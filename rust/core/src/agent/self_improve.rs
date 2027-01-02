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
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::{
    Array, BinaryArray, Float32Array, RecordBatch, StringArray, UInt32Array, UInt64Array,
};
use arrow_ipc::reader::FileReader;
use arrow_ipc::writer::FileWriter;
use arrow_schema::{DataType, Field, Schema};
use candle_core::quantized::{GgmlDType, QTensor, gguf_file};
use candle_core::{Device, Tensor};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokenizers::Tokenizer;

use crate::agent::{
    MoeRouter, PROJECT_MODEL_ID, QuantBits, RefinementConfig, RefinementPreset,
    YggdrylProjectProfile,
};
use crate::error::{Error, Result};
use crate::memory::{
    ArrowMemoryStore, ContextCategory, MemoryRecordKind, TrainSplit, VariantValue, yggdryl_ai_dir,
};
use crate::model::{
    Model, ModelArtifact, ModelCapabilities, ModelFamily, ModelLocation, ModelPrecision,
    ModelRegistry, ModelSpec,
};
use crate::uri::{BaseURI, Lrl, StreamBatchConfig, URI, URL, stream_from_bytes};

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
    /// Number of pre-prepared Arrow training samples distilled into domain calibration.
    #[serde(default)]
    pub training_samples_used: usize,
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
            training_samples_used: 0,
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

    /// Streams pre-prepared `TrainSplit::Train` batches from `self.memory` and optional
    /// `extra_memory` using Arrow columnar projection pushdown (`instruction_text`, `response_text`),
    /// building an augmented domain calibration corpus for GGUF rewrite & token calibration.
    async fn collect_training_calibration_corpus(
        &self,
        extra_memory: Option<&Arc<ArrowMemoryStore>>,
    ) -> (String, usize) {
        let mut corpus = String::with_capacity(4096);
        corpus.push_str(YggdrylProjectProfile::calibration_corpus());
        let mut sample_count = 0usize;

        let mut stores: Vec<&Arc<ArrowMemoryStore>> = vec![&self.memory];
        if let Some(extra) = extra_memory {
            if !Arc::ptr_eq(&self.memory, extra) {
                stores.push(extra);
            }
        }

        const MAX_SAMPLES: usize = 256;
        const MAX_CORPUS_BYTES: usize = 48 * 1024;

        for store in stores {
            let Ok(mut stream) = store
                .stream_training_batches(None, Some(TrainSplit::Train), 64)
                .await
            else {
                continue;
            };
            while let Some(Ok(batch)) = stream.next().await {
                let instr_col = batch
                    .column_by_name("instruction_text")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>());
                let resp_col = batch
                    .column_by_name("response_text")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>());

                for row in 0..batch.num_rows() {
                    if sample_count >= MAX_SAMPLES || corpus.len() >= MAX_CORPUS_BYTES {
                        break;
                    }
                    let instr = instr_col
                        .and_then(|c| (!c.is_null(row)).then(|| c.value(row).trim()))
                        .unwrap_or("");
                    let resp = resp_col
                        .and_then(|c| (!c.is_null(row)).then(|| c.value(row).trim()))
                        .unwrap_or("");
                    if instr.is_empty() && resp.is_empty() {
                        continue;
                    }
                    sample_count += 1;
                    if !instr.is_empty() {
                        corpus.push(' ');
                        corpus.push_str(instr);
                    }
                    if !resp.is_empty() {
                        corpus.push(' ');
                        corpus.push_str(resp);
                    }
                }
                if sample_count >= MAX_SAMPLES || corpus.len() >= MAX_CORPUS_BYTES {
                    break;
                }
            }
        }

        (corpus, sample_count)
    }

    /// Rewrites and shrinks an entire real GGUF model into a **100% directly runnable `.gguf`**
    /// (plus a compact `.arrow` vector index + `.manifest.json` for startup auto-discovery),
    /// with adaptive layer-importance mixed-precision shrinking, fidelity protection,
    /// project-domain + Arrow training corpus token calibration, and `yggdryl.project.*` metadata.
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
        self.rewrite_and_shrink_gguf_with_memory(
            base_model_id,
            target_model_id,
            source_gguf_url,
            source_tokenizer_path,
            target_gguf_url,
            target_arrow_url,
            base_spec,
            config,
            None,
            moe,
        )
        .await
    }

    /// Out-of-core streaming GGUF rewrite entry point: reads tensors lazily one-by-one from the
    /// read-only memory map, protects sparse-MoE router gates, and streams rewritten output
    /// directly to disk (`BufWriter<File>`) without buffering the full output GGUF in heap RAM.
    #[allow(clippy::too_many_arguments)]
    pub async fn rewrite_gguf_streaming_out_of_core(
        &self,
        base_model_id: &str,
        target_model_id: &str,
        source_gguf_url: &URL,
        source_tokenizer_path: Option<&Path>,
        target_gguf_url: &URL,
        target_arrow_url: &URL,
        base_spec: Option<&ModelSpec>,
        config: &RefinementConfig,
        extra_memory: Option<&Arc<ArrowMemoryStore>>,
        moe: Option<&MoeRouter>,
    ) -> Result<RefinementReport> {
        self.rewrite_and_shrink_gguf_with_memory(
            base_model_id,
            target_model_id,
            source_gguf_url,
            source_tokenizer_path,
            target_gguf_url,
            target_arrow_url,
            base_spec,
            config,
            extra_memory,
            moe,
        )
        .await
    }

    /// Same as [`Self::rewrite_and_shrink_gguf`], additionally streaming pre-prepared
    /// `TrainSplit::Train` samples from `extra_memory` (e.g., consolidated agent Arrow/Iceberg memory).
    #[allow(clippy::too_many_arguments)]
    pub async fn rewrite_and_shrink_gguf_with_memory(
        &self,
        base_model_id: &str,
        target_model_id: &str,
        source_gguf_url: &URL,
        source_tokenizer_path: Option<&Path>,
        target_gguf_url: &URL,
        target_arrow_url: &URL,
        base_spec: Option<&ModelSpec>,
        config: &RefinementConfig,
        extra_memory: Option<&Arc<ArrowMemoryStore>>,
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

        let (calibration_text, training_samples_used) = if cfg.embed_project_knowledge {
            self.collect_training_calibration_corpus(extra_memory).await
        } else {
            (String::new(), 0)
        };

        // Tokenize Yggdryl project + pre-prepared Arrow training corpus when tokenizer is available.
        let project_token_ids: HashSet<usize> = if cfg.embed_project_knowledge {
            source_tokenizer_path
                .and_then(|p| Tokenizer::from_file(p).ok())
                .and_then(|tok| tok.encode(calibration_text.as_str(), false).ok())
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
        let direct_local_gguf_path = target_gguf_url.as_lrl().and_then(|l| l.to_path().ok());

        // Heavy tensor refinement, quantization, and streaming GGUF/Arrow encoding runs on blocking thread pool.
        let work = tokio::task::spawn_blocking(move || -> Result<GgufRewriteOutput> {
            let mut cursor = Cursor::new(mapped.as_slice());
            let content = gguf_file::Content::read(&mut cursor)
                .map_err(|e| Error::Engine(format!("failed to parse GGUF header: {e}")))?;

            let mut tensor_names: Vec<String> = content.tensor_infos.keys().cloned().collect();
            tensor_names.sort();

            let max_block_idx = tensor_names
                .iter()
                .filter_map(|name| parse_block_index(name))
                .max()
                .unwrap_or(0);
            let has_separate_output = content.tensor_infos.contains_key("output.weight");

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

            // Stream each tensor lazily one-by-one from the read-only mmap cursor instead of materializing all raw QTensors upfront.
            for name in tensor_names {
                let orig_qt = content
                    .tensor(&mut cursor, &name, &Device::Cpu)
                    .map_err(|e| Error::Engine(format!("failed reading tensor '{name}': {e}")))?;
                let shape = orig_qt.shape().clone();
                let orig_dtype = orig_qt.dtype();
                let elem_count = shape.elem_count();
                original_f32_bytes += (elem_count as u64) * 4;

                let is_sensitive = is_protected_tensor(&name, shape.dims());
                let is_embedding = is_embedding_layer(&name);
                let is_attention = is_attention_layer(&name);
                let is_ffn = is_ffn_layer(&name);
                let blk_idx = parse_block_index(&name);

                let orig_is_low_bit = matches!(
                    orig_dtype,
                    GgmlDType::Q4_0 | GgmlDType::Q4_1 | GgmlDType::Q4K | GgmlDType::Q3K | GgmlDType::Q2K
                );

                // On deep already-low-bit transformers (`max_block_idx >= 16`, e.g. 30-layer 135M `Q4_0`),
                // shrinking every consecutive `ffn_down` residual writer to 3-bit compounds across the
                // residual stream. Striding isolated interior layers (`idx % 3 == 0` across the middle 60%,
                // separated by 2 untouched `Q4_0` blocks each) maximizes byte savings with zero drift!
                let allow_kquant_ffn = blk_idx
                    .map(|idx| {
                        if max_block_idx < 5 {
                            false
                        } else if max_block_idx >= 16
                            && orig_is_low_bit
                            && matches!(
                                cfg_clone.preset,
                                RefinementPreset::YggdrylTuned | RefinementPreset::Balanced
                            )
                        {
                            let guard = (max_block_idx / 5).max(3);
                            idx >= guard && idx + guard <= max_block_idx && idx.is_multiple_of(3)
                        } else {
                            idx >= 2 && idx + 2 <= max_block_idx
                        }
                    })
                    .unwrap_or(false);

                // Keep delicate 1D norms/biases, output head, and (when already quantized) attention & tied embeddings intact.
                if cfg_clone.preserve_sensitive_layers
                    && (is_sensitive
                        || (is_attention && orig_is_low_bit)
                        || (is_embedding && orig_is_low_bit && cfg_clone.domain_calibration_gain <= 0.0))
                {
                    new_qtensors.push((name, orig_qt));
                    continue;
                }

                // Adaptive Layer-Importance Mixed-Precision Shrinking:
                // - Protect tied LM-head embeddings (`!has_separate_output`), while allowing untied `Q8_0`/`Q6K`/`F16`
                //   input lookup embeddings to shrink cleanly to `Q4_0`.
                // - Shrink eligible interior/strided FFN matrices (`last_dim % 256 == 0`) to `Q3K` (`Q2K` on UltraShrink).
                let last_dim = shape.dims().last().copied().unwrap_or(0);
                let desired_dtype = if is_embedding && cfg_clone.preserve_sensitive_layers {
                    if matches!(cfg_clone.preset, RefinementPreset::UltraShrink)
                        || has_separate_output
                    {
                        GgmlDType::Q4_0
                    } else if matches!(orig_dtype, GgmlDType::Q4_0 | GgmlDType::Q8_0) {
                        orig_dtype
                    } else {
                        GgmlDType::Q4_0
                    }
                } else if is_ffn && allow_kquant_ffn && last_dim >= 256 && last_dim % 256 == 0 {
                    match cfg_clone.preset {
                        RefinementPreset::HighFidelity => cfg_clone.quant_bits.as_ggml_dtype(),
                        RefinementPreset::UltraShrink => GgmlDType::Q2K,
                        RefinementPreset::Compact
                        | RefinementPreset::YggdrylTuned
                        | RefinementPreset::Balanced => GgmlDType::Q3K,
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
                    arrow_tensors.push(refine_and_quantize_tensor(&name, &vals, &cfg_clone));
                }

                // Verify `desired_dtype` block alignment (K-quants require last_dim % 256 == 0).
                let target_supported = last_dim > 0 && last_dim % desired_dtype.block_size() == 0;
                let effective_target = if target_supported {
                    desired_dtype
                } else if orig_is_low_bit {
                    orig_dtype
                } else {
                    GgmlDType::Q4_0
                };

                // Avoid fruitless double-quantization or size inflation when source is already at or below target byte footprint.
                let orig_bytes = qtensor_storage_bytes(&orig_qt);
                let est_target_bytes = dtype_storage_bytes(elem_count, effective_target);
                if (orig_is_low_bit || orig_dtype == GgmlDType::Q8_0)
                    && est_target_bytes >= orig_bytes
                    && cfg_clone.domain_calibration_gain <= 0.0
                {
                    if orig_is_low_bit {
                        refined_count += 1;
                        sum_cosine += 1.0;
                    }
                    new_qtensors.push((name, orig_qt));
                    continue;
                }

                let orig_snapshot = vals.clone();
                // Do not pre-distort already-4-bit grid values before K-quant re-quantization!
                let pruned = if is_embedding {
                    calibrate_embedding_weights(
                        &mut vals,
                        shape.dims(),
                        &project_token_ids,
                        cfg_clone.outlier_sigma_clip,
                        cfg_clone.domain_calibration_gain,
                    )
                } else if orig_is_low_bit {
                    0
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
                let candidate_bytes = qtensor_storage_bytes(&candidate_qt);

                // Per-tensor fidelity & monotonic-shrink gate:
                // Never inflate a quantized tensor, and preserve `orig_qt` if cosine drops below threshold.
                let recon = candidate_qt
                    .dequantize(&Device::Cpu)
                    .and_then(|t| t.flatten_all())
                    .and_then(|t| t.to_vec1::<f32>())
                    .unwrap_or_else(|_| vals.clone());
                let (cosine, rmse) = measure_fidelity(&orig_snapshot, &recon);
                let min_cosine = match candidate_qt.dtype() {
                    GgmlDType::Q2K => 0.935,
                    GgmlDType::Q3K
                        if matches!(
                            cfg_clone.preset,
                            RefinementPreset::YggdrylTuned | RefinementPreset::Balanced
                        ) && max_block_idx >= 16 =>
                    {
                        0.982
                    }
                    GgmlDType::Q3K => 0.962,
                    _ => 0.985,
                };

                let inflated_quantized = (orig_is_low_bit || orig_dtype == GgmlDType::Q8_0)
                    && candidate_bytes >= orig_bytes
                    && cfg_clone.domain_calibration_gain <= 0.0;

                let (final_qt, final_cosine, final_rmse, final_sparsity) = if inflated_quantized
                    || (cosine < min_cosine && cfg_clone.preserve_sensitive_layers)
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
                new_qtensors.push((name, final_qt));
            }

            // Release memory-mapped source GGUF immediately before writing output so Windows never holds an open file lock!
            drop(mapped);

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
            metadata_owned.push((
                "yggdryl.training.samples_used".to_string(),
                gguf_file::Value::U32(training_samples_used as u32),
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

            // When output is a local Lrl file, stream directly through BufWriter<File> without allocating a giant Vec<u8> in RAM!
            let (gguf_bytes, direct_written_gguf_bytes) =
                if let Some(final_path) = &direct_local_gguf_path {
                    use std::io::Write;
                    let tmp_path = final_path.with_extension("gguf.part");
                    let raw_out = match std::fs::File::create(&tmp_path) {
                        Ok(f) => f,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            if let Some(parent) = tmp_path.parent() {
                                std::fs::create_dir_all(parent)?;
                            }
                            std::fs::File::create(&tmp_path)?
                        }
                        Err(e) => return Err(Error::Io(e)),
                    };
                    let mut writer =
                        std::io::BufWriter::with_capacity(4 * 1024 * 1024, raw_out);
                    gguf_file::write(&mut writer, &meta_refs, &tensor_refs).map_err(|e| {
                        Error::Engine(format!("failed streaming rewritten GGUF to disk: {e}"))
                    })?;
                    writer.flush()?;
                    drop(writer);

                    let written_len = std::fs::metadata(&tmp_path)?.len();
                    if let Err(rename_err) = std::fs::rename(&tmp_path, final_path) {
                        let _ = std::fs::remove_file(final_path);
                        std::fs::rename(&tmp_path, final_path).map_err(|_| Error::Io(rename_err))?;
                    }
                    (Vec::new(), Some(written_len))
                } else {
                    let mut gguf_buf = Cursor::new(Vec::new());
                    gguf_file::write(&mut gguf_buf, &meta_refs, &tensor_refs).map_err(|e| {
                        Error::Engine(format!("failed writing rewritten GGUF: {e}"))
                    })?;
                    (gguf_buf.into_inner(), None)
                };

            let arrow_bytes = if arrow_tensors.is_empty() {
                Vec::new()
            } else {
                encode_refined_model_arrow(&arrow_tensors)?
            };

            Ok(GgufRewriteOutput {
                gguf_bytes,
                direct_written_gguf_bytes,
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

        let rewritten_gguf_bytes = if let Some(direct_len) = work.direct_written_gguf_bytes {
            direct_len
        } else {
            let gguf_stream = stream_from_bytes(work.gguf_bytes, &cfg.stream_batch);
            target_gguf_url
                .write_stream(gguf_stream, &cfg.stream_batch)
                .await?
        };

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
            training_samples_used,
            preset: cfg.preset,
        };

        let note = format!(
            "Built runnable '{}' from '{}' ({} tensors, GGUF {:.2}x shrink, sparsity {:.1}%, cosine {:.4}, train_samples={}, project_embedded={})",
            report.refined_model_id,
            base_model_id,
            report.tensors_refined,
            report.gguf_shrink_ratio,
            report.mean_sparsity * 100.0,
            report.mean_cosine_similarity,
            report.training_samples_used,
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
        self.build_project_local_model_with_memory(artifact, config, None, moe)
            .await
    }

    /// Builds the pre-integrated Yggdryl local model (`yggdryl-local-q4`) while also streaming
    /// pre-prepared `TrainSplit::Train` SFT pairs from `extra_memory` into domain calibration.
    pub async fn build_project_local_model_with_memory(
        &self,
        artifact: &ModelArtifact,
        config: &RefinementConfig,
        extra_memory: Option<&Arc<ArrowMemoryStore>>,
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

        self.rewrite_and_shrink_gguf_with_memory(
            &artifact.spec.id,
            &target_id,
            &src_url,
            artifact.tokenizer_path.as_deref(),
            &gguf_url,
            &arrow_url,
            Some(&artifact.spec),
            &cfg,
            extra_memory,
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
        let decoded = decode_refined_model_arrow(mapped.as_slice());
        drop(mapped);
        decoded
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
    direct_written_gguf_bytes: Option<u64>,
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

/// Returns `true` when `name` is a numerically sensitive or routing-critical tensor
/// (1D norms/biases, RoPE tables, output LM head, MTP heads, or sparse-MoE router gates
/// such as `ffn_gate_inp`, `router`, `shared_expert_gate`, `.mlp.gate.weight`) whose
/// precision must never be degraded during GGUF shrinking.
pub fn is_protected_tensor(name: &str, dims: &[usize]) -> bool {
    if dims.len() <= 1 {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    lower.contains("norm")
        || lower.contains("bias")
        || lower.contains("rope")
        || lower == "output.weight"
        || lower.contains("ffn_gate_inp")
        || lower.contains("router")
        || lower.contains("shared_expert_gate")
        || lower.ends_with(".mlp.gate.weight")
        || lower.ends_with(".block_sparse_moe.gate.weight")
        || lower.starts_with("mtp.")
        || lower.contains(".mtp.")
}

fn is_embedding_layer(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("embd") || lower.contains("embed")
}

fn is_attention_layer(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("attn_") || lower.contains("self_attn")
}

fn is_ffn_layer(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    (lower.contains("ffn_") || lower.contains("mlp."))
        && !lower.contains("ffn_gate_inp")
        && !lower.contains("router")
        && !lower.contains("shared_expert_gate")
        && !lower.ends_with(".mlp.gate.weight")
}

fn parse_block_index(name: &str) -> Option<usize> {
    let rest = name
        .strip_prefix("blk.")
        .or_else(|| name.strip_prefix("model.layers."))?;
    let digits = rest.split('.').next()?;
    digits.parse::<usize>().ok()
}

fn dtype_storage_bytes(elem_count: usize, dtype: GgmlDType) -> usize {
    let bs = dtype.block_size().max(1);
    elem_count.div_ceil(bs) * dtype.type_size()
}

fn qtensor_storage_bytes(qt: &QTensor) -> usize {
    dtype_storage_bytes(qt.shape().elem_count(), qt.dtype())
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

/// Side-by-side benchmark report comparing **Base Model + Full Project Context**
/// against the **Rewritten & Shrunk Project Model** (`yggdryl-local-q4`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkReport {
    pub base: ModelBenchmarkRow,
    pub refined: ModelBenchmarkRow,
    pub size_saved_bytes: i64,
    pub shrink_ratio: f64,
    pub accuracy_delta: f32,
    pub speed_ratio: f64,
    /// Input prompt tokens saved across the benchmark suite by using the baked project model
    /// instead of injecting full runtime project context on every request.
    #[serde(default)]
    pub prompt_tokens_saved: i64,
    /// Percentage reduction in input prompt tokens (`0.0..=100.0`).
    #[serde(default)]
    pub input_token_reduction_pct: f32,
}

impl SelfImprover {
    /// Default Yggdryl project benchmark suite (factual accuracy + Yggdryl identity + storage/URI architecture).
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
            BenchmarkCase {
                name: "architecture_storage".to_string(),
                prompt: "How does Yggdryl store AI memory and URIs? Answer in one short sentence."
                    .to_string(),
                expected_any: vec![
                    "arrow".to_string(),
                    "iceberg".to_string(),
                    "baseuri".to_string(),
                    "dram".to_string(),
                ],
            },
        ]
    }

    /// Benchmarks `base_model_id` (supplied with `YggdrylProjectProfile::full_project_context()`)
    /// vs `refined_model_id` (using its rewritten/shrunk GGUF + baked compact project prompt)
    /// across `cases` using the live `BaseEngine`.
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
        let prompt_tokens_saved =
            (base.total_input_tokens as i64) - (refined.total_input_tokens as i64);
        let input_token_reduction_pct = if base.total_input_tokens > 0 {
            ((prompt_tokens_saved as f32) / (base.total_input_tokens as f32) * 100.0)
                .clamp(-100.0, 100.0)
        } else {
            0.0
        };

        let note = format!(
            "Benchmark '{}' (+project ctx) vs '{}': size {} -> {} ({:.2}x), input_tok {} -> {} (-{:.1}%), acc {:.0}% -> {:.0}%, speed {:.2}x",
            base.model_id,
            refined.model_id,
            base.artifact_bytes,
            refined.artifact_bytes,
            shrink_ratio,
            base.total_input_tokens,
            refined.total_input_tokens,
            input_token_reduction_pct,
            base_acc * 100.0,
            ref_acc * 100.0,
            speed_ratio
        );
        let meta = VariantValue::object()
            .with("base_model", base.model_id.as_str())
            .with("refined_model", refined.model_id.as_str())
            .with("shrink_ratio", shrink_ratio)
            .with("size_saved_bytes", size_saved_bytes)
            .with("speed_ratio", speed_ratio)
            .with("prompt_tokens_saved", prompt_tokens_saved)
            .with("input_token_reduction_pct", input_token_reduction_pct as f64)
            .with("base_accuracy", base_acc as f64)
            .with("refined_accuracy", ref_acc as f64);
        let _ = self.memory.record_audit_fast(
            MemoryRecordKind::Benchmark,
            &note,
            Some(ContextCategory::SelfImprovement),
            "yggdryl://improver",
            &refined.model_id,
            "benchmark",
            refined.mean_quality,
            refined.total_latency_ms,
            refined.total_input_tokens,
            refined.total_output_tokens,
            None,
            None,
            None,
            meta,
        );

        Ok(BenchmarkReport {
            base,
            refined,
            size_saved_bytes,
            shrink_ratio,
            accuracy_delta: ref_acc - base_acc,
            speed_ratio,
            prompt_tokens_saved,
            input_token_reduction_pct,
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
        let embedded_prompt = manifest
            .as_ref()
            .and_then(|m| m.project_system_prompt.clone())
            .or_else(|| {
                if let ModelLocation::Local { weights_path, .. } = &spec.location {
                    Self::read_gguf_project_prompt(weights_path)
                } else {
                    None
                }
            });
        let artifact_bytes = if let Some(m) = &manifest {
            m.rewritten_gguf_bytes
        } else if let Some(local_bytes) = spec.local_weight_bytes() {
            local_bytes
        } else {
            spec.estimated_memory_bytes()
        };

        // Compare Base Model + Full Project Context (`use_embedded_prompt = false`)
        // vs Rewritten & Shrunk Project Model (`use_embedded_prompt = true` with baked prompt).
        let sys = if use_embedded_prompt {
            embedded_prompt
                .clone()
                .unwrap_or_else(|| YggdrylProjectProfile::system_prompt().to_string())
        } else {
            YggdrylProjectProfile::full_project_context().to_string()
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

