//! Model abstraction (`BaseModel`), metadata enums, concrete `Model` (raw or rewritten binary source),
//! curated presets, and `ModelRegistry`.

pub mod registry;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::aws::{Arl, Arn};
use crate::error::{Error, Result};
use crate::source::SourceKind;
use crate::uri::{BaseURI, BaseURL, Lrl, URI, URL, URN};

pub use registry::ModelRegistry;

/// Architecture family of a model, used for prompt templating and engine selection.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelFamily {
    /// Meta Llama / TinyLlama architecture.
    Llama,
    /// HuggingFace SmolLM / SmolLM2 (Llama-compatible with ChatML template).
    SmolLm,
    /// Alibaba Qwen2 / Qwen2.5 architecture.
    Qwen2,
    /// Mistral / Mixtral architecture.
    Mistral,
    /// Anthropic Claude (typically remote via AWS Bedrock).
    Claude,
    /// Amazon Nova / Titan (remote via AWS Bedrock).
    AmazonNova,
    /// Custom or uncategorized architecture.
    Custom(String),
}

impl std::fmt::Display for ModelFamily {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Llama => write!(f, "llama"),
            Self::SmolLm => write!(f, "smollm"),
            Self::Qwen2 => write!(f, "qwen2"),
            Self::Mistral => write!(f, "mistral"),
            Self::Claude => write!(f, "claude"),
            Self::AmazonNova => write!(f, "amazon_nova"),
            Self::Custom(name) => write!(f, "{name}"),
        }
    }
}

/// Numeric weight precision / quantization format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelPrecision {
    /// 32-bit floating point.
    Fp32,
    /// 16-bit floating point.
    Fp16,
    /// BFloat16.
    Bf16,
    /// 8-bit integer / GGUF Q8_0.
    Q8_0,
    /// GGUF 6-bit K-quant.
    Q6K,
    /// GGUF 5-bit K-quant medium.
    Q5KM,
    /// GGUF 4-bit K-quant medium.
    Q4KM,
    /// GGUF 4-bit legacy quant (fast on CPU).
    Q4_0,
    /// GGUF 2-bit K-quant.
    Q2K,
    /// Remote/managed precision opaque to the local client.
    CloudManaged,
}

impl ModelPrecision {
    /// Approximate bytes per parameter for RAM footprint estimation.
    pub fn bytes_per_param(self) -> f64 {
        match self {
            Self::Fp32 => 4.0,
            Self::Fp16 | Self::Bf16 => 2.0,
            Self::Q8_0 => 1.06,
            Self::Q6K => 0.82,
            Self::Q5KM => 0.70,
            Self::Q4KM => 0.60,
            Self::Q4_0 => 0.56,
            Self::Q2K => 0.35,
            Self::CloudManaged => 0.0,
        }
    }
}

/// Where a model's weights or inference endpoint reside.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModelLocation {
    /// Hosted on HuggingFace Hub (primary local-cached source).
    Hf {
        /// Repository containing model weights.
        repo_id: String,
        /// Target weight filename inside the repository.
        filename: String,
        /// Git revision/branch/commit (e.g. `"main"`).
        revision: String,
        /// Optional separate repo hosting `tokenizer.json`.
        tokenizer_repo_id: Option<String>,
        /// Tokenizer filename (defaults to `"tokenizer.json"`).
        tokenizer_filename: Option<String>,
    },
    /// Stored in an AWS S3 bucket and synced locally when run on host.
    AwsS3 {
        /// S3 bucket name.
        bucket: String,
        /// Object key for the model weights.
        key: String,
        /// Optional object key for `tokenizer.json`.
        tokenizer_key: Option<String>,
    },
    /// Served remotely on AWS Bedrock.
    AwsBedrock {
        /// Bedrock model identifier or foundation-model ARN.
        model_id: String,
    },
    /// Served remotely on an AWS SageMaker endpoint.
    AwsSageMaker {
        /// SageMaker endpoint name or endpoint ARN.
        endpoint_name: String,
    },
    /// Directly present on the local filesystem.
    Local {
        /// Path to weights file.
        weights_path: PathBuf,
        /// Optional path to `tokenizer.json`.
        tokenizer_path: Option<PathBuf>,
    },
}

impl ModelLocation {
    /// Returns the `SourceKind` corresponding to this location.
    pub fn source_kind(&self) -> SourceKind {
        match self {
            Self::Hf { .. } => SourceKind::Hf,
            Self::AwsS3 { .. } => SourceKind::AwsS3,
            Self::AwsBedrock { .. } => SourceKind::AwsBedrock,
            Self::AwsSageMaker { .. } => SourceKind::AwsSageMaker,
            Self::Local { .. } => SourceKind::Local,
        }
    }

    /// Returns `true` when this location represents a remote-only cloud inference endpoint.
    pub fn is_remote_endpoint(&self) -> bool {
        matches!(self, Self::AwsBedrock { .. } | Self::AwsSageMaker { .. })
    }

    /// Parses any generic identifier (`file://`, local path, `hf://`, `s3://`, `arn:aws:...`, `lrn:...`)
    /// into a typed `ModelLocation` via `URI::parse`.
    pub fn from_uri(raw: &str) -> Result<Self> {
        let uri = URI::parse(raw)?;
        Self::from_parsed_uri(&uri)
    }

    /// Converts a parsed `URI` (`URL` or `URN`) into a `ModelLocation`.
    pub fn from_parsed_uri(uri: &URI) -> Result<Self> {
        match uri {
            URI::Urn(URN::Arn(arn)) => {
                if let Some((bucket, key)) = arn.as_s3() {
                    return Ok(Self::AwsS3 {
                        bucket: bucket.to_string(),
                        key: key.to_string(),
                        tokenizer_key: None,
                    });
                }
                if let Some(model_id) = arn.as_bedrock_model_id() {
                    return Ok(Self::AwsBedrock {
                        model_id: model_id.to_string(),
                    });
                }
                if let Some(endpoint_name) = arn.as_sagemaker_endpoint() {
                    return Ok(Self::AwsSageMaker {
                        endpoint_name: endpoint_name.to_string(),
                    });
                }
                Err(Error::Config(format!("unsupported model ARN: '{arn}'")))
            }
            URI::Url(URL::Arl(arl)) => {
                if let Some((bucket, key)) = arl.as_s3() {
                    return Ok(Self::AwsS3 {
                        bucket: bucket.to_string(),
                        key: key.to_string(),
                        tokenizer_key: arl.query_param("tokenizer").map(ToString::to_string),
                    });
                }
                Err(Error::Config(format!(
                    "unsupported AWS locator ARL for ModelLocation: '{arl}'"
                )))
            }
            URI::Url(URL::Lrl(lrl)) => Ok(Self::Local {
                weights_path: lrl.to_path()?,
                tokenizer_path: lrl.query_param("tokenizer").map(PathBuf::from),
            }),
            URI::Urn(URN::Lrn(lrn)) => {
                let lrl = lrn.to_lrl();
                Ok(Self::Local {
                    weights_path: lrl.to_path()?,
                    tokenizer_path: None,
                })
            }
            URI::Url(URL::Http(url)) if url.is_hf() => {
                let owner = url
                    .host()
                    .ok_or_else(|| Error::Config(format!("hf URL missing owner: '{url}'")))?;
                let segments = url.segments();
                if segments.len() < 2 {
                    return Err(Error::Config(format!(
                        "hf URL must be hf://<owner>/<repo>/<filename>: '{url}'"
                    )));
                }
                let repo_id = format!("{owner}/{}", segments[0]);
                let filename = segments[1..].join("/");
                let revision = url.query_param("revision").unwrap_or("main").to_string();
                Ok(Self::Hf {
                    repo_id,
                    filename,
                    revision,
                    tokenizer_repo_id: url.query_param("tokenizer_repo").map(ToString::to_string),
                    tokenizer_filename: url.query_param("tokenizer").map(ToString::to_string),
                })
            }
            other => Err(Error::Config(format!(
                "cannot resolve ModelLocation from URI '{other}'"
            ))),
        }
    }

    /// Converts this `ModelLocation` into a canonical `URI` (`URL` or `URN`).
    pub fn to_uri(&self, aws_region: &str) -> Result<URI> {
        match self {
            Self::Hf {
                repo_id,
                filename,
                revision,
                ..
            } => Ok(URI::Url(URL::hf_locator(repo_id, revision, filename)?)),
            Self::AwsS3 { bucket, key, .. } => Ok(URI::Url(URL::Arl(Arl::s3(bucket, key)))),
            Self::AwsBedrock { model_id } => {
                let arn = if model_id.starts_with("arn:") {
                    Arn::parse(model_id)?
                } else {
                    Arn::bedrock_model(aws_region, model_id)?
                };
                Ok(URI::Urn(URN::Arn(arn)))
            }
            Self::AwsSageMaker { endpoint_name } => {
                let arn = if endpoint_name.starts_with("arn:") {
                    Arn::parse(endpoint_name)?
                } else {
                    Arn::sagemaker_endpoint(aws_region, "", endpoint_name)?
                };
                Ok(URI::Urn(URN::Arn(arn)))
            }
            Self::Local { weights_path, .. } => Ok(URI::from(Lrl::disk(weights_path))),
        }
    }
}

/// Feature flags describing what a model supports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapabilities {
    /// Supports conversational multi-turn chat.
    pub chat: bool,
    /// Supports incremental token streaming.
    pub streaming: bool,
    /// Supports structured tool/function calling.
    pub tool_calling: bool,
    /// Maximum supported context window in tokens.
    pub context_length: usize,
}

impl Default for ModelCapabilities {
    fn default() -> Self {
        Self {
            chat: true,
            streaming: true,
            tool_calling: true,
            context_length: 2048,
        }
    }
}

/// Serializable specification describing any local or remote model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSpec {
    /// Unique alias/identifier within Yggdryl (e.g. `"smollm2-135m-q4"`).
    pub id: String,
    /// Human-readable display name.
    pub display_name: String,
    /// Architecture family.
    pub family: ModelFamily,
    /// Weight precision / quantization.
    pub precision: ModelPrecision,
    /// Approximate parameter count in millions (e.g. `135` for 135M).
    pub params_millions: u64,
    /// Primary location of the model artifact or cloud endpoint.
    pub location: ModelLocation,
    /// Optional cloud fallback model ID when local hardware cannot fit this model.
    pub cloud_fallback_id: Option<String>,
    /// Functional capabilities.
    pub capabilities: ModelCapabilities,
}

impl ModelSpec {
    /// Canonical logical URN for this model (`urn:yggdryl:model:<family>:<id>`).
    pub fn urn(&self) -> URN {
        URN::model(&self.family.to_string(), &self.id)
    }

    /// Estimates runtime memory footprint in bytes (weights + KV cache overhead).
    pub fn estimated_memory_bytes(&self) -> u64 {
        if self.location.is_remote_endpoint() {
            return 0;
        }
        let params = (self.params_millions as f64) * 1_000_000.0;
        let weight_bytes = params * self.precision.bytes_per_param();
        let overhead = (weight_bytes * 0.35) + (64.0 * 1024.0 * 1024.0);
        (weight_bytes + overhead) as u64
    }
}

/// Resolved local paths ready for an inference engine to load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelArtifact {
    /// Model specification.
    pub spec: ModelSpec,
    /// Path to locally materialized weights (if local execution).
    pub weights_path: Option<PathBuf>,
    /// Path to locally materialized tokenizer JSON (if local execution).
    pub tokenizer_path: Option<PathBuf>,
    /// `true` if served from the local cache without network download.
    pub from_cache: bool,
}

/// Core abstract `BaseModel` trait implemented by all model descriptors.
pub trait BaseModel: Send + Sync {
    /// Unique model identifier.
    fn id(&self) -> &str;

    /// Human-readable display name.
    fn display_name(&self) -> &str;

    /// Architecture family.
    fn family(&self) -> &ModelFamily;

    /// Quantization / numeric precision.
    fn precision(&self) -> ModelPrecision;

    /// Primary location (`Hf`, `AwsS3`, `AwsBedrock`, `AwsSageMaker`, `Local`).
    fn location(&self) -> &ModelLocation;

    /// Functional capabilities.
    fn capabilities(&self) -> &ModelCapabilities;

    /// Estimated RAM needed for local execution (0 for remote-only endpoints).
    fn estimated_memory_bytes(&self) -> u64;

    /// Full serializable specification snapshot.
    fn spec(&self) -> &ModelSpec;

    /// Whether this model requires a remote cloud backend.
    fn is_remote_only(&self) -> bool {
        self.location().is_remote_endpoint()
    }
}

/// Concrete `Model` implementing `BaseModel`.
#[derive(Debug, Clone)]
pub struct Model {
    spec: ModelSpec,
}

impl Model {
    /// Wraps a `ModelSpec` into a `Model`.
    pub fn new(spec: ModelSpec) -> Self {
        Self { spec }
    }

    /// Consumes `self` and returns the inner `ModelSpec`.
    pub fn into_spec(self) -> ModelSpec {
        self.spec
    }
}

impl BaseModel for Model {
    fn id(&self) -> &str {
        &self.spec.id
    }

    fn display_name(&self) -> &str {
        &self.spec.display_name
    }

    fn family(&self) -> &ModelFamily {
        &self.spec.family
    }

    fn precision(&self) -> ModelPrecision {
        self.spec.precision
    }

    fn location(&self) -> &ModelLocation {
        &self.spec.location
    }

    fn capabilities(&self) -> &ModelCapabilities {
        &self.spec.capabilities
    }

    fn estimated_memory_bytes(&self) -> u64 {
        self.spec.estimated_memory_bytes()
    }

    fn spec(&self) -> &ModelSpec {
        &self.spec
    }
}

/// Curated presets for lightweight local HuggingFace models and AWS cloud models.
pub struct ModelPresets;

impl ModelPresets {
    /// Ultra-lightweight SmolLM2-135M-Instruct (Q4_0 GGUF, ~88 MB).
    pub fn smollm2_135m_q4() -> Model {
        Model::new(ModelSpec {
            id: "smollm2-135m-q4".to_string(),
            display_name: "SmolLM2 135M Instruct (Q4_0 GGUF)".to_string(),
            family: ModelFamily::SmolLm,
            precision: ModelPrecision::Q4_0,
            params_millions: 135,
            location: ModelLocation::Hf {
                repo_id: "bartowski/SmolLM2-135M-Instruct-GGUF".to_string(),
                filename: "SmolLM2-135M-Instruct-Q4_0.gguf".to_string(),
                revision: "main".to_string(),
                tokenizer_repo_id: Some("HuggingFaceTB/SmolLM2-135M-Instruct".to_string()),
                tokenizer_filename: Some("tokenizer.json".to_string()),
            },
            cloud_fallback_id: Some("aws-claude-haiku".to_string()),
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 2048,
            },
        })
    }

    /// Lightweight SmolLM2-360M-Instruct (Q4_K_M GGUF, ~270 MB).
    pub fn smollm2_360m_q4() -> Model {
        Model::new(ModelSpec {
            id: "smollm2-360m-q4".to_string(),
            display_name: "SmolLM2 360M Instruct (Q4_K_M GGUF)".to_string(),
            family: ModelFamily::SmolLm,
            precision: ModelPrecision::Q4KM,
            params_millions: 360,
            location: ModelLocation::Hf {
                repo_id: "bartowski/SmolLM2-360M-Instruct-GGUF".to_string(),
                filename: "SmolLM2-360M-Instruct-Q4_K_M.gguf".to_string(),
                revision: "main".to_string(),
                tokenizer_repo_id: Some("HuggingFaceTB/SmolLM2-360M-Instruct".to_string()),
                tokenizer_filename: Some("tokenizer.json".to_string()),
            },
            cloud_fallback_id: Some("aws-claude-haiku".to_string()),
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 4096,
            },
        })
    }

    /// Compact Qwen2.5-0.5B-Instruct (Q4_K_M GGUF, ~400 MB).
    pub fn qwen25_0_5b_q4() -> Model {
        Model::new(ModelSpec {
            id: "qwen2.5-0.5b-q4".to_string(),
            display_name: "Qwen2.5 0.5B Instruct (Q4_K_M GGUF)".to_string(),
            family: ModelFamily::Qwen2,
            precision: ModelPrecision::Q4KM,
            params_millions: 500,
            location: ModelLocation::Hf {
                repo_id: "Qwen/Qwen2.5-0.5B-Instruct-GGUF".to_string(),
                filename: "qwen2.5-0.5b-instruct-q4_k_m.gguf".to_string(),
                revision: "main".to_string(),
                tokenizer_repo_id: Some("Qwen/Qwen2.5-0.5B-Instruct".to_string()),
                tokenizer_filename: Some("tokenizer.json".to_string()),
            },
            cloud_fallback_id: Some("aws-claude-haiku".to_string()),
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 4096,
            },
        })
    }

    /// Larger local Llama 3.1 8B Q4_K_M (~5.2 GiB RAM) — runs on workstations or auto-offloads to AWS.
    pub fn llama3_8b_q4() -> Model {
        Model::new(ModelSpec {
            id: "llama3-8b-q4".to_string(),
            display_name: "Meta Llama 3.1 8B Instruct (Q4_K_M GGUF)".to_string(),
            family: ModelFamily::Llama,
            precision: ModelPrecision::Q4KM,
            params_millions: 8000,
            location: ModelLocation::Hf {
                repo_id: "bartowski/Meta-Llama-3.1-8B-Instruct-GGUF".to_string(),
                filename: "Meta-Llama-3.1-8B-Instruct-Q4_K_M.gguf".to_string(),
                revision: "main".to_string(),
                tokenizer_repo_id: Some("unsloth/Meta-Llama-3.1-8B-Instruct".to_string()),
                tokenizer_filename: Some("tokenizer.json".to_string()),
            },
            cloud_fallback_id: Some("aws-claude-sonnet".to_string()),
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 8192,
            },
        })
    }

    /// Remote AWS Bedrock Claude 3.5 Haiku model.
    pub fn aws_claude_haiku() -> Model {
        Model::new(ModelSpec {
            id: "aws-claude-haiku".to_string(),
            display_name: "AWS Bedrock Claude 3.5 Haiku".to_string(),
            family: ModelFamily::Claude,
            precision: ModelPrecision::CloudManaged,
            params_millions: 0,
            location: ModelLocation::AwsBedrock {
                model_id: "anthropic.claude-3-5-haiku-20241022-v1:0".to_string(),
            },
            cloud_fallback_id: None,
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 200_000,
            },
        })
    }

    /// Remote AWS Bedrock Claude 3.7 Sonnet model.
    pub fn aws_claude_sonnet() -> Model {
        Model::new(ModelSpec {
            id: "aws-claude-sonnet".to_string(),
            display_name: "AWS Bedrock Claude 3.7 Sonnet".to_string(),
            family: ModelFamily::Claude,
            precision: ModelPrecision::CloudManaged,
            params_millions: 0,
            location: ModelLocation::AwsBedrock {
                model_id: "anthropic.claude-3-7-sonnet-20250219-v1:0".to_string(),
            },
            cloud_fallback_id: None,
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 200_000,
            },
        })
    }

    /// Returns all built-in presets.
    pub fn all() -> Vec<Model> {
        vec![
            Self::smollm2_135m_q4(),
            Self::smollm2_360m_q4(),
            Self::qwen25_0_5b_q4(),
            Self::llama3_8b_q4(),
            Self::aws_claude_haiku(),
            Self::aws_claude_sonnet(),
        ]
    }
}
