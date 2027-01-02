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

/// Architecture family of a model, used for prompt templating, geometry inference, and engine selection.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelFamily {
    /// Meta Llama / TinyLlama architecture.
    Llama,
    /// HuggingFace SmolLM / SmolLM2 (Llama-compatible with ChatML template).
    SmolLm,
    /// Alibaba Qwen2 / Qwen2.5 dense architecture.
    Qwen2,
    /// Alibaba Qwen3 / Qwen3.5 dense architecture.
    Qwen3,
    /// Alibaba Qwen3 / Qwen3.5 sparse Mixture-of-Experts architecture (e.g. 30B-A3B, 122B-A10B, 235B-A22B).
    Qwen3Moe,
    /// DeepSeek dense distillations and sparse MLA/MoE architectures (V2, V3, R1).
    DeepSeek,
    /// Mistral dense architecture.
    Mistral,
    /// Mistral sparse Mixture-of-Experts architecture (Mixtral 8x7B / 8x22B).
    Mixtral,
    /// Google Gemma 2 / Gemma 3 / Gemma 4 architecture.
    Gemma,
    /// Z.ai / THUDM GLM-4 / GLM-4.5 / GLM-5 architecture.
    Glm,
    /// NVIDIA Nemotron dense & hybrid-MoE architecture.
    Nemotron,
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
            Self::Qwen3 => write!(f, "qwen3"),
            Self::Qwen3Moe => write!(f, "qwen3_moe"),
            Self::DeepSeek => write!(f, "deepseek"),
            Self::Mistral => write!(f, "mistral"),
            Self::Mixtral => write!(f, "mixtral"),
            Self::Gemma => write!(f, "gemma"),
            Self::Glm => write!(f, "glm"),
            Self::Nemotron => write!(f, "nemotron"),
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
    /// GGUF 3-bit K-quant (`Q3_K`, ~0.43 bytes/param).
    Q3K,
    /// GGUF 2-bit K-quant (`Q2_K`, ~0.33 bytes/param).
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
            Self::Q8_0 => 1.0625,
            Self::Q6K => 0.8203,
            Self::Q5KM => 0.70,
            Self::Q4KM => 0.60,
            Self::Q4_0 => 0.5625,
            Self::Q3K => 0.4297,
            Self::Q2K => 0.3281,
            Self::CloudManaged => 0.0,
        }
    }

    /// Small quantization quality penalty subtracted from base ECI `intelligence_index`
    /// so quant-ladder selection naturally prefers higher-precision quants when speed stays usable.
    pub fn intelligence_penalty(self) -> f32 {
        match self {
            Self::Fp32 | Self::Fp16 | Self::Bf16 | Self::CloudManaged => 0.0,
            Self::Q8_0 => 0.05,
            Self::Q6K => 0.25,
            Self::Q5KM => 0.45,
            Self::Q4KM => 0.85,
            Self::Q4_0 => 1.25,
            Self::Q3K => 2.80,
            Self::Q2K => 5.50,
        }
    }
}

/// KV-cache numeric quantization precision negotiated dynamically under memory pressure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum KvCachePrecision {
    /// Full 16-bit floating-point KV cache (`2.0` bytes/element).
    #[default]
    Fp16,
    /// 8-bit block-quantized KV cache (`Q8_0`, `1.0625` bytes/element: 34 bytes / 32 elements).
    Q8_0,
    /// 4-bit block-quantized KV cache (`Q4_0`, `0.5625` bytes/element: 18 bytes / 32 elements).
    Q4_0,
}

impl KvCachePrecision {
    /// Storage bytes per scalar KV element including block scale overhead.
    pub const fn bytes_per_element(self) -> f64 {
        match self {
            Self::Fp16 => 2.0,
            Self::Q8_0 => 1.0625,
            Self::Q4_0 => 0.5625,
        }
    }

    /// Steps down one notch along the KV quantization ladder (`Fp16 -> Q8_0 -> Q4_0`).
    pub const fn downgrade(self) -> Option<Self> {
        match self {
            Self::Fp16 => Some(Self::Q8_0),
            Self::Q8_0 => Some(Self::Q4_0),
            Self::Q4_0 => None,
        }
    }

    /// Relative attention recall fidelity factor (`0.0..=1.0`).
    pub const fn quality_retention(self) -> f32 {
        match self {
            Self::Fp16 => 1.0,
            Self::Q8_0 => 0.996,
            Self::Q4_0 => 0.978,
        }
    }
}

impl std::fmt::Display for KvCachePrecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fp16 => write!(f, "fp16"),
            Self::Q8_0 => write!(f, "q8_0"),
            Self::Q4_0 => write!(f, "q4_0"),
        }
    }
}

/// Speculative decoding hierarchy ordered across zero-VRAM lookup, native MTP heads, and paired drafters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SpeculativeMethod {
    /// Standard single-token autoregressive decoding.
    #[default]
    None,
    /// Zero-VRAM N-gram prompt and generation suffix lookup drafter.
    PromptLookup,
    /// Native Multi-Token Prediction (MTP) heads embedded in the model (e.g. DeepSeek-V3, Qwen3).
    Mtp,
    /// DFlash block-diffusion speculative drafter.
    DFlash,
    /// DSpark compact speculative drafter.
    DSpark,
    /// DFlash2 second-generation block-diffusion speculative drafter.
    DFlash2,
    /// LiLiCorr linear-lightweight correlated speculative drafter.
    LiLiCorr,
}

impl SpeculativeMethod {
    /// Expected decode throughput multiplier when verification compute is available.
    pub const fn expected_decode_speedup(self) -> f64 {
        match self {
            Self::None => 1.0,
            Self::PromptLookup => 1.35,
            Self::LiLiCorr => 1.75,
            Self::Mtp => 1.85,
            Self::DSpark => 1.95,
            Self::DFlash => 2.25,
            Self::DFlash2 => 2.55,
        }
    }

    /// Additional resident VRAM/RAM footprint required for auxiliary drafter weights.
    pub const fn extra_drafter_vram_bytes(self) -> u64 {
        const MIB: u64 = 1024 * 1024;
        match self {
            Self::None | Self::PromptLookup => 0,
            Self::Mtp => 128 * MIB,
            Self::LiLiCorr => 192 * MIB,
            Self::DSpark => 256 * MIB,
            Self::DFlash => 512 * MIB,
            Self::DFlash2 => 640 * MIB,
        }
    }
}

impl std::fmt::Display for SpeculativeMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => write!(f, "none"),
            Self::PromptLookup => write!(f, "prompt_lookup"),
            Self::Mtp => write!(f, "mtp"),
            Self::DFlash => write!(f, "dflash"),
            Self::DSpark => write!(f, "dspark"),
            Self::DFlash2 => write!(f, "dflash2"),
            Self::LiLiCorr => write!(f, "lilicorr"),
        }
    }
}

/// Structural transformer & sparse-MoE geometry used for exact GQA KV sizing,
/// active vs. total parameter bandwidth calculation, and 3-tier placement planning.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelArchitectureGeometry {
    /// Active parameters evaluated per token in millions (much smaller than total params for sparse MoE).
    pub active_params_millions: u64,
    /// Number of transformer blocks/layers.
    pub num_layers: u32,
    /// Number of query attention heads per layer.
    pub num_attention_heads: u32,
    /// Number of key/value GQA/MLA heads per layer.
    pub num_kv_heads: u32,
    /// Per-head attention dimension.
    pub head_dim: u32,
    /// Residual stream hidden dimension.
    pub hidden_size: u32,
    /// Whether this model uses sparse Mixture-of-Experts FFN routing.
    pub is_moe: bool,
    /// Total routed experts per MoE layer (`1` for dense models).
    pub num_experts: u32,
    /// Active routed experts evaluated per token per MoE layer (`1` for dense models).
    pub num_active_experts: u32,
    /// Fraction of total weight bytes occupied by always-active shared tensors (embeddings, norms, attention, shared FFN, router gates, LM head).
    pub shared_weight_ratio: f64,
    /// ECI-inspired capability score (`0.0..=100.0`) used for usable-tier model ranking.
    pub intelligence_index: f32,
    /// Preferred speculative decoding method for this architecture.
    pub speculative_method: SpeculativeMethod,
    /// Optional paired drafter model identifier.
    pub drafter_model_id: Option<String>,
}

impl Default for ModelArchitectureGeometry {
    fn default() -> Self {
        Self::infer_for_spec(&ModelFamily::Llama, 8000)
    }
}

impl ModelArchitectureGeometry {
    /// Total scalar KV elements appended across all layers per token (`2 * num_layers * num_kv_heads * head_dim`).
    pub fn kv_elements_per_token(&self) -> u64 {
        2u64.saturating_mul(self.num_layers as u64)
            .saturating_mul(self.num_kv_heads as u64)
            .saturating_mul(self.head_dim as u64)
    }

    /// Infers realistic GQA / MLA / sparse-MoE geometry from `(family, params_millions)`.
    pub fn infer_for_spec(family: &ModelFamily, params_millions: u64) -> Self {
        if params_millions == 0 || matches!(family, ModelFamily::Claude | ModelFamily::AmazonNova) {
            return Self {
                active_params_millions: 0,
                num_layers: 0,
                num_attention_heads: 0,
                num_kv_heads: 0,
                head_dim: 128,
                hidden_size: 0,
                is_moe: false,
                num_experts: 1,
                num_active_experts: 1,
                shared_weight_ratio: 1.0,
                intelligence_index: 88.0,
                speculative_method: SpeculativeMethod::None,
                drafter_model_id: None,
            };
        }

        match family {
            ModelFamily::Qwen3Moe => {
                if params_millions >= 160_000 {
                    // Qwen3-235B-A22B / Qwen3.5-397B-A17B class
                    let active = (params_millions / 11).clamp(17_000, 24_000);
                    Self {
                        active_params_millions: active,
                        num_layers: 94,
                        num_attention_heads: 64,
                        num_kv_heads: 4,
                        head_dim: 128,
                        hidden_size: 4096,
                        is_moe: true,
                        num_experts: 128,
                        num_active_experts: 8,
                        shared_weight_ratio: 0.035,
                        intelligence_index: 92.5,
                        speculative_method: SpeculativeMethod::DFlash2,
                        drafter_model_id: Some("qwen3-235b-dflash2".to_string()),
                    }
                } else if params_millions >= 70_000 {
                    // Qwen3.5-122B-A10B class
                    Self {
                        active_params_millions: 10_000,
                        num_layers: 64,
                        num_attention_heads: 64,
                        num_kv_heads: 4,
                        head_dim: 128,
                        hidden_size: 4096,
                        is_moe: true,
                        num_experts: 128,
                        num_active_experts: 8,
                        shared_weight_ratio: 0.040,
                        intelligence_index: 87.5,
                        speculative_method: SpeculativeMethod::DFlash2,
                        drafter_model_id: Some("qwen3-122b-dflash2".to_string()),
                    }
                } else if params_millions >= 20_000 {
                    // Qwen3-30B-A3B / Qwen3.5-35B-A3B class
                    Self {
                        active_params_millions: 3_050,
                        num_layers: 48,
                        num_attention_heads: 32,
                        num_kv_heads: 4,
                        head_dim: 128,
                        hidden_size: 2048,
                        is_moe: true,
                        num_experts: 128,
                        num_active_experts: 8,
                        shared_weight_ratio: 0.045,
                        intelligence_index: 79.0,
                        speculative_method: SpeculativeMethod::DFlash2,
                        drafter_model_id: Some("qwen3-30b-a3b-dflash2".to_string()),
                    }
                } else {
                    let active = (params_millions / 8).max(400);
                    Self {
                        active_params_millions: active,
                        num_layers: 28,
                        num_attention_heads: 16,
                        num_kv_heads: 4,
                        head_dim: 128,
                        hidden_size: 2048,
                        is_moe: true,
                        num_experts: 64,
                        num_active_experts: 8,
                        shared_weight_ratio: 0.08,
                        intelligence_index: 68.0,
                        speculative_method: SpeculativeMethod::DFlash,
                        drafter_model_id: None,
                    }
                }
            }
            ModelFamily::Mixtral => {
                if params_millions > 70_000 {
                    // Mixtral 8x22B (~141B total, ~39B active)
                    Self {
                        active_params_millions: 39_000,
                        num_layers: 56,
                        num_attention_heads: 48,
                        num_kv_heads: 8,
                        head_dim: 128,
                        hidden_size: 6144,
                        is_moe: true,
                        num_experts: 8,
                        num_active_experts: 2,
                        shared_weight_ratio: 0.06,
                        intelligence_index: 80.5,
                        speculative_method: SpeculativeMethod::PromptLookup,
                        drafter_model_id: None,
                    }
                } else {
                    // Mixtral 8x7B (~46.7B total, ~12.9B active)
                    let active = ((params_millions as f64) * 0.276).round() as u64;
                    Self {
                        active_params_millions: active.max(1),
                        num_layers: 32,
                        num_attention_heads: 32,
                        num_kv_heads: 8,
                        head_dim: 128,
                        hidden_size: 4096,
                        is_moe: true,
                        num_experts: 8,
                        num_active_experts: 2,
                        shared_weight_ratio: 0.07,
                        intelligence_index: 73.5,
                        speculative_method: SpeculativeMethod::PromptLookup,
                        drafter_model_id: None,
                    }
                }
            }
            ModelFamily::DeepSeek if params_millions >= 15_000 => {
                if params_millions >= 300_000 {
                    // DeepSeek-V3 / R1 671B-A37B (MLA compressed KV + native MTP)
                    Self {
                        active_params_millions: 37_000,
                        num_layers: 61,
                        num_attention_heads: 128,
                        num_kv_heads: 2,
                        head_dim: 128,
                        hidden_size: 7168,
                        is_moe: true,
                        num_experts: 256,
                        num_active_experts: 8,
                        shared_weight_ratio: 0.032,
                        intelligence_index: 95.5,
                        speculative_method: SpeculativeMethod::Mtp,
                        drafter_model_id: None,
                    }
                } else if params_millions >= 100_000 {
                    // DeepSeek-V2 236B-A21B
                    Self {
                        active_params_millions: 21_000,
                        num_layers: 60,
                        num_attention_heads: 128,
                        num_kv_heads: 2,
                        head_dim: 128,
                        hidden_size: 5120,
                        is_moe: true,
                        num_experts: 160,
                        num_active_experts: 6,
                        shared_weight_ratio: 0.04,
                        intelligence_index: 86.5,
                        speculative_method: SpeculativeMethod::Mtp,
                        drafter_model_id: None,
                    }
                } else {
                    // DeepSeek-V2-Lite 16B-A2.4B
                    Self {
                        active_params_millions: 2_400,
                        num_layers: 27,
                        num_attention_heads: 16,
                        num_kv_heads: 2,
                        head_dim: 128,
                        hidden_size: 2048,
                        is_moe: true,
                        num_experts: 64,
                        num_active_experts: 6,
                        shared_weight_ratio: 0.08,
                        intelligence_index: 71.0,
                        speculative_method: SpeculativeMethod::Mtp,
                        drafter_model_id: None,
                    }
                }
            }
            ModelFamily::Nemotron if params_millions >= 25_000 => {
                // Nemotron-3 Nano 30B-A3B / Super 120B-A12B hybrid MoE
                let active = (params_millions / 10).max(3_000);
                let (layers, intel) = if params_millions >= 80_000 {
                    (64, 88.0)
                } else {
                    (48, 78.0)
                };
                Self {
                    active_params_millions: active,
                    num_layers: layers,
                    num_attention_heads: 32,
                    num_kv_heads: 4,
                    head_dim: 128,
                    hidden_size: 2688,
                    is_moe: true,
                    num_experts: 128,
                    num_active_experts: 8,
                    shared_weight_ratio: 0.05,
                    intelligence_index: intel,
                    speculative_method: SpeculativeMethod::Mtp,
                    drafter_model_id: None,
                }
            }
            ModelFamily::Glm if params_millions >= 80_000 => {
                // GLM-4.5 106B-A12B / GLM-5 355B-A32B MoE
                let active = (params_millions / 9).max(12_000);
                let intel = if params_millions >= 250_000 { 93.0 } else { 86.0 };
                Self {
                    active_params_millions: active,
                    num_layers: 62,
                    num_attention_heads: 64,
                    num_kv_heads: 4,
                    head_dim: 128,
                    hidden_size: 4096,
                    is_moe: true,
                    num_experts: 128,
                    num_active_experts: 8,
                    shared_weight_ratio: 0.045,
                    intelligence_index: intel,
                    speculative_method: SpeculativeMethod::Mtp,
                    drafter_model_id: None,
                }
            }
            _ => {
                // Dense transformer scaling across 135M .. 70B+
                let (num_layers, num_attention_heads, num_kv_heads, head_dim, hidden_size, mut intel) =
                    if params_millions <= 200 {
                        (30, 9, 3, 64, 576, 28.0)
                    } else if params_millions <= 450 {
                        (32, 15, 5, 64, 960, 35.0)
                    } else if params_millions <= 900 {
                        (24, 14, 2, 64, 896, 42.5)
                    } else if params_millions <= 2_200 {
                        (28, 16, 2, 128, 1536, 51.5)
                    } else if params_millions <= 5_000 {
                        (36, 16, 2, 128, 2048, 62.0)
                    } else if params_millions <= 10_500 {
                        (32, 32, 8, 128, 4096, 68.5)
                    } else if params_millions <= 20_000 {
                        (40, 40, 8, 128, 5120, 76.0)
                    } else if params_millions <= 40_000 {
                        (64, 40, 8, 128, 5120, 82.5)
                    } else {
                        (80, 64, 8, 128, 8192, 85.5)
                    };

                if matches!(family, ModelFamily::Qwen3 | ModelFamily::DeepSeek) {
                    intel += 3.5;
                } else if matches!(family, ModelFamily::Gemma) {
                    intel += 2.5;
                }

                let speculative_method = match family {
                    ModelFamily::Qwen3 if params_millions >= 4_000 => SpeculativeMethod::DFlash,
                    ModelFamily::Gemma if params_millions >= 9_000 => SpeculativeMethod::LiLiCorr,
                    _ => SpeculativeMethod::PromptLookup,
                };

                Self {
                    active_params_millions: params_millions,
                    num_layers,
                    num_attention_heads,
                    num_kv_heads,
                    head_dim,
                    hidden_size,
                    is_moe: false,
                    num_experts: 1,
                    num_active_experts: 1,
                    shared_weight_ratio: 1.0,
                    intelligence_index: intel,
                    speculative_method,
                    drafter_model_id: None,
                }
            }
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

    /// Exact on-disk weight file size when locally materialized, if available.
    pub fn local_weight_bytes(&self) -> Option<u64> {
        if let ModelLocation::Local { weights_path, .. } = &self.location {
            std::fs::metadata(weights_path).ok().map(|m| m.len())
        } else {
            None
        }
    }

    /// Infers structural transformer & sparse-MoE geometry for this model specification.
    pub fn geometry(&self) -> ModelArchitectureGeometry {
        let mut geom = ModelArchitectureGeometry::infer_for_spec(&self.family, self.params_millions);
        geom.intelligence_index =
            (geom.intelligence_index - self.precision.intelligence_penalty()).clamp(0.0, 100.0);
        geom
    }

    /// Exact GQA/MLA KV-cache bytes required per token at `kv_precision`.
    pub fn kv_bytes_per_token(&self, kv_precision: KvCachePrecision) -> u64 {
        if self.location.is_remote_endpoint() {
            return 0;
        }
        let elems = self.geometry().kv_elements_per_token();
        ((elems as f64) * kv_precision.bytes_per_element()).ceil() as u64
    }

    /// Estimates FP16 GQA/MLA KV-cache bytes for `tokens` context length.
    pub fn estimated_kv_bytes_for_tokens(&self, tokens: usize) -> u64 {
        (tokens as u64).saturating_mul(self.kv_bytes_per_token(KvCachePrecision::Fp16))
    }

    /// Total weight bytes across all layers and experts (0 for remote-only cloud endpoints).
    pub fn total_weight_bytes(&self) -> u64 {
        if self.location.is_remote_endpoint() {
            return 0;
        }
        self.local_weight_bytes().unwrap_or_else(|| {
            ((self.params_millions as f64) * 1_000_000.0 * self.precision.bytes_per_param()).ceil()
                as u64
        })
    }

    /// Active weight bytes evaluated per generated token (for sparse MoE, shared tensors + active routed experts).
    pub fn active_weight_bytes(&self) -> u64 {
        if self.location.is_remote_endpoint() {
            return 0;
        }
        let total = self.total_weight_bytes();
        let geom = self.geometry();
        if !geom.is_moe || self.params_millions == 0 {
            return total;
        }
        let active_ratio = ((geom.active_params_millions as f64)
            / (self.params_millions.max(1) as f64))
            .clamp(geom.shared_weight_ratio.clamp(0.01, 1.0), 1.0);
        ((total as f64) * active_ratio).ceil() as u64
    }

    /// Minimum resident RAM/VRAM working set required to execute safely (shared layers + active expert bank floor + 64 MiB arena),
    /// enabling 30B–671B sparse MoE models to run via 3-tier SSD/RAM/VRAM expert streaming without OOM.
    pub fn minimum_resident_bytes(&self) -> u64 {
        if self.location.is_remote_endpoint() {
            return 0;
        }
        const SCRATCH_ARENA_BYTES: u64 = 64 * 1024 * 1024;
        let total = self.total_weight_bytes();
        let geom = self.geometry();
        if !geom.is_moe {
            return total.saturating_add(SCRATCH_ARENA_BYTES);
        }
        let shared_bytes = ((total as f64) * geom.shared_weight_ratio.clamp(0.01, 1.0)) as u64;
        let active_routed_per_step = self.active_weight_bytes().saturating_sub(shared_bytes);
        let layers = (geom.num_layers.max(1)) as u64;
        let per_layer_active = (active_routed_per_step / layers).max(1024 * 1024);
        let expert_floor = per_layer_active
            .saturating_mul(8)
            .max(active_routed_per_step / 4);
        shared_bytes
            .saturating_add(expert_floor)
            .saturating_add(SCRATCH_ARENA_BYTES)
    }

    /// Estimates runtime memory footprint in bytes (using exact on-disk bytes for local rewritten
    /// models when present, plus KV cache & activation headroom).
    pub fn estimated_memory_bytes(&self) -> u64 {
        if self.location.is_remote_endpoint() {
            return 0;
        }
        let weight_bytes = self.total_weight_bytes() as f64;
        let overhead = (weight_bytes * 0.35) + (64.0 * 1024.0 * 1024.0);
        (weight_bytes + overhead) as u64
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn gguf_value_as_u64(val: &candle_core::quantized::gguf_file::Value) -> Option<u64> {
    use candle_core::quantized::gguf_file::Value;
    match val {
        Value::U8(v) => Some(*v as u64),
        Value::U16(v) => Some(*v as u64),
        Value::U32(v) => Some(*v as u64),
        Value::U64(v) => Some(*v),
        Value::I8(v) if *v >= 0 => Some(*v as u64),
        Value::I16(v) if *v >= 0 => Some(*v as u64),
        Value::I32(v) if *v >= 0 => Some(*v as u64),
        Value::I64(v) if *v >= 0 => Some(*v as u64),
        _ => None,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn gguf_meta_u64(
    metadata: &std::collections::HashMap<String, candle_core::quantized::gguf_file::Value>,
    arch: Option<&str>,
    suffix: &str,
) -> Option<u64> {
    if let Some(a) = arch {
        let key = format!("{a}.{suffix}");
        if let Some(v) = metadata.get(&key).and_then(gguf_value_as_u64) {
            return Some(v);
        }
    }
    metadata
        .iter()
        .find(|(k, _)| k.ends_with(&format!(".{suffix}")))
        .and_then(|(_, v)| gguf_value_as_u64(v))
}

#[cfg(target_arch = "wasm32")]
mod wasm_gguf_reader {
    use std::collections::{BTreeMap, HashMap};

    use super::GgufHeaderSummary;
    use crate::error::{Error, Result};

    enum GgufMetaVal {
        U64(u64),
        Str(String),
        ArrayLen(usize),
        Other,
    }

    struct ByteCursor<'a> {
        buf: &'a [u8],
        pos: usize,
        is_v1: bool,
    }

    impl<'a> ByteCursor<'a> {
        fn take(&mut self, n: usize) -> Result<&'a [u8]> {
            let end = self
                .pos
                .checked_add(n)
                .ok_or_else(|| Error::Engine("GGUF header offset overflow".to_string()))?;
            if end > self.buf.len() {
                return Err(Error::Engine(format!(
                    "truncated GGUF header at byte {} (needed {n}, len {})",
                    self.pos,
                    self.buf.len()
                )));
            }
            let slice = &self.buf[self.pos..end];
            self.pos = end;
            Ok(slice)
        }

        fn read_u8(&mut self) -> Result<u8> {
            Ok(self.take(1)?[0])
        }

        fn read_i8(&mut self) -> Result<i8> {
            Ok(self.read_u8()? as i8)
        }

        fn read_u16(&mut self) -> Result<u16> {
            let b = self.take(2)?;
            Ok(u16::from_le_bytes([b[0], b[1]]))
        }

        fn read_i16(&mut self) -> Result<i16> {
            let b = self.take(2)?;
            Ok(i16::from_le_bytes([b[0], b[1]]))
        }

        fn read_u32(&mut self) -> Result<u32> {
            let b = self.take(4)?;
            Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        }

        fn read_i32(&mut self) -> Result<i32> {
            let b = self.take(4)?;
            Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        }

        fn read_u64(&mut self) -> Result<u64> {
            let b = self.take(8)?;
            Ok(u64::from_le_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ]))
        }

        fn read_i64(&mut self) -> Result<i64> {
            let b = self.take(8)?;
            Ok(i64::from_le_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ]))
        }

        fn read_count(&mut self) -> Result<usize> {
            let raw = if self.is_v1 {
                self.read_u32()? as u64
            } else {
                self.read_u64()?
            };
            usize::try_from(raw)
                .map_err(|_| Error::Engine(format!("GGUF count {raw} exceeds usize")))
        }

        fn read_str(&mut self) -> Result<String> {
            let len = self.read_count()?;
            let raw = self.take(len)?;
            Ok(String::from_utf8_lossy(raw).into_owned())
        }

        fn skip_str(&mut self) -> Result<()> {
            let len = self.read_count()?;
            let _ = self.take(len)?;
            Ok(())
        }

        fn read_typed_val(&mut self, vtype: u32) -> Result<GgufMetaVal> {
            match vtype {
                0 => Ok(GgufMetaVal::U64(self.read_u8()? as u64)),
                1 => {
                    let v = self.read_i8()?;
                    Ok(if v >= 0 { GgufMetaVal::U64(v as u64) } else { GgufMetaVal::Other })
                }
                2 => Ok(GgufMetaVal::U64(self.read_u16()? as u64)),
                3 => {
                    let v = self.read_i16()?;
                    Ok(if v >= 0 { GgufMetaVal::U64(v as u64) } else { GgufMetaVal::Other })
                }
                4 => Ok(GgufMetaVal::U64(self.read_u32()? as u64)),
                5 => {
                    let v = self.read_i32()?;
                    Ok(if v >= 0 { GgufMetaVal::U64(v as u64) } else { GgufMetaVal::Other })
                }
                6 => {
                    let _ = self.take(4)?;
                    Ok(GgufMetaVal::Other)
                }
                7 => {
                    let _ = self.take(1)?;
                    Ok(GgufMetaVal::Other)
                }
                8 => Ok(GgufMetaVal::Str(self.read_str()?)),
                9 => {
                    let elem_type = self.read_u32()?;
                    let len = self.read_count()?;
                    match elem_type {
                        0 | 1 | 7 => {
                            let _ = self.take(len)?;
                        }
                        2 | 3 => {
                            let _ = self.take(len.checked_mul(2).ok_or_else(|| {
                                Error::Engine("GGUF array byte length overflow".to_string())
                            })?)?;
                        }
                        4..=6 => {
                            let _ = self.take(len.checked_mul(4).ok_or_else(|| {
                                Error::Engine("GGUF array byte length overflow".to_string())
                            })?)?;
                        }
                        10..=12 => {
                            let _ = self.take(len.checked_mul(8).ok_or_else(|| {
                                Error::Engine("GGUF array byte length overflow".to_string())
                            })?)?;
                        }
                        8 => {
                            for _ in 0..len {
                                self.skip_str()?;
                            }
                        }
                        _ => {
                            for _ in 0..len {
                                let _ = self.read_typed_val(elem_type)?;
                            }
                        }
                    }
                    Ok(GgufMetaVal::ArrayLen(len))
                }
                10 => Ok(GgufMetaVal::U64(self.read_u64()?)),
                11 => {
                    let v = self.read_i64()?;
                    Ok(if v >= 0 { GgufMetaVal::U64(v as u64) } else { GgufMetaVal::Other })
                }
                12 => {
                    let _ = self.take(8)?;
                    Ok(GgufMetaVal::Other)
                }
                other => Err(Error::Engine(format!(
                    "unsupported GGUF metadata value type {other}"
                ))),
            }
        }
    }

    fn ggml_dtype_label(code: u32) -> String {
        match code {
            0 => "F32".to_string(),
            1 => "F16".to_string(),
            2 => "Q4_0".to_string(),
            3 => "Q4_1".to_string(),
            6 => "Q5_0".to_string(),
            7 => "Q5_1".to_string(),
            8 => "Q8_0".to_string(),
            9 => "Q8_1".to_string(),
            10 => "Q2K".to_string(),
            11 => "Q3K".to_string(),
            12 => "Q4K".to_string(),
            13 => "Q5K".to_string(),
            14 => "Q6K".to_string(),
            15 => "Q8K".to_string(),
            30 => "BF16".to_string(),
            other => format!("GGML_{other}"),
        }
    }

    fn meta_u64(meta: &HashMap<String, GgufMetaVal>, arch: Option<&str>, suffix: &str) -> Option<u64> {
        if let Some(a) = arch {
            let key = format!("{a}.{suffix}");
            if let Some(GgufMetaVal::U64(v)) = meta.get(&key) {
                return Some(*v);
            }
        }
        let dot_suffix = format!(".{suffix}");
        meta.iter().find_map(|(k, v)| match v {
            GgufMetaVal::U64(n) if k.ends_with(&dot_suffix) => Some(*n),
            _ => None,
        })
    }

    fn meta_str(meta: &HashMap<String, GgufMetaVal>, key: &str) -> Option<String> {
        match meta.get(key) {
            Some(GgufMetaVal::Str(s)) => Some(s.clone()),
            _ => None,
        }
    }

    pub(super) fn parse_gguf_header(bytes: &[u8]) -> Result<GgufHeaderSummary> {
        if bytes.len() < 4 || &bytes[..4] != b"GGUF" {
            return Err(Error::Engine("invalid GGUF magic header".to_string()));
        }
        let mut cur = ByteCursor {
            buf: bytes,
            pos: 4,
            is_v1: false,
        };
        let version = cur.read_u32()?;
        if !(1..=3).contains(&version) {
            return Err(Error::Engine(format!(
                "unsupported GGUF version {version} (expected 1, 2, or 3)"
            )));
        }
        cur.is_v1 = version == 1;

        let tensor_count = cur.read_count()?;
        let kv_count = cur.read_count()?;
        let mut meta = HashMap::with_capacity(kv_count.min(1024));
        for _ in 0..kv_count {
            let key = cur.read_str()?;
            let vtype = cur.read_u32()?;
            let val = cur.read_typed_val(vtype)?;
            meta.insert(key, val);
        }

        let mut dtype_distribution = BTreeMap::new();
        let mut total_elements = 0u64;
        for _ in 0..tensor_count {
            cur.skip_str()?;
            let n_dims = cur.read_u32()? as usize;
            if n_dims > 16 {
                return Err(Error::Engine(format!(
                    "invalid GGUF tensor rank {n_dims} (> 16)"
                )));
            }
            let mut elems = 1u64;
            for _ in 0..n_dims {
                let d = cur.read_count()? as u64;
                elems = elems.saturating_mul(d);
            }
            let dtype_code = cur.read_u32()?;
            let _offset = cur.read_u64()?;
            total_elements = total_elements.saturating_add(elems);
            *dtype_distribution
                .entry(ggml_dtype_label(dtype_code))
                .or_insert(0) += 1;
        }

        let architecture = meta_str(&meta, "general.architecture");
        let arch_ref = architecture.as_deref();
        let project_system_prompt = meta_str(&meta, "yggdryl.project.system_prompt");
        let project_profile_hash = meta_str(&meta, "yggdryl.project.profile_hash");
        let training_samples_used = match meta.get("yggdryl.training.samples_used") {
            Some(GgufMetaVal::U64(v)) => Some(*v as u32),
            _ => None,
        };
        let block_count = meta_u64(&meta, arch_ref, "block_count").map(|v| v as u32);
        let embedding_length = meta_u64(&meta, arch_ref, "embedding_length").map(|v| v as u32);
        let attention_head_count =
            meta_u64(&meta, arch_ref, "attention.head_count").map(|v| v as u32);
        let attention_head_count_kv =
            meta_u64(&meta, arch_ref, "attention.head_count_kv").map(|v| v as u32);
        let context_length = meta_u64(&meta, arch_ref, "context_length");
        let expert_count = meta_u64(&meta, arch_ref, "expert_count").map(|v| v as u32);
        let expert_used_count = meta_u64(&meta, arch_ref, "expert_used_count").map(|v| v as u32);
        let tokenizer_vocab_size = match meta.get("tokenizer.ggml.tokens") {
            Some(GgufMetaVal::ArrayLen(n)) => Some(*n),
            _ => None,
        };
        let tokenizer_model = meta_str(&meta, "tokenizer.ggml.model");

        Ok(GgufHeaderSummary {
            file_size_bytes: bytes.len() as u64,
            architecture,
            tensor_count,
            total_elements,
            dtype_distribution,
            project_system_prompt,
            project_profile_hash,
            training_samples_used,
            block_count,
            embedding_length,
            attention_head_count,
            attention_head_count_kv,
            context_length,
            expert_count,
            expert_used_count,
            tokenizer_vocab_size,
            tokenizer_model,
        })
    }
}

/// Fast zero-tensor-load summary of a GGUF binary artifact's header, geometry, dtypes, and embedded project metadata.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GgufHeaderSummary {
    pub file_size_bytes: u64,
    pub architecture: Option<String>,
    pub tensor_count: usize,
    pub total_elements: u64,
    pub dtype_distribution: std::collections::BTreeMap<String, usize>,
    pub project_system_prompt: Option<String>,
    pub project_profile_hash: Option<String>,
    pub training_samples_used: Option<u32>,
    #[serde(default)]
    pub block_count: Option<u32>,
    #[serde(default)]
    pub embedding_length: Option<u32>,
    #[serde(default)]
    pub attention_head_count: Option<u32>,
    #[serde(default)]
    pub attention_head_count_kv: Option<u32>,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub expert_count: Option<u32>,
    #[serde(default)]
    pub expert_used_count: Option<u32>,
    #[serde(default)]
    pub tokenizer_vocab_size: Option<usize>,
    #[serde(default)]
    pub tokenizer_model: Option<String>,
}

impl GgufHeaderSummary {
    /// Inspects any GGUF `URL` (`Lrl`, `Mrl`, `Arl`) via `read_mmap()`, parsing only the compact header!
    pub async fn inspect_url(url: &URL) -> Result<Self> {
        let mapped = url.read_mmap().await?;
        let summary = Self::from_bytes(mapped.as_slice())?;
        drop(mapped);
        Ok(summary)
    }

    /// Parses GGUF header metadata and tensor descriptors from a byte slice without loading tensor bodies.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        use candle_core::quantized::gguf_file::{self, Value};
        if bytes.len() < 4 || &bytes[..4] != b"GGUF" {
            return Err(Error::Engine("invalid GGUF magic header".to_string()));
        }
        let mut cursor = std::io::Cursor::new(bytes);
        let content = gguf_file::Content::read(&mut cursor)
            .map_err(|e| Error::Engine(format!("GGUF header parse error: {e}")))?;

        let mut dtype_distribution = std::collections::BTreeMap::new();
        let mut total_elements = 0u64;
        for info in content.tensor_infos.values() {
            total_elements += info.shape.elem_count() as u64;
            let label = format!("{:?}", info.ggml_dtype);
            *dtype_distribution.entry(label).or_insert(0) += 1;
        }

        let architecture = content
            .metadata
            .get("general.architecture")
            .and_then(|v| v.to_string().ok())
            .cloned();
        let arch_ref = architecture.as_deref();
        let project_system_prompt = content
            .metadata
            .get("yggdryl.project.system_prompt")
            .and_then(|v| v.to_string().ok())
            .cloned();
        let project_profile_hash = content
            .metadata
            .get("yggdryl.project.profile_hash")
            .and_then(|v| v.to_string().ok())
            .cloned();
        let training_samples_used = content
            .metadata
            .get("yggdryl.training.samples_used")
            .and_then(gguf_value_as_u64)
            .map(|v| v as u32);

        let block_count = gguf_meta_u64(&content.metadata, arch_ref, "block_count").map(|v| v as u32);
        let embedding_length =
            gguf_meta_u64(&content.metadata, arch_ref, "embedding_length").map(|v| v as u32);
        let attention_head_count =
            gguf_meta_u64(&content.metadata, arch_ref, "attention.head_count").map(|v| v as u32);
        let attention_head_count_kv =
            gguf_meta_u64(&content.metadata, arch_ref, "attention.head_count_kv").map(|v| v as u32);
        let context_length = gguf_meta_u64(&content.metadata, arch_ref, "context_length");
        let expert_count =
            gguf_meta_u64(&content.metadata, arch_ref, "expert_count").map(|v| v as u32);
        let expert_used_count =
            gguf_meta_u64(&content.metadata, arch_ref, "expert_used_count").map(|v| v as u32);

        let tokenizer_vocab_size = content.metadata.get("tokenizer.ggml.tokens").and_then(|v| {
            if let Value::Array(arr) = v {
                Some(arr.len())
            } else {
                None
            }
        });
        let tokenizer_model = content
            .metadata
            .get("tokenizer.ggml.model")
            .and_then(|v| v.to_string().ok())
            .cloned();

        Ok(Self {
            file_size_bytes: bytes.len() as u64,
            architecture,
            tensor_count: content.tensor_infos.len(),
            total_elements,
            dtype_distribution,
            project_system_prompt,
            project_profile_hash,
            training_samples_used,
            block_count,
            embedding_length,
            attention_head_count,
            attention_head_count_kv,
            context_length,
            expert_count,
            expert_used_count,
            tokenizer_vocab_size,
            tokenizer_model,
        })
    }

    /// Parses GGUF header metadata and tensor descriptors from a byte slice on WebAssembly without requiring `candle-core`.
    #[cfg(target_arch = "wasm32")]
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        wasm_gguf_reader::parse_gguf_header(bytes)
    }
}

/// Descriptor for a single tensor inside a `.safetensors` header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetensorsTensorInfo {
    pub name: String,
    pub dtype: String,
    pub shape: Vec<usize>,
    pub data_offsets: (u64, u64),
}

/// Zero-tensor-load summary of a HuggingFace `.safetensors` binary artifact parsed
/// strictly from the 8-byte little-endian header length + UTF-8 JSON tensor map.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SafetensorsHeaderSummary {
    pub file_size_bytes: u64,
    pub header_json_bytes: u64,
    pub tensor_count: usize,
    pub total_elements: u64,
    pub total_tensor_bytes: u64,
    pub dtype_distribution: std::collections::BTreeMap<String, usize>,
    pub metadata: std::collections::BTreeMap<String, String>,
    pub inferred_layers: u32,
    pub is_moe: bool,
    pub tensors: Vec<SafetensorsTensorInfo>,
}

impl SafetensorsHeaderSummary {
    /// Inspects any `.safetensors` `URL` via `read_mmap()`, reading only the JSON header and immediately dropping `mapped`.
    pub async fn inspect_url(url: &URL) -> Result<Self> {
        let mapped = url.read_mmap().await?;
        let summary = Self::from_bytes(mapped.as_slice())?;
        drop(mapped);
        Ok(summary)
    }

    /// Parses `.safetensors` header metadata and tensor offsets from `bytes` without touching tensor bodies.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 8 {
            return Err(Error::Engine(
                "invalid safetensors file: fewer than 8 bytes".to_string(),
            ));
        }
        let header_len = u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]);
        const MAX_SAFETENSORS_HEADER_BYTES: u64 = 100 * 1024 * 1024;
        if header_len == 0 || header_len > MAX_SAFETENSORS_HEADER_BYTES {
            return Err(Error::Engine(format!(
                "invalid safetensors header length: {header_len}"
            )));
        }
        let header_end = 8usize.saturating_add(header_len as usize);
        if header_end > bytes.len() {
            return Err(Error::Engine(format!(
                "truncated safetensors header: expected {header_end} bytes, file has {}",
                bytes.len()
            )));
        }

        let root: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&bytes[8..header_end]).map_err(|e| {
                Error::Engine(format!("safetensors JSON header parse error: {e}"))
            })?;

        let mut dtype_distribution = std::collections::BTreeMap::new();
        let mut metadata = std::collections::BTreeMap::new();
        let mut tensors = Vec::new();
        let mut total_elements = 0u64;
        let mut total_tensor_bytes = 0u64;
        let mut max_layer_idx: Option<u32> = None;
        let mut is_moe = false;

        for (key, val) in root {
            if key == "__metadata__" {
                if let Some(obj) = val.as_object() {
                    for (mk, mv) in obj {
                        if let Some(s) = mv.as_str() {
                            metadata.insert(mk.clone(), s.to_string());
                        } else {
                            metadata.insert(mk.clone(), mv.to_string());
                        }
                    }
                }
                continue;
            }

            let Some(obj) = val.as_object() else {
                continue;
            };
            let dtype = obj
                .get("dtype")
                .and_then(|v| v.as_str())
                .unwrap_or("UNKNOWN")
                .to_string();
            let shape: Vec<usize> = obj
                .get("shape")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|d| d.as_u64().map(|n| n as usize))
                        .collect()
                })
                .unwrap_or_default();
            let offsets = obj
                .get("data_offsets")
                .and_then(|v| v.as_array())
                .and_then(|arr| {
                    if arr.len() == 2 {
                        Some((arr[0].as_u64()?, arr[1].as_u64()?))
                    } else {
                        None
                    }
                })
                .unwrap_or((0, 0));

            let elems: u64 = if shape.is_empty() {
                0
            } else {
                shape.iter().fold(1u64, |acc, &d| acc.saturating_mul(d as u64))
            };
            total_elements = total_elements.saturating_add(elems);
            total_tensor_bytes =
                total_tensor_bytes.saturating_add(offsets.1.saturating_sub(offsets.0));
            *dtype_distribution.entry(dtype.clone()).or_insert(0) += 1;

            let lower = key.to_ascii_lowercase();
            if lower.contains(".experts.") || lower.contains("ffn_experts") || lower.contains("_exps")
            {
                is_moe = true;
            }
            if let Some(rest) = key
                .strip_prefix("model.layers.")
                .or_else(|| key.strip_prefix("layers."))
                .or_else(|| key.strip_prefix("blk."))
            {
                if let Some(idx) = rest.split('.').next().and_then(|s| s.parse::<u32>().ok()) {
                    max_layer_idx = Some(max_layer_idx.map_or(idx, |cur| cur.max(idx)));
                }
            }

            tensors.push(SafetensorsTensorInfo {
                name: key,
                dtype,
                shape,
                data_offsets: offsets,
            });
        }

        tensors.sort_by_key(|a| a.data_offsets.0);

        Ok(Self {
            file_size_bytes: bytes.len() as u64,
            header_json_bytes: header_len,
            tensor_count: tensors.len(),
            total_elements,
            total_tensor_bytes,
            dtype_distribution,
            metadata,
            inferred_layers: max_layer_idx.map_or(0, |idx| idx + 1),
            is_moe,
            tensors,
        })
    }
}

/// Inspects a `.safetensors` binary header (8-byte little-endian `u64` JSON header length + JSON
/// metadata map) without loading tensor bodies, returning the parsed header summary as JSON.
pub fn inspect_safetensors_header_bytes(bytes: &[u8]) -> Result<serde_json::Value> {
    let summary = SafetensorsHeaderSummary::from_bytes(bytes)?;
    serde_json::to_value(summary).map_err(Error::Serialization)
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

    /// Inspects the local GGUF header metadata & dtype distribution optimistically without preflight `exists()`.
    pub async fn inspect_local_gguf(&self) -> Result<Option<GgufHeaderSummary>> {
        if let ModelLocation::Local { weights_path, .. } = &self.spec.location {
            let url = URL::from_local_path(weights_path);
            match GgufHeaderSummary::inspect_url(&url).await {
                Ok(summary) => return Ok(Some(summary)),
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    /// Inspects the local `.safetensors` header metadata & tensor map optimistically without preflight `exists()`.
    pub async fn inspect_local_safetensors(&self) -> Result<Option<SafetensorsHeaderSummary>> {
        if let ModelLocation::Local { weights_path, .. } = &self.spec.location {
            let url = URL::from_local_path(weights_path);
            match SafetensorsHeaderSummary::inspect_url(&url).await {
                Ok(summary) => return Ok(Some(summary)),
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        Ok(None)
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

/// Curated presets for lightweight local HuggingFace models, workstation/MoE models, and AWS cloud models.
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

    /// Dense Qwen3-8B (Q4_K_M GGUF, 128K native context).
    pub fn qwen3_8b_q4() -> Model {
        Model::new(ModelSpec {
            id: "qwen3-8b-q4".to_string(),
            display_name: "Qwen3 8B Instruct (Q4_K_M GGUF)".to_string(),
            family: ModelFamily::Qwen3,
            precision: ModelPrecision::Q4KM,
            params_millions: 8_200,
            location: ModelLocation::Hf {
                repo_id: "Qwen/Qwen3-8B-GGUF".to_string(),
                filename: "Qwen3-8B-Q4_K_M.gguf".to_string(),
                revision: "main".to_string(),
                tokenizer_repo_id: Some("Qwen/Qwen3-8B".to_string()),
                tokenizer_filename: Some("tokenizer.json".to_string()),
            },
            cloud_fallback_id: Some("aws-claude-sonnet".to_string()),
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 131_072,
            },
        })
    }

    /// Dense Qwen3-8B high-precision quant-ladder rung (Q8_0 GGUF, 128K native context).
    pub fn qwen3_8b_q8() -> Model {
        Model::new(ModelSpec {
            id: "qwen3-8b-q8".to_string(),
            display_name: "Qwen3 8B Instruct (Q8_0 GGUF)".to_string(),
            family: ModelFamily::Qwen3,
            precision: ModelPrecision::Q8_0,
            params_millions: 8_200,
            location: ModelLocation::Hf {
                repo_id: "Qwen/Qwen3-8B-GGUF".to_string(),
                filename: "Qwen3-8B-Q8_0.gguf".to_string(),
                revision: "main".to_string(),
                tokenizer_repo_id: Some("Qwen/Qwen3-8B".to_string()),
                tokenizer_filename: Some("tokenizer.json".to_string()),
            },
            cloud_fallback_id: Some("aws-claude-sonnet".to_string()),
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 131_072,
            },
        })
    }

    /// Sparse-MoE Qwen3-30B-A3B (Q4_K_M GGUF, 30.5B total / 3.05B active, 256K native context).
    pub fn qwen3_30b_a3b_q4() -> Model {
        Model::new(ModelSpec {
            id: "qwen3-30b-a3b-q4".to_string(),
            display_name: "Qwen3 30B-A3B MoE (Q4_K_M GGUF)".to_string(),
            family: ModelFamily::Qwen3Moe,
            precision: ModelPrecision::Q4KM,
            params_millions: 30_500,
            location: ModelLocation::Hf {
                repo_id: "Qwen/Qwen3-30B-A3B-GGUF".to_string(),
                filename: "Qwen3-30B-A3B-Q4_K_M.gguf".to_string(),
                revision: "main".to_string(),
                tokenizer_repo_id: Some("Qwen/Qwen3-30B-A3B".to_string()),
                tokenizer_filename: Some("tokenizer.json".to_string()),
            },
            cloud_fallback_id: Some("aws-claude-sonnet".to_string()),
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 262_144,
            },
        })
    }

    /// Sparse-MoE Qwen3-30B-A3B high-fidelity quant-ladder rung (Q8_0 GGUF, 256K native context).
    pub fn qwen3_30b_a3b_q8() -> Model {
        Model::new(ModelSpec {
            id: "qwen3-30b-a3b-q8".to_string(),
            display_name: "Qwen3 30B-A3B MoE (Q8_0 GGUF)".to_string(),
            family: ModelFamily::Qwen3Moe,
            precision: ModelPrecision::Q8_0,
            params_millions: 30_500,
            location: ModelLocation::Hf {
                repo_id: "Qwen/Qwen3-30B-A3B-GGUF".to_string(),
                filename: "Qwen3-30B-A3B-Q8_0.gguf".to_string(),
                revision: "main".to_string(),
                tokenizer_repo_id: Some("Qwen/Qwen3-30B-A3B".to_string()),
                tokenizer_filename: Some("tokenizer.json".to_string()),
            },
            cloud_fallback_id: Some("aws-claude-sonnet".to_string()),
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 262_144,
            },
        })
    }

    /// Ultra-sparse Qwen3-235B-A22B MoE (Q4_K_M GGUF, 235B total / 22B active, 256K native context).
    pub fn qwen3_235b_a22b_q4() -> Model {
        Model::new(ModelSpec {
            id: "qwen3-235b-a22b-q4".to_string(),
            display_name: "Qwen3 235B-A22B MoE (Q4_K_M GGUF)".to_string(),
            family: ModelFamily::Qwen3Moe,
            precision: ModelPrecision::Q4KM,
            params_millions: 235_000,
            location: ModelLocation::Hf {
                repo_id: "Qwen/Qwen3-235B-A22B-GGUF".to_string(),
                filename: "Qwen3-235B-A22B-Q4_K_M.gguf".to_string(),
                revision: "main".to_string(),
                tokenizer_repo_id: Some("Qwen/Qwen3-235B-A22B".to_string()),
                tokenizer_filename: Some("tokenizer.json".to_string()),
            },
            cloud_fallback_id: Some("aws-claude-sonnet".to_string()),
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 262_144,
            },
        })
    }

    /// Sparse-MoE Mixtral 8x7B Instruct (Q4_K_M GGUF, 46.7B total / 12.9B active, 32K context).
    pub fn mixtral_8x7b_q4() -> Model {
        Model::new(ModelSpec {
            id: "mixtral-8x7b-q4".to_string(),
            display_name: "Mixtral 8x7B Instruct (Q4_K_M GGUF)".to_string(),
            family: ModelFamily::Mixtral,
            precision: ModelPrecision::Q4KM,
            params_millions: 46_700,
            location: ModelLocation::Hf {
                repo_id: "TheBloke/Mixtral-8x7B-Instruct-v0.1-GGUF".to_string(),
                filename: "mixtral-8x7b-instruct-v0.1.Q4_K_M.gguf".to_string(),
                revision: "main".to_string(),
                tokenizer_repo_id: Some("mistralai/Mixtral-8x7B-Instruct-v0.1".to_string()),
                tokenizer_filename: Some("tokenizer.json".to_string()),
            },
            cloud_fallback_id: Some("aws-claude-sonnet".to_string()),
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 32_768,
            },
        })
    }

    /// Frontier-scale DeepSeek-V3 671B-A37B MoE (Q4_K_M GGUF, 671B total / 37B active, 128K context).
    pub fn deepseek_v3_671b_a37b_q4() -> Model {
        Model::new(ModelSpec {
            id: "deepseek-v3-671b-a37b-q4".to_string(),
            display_name: "DeepSeek-V3 671B-A37B MoE (Q4_K_M GGUF)".to_string(),
            family: ModelFamily::DeepSeek,
            precision: ModelPrecision::Q4KM,
            params_millions: 671_000,
            location: ModelLocation::Hf {
                repo_id: "unsloth/DeepSeek-V3-GGUF".to_string(),
                filename: "DeepSeek-V3-Q4_K_M.gguf".to_string(),
                revision: "main".to_string(),
                tokenizer_repo_id: Some("deepseek-ai/DeepSeek-V3".to_string()),
                tokenizer_filename: Some("tokenizer.json".to_string()),
            },
            cloud_fallback_id: Some("aws-claude-sonnet".to_string()),
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 131_072,
            },
        })
    }

    /// Dense Google Gemma 3 27B Instruct (Q4_K_M GGUF, 128K native context).
    pub fn gemma3_27b_q4() -> Model {
        Model::new(ModelSpec {
            id: "gemma3-27b-q4".to_string(),
            display_name: "Google Gemma 3 27B Instruct (Q4_K_M GGUF)".to_string(),
            family: ModelFamily::Gemma,
            precision: ModelPrecision::Q4KM,
            params_millions: 27_000,
            location: ModelLocation::Hf {
                repo_id: "bartowski/google_gemma-3-27b-it-GGUF".to_string(),
                filename: "google_gemma-3-27b-it-Q4_K_M.gguf".to_string(),
                revision: "main".to_string(),
                tokenizer_repo_id: Some("google/gemma-3-27b-it".to_string()),
                tokenizer_filename: Some("tokenizer.json".to_string()),
            },
            cloud_fallback_id: Some("aws-claude-sonnet".to_string()),
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 131_072,
            },
        })
    }

    /// Dense Meta Llama 3.3 70B Instruct (Q4_K_M GGUF, 128K native context).
    pub fn llama33_70b_q4() -> Model {
        Model::new(ModelSpec {
            id: "llama3.3-70b-q4".to_string(),
            display_name: "Meta Llama 3.3 70B Instruct (Q4_K_M GGUF)".to_string(),
            family: ModelFamily::Llama,
            precision: ModelPrecision::Q4KM,
            params_millions: 70_600,
            location: ModelLocation::Hf {
                repo_id: "bartowski/Llama-3.3-70B-Instruct-GGUF".to_string(),
                filename: "Llama-3.3-70B-Instruct-Q4_K_M.gguf".to_string(),
                revision: "main".to_string(),
                tokenizer_repo_id: Some("unsloth/Llama-3.3-70B-Instruct".to_string()),
                tokenizer_filename: Some("tokenizer.json".to_string()),
            },
            cloud_fallback_id: Some("aws-claude-sonnet".to_string()),
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 131_072,
            },
        })
    }

    /// Hybrid-MoE NVIDIA Nemotron-3 Nano 30B-A3B (Q4_K_M GGUF, 256K native context).
    pub fn nemotron3_30b_a3b_q4() -> Model {
        Model::new(ModelSpec {
            id: "nemotron3-30b-a3b-q4".to_string(),
            display_name: "NVIDIA Nemotron-3 30B-A3B MoE (Q4_K_M GGUF)".to_string(),
            family: ModelFamily::Nemotron,
            precision: ModelPrecision::Q4KM,
            params_millions: 30_000,
            location: ModelLocation::Hf {
                repo_id: "nvidia/Nemotron-3-30B-A3B-GGUF".to_string(),
                filename: "Nemotron-3-30B-A3B-Q4_K_M.gguf".to_string(),
                revision: "main".to_string(),
                tokenizer_repo_id: Some("nvidia/Nemotron-3-30B-A3B".to_string()),
                tokenizer_filename: Some("tokenizer.json".to_string()),
            },
            cloud_fallback_id: Some("aws-claude-sonnet".to_string()),
            capabilities: ModelCapabilities {
                chat: true,
                streaming: true,
                tool_calling: true,
                context_length: 262_144,
            },
        })
    }

    /// Returns the 6 core built-in presets (preserving exact compatibility with default startup & unit tests).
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

    /// Extended workstation, server, quant-ladder, and sparse-MoE catalog for 3-tier hardware placement.
    pub fn large_and_moe_catalog() -> Vec<Model> {
        vec![
            Self::qwen3_8b_q4(),
            Self::qwen3_8b_q8(),
            Self::gemma3_27b_q4(),
            Self::qwen3_30b_a3b_q4(),
            Self::qwen3_30b_a3b_q8(),
            Self::nemotron3_30b_a3b_q4(),
            Self::mixtral_8x7b_q4(),
            Self::llama33_70b_q4(),
            Self::qwen3_235b_a22b_q4(),
            Self::deepseek_v3_671b_a37b_q4(),
        ]
    }

    /// Combined catalog containing both core presets and the extended dense/MoE catalog.
    pub fn extended_all() -> Vec<Model> {
        let mut list = Self::all();
        list.extend(Self::large_and_moe_catalog());
        list
    }
}
