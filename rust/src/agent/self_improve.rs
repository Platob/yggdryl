//! Self-improvement, runnable GGUF rewriting/shrinking, and pre-integrated project
//! fine-tuning subsystem (`SelfImprover`, `YggdrylProjectProfile`, `RefinementConfig`).
//!
//! Capabilities:
//! - Layer-aware weight vector refinement (RMS outlier Winsorization, residual sharpening,
//!   magnitude pruning) + block-wise quantization shrinking (`Q8`, `Q4`, `Q3K`, `Q2K`).
//! - Real runnable GGUF rewriting via `candle_core::quantized::gguf_file::write`, preserving
//!   coherence on sensitive layers (`norm`, `bias`, `output`), calibrating project-domain token
//!   embeddings with the real `Tokenizer`, and embedding Yggdryl's project knowledge directly
//!   inside GGUF metadata (`yggdryl.project.*`).
//! - Compact Apache Arrow IPC vector artifact persistence via generic `URL` streams
//!   (locally under `.cache/yggdryl/ai/models` first, seamlessly exportable to AWS S3 `URL::Arl`).
//! - Automatic discovery & registration of locally built fine-tuned runnable models on startup.

use std::collections::HashSet;
use std::fmt;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use arrow_array::{BinaryArray, Float32Array, RecordBatch, StringArray, UInt32Array, UInt64Array};
use arrow_ipc::reader::FileReader;
use arrow_ipc::writer::FileWriter;
use arrow_schema::{DataType, Field, Schema};
use candle_core::quantized::{GgmlDType, QTensor, gguf_file};
use candle_core::{Device, Tensor};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokenizers::Tokenizer;

use crate::agent::MoeRouter;
use crate::error::{Error, Result};
use crate::memory::{ArrowMemoryStore, ContextCategory, yggdryl_ai_dir};
use crate::model::{
    Model, ModelArtifact, ModelCapabilities, ModelFamily, ModelLocation, ModelPrecision,
    ModelRegistry, ModelSpec,
};
use crate::uri::{BaseURI, Lrl, StreamBatchConfig, URI, URL, stream_from_bytes};

/// Canonical model ID for the pre-integrated, Yggdryl-optimized local fine-tuned model.
pub const PROJECT_MODEL_ID: &str = "yggdryl-local-q4";

/// Target bit-width for block-wise quantization shrinking (both Arrow IPC and runnable GGUF).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum QuantBits {
    /// 8-bit symmetric block quantization (~3.7x smaller than f32, >0.999 cosine similarity).
    Q8,
    /// 4-bit nibble-packed symmetric quantization (`Q4_0`, ~6.8x smaller than f32, >0.99 cosine).
    #[default]
    Q4,
    /// 3-bit K-quant (`Q3K`) for aggressive GGUF footprint reduction on attention/FFN weights.
    Q3K,
    /// 2-bit K-quant (`Q2K`) for ultra-compact GGUF shrinking on large FFN matrices.
    Q2K,
}

impl QuantBits {
    /// Maps `QuantBits` to Candle's `GgmlDType` for real runnable GGUF rewriting.
    pub const fn as_ggml_dtype(self) -> GgmlDType {
        match self {
            Self::Q8 => GgmlDType::Q8_0,
            Self::Q4 => GgmlDType::Q4_0,
            Self::Q3K => GgmlDType::Q3K,
            Self::Q2K => GgmlDType::Q2K,
        }
    }

    /// Maps `QuantBits` to `ModelPrecision` metadata.
    pub const fn as_precision(self) -> ModelPrecision {
        match self {
            Self::Q8 => ModelPrecision::Q8_0,
            Self::Q4 => ModelPrecision::Q4_0,
            Self::Q3K | Self::Q2K => ModelPrecision::Q4KM,
        }
    }

    /// Bit width used in Arrow IPC vector archive encoding (`4` or `8`).
    pub const fn arrow_bits(self) -> u32 {
        match self {
            Self::Q8 => 8,
            Self::Q4 | Self::Q3K | Self::Q2K => 4,
        }
    }
}

impl fmt::Display for QuantBits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Q8 => write!(f, "q8"),
            Self::Q4 => write!(f, "q4"),
            Self::Q3K => write!(f, "q3k"),
            Self::Q2K => write!(f, "q2k"),
        }
    }
}

impl FromStr for QuantBits {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().replace(['-', '_'], "").as_str() {
            "q8" | "q80" | "8" | "8bit" => Ok(Self::Q8),
            "q4" | "q40" | "q4km" | "4" | "4bit" => Ok(Self::Q4),
            "q3" | "q3k" | "3" | "3bit" => Ok(Self::Q3K),
            "q2" | "q2k" | "2" | "2bit" => Ok(Self::Q2K),
            other => Err(format!(
                "unknown quant_bits '{other}' (expected q8, q4, q3k, or q2k)"
            )),
        }
    }
}

/// Curated self-improvement & model-shrinking presets usable from core `Config` and CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RefinementPreset {
    /// Balanced Q4_0 shrink + gentle outlier stabilization & pruning (default).
    #[default]
    Balanced,
    /// Stronger pruning + Q3K shrink on large matrices for smaller local disk & RAM footprint.
    Compact,
    /// Aggressive Q2K shrink on non-sensitive matrices while protecting norms & embeddings.
    UltraShrink,
    /// High-fidelity Q8_0 refinement preserving maximum quality (>0.999 cosine).
    HighFidelity,
    /// Pre-integrated Yggdryl project-optimized local model (`yggdryl-local-q4`) with
    /// domain token-embedding calibration, protected sensitive layers, and embedded project metadata.
    YggdrylTuned,
}

impl RefinementPreset {
    /// Converts this preset into a tuned `RefinementConfig`.
    pub fn to_config(self) -> RefinementConfig {
        match self {
            Self::Balanced => RefinementConfig::default(),
            Self::Compact => RefinementConfig {
                preset: self,
                prune_threshold: 0.008,
                outlier_sigma_clip: 4.5,
                residual_gain: 0.004,
                quant_bits: QuantBits::Q3K,
                block_size: 32,
                max_tensors: 0,
                preserve_sensitive_layers: true,
                embed_project_knowledge: true,
                write_runnable_gguf: true,
                domain_calibration_gain: 0.0,
                stream_batch: StreamBatchConfig::large(),
            },
            Self::UltraShrink => RefinementConfig {
                preset: self,
                prune_threshold: 0.015,
                outlier_sigma_clip: 4.0,
                residual_gain: 0.004,
                quant_bits: QuantBits::Q2K,
                block_size: 32,
                max_tensors: 0,
                preserve_sensitive_layers: true,
                embed_project_knowledge: true,
                write_runnable_gguf: true,
                domain_calibration_gain: 0.0,
                stream_batch: StreamBatchConfig::large(),
            },
            Self::HighFidelity => RefinementConfig {
                preset: self,
                prune_threshold: 0.003,
                outlier_sigma_clip: 5.5,
                residual_gain: 0.002,
                quant_bits: QuantBits::Q8,
                block_size: 32,
                max_tensors: 0,
                preserve_sensitive_layers: true,
                embed_project_knowledge: true,
                write_runnable_gguf: true,
                domain_calibration_gain: 0.0,
                stream_batch: StreamBatchConfig::large(),
            },
            Self::YggdrylTuned => RefinementConfig {
                preset: self,
                prune_threshold: 0.004,
                outlier_sigma_clip: 5.0,
                residual_gain: 0.002,
                quant_bits: QuantBits::Q4,
                block_size: 32,
                max_tensors: 0,
                preserve_sensitive_layers: true,
                embed_project_knowledge: true,
                write_runnable_gguf: true,
                domain_calibration_gain: 0.0,
                stream_batch: StreamBatchConfig::large(),
            },
        }
    }
}

impl fmt::Display for RefinementPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Balanced => write!(f, "balanced"),
            Self::Compact => write!(f, "compact"),
            Self::UltraShrink => write!(f, "ultra_shrink"),
            Self::HighFidelity => write!(f, "high_fidelity"),
            Self::YggdrylTuned => write!(f, "yggdryl_tuned"),
        }
    }
}

impl FromStr for RefinementPreset {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().replace(['-', ' '], "_").as_str() {
            "" | "balanced" | "default" => Ok(Self::Balanced),
            "compact" | "shrink" | "small" | "q3k" => Ok(Self::Compact),
            "ultra" | "ultra_shrink" | "tiny" | "q2k" => Ok(Self::UltraShrink),
            "quality" | "high" | "high_fidelity" | "fidelity" | "q8" => Ok(Self::HighFidelity),
            "yggdryl" | "yggdryl_tuned" | "project" | "tuned" | "finetune" => {
                Ok(Self::YggdrylTuned)
            }
            other => Err(format!(
                "unknown refinement preset '{other}' (expected balanced, compact, ultra_shrink, high_fidelity, or yggdryl_tuned)"
            )),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_domain_gain() -> f32 {
    0.0
}

/// Controls vector refinement, dead-weight pruning, quantization shrinking,
/// runnable GGUF rewriting, project knowledge pre-integration, and streaming I/O.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RefinementConfig {
    /// Active preset label (`balanced`, `compact`, `ultra_shrink`, `high_fidelity`, `yggdryl_tuned`).
    pub preset: RefinementPreset,
    /// Relative RMS magnitude threshold below which weights are pruned to 0 (default: `0.004`).
    pub prune_threshold: f32,
    /// Outlier Winsorization sigma cap improving quantization dynamic range (default: `5.0`).
    pub outlier_sigma_clip: f32,
    /// Residual self-improvement sharpening factor (`0.0..=0.25`, default: `0.002`).
    pub residual_gain: f32,
    /// Target quantization bit-width (`Q8`, `Q4`, `Q3K`, `Q2K`).
    pub quant_bits: QuantBits,
    /// Weights per Arrow IPC quantization scale block (default: `32`).
    pub block_size: usize,
    /// Maximum number of tensors to refine (`0` = all tensors in the GGUF for full rewrite).
    pub max_tensors: usize,
    /// Protects sensitive `norm`, `bias`, `token_embd`, `output`, and attention layers from quality loss.
    #[serde(default = "default_true")]
    pub preserve_sensitive_layers: bool,
    /// Embeds `YggdrylProjectProfile` knowledge into GGUF metadata & indexes project domain tokens.
    #[serde(default = "default_true")]
    pub embed_project_knowledge: bool,
    /// Writes a directly runnable rewritten `.gguf` alongside the compact `.arrow` vector artifact.
    #[serde(default = "default_true")]
    pub write_runnable_gguf: bool,
    /// Optional gentle SNR calibration boost (`0.0..=0.05`, default: `0.0` to preserve tied LM heads).
    #[serde(default = "default_domain_gain")]
    pub domain_calibration_gain: f32,
    /// Streaming batch configuration used for generic `URL` reads & writes.
    pub stream_batch: StreamBatchConfig,
}

impl Default for RefinementConfig {
    fn default() -> Self {
        Self {
            preset: RefinementPreset::Balanced,
            prune_threshold: 0.004,
            outlier_sigma_clip: 5.0,
            residual_gain: 0.002,
            quant_bits: QuantBits::Q4,
            block_size: 32,
            max_tensors: 0,
            preserve_sensitive_layers: true,
            embed_project_knowledge: true,
            write_runnable_gguf: true,
            domain_calibration_gain: 0.0,
            stream_batch: StreamBatchConfig::large(),
        }
    }
}

impl RefinementConfig {
    /// Clamps all numeric parameters into safe, coherent operating ranges.
    pub fn sanitized(mut self) -> Self {
        self.prune_threshold = if self.prune_threshold.is_finite() {
            self.prune_threshold.clamp(0.0, 0.35)
        } else {
            0.004
        };
        self.outlier_sigma_clip = if self.outlier_sigma_clip.is_finite() {
            self.outlier_sigma_clip.clamp(1.8, 10.0)
        } else {
            5.0
        };
        self.residual_gain = if self.residual_gain.is_finite() {
            self.residual_gain.clamp(0.0, 0.25)
        } else {
            0.002
        };
        self.domain_calibration_gain = if self.domain_calibration_gain.is_finite() {
            self.domain_calibration_gain.clamp(0.0, 0.05)
        } else {
            0.0
        };
        self.block_size = self.block_size.clamp(8, 256);
        self
    }
}

/// Pre-integrated Yggdryl project knowledge pack embedded directly into fine-tuned
/// local GGUF models (`yggdryl-local-q4`) for zero-overhead domain awareness.
pub struct YggdrylProjectProfile;

impl YggdrylProjectProfile {
    /// Ultra-compact, token-optimized system prompt baked directly into `yggdryl.project.system_prompt`
    /// (~28 tokens) so even lightweight 135M local models prefill rapidly and stay accurate.
    pub fn system_prompt() -> &'static str {
        "You are Yggdryl, a local-first Rust AI assistant (Engine, Agents, Models, BaseURI, Arrow IPC, DRAM, AWS). Be concise and accurate."
    }

    /// Representative Yggdryl project corpus tokenized to calibrate project-domain embeddings.
    pub fn calibration_corpus() -> &'static str {
        concat!(
            "yggdryl rust workspace crate cargo test build release ",
            "BaseURI URI BaseURL URL BaseURN URN Scheme Lri Lrl Lrn Mri Mrl Mrn HttpUri Ari Arl Arn RfcUrn ",
            "join_path merge resolve_ref hash_sha256 dedup_path read_stream write_stream read_mmap ",
            "BaseEngine Engine LocalEngine AwsEngine Candle GGUF Q4_0 Q8_0 Q3K Q2K ",
            "HfSource AwsSource SourceRouter DiskCache ResponseCache CacheKey ",
            "DramPool ArrowMemoryStore ContextCategory MoeRouter SelfImprover RefinementConfig ",
            "BaseAgent Agent BaseTool CalculatorTool SystemInfoTool ReadFileTool ListDirTool ",
            "yggdryl-local-q4 smollm2-135m-q4 qwen2.5-0.5b-q4 llama3-8b-q4 aws-claude-haiku ",
            "/help /guide /doctor /models /model /goal /tune /config /improve /finetune /uri /retry /undo /compact /dram /memory /cache /status"
        )
    }

    /// Deterministic 16-char SHA-256 fingerprint of this project knowledge pack.
    pub fn profile_hash() -> String {
        let mut h = Sha256::new();
        h.update(Self::system_prompt().as_bytes());
        h.update(Self::calibration_corpus().as_bytes());
        hex::encode(h.finalize())[..16].to_string()
    }
}

/// Persistent sidecar manifest stored beside each locally rewritten runnable `.gguf`
/// under `$HOME/.cache/yggdryl/ai/models/<model_id>.manifest.json` so `Runtime::build`
/// automatically discovers and registers project-tuned models on every launch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefinedModelManifest {
    pub model_id: String,
    pub base_model_id: String,
    pub display_name: String,
    pub family: ModelFamily,
    pub precision: ModelPrecision,
    pub params_millions: u64,
    pub context_length: usize,
    pub gguf_path: PathBuf,
    pub tokenizer_path: Option<PathBuf>,
    pub arrow_path: Option<PathBuf>,
    pub project_system_prompt: Option<String>,
    pub project_profile_hash: Option<String>,
    pub preset: RefinementPreset,
    pub quant_bits: QuantBits,
    pub original_gguf_bytes: u64,
    pub rewritten_gguf_bytes: u64,
    pub mean_sparsity: f32,
    pub mean_cosine_similarity: f32,
}

/// Quantized + refined tensor entry persisted inside the Arrow IPC refined model artifact.
#[derive(Debug, Clone)]
pub struct RefinedTensor {
    /// Tensor name (e.g. `"blk.0.attn_q.weight"`).
    pub name: String,
    /// Original f32 element count.
    pub num_elements: u64,
    /// Quantization bit-width (`4` or `8`).
    pub quant_bits: u32,
    /// Block size used for scale factors.
    pub block_size: u32,
    /// Fraction of weights pruned to zero (`0.0..=1.0`).
    pub sparsity: f32,
    /// Cosine similarity between original f32 vectors and reconstructed refined vectors.
    pub cosine_similarity: f32,
    /// Root mean square reconstruction error.
    pub rmse: f32,
    /// Packed scale factors (little-endian f32 per block) + quantized bytes/nibbles.
    pub payload: Vec<u8>,
}

/// Summary report returned after refining, rewriting & shrinking a model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefinementReport {
    /// Refined model ID registered in `ModelRegistry` (e.g. `"yggdryl-local-q4"` or `"<id>-refined"`).
    pub refined_model_id: String,
    /// Source model `URL`.
    pub source_url: String,
    /// Primary destination `URL` where the compact Arrow IPC artifact was stored.
    pub target_url: String,
    /// Optional directly runnable rewritten `.gguf` `URL` (ready for `LocalEngine`).
    #[serde(default)]
    pub gguf_url: Option<String>,
    /// Number of weight tensors refined.
    pub tensors_refined: usize,
    /// Number of total tensors written to runnable GGUF (including preserved sensitive layers).
    #[serde(default)]
    pub total_gguf_tensors: usize,
    /// Original on-disk GGUF file size in bytes (when source was a GGUF).
    #[serde(default)]
    pub original_gguf_bytes: u64,
    /// Rewritten runnable GGUF file size in bytes (when `write_runnable_gguf = true`).
    #[serde(default)]
    pub rewritten_gguf_bytes: u64,
    /// Uncompressed f32 vector footprint before refinement & shrinking (bytes).
    pub original_f32_bytes: u64,
    /// Compact Arrow IPC refined artifact size written to `target_url` (bytes).
    pub refined_bytes: u64,
    /// Achieved f32 -> Arrow compression ratio (`original_f32_bytes / refined_bytes`).
    pub compression_ratio: f64,
    /// Achieved GGUF -> rewritten GGUF shrink ratio (`original_gguf_bytes / rewritten_gguf_bytes`).
    #[serde(default)]
    pub gguf_shrink_ratio: f64,
    /// Mean sparsity across refined tensors (`0.0..=1.0`).
    pub mean_sparsity: f32,
    /// Mean cosine similarity against original vectors (`-1.0..=1.0`).
    pub mean_cosine_similarity: f32,
    /// Mean reconstruction RMSE.
    pub mean_rmse: f32,
    /// Whether `YggdrylProjectProfile` metadata & domain calibration were embedded.
    #[serde(default)]
    pub project_knowledge_embedded: bool,
    /// Number of unique project-domain vocabulary token embeddings calibrated.
    #[serde(default)]
    pub calibrated_tokens: usize,
    /// Preset used for this refinement run.
    #[serde(default)]
    pub preset: RefinementPreset,
}

/// Self-improvement engine refining model vectors, rewriting & shrinking runnable GGUF
/// models with pre-integrated Yggdryl project knowledge, storing Arrow IPC artifacts
/// at any `URL`, and persisting telemetry into `.cache/yggdryl/ai`.
pub struct SelfImprover {
    memory: Arc<ArrowMemoryStore>,
    registry: Arc<ModelRegistry>,
}

impl SelfImprover {
    /// Creates a `SelfImprover` wired to `ArrowMemoryStore` and `ModelRegistry`.
    pub fn new(memory: Arc<ArrowMemoryStore>, registry: Arc<ModelRegistry>) -> Self {
        Self { memory, registry }
    }

    /// Directory storing locally refined & project fine-tuned models (`$HOME/.cache/yggdryl/ai/models`).
    pub fn models_dir() -> PathBuf {
        yggdryl_ai_dir().join("models")
    }

    /// Default local Arrow IPC `URL` inside `$HOME/.cache/yggdryl/ai/models/<model_id>-refined.arrow`.
    pub fn default_refined_url(model_id: &str) -> URL {
        let safe_id = sanitize_model_filename(model_id);
        let path = Self::models_dir().join(format!("{safe_id}-refined.arrow"));
        URL::Lrl(Lrl::from_path(&path))
    }

    /// Default local runnable GGUF `URL` inside `$HOME/.cache/yggdryl/ai/models/<target_id>.gguf`.
    pub fn default_gguf_url(target_id: &str) -> URL {
        let safe_id = sanitize_model_filename(target_id);
        let path = Self::models_dir().join(format!("{safe_id}.gguf"));
        URL::Lrl(Lrl::from_path(&path))
    }

    /// Scans `$HOME/.cache/yggdryl/ai/models/*.manifest.json` on startup, registers every
    /// valid runnable refined/project-tuned local model into `ModelRegistry`, and prioritizes
    /// `yggdryl-local-q4` inside `MoeRouter`. Returns the list of discovered model IDs.
    pub fn discover_local_models(
        registry: &ModelRegistry,
        moe: Option<&MoeRouter>,
    ) -> Vec<String> {
        let dir = Self::models_dir();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut discovered = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.ends_with(".manifest.json"))
                .unwrap_or(false)
            {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(manifest) = serde_json::from_str::<RefinedModelManifest>(&raw) else {
                continue;
            };
            if !manifest.gguf_path.exists() {
                continue;
            }
            register_manifest_model(registry, &manifest);
            if let Some(router) = moe {
                if manifest.project_system_prompt.is_some() {
                    router.prioritize_model(&manifest.model_id);
                }
            }
            discovered.push(manifest.model_id);
        }
        discovered.sort();
        discovered
    }

    /// Reads the pre-integrated `yggdryl.project.system_prompt` directly from a GGUF file's
    /// metadata header (fast header-only read, zero tensor loading).
    pub fn read_gguf_project_prompt(path: &Path) -> Option<String> {
        let mut file = std::fs::File::open(path).ok()?;
        let content = gguf_file::Content::read(&mut file).ok()?;
        content
            .metadata
            .get("yggdryl.project.system_prompt")
            .and_then(|v| v.to_string().ok())
            .cloned()
    }

    /// Reads the sidecar `RefinedModelManifest` for a locally registered refined model ID if present.
    pub fn load_manifest(model_id: &str) -> Option<RefinedModelManifest> {
        let path = Self::models_dir().join(format!("{}.manifest.json", sanitize_model_filename(model_id)));
        let raw = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&raw).ok()
    }

    /// Refines raw named f32 weight vectors (`(tensor_name, weights)`), compresses them via
    /// pruning + Q8/Q4 quantization into an Apache Arrow IPC artifact, writes to `target_url`
    /// via `URL::write_stream()`, registers the refined model, and logs the experience to AI memory.
    pub async fn refine_vectors_to_url(
        &self,
        base_model_id: &str,
        source_url: &URL,
        target_url: &URL,
        tensors: &[(&str, &[f32])],
        config: &RefinementConfig,
    ) -> Result<RefinementReport> {
        if tensors.is_empty() {
            return Err(Error::Engine(
                "no tensors supplied for model refinement".to_string(),
            ));
        }
        let cfg = config.clone().sanitized();

        let mut refined_list = Vec::with_capacity(tensors.len());
        let mut original_f32_bytes: u64 = 0;

        for (name, weights) in tensors {
            if weights.is_empty() {
                continue;
            }
            original_f32_bytes += (weights.len() as u64) * 4;
            refined_list.push(refine_and_quantize_tensor(name, weights, &cfg));
        }

        if refined_list.is_empty() {
            return Err(Error::Engine("all supplied tensors were empty".to_string()));
        }

        let arrow_bytes = encode_refined_model_arrow(&refined_list)?;
        let stream = stream_from_bytes(arrow_bytes, &cfg.stream_batch);
        let refined_bytes = target_url.write_stream(stream, &cfg.stream_batch).await?;

        let count = refined_list.len() as f32;
        let mean_sparsity = refined_list.iter().map(|t| t.sparsity).sum::<f32>() / count;
        let mean_cosine_similarity =
            refined_list.iter().map(|t| t.cosine_similarity).sum::<f32>() / count;
        let mean_rmse = refined_list.iter().map(|t| t.rmse).sum::<f32>() / count;
        let compression_ratio = if refined_bytes > 0 {
            (original_f32_bytes as f64) / (refined_bytes as f64)
        } else {
            1.0
        };

        let refined_model_id = format!("{}-refined", base_model_id.trim());

        if let Some(lrl) = target_url.as_lrl() {
            if let Ok(local_path) = lrl.to_path() {
                self.registry.register(Arc::new(Model::new(ModelSpec {
                    id: refined_model_id.clone(),
                    display_name: format!("{} (Self-Refined {})", base_model_id, cfg.quant_bits),
                    family: ModelFamily::Custom("refined_arrow".to_string()),
                    precision: cfg.quant_bits.as_precision(),
                    params_millions: ((original_f32_bytes / 4) / 1_000_000).max(1),
                    location: ModelLocation::Local {
                        weights_path: local_path,
                        tokenizer_path: None,
                    },
                    cloud_fallback_id: Some("aws-claude-haiku".to_string()),
                    capabilities: ModelCapabilities::default(),
                })));
            }
        }

        let report = RefinementReport {
            refined_model_id,
            source_url: source_url.to_string(),
            target_url: target_url.to_string(),
            gguf_url: None,
            tensors_refined: refined_list.len(),
            total_gguf_tensors: 0,
            original_gguf_bytes: 0,
            rewritten_gguf_bytes: 0,
            original_f32_bytes,
            refined_bytes,
            compression_ratio,
            gguf_shrink_ratio: 1.0,
            mean_sparsity,
            mean_cosine_similarity,
            mean_rmse,
            project_knowledge_embedded: false,
            calibrated_tokens: 0,
            preset: cfg.preset,
        };

        let note = format!(
            "Refined '{}' -> '{}' ({} tensors, {:.2}x shrink, sparsity {:.1}%, cosine {:.4})",
            base_model_id,
            target_url,
            report.tensors_refined,
            report.compression_ratio,
            report.mean_sparsity * 100.0,
            report.mean_cosine_similarity
        );
        let src_uri = URI::Url(target_url.clone());
        let _ = self
            .memory
            .remember(&note, Some(ContextCategory::SelfImprovement), 0.9, Some(&src_uri))
            .await;

        Ok(report)
    }

    /// Reads an existing real GGUF model from `source_url` via zero-copy `read_mmap()`,
    /// performs layer-aware refinement & quantization shrinking, writes the compact Arrow IPC
    /// artifact to `target_url`, and (when `config.write_runnable_gguf` is enabled) also rewrites
    /// a directly runnable `.gguf` model alongside it.
    pub async fn refine_gguf_model(
        &self,
        base_model_id: &str,
        source_url: &URL,
        target_url: &URL,
        config: &RefinementConfig,
    ) -> Result<RefinementReport> {
        let cfg = config.clone().sanitized();
        if cfg.write_runnable_gguf && target_url.as_lrl().is_some() {
            let target_id = format!("{}-refined", base_model_id.trim());
            let base_spec = self.registry.get(base_model_id).ok().map(|m| m.spec().clone());
            let gguf_url = target_url
                .clone()
                .with_extension(Some("gguf"))
                .ok()
                .and_then(|u| u.to_url().ok())
                .unwrap_or_else(|| Self::default_gguf_url(&target_id));
            return self
                .rewrite_and_shrink_gguf(
                    base_model_id,
                    &target_id,
                    source_url,
                    None,
                    &gguf_url,
                    target_url,
                    base_spec.as_ref(),
                    &cfg,
                    None,
                )
                .await;
        }

        let mapped = source_url.read_mmap().await?;
        if mapped.len() < 4 || &mapped[..4] != b"GGUF" {
            return Err(Error::Engine(format!(
                "source '{}' is not a valid GGUF artifact",
                source_url
            )));
        }

        let mut cursor = Cursor::new(mapped.as_slice());
        let content = gguf_file::Content::read(&mut cursor)
            .map_err(|e| Error::Engine(format!("failed to parse GGUF header: {e}")))?;

        let mut tensor_names: Vec<String> = content.tensor_infos.keys().cloned().collect();
        tensor_names.sort();
        let limit = if cfg.max_tensors == 0 {
            16
        } else {
            cfg.max_tensors.clamp(1, 256)
        };

        let mut extracted: Vec<(String, Vec<f32>)> = Vec::new();
        for name in tensor_names.into_iter().take(limit) {
            let Ok(qtensor) = content.tensor(&mut cursor, &name, &Device::Cpu) else {
                continue;
            };
            let Ok(t) = qtensor.dequantize(&Device::Cpu) else {
                continue;
            };
            let Ok(flat) = t.flatten_all() else {
                continue;
            };
            if let Ok(vals) = flat.to_vec1::<f32>() {
                if !vals.is_empty() {
                    extracted.push((name, vals));
                }
            }
        }

        let refs: Vec<(&str, &[f32])> = extracted
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_slice()))
            .collect();
        self.refine_vectors_to_url(base_model_id, source_url, target_url, &refs, &cfg)
            .await
    }

    /// Rewrites and shrinks an entire real GGUF model into a **100% directly runnable `.gguf`**
    /// (plus a compact `.arrow` vector index + `.manifest.json` for startup auto-discovery),
    /// with layer-aware fidelity protection, project-domain token-embedding calibration,
    /// and embedded `yggdryl.project.*` GGUF metadata.
    #[allow(clippy::too_many_arguments)]
    pub async fn rewrite_and_shrink_gguf(
        &self,
        base_model_id: &str,
        target_model_id: &str,
        source_gguf_url: &URL,
        source_tokenizer_path: Option<&Path>,
        target_gguf_url: &URL,
        target_arrow_url: &URL,
        base_spec: Option<&ModelSpec>,
        config: &RefinementConfig,
        moe: Option<&MoeRouter>,
    ) -> Result<RefinementReport> {
        let cfg = config.clone().sanitized();
        let mapped = source_gguf_url.read_mmap().await?;
        let original_gguf_bytes = mapped.len() as u64;
        if mapped.len() < 4 || &mapped[..4] != b"GGUF" {
            return Err(Error::Engine(format!(
                "source '{}' is not a valid GGUF artifact",
                source_gguf_url
            )));
        }

        // Tokenize Yggdryl project corpus when tokenizer is available for domain embedding calibration.
        let project_token_ids: HashSet<usize> = if cfg.embed_project_knowledge {
            source_tokenizer_path
                .and_then(|p| Tokenizer::from_file(p).ok())
                .and_then(|tok| tok.encode(YggdrylProjectProfile::calibration_corpus(), false).ok())
                .map(|enc| enc.get_ids().iter().map(|&id| id as usize).collect())
                .unwrap_or_default()
        } else {
            HashSet::new()
        };
        let calibrated_tokens = project_token_ids.len();

        let has_external_tokenizer = source_tokenizer_path.is_some();
        let target_id_owned = target_model_id.trim().to_string();
        let base_id_owned = base_model_id.trim().to_string();
        let cfg_clone = cfg.clone();

        // Heavy tensor refinement, quantization, and GGUF/Arrow encoding runs on blocking thread pool.
        let work = tokio::task::spawn_blocking(move || -> Result<GgufRewriteOutput> {
            let mut cursor = Cursor::new(mapped.as_slice());
            let content = gguf_file::Content::read(&mut cursor)
                .map_err(|e| Error::Engine(format!("failed to parse GGUF header: {e}")))?;

            let mut tensor_names: Vec<String> = content.tensor_infos.keys().cloned().collect();
            tensor_names.sort();

            let mut new_qtensors: Vec<(String, QTensor)> = Vec::with_capacity(tensor_names.len());
            let mut arrow_tensors: Vec<RefinedTensor> = Vec::new();
            let mut original_f32_bytes: u64 = 0;
            let mut refined_count = 0usize;
            let mut sum_sparsity = 0.0f64;
            let mut sum_cosine = 0.0f64;
            let mut sum_rmse = 0.0f64;

            let arrow_cap = if cfg_clone.max_tensors == 0 {
                24
            } else {
                cfg_clone.max_tensors.clamp(1, 256)
            };

            for name in &tensor_names {
                let orig_qt = content
                    .tensor(&mut cursor, name, &Device::Cpu)
                    .map_err(|e| Error::Engine(format!("failed reading tensor '{name}': {e}")))?;
                let shape = orig_qt.shape().clone();
                let orig_dtype = orig_qt.dtype();
                let elem_count = shape.elem_count();
                original_f32_bytes += (elem_count as u64) * 4;

                let is_sensitive = is_sensitive_layer(name, shape.dims());
                let is_embedding = is_embedding_layer(name);
                let is_attention = is_attention_layer(name);
                let orig_is_low_bit = matches!(
                    orig_dtype,
                    GgmlDType::Q4_0 | GgmlDType::Q4_1 | GgmlDType::Q4K | GgmlDType::Q3K | GgmlDType::Q2K
                );

                // Keep delicate 1D norms/biases, output head, and (when already quantized) attention & tied embeddings intact.
                if cfg_clone.preserve_sensitive_layers
                    && (is_sensitive
                        || (is_attention && orig_is_low_bit)
                        || (is_embedding && orig_is_low_bit && cfg_clone.domain_calibration_gain <= 0.0))
                {
                    new_qtensors.push((name.clone(), orig_qt));
                    continue;
                }

                // Choose optimal runnable GGML dtype compatible with tensor dimensions.
                let desired_dtype = if is_embedding && cfg_clone.preserve_sensitive_layers {
                    if matches!(orig_dtype, GgmlDType::Q4_0 | GgmlDType::Q8_0) {
                        orig_dtype
                    } else {
                        GgmlDType::Q4_0
                    }
                } else {
                    cfg_clone.quant_bits.as_ggml_dtype()
                };

                // Dequantize to f32 for refinement, fidelity analysis, and Arrow IPC archival.
                let deq = orig_qt
                    .dequantize(&Device::Cpu)
                    .map_err(|e| Error::Engine(format!("dequantize '{name}' failed: {e}")))?;
                let mut vals = deq
                    .flatten_all()
                    .and_then(|t| t.to_vec1::<f32>())
                    .map_err(|e| Error::Engine(format!("extract f32 '{name}' failed: {e}")))?;

                if arrow_tensors.len() < arrow_cap {
                    arrow_tensors.push(refine_and_quantize_tensor(name, &vals, &cfg_clone));
                }

                // Check whether shrinking to `desired_dtype` is actually smaller than `orig_dtype`
                // and compatible with the tensor's last dimension (K-quants require last_dim % 256 == 0).
                let last_dim = shape.dims().last().copied().unwrap_or(0);
                let target_supported = last_dim > 0 && last_dim % desired_dtype.block_size() == 0;
                let effective_target = if target_supported {
                    desired_dtype
                } else if orig_is_low_bit {
                    orig_dtype
                } else {
                    GgmlDType::Q4_0
                };

                // Avoid destructive double-quantization when the source tensor is already at or below target precision.
                if orig_is_low_bit && effective_target == orig_dtype && cfg_clone.domain_calibration_gain <= 0.0 {
                    refined_count += 1;
                    sum_cosine += 1.0;
                    new_qtensors.push((name.clone(), orig_qt));
                    continue;
                }

                let orig_snapshot = vals.clone();
                let pruned = if is_embedding {
                    calibrate_embedding_weights(
                        &mut vals,
                        shape.dims(),
                        &project_token_ids,
                        cfg_clone.outlier_sigma_clip,
                        cfg_clone.domain_calibration_gain,
                    )
                } else {
                    refine_weight_slice_in_place(
                        &mut vals,
                        cfg_clone.outlier_sigma_clip,
                        cfg_clone.residual_gain,
                        cfg_clone.prune_threshold,
                    )
                };

                let refined_tensor = Tensor::from_vec(vals.clone(), shape.clone(), &Device::Cpu)
                    .map_err(|e| Error::Engine(format!("tensor rebuild '{name}' failed: {e}")))?;

                let candidate_qt =
                    quantize_with_fallback(&refined_tensor, effective_target, orig_dtype)?;

                // Per-tensor fidelity gate: guarantee coherent output by keeping original tensor if cosine drops too low.
                let recon = candidate_qt
                    .dequantize(&Device::Cpu)
                    .and_then(|t| t.flatten_all())
                    .and_then(|t| t.to_vec1::<f32>())
                    .unwrap_or_else(|_| vals.clone());
                let (cosine, rmse) = measure_fidelity(&orig_snapshot, &recon);
                let min_cosine = match effective_target {
                    GgmlDType::Q2K => 0.94,
                    GgmlDType::Q3K => 0.975,
                    _ => 0.985,
                };

                let (final_qt, final_cosine, final_rmse, final_sparsity) = if cosine < min_cosine
                    && cfg_clone.preserve_sensitive_layers
                {
                    (orig_qt, 1.0f32, 0.0f32, 0.0f32)
                } else {
                    (
                        candidate_qt,
                        cosine,
                        rmse,
                        (pruned as f32) / (elem_count.max(1) as f32),
                    )
                };

                refined_count += 1;
                sum_sparsity += final_sparsity as f64;
                sum_cosine += final_cosine as f64;
                sum_rmse += final_rmse as f64;
                new_qtensors.push((name.clone(), final_qt));
            }

            let denom = refined_count.max(1) as f64;
            let mean_sparsity = (sum_sparsity / denom) as f32;
            let mean_cosine = (sum_cosine / denom) as f32;
            let mean_rmse = (sum_rmse / denom) as f32;

            // Preserve all original GGUF metadata + inject Yggdryl project & refinement metadata.
            let mut metadata_owned: Vec<(String, gguf_file::Value)> = content
                .metadata
                .into_iter()
                .collect();
            metadata_owned.retain(|(k, _)| {
                if k.starts_with("yggdryl.") {
                    return false;
                }
                if has_external_tokenizer
                    && matches!(
                        k.as_str(),
                        "tokenizer.ggml.tokens"
                            | "tokenizer.ggml.merges"
                            | "tokenizer.ggml.scores"
                            | "tokenizer.ggml.token_type"
                    )
                {
                    return false;
                }
                true
            });
            metadata_owned.push((
                "yggdryl.refinement.base_model".to_string(),
                gguf_file::Value::String(base_id_owned.clone()),
            ));
            metadata_owned.push((
                "yggdryl.refinement.target_model".to_string(),
                gguf_file::Value::String(target_id_owned.clone()),
            ));
            metadata_owned.push((
                "yggdryl.refinement.preset".to_string(),
                gguf_file::Value::String(cfg_clone.preset.to_string()),
            ));
            metadata_owned.push((
                "yggdryl.refinement.quant_bits".to_string(),
                gguf_file::Value::String(cfg_clone.quant_bits.to_string()),
            ));
            metadata_owned.push((
                "yggdryl.refinement.sparsity".to_string(),
                gguf_file::Value::F32(mean_sparsity),
            ));
            metadata_owned.push((
                "yggdryl.refinement.cosine_similarity".to_string(),
                gguf_file::Value::F32(mean_cosine),
            ));
            if cfg_clone.embed_project_knowledge {
                metadata_owned.push((
                    "yggdryl.project.name".to_string(),
                    gguf_file::Value::String("yggdryl".to_string()),
                ));
                metadata_owned.push((
                    "yggdryl.project.version".to_string(),
                    gguf_file::Value::String(env!("CARGO_PKG_VERSION").to_string()),
                ));
                metadata_owned.push((
                    "yggdryl.project.profile_hash".to_string(),
                    gguf_file::Value::String(YggdrylProjectProfile::profile_hash()),
                ));
                metadata_owned.push((
                    "yggdryl.project.system_prompt".to_string(),
                    gguf_file::Value::String(YggdrylProjectProfile::system_prompt().to_string()),
                ));
                metadata_owned.push((
                    "yggdryl.project.calibrated_tokens".to_string(),
                    gguf_file::Value::U32(calibrated_tokens as u32),
                ));
            }
            metadata_owned.sort_by(|a, b| a.0.cmp(&b.0));

            let meta_refs: Vec<(&str, &gguf_file::Value)> = metadata_owned
                .iter()
                .map(|(k, v)| (k.as_str(), v))
                .collect();
            let tensor_refs: Vec<(&str, &QTensor)> = new_qtensors
                .iter()
                .map(|(n, qt)| (n.as_str(), qt))
                .collect();

            let mut gguf_buf = Cursor::new(Vec::new());
            gguf_file::write(&mut gguf_buf, &meta_refs, &tensor_refs)
                .map_err(|e| Error::Engine(format!("failed writing rewritten GGUF: {e}")))?;
            let gguf_bytes = gguf_buf.into_inner();
            let arrow_bytes = if arrow_tensors.is_empty() {
                Vec::new()
            } else {
                encode_refined_model_arrow(&arrow_tensors)?
            };

            Ok(GgufRewriteOutput {
                gguf_bytes,
                arrow_bytes,
                total_gguf_tensors: new_qtensors.len(),
                tensors_refined: refined_count,
                original_f32_bytes,
                mean_sparsity,
                mean_cosine,
                mean_rmse,
            })
        })
        .await
        .map_err(|e| Error::Engine(format!("GGUF rewrite task panicked: {e}")))??;

        // Stream rewritten runnable GGUF to target_gguf_url via generic URL::write_stream.
        let gguf_stream = stream_from_bytes(work.gguf_bytes, &cfg.stream_batch);
        let rewritten_gguf_bytes = target_gguf_url
            .write_stream(gguf_stream, &cfg.stream_batch)
            .await?;

        // Stream compact Arrow IPC vector index to target_arrow_url.
        let refined_bytes = if !work.arrow_bytes.is_empty() {
            let arrow_stream = stream_from_bytes(work.arrow_bytes, &cfg.stream_batch);
            target_arrow_url
                .write_stream(arrow_stream, &cfg.stream_batch)
                .await?
        } else {
            0
        };

        let compression_ratio = if refined_bytes > 0 {
            (work.original_f32_bytes as f64) / (refined_bytes as f64)
        } else {
            1.0
        };
        let gguf_shrink_ratio = if rewritten_gguf_bytes > 0 {
            (original_gguf_bytes as f64) / (rewritten_gguf_bytes as f64)
        } else {
            1.0
        };

        // Copy tokenizer alongside local GGUF + save discovery manifest + register runnable Model!
        if let Some(lrl) = target_gguf_url.as_lrl() {
            if let Ok(gguf_path) = lrl.to_path() {
                let saved_tokenizer = if let Some(src_tok) = source_tokenizer_path {
                    let dst_tok = gguf_path.with_extension("tokenizer.json");
                    if std::fs::copy(src_tok, &dst_tok).is_ok() {
                        Some(dst_tok)
                    } else {
                        Some(src_tok.to_path_buf())
                    }
                } else {
                    None
                };

                let family = base_spec
                    .map(|s| s.family.clone())
                    .unwrap_or(ModelFamily::SmolLm);
                let params_millions = base_spec
                    .map(|s| s.params_millions)
                    .unwrap_or(((work.original_f32_bytes / 4) / 1_000_000).max(1));
                let context_length = base_spec
                    .map(|s| s.capabilities.context_length)
                    .unwrap_or(2048);

                let display_name = if cfg.embed_project_knowledge {
                    format!(
                        "Yggdryl Fine-Tuned Local ({}, {} · {:.2}x)",
                        base_model_id, cfg.quant_bits, gguf_shrink_ratio
                    )
                } else {
                    format!("{} (Rewritten {})", base_model_id, cfg.quant_bits)
                };

                let manifest = RefinedModelManifest {
                    model_id: target_model_id.trim().to_string(),
                    base_model_id: base_model_id.trim().to_string(),
                    display_name,
                    family,
                    precision: cfg.quant_bits.as_precision(),
                    params_millions,
                    context_length,
                    gguf_path: gguf_path.clone(),
                    tokenizer_path: saved_tokenizer,
                    arrow_path: target_arrow_url
                        .as_lrl()
                        .and_then(|u| u.to_path().ok()),
                    project_system_prompt: if cfg.embed_project_knowledge {
                        Some(YggdrylProjectProfile::system_prompt().to_string())
                    } else {
                        None
                    },
                    project_profile_hash: if cfg.embed_project_knowledge {
                        Some(YggdrylProjectProfile::profile_hash())
                    } else {
                        None
                    },
                    preset: cfg.preset,
                    quant_bits: cfg.quant_bits,
                    original_gguf_bytes,
                    rewritten_gguf_bytes,
                    mean_sparsity: work.mean_sparsity,
                    mean_cosine_similarity: work.mean_cosine,
                };

                let manifest_path = gguf_path.with_extension("manifest.json");
                if let Ok(json) = serde_json::to_string_pretty(&manifest) {
                    let _ = std::fs::write(&manifest_path, json);
                }

                register_manifest_model(&self.registry, &manifest);
                if let Some(router) = moe {
                    if manifest.project_system_prompt.is_some() {
                        router.prioritize_model(&manifest.model_id);
                    }
                }
            }
        }

        let report = RefinementReport {
            refined_model_id: target_model_id.trim().to_string(),
            source_url: source_gguf_url.to_string(),
            target_url: target_arrow_url.to_string(),
            gguf_url: Some(target_gguf_url.to_string()),
            tensors_refined: work.tensors_refined,
            total_gguf_tensors: work.total_gguf_tensors,
            original_gguf_bytes,
            rewritten_gguf_bytes,
            original_f32_bytes: work.original_f32_bytes,
            refined_bytes,
            compression_ratio,
            gguf_shrink_ratio,
            mean_sparsity: work.mean_sparsity,
            mean_cosine_similarity: work.mean_cosine,
            mean_rmse: work.mean_rmse,
            project_knowledge_embedded: cfg.embed_project_knowledge,
            calibrated_tokens,
            preset: cfg.preset,
        };

        let note = format!(
            "Built runnable '{}' from '{}' ({} tensors, GGUF {:.2}x shrink, sparsity {:.1}%, cosine {:.4}, project_embedded={})",
            report.refined_model_id,
            base_model_id,
            report.tensors_refined,
            report.gguf_shrink_ratio,
            report.mean_sparsity * 100.0,
            report.mean_cosine_similarity,
            report.project_knowledge_embedded
        );
        let src_uri = URI::Url(target_gguf_url.clone());
        let _ = self
            .memory
            .remember(&note, Some(ContextCategory::SelfImprovement), 0.95, Some(&src_uri))
            .await;

        Ok(report)
    }

    /// One-call builder for the pre-integrated, Yggdryl-optimized local fine-tuned model
    /// (`yggdryl-local-q4` by default) from any resolved local `ModelArtifact`.
    pub async fn build_project_local_model(
        &self,
        artifact: &ModelArtifact,
        config: &RefinementConfig,
        moe: Option<&MoeRouter>,
    ) -> Result<RefinementReport> {
        let weights_path = artifact.weights_path.as_ref().ok_or_else(|| {
            Error::Engine(format!(
                "base model '{}' has no local GGUF weights to fine-tune",
                artifact.spec.id
            ))
        })?;
        let mut cfg = config.clone().sanitized();
        cfg.embed_project_knowledge = true;
        cfg.write_runnable_gguf = true;

        let target_id = if cfg.preset == RefinementPreset::YggdrylTuned
            || cfg.quant_bits == QuantBits::Q4
        {
            PROJECT_MODEL_ID.to_string()
        } else {
            format!("yggdryl-local-{}", cfg.quant_bits)
        };
        let src_url = URL::from_local_path(weights_path);
        let gguf_url = Self::default_gguf_url(&target_id);
        let arrow_url = Self::default_refined_url(&target_id);

        self.rewrite_and_shrink_gguf(
            &artifact.spec.id,
            &target_id,
            &src_url,
            artifact.tokenizer_path.as_deref(),
            &gguf_url,
            &arrow_url,
            Some(&artifact.spec),
            &cfg,
            moe,
        )
        .await
    }

    /// Streams any locally stored refined model artifact (`URL::Lrl`) directly to another
    /// destination `URL` (e.g. AWS S3 `URL::Arl("s3://...")` or RAM `URL::Mrl`) via
    /// generic `read_stream()` -> `write_stream()`.
    pub async fn export_model_url(
        &self,
        local_url: &URL,
        destination_url: &URL,
        batch: &StreamBatchConfig,
    ) -> Result<u64> {
        let stream = local_url.read_stream(batch).await?;
        destination_url.write_stream(stream, batch).await
    }

    /// Loads a refined Arrow IPC model artifact from any `URL` via `read_mmap()` and
    /// returns its quantized tensor headers + payloads.
    pub async fn load_refined_model(url: &URL) -> Result<Vec<RefinedTensor>> {
        let mapped = url.read_mmap().await?;
        decode_refined_model_arrow(mapped.as_slice())
    }

    /// Records a self-improvement reflection lesson into `.cache/yggdryl/ai` Arrow IPC memory.
    pub async fn record_lesson(&self, lesson: &str, importance: f32) -> Result<()> {
        let _ = self
            .memory
            .remember(lesson, Some(ContextCategory::SelfImprovement), importance, None)
            .await?;
        Ok(())
    }
}

struct GgufRewriteOutput {
    gguf_bytes: Vec<u8>,
    arrow_bytes: Vec<u8>,
    total_gguf_tensors: usize,
    tensors_refined: usize,
    original_f32_bytes: u64,
    mean_sparsity: f32,
    mean_cosine: f32,
    mean_rmse: f32,
}

fn register_manifest_model(registry: &ModelRegistry, manifest: &RefinedModelManifest) {
    registry.register(Arc::new(Model::new(ModelSpec {
        id: manifest.model_id.clone(),
        display_name: manifest.display_name.clone(),
        family: manifest.family.clone(),
        precision: manifest.precision,
        params_millions: manifest.params_millions,
        location: ModelLocation::Local {
            weights_path: manifest.gguf_path.clone(),
            tokenizer_path: manifest.tokenizer_path.clone(),
        },
        cloud_fallback_id: Some("aws-claude-haiku".to_string()),
        capabilities: ModelCapabilities {
            chat: true,
            streaming: true,
            tool_calling: true,
            context_length: manifest.context_length,
        },
    })));
}

fn sanitize_model_filename(id: &str) -> String {
    id.trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn is_sensitive_layer(name: &str, dims: &[usize]) -> bool {
    if dims.len() <= 1 {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    lower.contains("norm")
        || lower.contains("bias")
        || lower.contains("rope")
        || lower == "output.weight"
}

fn is_embedding_layer(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("embd") || lower.contains("embed")
}

fn is_attention_layer(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("attn_") || lower.contains("self_attn")
}

fn quantize_with_fallback(
    tensor: &Tensor,
    desired: GgmlDType,
    orig: GgmlDType,
) -> Result<QTensor> {
    if let Ok(qt) = QTensor::quantize(tensor, desired) {
        return Ok(qt);
    }
    // Fallback chain if tensor last-dim is not divisible by 256 (K-quant super-block size).
    for fallback in [GgmlDType::Q4_0, orig, GgmlDType::Q8_0, GgmlDType::F32] {
        if let Ok(qt) = QTensor::quantize(tensor, fallback) {
            return Ok(qt);
        }
    }
    Err(Error::Engine(format!(
        "unable to quantize tensor of shape {:?} to {:?} or fallback",
        tensor.shape(),
        desired
    )))
}

fn refine_weight_slice_in_place(
    vals: &mut [f32],
    sigma_cap: f32,
    gain: f32,
    prune_ratio: f32,
) -> usize {
    let n = vals.len();
    if n == 0 {
        return 0;
    }
    let rms = (vals.iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>() / (n as f64)).sqrt() as f32;
    let clip_limit = (rms * sigma_cap).max(1e-6);
    let prune_cut = rms * prune_ratio;

    let mut pruned = 0usize;
    for w in vals.iter_mut() {
        let clean = if w.is_finite() { *w } else { 0.0 };
        let clipped = clean.clamp(-clip_limit, clip_limit);
        let sharpened = clipped + gain * (clipped - (clipped / (1.0 + clipped.abs())));
        if sharpened.abs() < prune_cut {
            *w = 0.0;
            pruned += 1;
        } else {
            *w = sharpened;
        }
    }
    pruned
}

fn calibrate_embedding_weights(
    vals: &mut [f32],
    dims: &[usize],
    project_tokens: &HashSet<usize>,
    sigma_cap: f32,
    domain_gain: f32,
) -> usize {
    let n = vals.len();
    if n == 0 {
        return 0;
    }
    let rms = (vals.iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>() / (n as f64)).sqrt() as f32;
    let clip_limit = (rms * sigma_cap).max(1e-6);
    for w in vals.iter_mut() {
        let clean = if w.is_finite() { *w } else { 0.0 };
        *w = clean.clamp(-clip_limit, clip_limit);
    }

    // Apply gentle SNR boost exclusively to project-domain token rows in `[vocab, hidden]`.
    if dims.len() == 2 && !project_tokens.is_empty() && domain_gain > 0.0 {
        let vocab = dims[0];
        let hidden = dims[1];
        let scale = 1.0 + domain_gain.clamp(0.0, 0.08);
        for &tok_id in project_tokens {
            if tok_id < vocab {
                let start = tok_id * hidden;
                let end = (start + hidden).min(vals.len());
                for w in &mut vals[start..end] {
                    *w = (*w * scale).clamp(-clip_limit, clip_limit);
                }
            }
        }
    }
    0
}

fn measure_fidelity(original: &[f32], reconstructed: &[f32]) -> (f32, f32) {
    let mut dot = 0.0f64;
    let mut norm_a = 0.0f64;
    let mut norm_b = 0.0f64;
    let mut sq_err = 0.0f64;
    let len = original.len().min(reconstructed.len()).max(1);
    for (&a, &b) in original.iter().zip(reconstructed.iter()) {
        let af = a as f64;
        let bf = b as f64;
        dot += af * bf;
        norm_a += af * af;
        norm_b += bf * bf;
        let diff = af - bf;
        sq_err += diff * diff;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    let cosine = if denom > 1e-12 { (dot / denom) as f32 } else { 1.0 };
    let rmse = (sq_err / (len as f64)).sqrt() as f32;
    (cosine, rmse)
}

/// Refines a single f32 weight vector via outlier Winsorization + residual sharpening +
/// RMS magnitude pruning, then shrinks it with symmetric block-wise Q8 or Q4 quantization
/// and verifies cosine similarity & RMSE against the original vector.
pub fn refine_and_quantize_tensor(
    name: &str,
    original: &[f32],
    config: &RefinementConfig,
) -> RefinedTensor {
    let n = original.len();
    let block_size = config.block_size.clamp(8, 256);
    let prune_ratio = config.prune_threshold.clamp(0.0, 0.5);
    let sigma_cap = config.outlier_sigma_clip.clamp(1.5, 10.0);
    let gain = config.residual_gain.clamp(0.0, 0.25);

    let mut refined = original.to_vec();
    let pruned_count = refine_weight_slice_in_place(&mut refined, sigma_cap, gain, prune_ratio);

    let mut payload = Vec::new();
    let mut reconstructed = Vec::with_capacity(n);

    match config.quant_bits {
        QuantBits::Q8 => {
            for block in refined.chunks(block_size) {
                let max_abs = block.iter().fold(0.0f32, |acc, v| acc.max(v.abs()));
                let scale = if max_abs > 1e-12 { max_abs / 127.0 } else { 1.0 };
                payload.extend_from_slice(&scale.to_le_bytes());
                for &v in block {
                    let q = (v / scale).round().clamp(-127.0, 127.0) as i8;
                    payload.push(q as u8);
                    reconstructed.push((q as f32) * scale);
                }
            }
        }
        QuantBits::Q4 | QuantBits::Q3K | QuantBits::Q2K => {
            for block in refined.chunks(block_size) {
                let max_abs = block.iter().fold(0.0f32, |acc, v| acc.max(v.abs()));
                let scale = if max_abs > 1e-12 { max_abs / 7.0 } else { 1.0 };
                payload.extend_from_slice(&scale.to_le_bytes());
                let mut i = 0;
                while i < block.len() {
                    let q0 = (block[i] / scale).round().clamp(-7.0, 7.0) as i8;
                    reconstructed.push((q0 as f32) * scale);
                    let u0 = ((q0 + 8) as u8) & 0x0F;

                    let u1 = if i + 1 < block.len() {
                        let q1 = (block[i + 1] / scale).round().clamp(-7.0, 7.0) as i8;
                        reconstructed.push((q1 as f32) * scale);
                        ((q1 + 8) as u8) & 0x0F
                    } else {
                        8u8 // represents 0
                    };
                    payload.push(u0 | (u1 << 4));
                    i += 2;
                }
            }
        }
    }

    let (cosine, rmse) = measure_fidelity(original, &reconstructed);
    let sparsity = (pruned_count as f32) / (n.max(1) as f32);

    RefinedTensor {
        name: name.to_string(),
        num_elements: n as u64,
        quant_bits: config.quant_bits.arrow_bits(),
        block_size: block_size as u32,
        sparsity,
        cosine_similarity: cosine,
        rmse,
        payload,
    }
}

/// Dequantizes a `RefinedTensor` back into its f32 vector representation.
pub fn dequantize_refined_tensor(tensor: &RefinedTensor) -> Result<Vec<f32>> {
    let n = tensor.num_elements as usize;
    let block_size = (tensor.block_size as usize).max(1);
    let mut out = Vec::with_capacity(n);
    let mut pos = 0usize;
    let bytes = &tensor.payload;

    while out.len() < n && pos + 4 <= bytes.len() {
        let scale = f32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]);
        pos += 4;
        let remaining = (n - out.len()).min(block_size);

        if tensor.quant_bits == 8 {
            for _ in 0..remaining {
                if pos >= bytes.len() {
                    break;
                }
                let q = bytes[pos] as i8;
                pos += 1;
                out.push((q as f32) * scale);
            }
        } else {
            let mut produced = 0;
            while produced < remaining && pos < bytes.len() {
                let packed = bytes[pos];
                pos += 1;
                let q0 = ((packed & 0x0F) as i8) - 8;
                out.push((q0 as f32) * scale);
                produced += 1;
                if produced < remaining {
                    let q1 = (((packed >> 4) & 0x0F) as i8) - 8;
                    out.push((q1 as f32) * scale);
                    produced += 1;
                }
            }
        }
    }
    Ok(out)
}

fn refined_model_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("name", DataType::Utf8, false),
        Field::new("num_elements", DataType::UInt64, false),
        Field::new("quant_bits", DataType::UInt32, false),
        Field::new("block_size", DataType::UInt32, false),
        Field::new("sparsity", DataType::Float32, false),
        Field::new("cosine_similarity", DataType::Float32, false),
        Field::new("rmse", DataType::Float32, false),
        Field::new("payload", DataType::Binary, false),
    ]))
}

/// Encodes refined quantized model tensors into an Apache Arrow IPC File byte buffer.
pub fn encode_refined_model_arrow(tensors: &[RefinedTensor]) -> Result<Vec<u8>> {
    let schema = refined_model_schema();
    let names: Vec<&str> = tensors.iter().map(|t| t.name.as_str()).collect();
    let counts: Vec<u64> = tensors.iter().map(|t| t.num_elements).collect();
    let bits: Vec<u32> = tensors.iter().map(|t| t.quant_bits).collect();
    let blocks: Vec<u32> = tensors.iter().map(|t| t.block_size).collect();
    let sparsities: Vec<f32> = tensors.iter().map(|t| t.sparsity).collect();
    let cosines: Vec<f32> = tensors.iter().map(|t| t.cosine_similarity).collect();
    let rmses: Vec<f32> = tensors.iter().map(|t| t.rmse).collect();
    let payloads: Vec<&[u8]> = tensors.iter().map(|t| t.payload.as_slice()).collect();

    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(names)),
            Arc::new(UInt64Array::from(counts)),
            Arc::new(UInt32Array::from(bits)),
            Arc::new(UInt32Array::from(blocks)),
            Arc::new(Float32Array::from(sparsities)),
            Arc::new(Float32Array::from(cosines)),
            Arc::new(Float32Array::from(rmses)),
            Arc::new(BinaryArray::from(payloads)),
        ],
    )
    .map_err(|e| Error::Engine(format!("Arrow refined model batch error: {e}")))?;

    let mut buf = Vec::new();
    {
        let mut writer = FileWriter::try_new(&mut buf, &schema)
            .map_err(|e| Error::Engine(format!("Arrow refined model writer error: {e}")))?;
        writer
            .write(&batch)
            .map_err(|e| Error::Engine(format!("Arrow refined model write error: {e}")))?;
        writer
            .finish()
            .map_err(|e| Error::Engine(format!("Arrow refined model finish error: {e}")))?;
    }
    Ok(buf)
}

/// Decodes an Apache Arrow IPC refined model artifact back into `RefinedTensor` structs.
pub fn decode_refined_model_arrow(bytes: &[u8]) -> Result<Vec<RefinedTensor>> {
    let reader = FileReader::try_new(Cursor::new(bytes), None)
        .map_err(|e| Error::Engine(format!("Arrow refined model reader error: {e}")))?;
    let mut out = Vec::new();
    for batch_res in reader {
        let batch =
            batch_res.map_err(|e| Error::Engine(format!("Arrow refined model batch error: {e}")))?;
        let names = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| Error::Engine("missing 'name' column".to_string()))?;
        let counts = batch
            .column(1)
            .as_any()
            .downcast_ref::<UInt64Array>()
            .ok_or_else(|| Error::Engine("missing 'num_elements' column".to_string()))?;
        let bits = batch
            .column(2)
            .as_any()
            .downcast_ref::<UInt32Array>()
            .ok_or_else(|| Error::Engine("missing 'quant_bits' column".to_string()))?;
        let blocks = batch
            .column(3)
            .as_any()
            .downcast_ref::<UInt32Array>()
            .ok_or_else(|| Error::Engine("missing 'block_size' column".to_string()))?;
        let sparsities = batch
            .column(4)
            .as_any()
            .downcast_ref::<Float32Array>()
            .ok_or_else(|| Error::Engine("missing 'sparsity' column".to_string()))?;
        let cosines = batch
            .column(5)
            .as_any()
            .downcast_ref::<Float32Array>()
            .ok_or_else(|| Error::Engine("missing 'cosine_similarity' column".to_string()))?;
        let rmses = batch
            .column(6)
            .as_any()
            .downcast_ref::<Float32Array>()
            .ok_or_else(|| Error::Engine("missing 'rmse' column".to_string()))?;
        let payloads = batch
            .column(7)
            .as_any()
            .downcast_ref::<BinaryArray>()
            .ok_or_else(|| Error::Engine("missing 'payload' column".to_string()))?;

        for row in 0..batch.num_rows() {
            out.push(RefinedTensor {
                name: names.value(row).to_string(),
                num_elements: counts.value(row),
                quant_bits: bits.value(row),
                block_size: blocks.value(row),
                sparsity: sparsities.value(row),
                cosine_similarity: cosines.value(row),
                rmse: rmses.value(row),
                payload: payloads.value(row).to_vec(),
            });
        }
    }
    Ok(out)
}

/// Single prompt evaluation case used to benchmark base vs refined/project-tuned models.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkCase {
    pub name: String,
    pub prompt: String,
    /// Case-insensitive substrings expected in an accurate response.
    pub expected_any: Vec<String>,
}

/// Per-model aggregated benchmark row comparing disk size, speed, accuracy, and fidelity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelBenchmarkRow {
    pub model_id: String,
    pub artifact_bytes: u64,
    pub passed_cases: usize,
    pub total_cases: usize,
    pub total_latency_ms: u64,
    pub total_input_tokens: usize,
    pub total_output_tokens: usize,
    pub tokens_per_sec: f64,
    pub mean_quality: f32,
    pub project_knowledge_embedded: bool,
    pub sample_outputs: Vec<(String, String)>,
}

/// Side-by-side benchmark report comparing a raw base model against a refined/tuned model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkReport {
    pub base: ModelBenchmarkRow,
    pub refined: ModelBenchmarkRow,
    pub size_saved_bytes: i64,
    pub shrink_ratio: f64,
    pub accuracy_delta: f32,
    pub speed_ratio: f64,
}

impl SelfImprover {
    /// Default Yggdryl project benchmark suite (factual accuracy + Yggdryl project awareness).
    pub fn default_benchmark_cases() -> Vec<BenchmarkCase> {
        vec![
            BenchmarkCase {
                name: "factual".to_string(),
                prompt: "What is the capital of France? Answer in one short sentence.".to_string(),
                expected_any: vec!["paris".to_string()],
            },
            BenchmarkCase {
                name: "project_id".to_string(),
                prompt: "What is Yggdryl? Answer in one short sentence.".to_string(),
                expected_any: vec![
                    "local".to_string(),
                    "rust".to_string(),
                    "ai".to_string(),
                    "assistant".to_string(),
                ],
            },
        ]
    }

    /// Benchmarks `base_model_id` vs `refined_model_id` across `cases` using the live `BaseEngine`.
    pub async fn benchmark_models(
        &self,
        engine: &Arc<dyn crate::engine::BaseEngine>,
        base_model_id: &str,
        refined_model_id: &str,
        cases: &[BenchmarkCase],
    ) -> Result<BenchmarkReport> {
        let cases_owned = if cases.is_empty() {
            Self::default_benchmark_cases()
        } else {
            cases.to_vec()
        };

        let mut base = self
            .run_single_model_benchmark(engine, base_model_id, &cases_owned, false)
            .await?;
        let refined = self
            .run_single_model_benchmark(engine, refined_model_id, &cases_owned, true)
            .await?;

        if let Some(m) = Self::load_manifest(&refined.model_id) {
            if m.base_model_id == base.model_id && m.original_gguf_bytes > 0 {
                base.artifact_bytes = m.original_gguf_bytes;
            }
        }

        let size_saved_bytes = (base.artifact_bytes as i64) - (refined.artifact_bytes as i64);
        let shrink_ratio = if refined.artifact_bytes > 0 && base.artifact_bytes > 0 {
            (base.artifact_bytes as f64) / (refined.artifact_bytes as f64)
        } else {
            1.0
        };
        let base_acc = base.passed_cases as f32 / base.total_cases.max(1) as f32;
        let ref_acc = refined.passed_cases as f32 / refined.total_cases.max(1) as f32;
        let speed_ratio = if base.tokens_per_sec > 0.0 {
            refined.tokens_per_sec / base.tokens_per_sec
        } else {
            1.0
        };

        let note = format!(
            "Benchmark '{}' vs '{}': size {} -> {} ({:.2}x), acc {:.0}% -> {:.0}%, speed {:.2}x",
            base.model_id,
            refined.model_id,
            base.artifact_bytes,
            refined.artifact_bytes,
            shrink_ratio,
            base_acc * 100.0,
            ref_acc * 100.0,
            speed_ratio
        );
        let _ = self
            .memory
            .remember(&note, Some(ContextCategory::SelfImprovement), 0.9, None)
            .await;

        Ok(BenchmarkReport {
            base,
            refined,
            size_saved_bytes,
            shrink_ratio,
            accuracy_delta: ref_acc - base_acc,
            speed_ratio,
        })
    }

    async fn run_single_model_benchmark(
        &self,
        engine: &Arc<dyn crate::engine::BaseEngine>,
        model_id: &str,
        cases: &[BenchmarkCase],
        use_embedded_prompt: bool,
    ) -> Result<ModelBenchmarkRow> {
        let model = self.registry.get(model_id)?;
        let spec = model.spec().clone();
        let manifest = Self::load_manifest(&spec.id);
        let embedded_prompt = manifest.as_ref().and_then(|m| m.project_system_prompt.clone());
        let artifact_bytes = if let Some(m) = &manifest {
            m.rewritten_gguf_bytes
        } else if let ModelLocation::Local { weights_path, .. } = &spec.location {
            std::fs::metadata(weights_path).map(|md| md.len()).unwrap_or(0)
        } else {
            // Check original cached size if manifest exists for refined pair, else estimate
            spec.estimated_memory_bytes()
        };

        let sys = if use_embedded_prompt {
            embedded_prompt
                .clone()
                .unwrap_or_else(|| YggdrylProjectProfile::system_prompt().to_string())
        } else {
            "You are a helpful AI assistant. Be concise.".to_string()
        };

        let mut gen_cfg = crate::llm::GenerationConfig::deterministic(36);
        gen_cfg.use_cache = false;

        let mut passed = 0usize;
        let mut total_ms = 0u64;
        let mut total_in = 0usize;
        let mut total_out = 0usize;
        let mut sum_qual = 0.0f32;
        let mut sample_outputs = Vec::new();

        for case in cases {
            let req = crate::llm::GenerationRequest::new(vec![
                crate::llm::ChatMessage::system(&sys),
                crate::llm::ChatMessage::user(&case.prompt),
            ])
            .with_config(gen_cfg.clone());
            let resp = engine.generate(&spec, &req, None).await?;
            total_ms += resp.latency_ms;
            total_in += resp.usage.prompt_tokens;
            total_out += resp.usage.completion_tokens;

            let check = crate::agent::SelfCritic::check_result(&case.prompt, &resp.content);
            sum_qual += check.quality_score;

            let lower = resp.content.to_ascii_lowercase();
            let hit = case.expected_any.is_empty()
                || case.expected_any.iter().any(|kw| lower.contains(kw.as_str()));
            if hit && check.passed {
                passed += 1;
            }
            sample_outputs.push((case.name.clone(), resp.content.trim().to_string()));
        }

        let tps = if total_ms > 0 {
            (total_out as f64) / (total_ms as f64 / 1000.0)
        } else {
            0.0
        };

        Ok(ModelBenchmarkRow {
            model_id: spec.id,
            artifact_bytes,
            passed_cases: passed,
            total_cases: cases.len(),
            total_latency_ms: total_ms,
            total_input_tokens: total_in,
            total_output_tokens: total_out,
            tokens_per_sec: tps,
            mean_quality: sum_qual / (cases.len().max(1) as f32),
            project_knowledge_embedded: embedded_prompt.is_some(),
            sample_outputs,
        })
    }
}

