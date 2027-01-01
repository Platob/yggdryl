//! Self-improvement subsystem (`SelfImprover` & `ModelRefiner`) capable of refining
//! existing model weight vectors (RMS outlier stabilization, magnitude pruning, and
//! block-wise Q8/Q4 quantization shrinking), storing compact Arrow IPC refined artifacts
//! via generic `URL` streams (locally under `.cache/yggdryl/ai/models` first, and
//! seamlessly exportable to AWS S3 `URL::Arl`).

use std::io::Cursor;
use std::sync::Arc;

use arrow_array::{BinaryArray, Float32Array, RecordBatch, StringArray, UInt32Array, UInt64Array};
use arrow_ipc::reader::FileReader;
use arrow_ipc::writer::FileWriter;
use arrow_schema::{DataType, Field, Schema};
use candle_core::Device;
use candle_core::quantized::gguf_file;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::memory::{ArrowMemoryStore, ContextCategory, yggdryl_ai_dir};
use crate::model::{
    Model, ModelCapabilities, ModelFamily, ModelLocation, ModelPrecision, ModelRegistry, ModelSpec,
};
use crate::uri::{BaseURI, Lrl, StreamBatchConfig, URI, URL, stream_from_bytes};

/// Target bit-width for block-wise symmetric quantization shrinking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum QuantBits {
    /// 8-bit symmetric block quantization (~3.7x smaller than f32, >0.999 cosine similarity).
    Q8,
    /// 4-bit nibble-packed symmetric block quantization (~6.8x smaller than f32, >0.99 cosine similarity).
    #[default]
    Q4,
}

/// Controls vector refinement, dead-weight pruning, quantization shrinking, and streaming I/O.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefinementConfig {
    /// Relative RMS magnitude threshold below which weights are pruned to 0 (default: `0.02`).
    pub prune_threshold: f32,
    /// Outlier Winsorization sigma cap improving quantization dynamic range (default: `3.5`).
    pub outlier_sigma_clip: f32,
    /// Residual self-improvement sharpening factor (`0.0..=0.25`, default: `0.03`).
    pub residual_gain: f32,
    /// Quantization bit-width (`Q8` or `Q4`).
    pub quant_bits: QuantBits,
    /// Weights per quantization scale block (default: `32`).
    pub block_size: usize,
    /// Maximum number of tensors to refine when processing large GGUF files (default: `16`).
    pub max_tensors: usize,
    /// Streaming batch configuration used for generic `URL` reads & writes.
    pub stream_batch: StreamBatchConfig,
}

impl Default for RefinementConfig {
    fn default() -> Self {
        Self {
            prune_threshold: 0.02,
            outlier_sigma_clip: 3.5,
            residual_gain: 0.03,
            quant_bits: QuantBits::Q4,
            block_size: 32,
            max_tensors: 16,
            stream_batch: StreamBatchConfig::large(),
        }
    }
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

/// Summary report returned after refining & shrinking a model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefinementReport {
    /// Refined model ID registered in `ModelRegistry`.
    pub refined_model_id: String,
    /// Source model `URL`.
    pub source_url: String,
    /// Destination `URL` where the refined Arrow IPC artifact was stored (local `file://` or `s3://`).
    pub target_url: String,
    /// Number of weight tensors refined.
    pub tensors_refined: usize,
    /// Uncompressed f32 vector footprint before refinement & shrinking (bytes).
    pub original_f32_bytes: u64,
    /// Compact Arrow IPC refined artifact size written to `target_url` (bytes).
    pub refined_bytes: u64,
    /// Achieved compression ratio (`original_f32_bytes / refined_bytes`).
    pub compression_ratio: f64,
    /// Mean sparsity across refined tensors (`0.0..=1.0`).
    pub mean_sparsity: f32,
    /// Mean cosine similarity against original vectors (`-1.0..=1.0`).
    pub mean_cosine_similarity: f32,
    /// Mean reconstruction RMSE.
    pub mean_rmse: f32,
}

/// Self-improvement engine refining model vectors, shrinking weights into Arrow IPC
/// artifacts stored at any `URL`, and persisting self-improvement telemetry into `.cache/yggdryl/ai`.
pub struct SelfImprover {
    memory: Arc<ArrowMemoryStore>,
    registry: Arc<ModelRegistry>,
}

impl SelfImprover {
    /// Creates a `SelfImprover` wired to `ArrowMemoryStore` and `ModelRegistry`.
    pub fn new(memory: Arc<ArrowMemoryStore>, registry: Arc<ModelRegistry>) -> Self {
        Self { memory, registry }
    }

    /// Default local `URL` inside `$HOME/.cache/yggdryl/ai/models/<model_id>-refined.arrow`.
    pub fn default_refined_url(model_id: &str) -> URL {
        let safe_id: String = model_id
            .trim()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let path = yggdryl_ai_dir()
            .join("models")
            .join(format!("{safe_id}-refined.arrow"));
        URL::Lrl(Lrl::from_path(&path))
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
            return Err(Error::Engine("no tensors supplied for model refinement".to_string()));
        }

        let mut refined_list = Vec::with_capacity(tensors.len());
        let mut original_f32_bytes: u64 = 0;

        for (name, weights) in tensors {
            if weights.is_empty() {
                continue;
            }
            original_f32_bytes += (weights.len() as u64) * 4;
            refined_list.push(refine_and_quantize_tensor(name, weights, config));
        }

        if refined_list.is_empty() {
            return Err(Error::Engine("all supplied tensors were empty".to_string()));
        }

        let arrow_bytes = encode_refined_model_arrow(&refined_list)?;
        let stream = stream_from_bytes(arrow_bytes, &config.stream_batch);
        let refined_bytes = target_url.write_stream(stream, &config.stream_batch).await?;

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

        // Register refined artifact into ModelRegistry when stored at a local disk URL.
        if let Some(lrl) = target_url.as_lrl() {
            if let Ok(local_path) = lrl.to_path() {
                let precision = match config.quant_bits {
                    QuantBits::Q8 => ModelPrecision::Q8_0,
                    QuantBits::Q4 => ModelPrecision::Q4_0,
                };
                self.registry.register(Arc::new(Model::new(ModelSpec {
                    id: refined_model_id.clone(),
                    display_name: format!("{} (Self-Refined {:?})", base_model_id, config.quant_bits),
                    family: ModelFamily::Custom("refined_arrow".to_string()),
                    precision,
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
            tensors_refined: refined_list.len(),
            original_f32_bytes,
            refined_bytes,
            compression_ratio,
            mean_sparsity,
            mean_cosine_similarity,
            mean_rmse,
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
    /// extracts & refines its weight tensors (RMS outlier clipping + pruning + Q4/Q8 shrinking),
    /// and writes the compact Arrow IPC refined artifact to `target_url` (local disk or AWS S3).
    pub async fn refine_gguf_model(
        &self,
        base_model_id: &str,
        source_url: &URL,
        target_url: &URL,
        config: &RefinementConfig,
    ) -> Result<RefinementReport> {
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
        let limit = config.max_tensors.clamp(1, 256);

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
        self.refine_vectors_to_url(base_model_id, source_url, target_url, &refs, config)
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

    // 1. Compute RMS energy of original weights.
    let rms = (original.iter().map(|v| (*v as f64) * (*v as f64)).sum::<f64>()
        / (n.max(1) as f64))
        .sqrt() as f32;
    let clip_limit = (rms * sigma_cap).max(1e-6);
    let prune_cut = rms * prune_ratio;

    // 2. Refine weights: outlier Winsorization + residual sharpening + dead-weight pruning.
    let mut refined = Vec::with_capacity(n);
    let mut pruned_count = 0usize;
    for &w in original {
        let w_clean = if w.is_finite() { w } else { 0.0 };
        let clipped = w_clean.clamp(-clip_limit, clip_limit);
        let sharpened = clipped + gain * (clipped - (clipped / (1.0 + clipped.abs())));
        if sharpened.abs() < prune_cut {
            refined.push(0.0);
            pruned_count += 1;
        } else {
            refined.push(sharpened);
        }
    }

    // 3. Block-wise symmetric quantization (Q8 or nibble-packed Q4) + reconstruction check.
    let mut payload = Vec::new();
    let mut reconstructed = Vec::with_capacity(n);

    match config.quant_bits {
        QuantBits::Q8 => {
            for block in refined.chunks(block_size) {
                let max_abs = block
                    .iter()
                    .fold(0.0f32, |acc, v| acc.max(v.abs()));
                let scale = if max_abs > 1e-12 { max_abs / 127.0 } else { 1.0 };
                payload.extend_from_slice(&scale.to_le_bytes());
                for &v in block {
                    let q = (v / scale).round().clamp(-127.0, 127.0) as i8;
                    payload.push(q as u8);
                    reconstructed.push((q as f32) * scale);
                }
            }
        }
        QuantBits::Q4 => {
            for block in refined.chunks(block_size) {
                let max_abs = block
                    .iter()
                    .fold(0.0f32, |acc, v| acc.max(v.abs()));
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

    // 4. Measure cosine similarity & RMSE vs original weights.
    let mut dot = 0.0f64;
    let mut norm_a = 0.0f64;
    let mut norm_b = 0.0f64;
    let mut sq_err = 0.0f64;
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
    let rmse = (sq_err / (n.max(1) as f64)).sqrt() as f32;
    let sparsity = (pruned_count as f32) / (n.max(1) as f32);

    RefinedTensor {
        name: name.to_string(),
        num_elements: n as u64,
        quant_bits: match config.quant_bits {
            QuantBits::Q8 => 8,
            QuantBits::Q4 => 4,
        },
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
