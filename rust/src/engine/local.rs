//! Pure-Rust `LocalEngine` running quantized GGUF models locally via Candle.

use std::collections::HashMap;
use std::fs::File;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use candle_core::quantized::gguf_file;
use candle_core::{Device, Tensor};
use candle_transformers::generation::{LogitsProcessor, Sampling};
use candle_transformers::models::{quantized_llama, quantized_qwen2};
use tokenizers::Tokenizer;

use crate::engine::{
    BaseEngine, EngineKind, EngineMetrics, EngineStatus, ExecutionTarget, LoadedModel,
    StreamCallback,
};
use crate::error::{Error, Result};
use crate::llm::{
    FinishReason, GenerationRequest, GenerationResponse, StreamChunk, TokenUsage, format_prompt,
};
use crate::model::{ModelArtifact, ModelFamily, ModelSpec};

enum QuantizedWeights {
    Llama(quantized_llama::ModelWeights),
    Qwen2(quantized_qwen2::ModelWeights),
}

impl QuantizedWeights {
    fn forward(&mut self, input: &Tensor, index_pos: usize) -> candle_core::Result<Tensor> {
        match self {
            Self::Llama(m) => m.forward(input, index_pos),
            Self::Qwen2(m) => m.forward(input, index_pos),
        }
    }
}

struct ResidentModel {
    handle: LoadedModel,
    weights: Arc<Mutex<QuantizedWeights>>,
    tokenizer: Arc<Tokenizer>,
    eos_token_ids: Vec<u32>,
}

/// Pure-Rust local GGUF inference engine powered by Candle.
pub struct LocalEngine {
    device: Device,
    threads: usize,
    models: tokio::sync::RwLock<HashMap<String, ResidentModel>>,
    total_requests: AtomicU64,
    total_tokens_generated: AtomicU64,
}

impl LocalEngine {
    /// Creates a new `LocalEngine` configured with `threads` CPU threads.
    pub fn new(threads: usize) -> Self {
        Self {
            device: Device::Cpu,
            threads: threads.max(1),
            models: tokio::sync::RwLock::new(HashMap::new()),
            total_requests: AtomicU64::new(0),
            total_tokens_generated: AtomicU64::new(0),
        }
    }

    fn target(&self) -> ExecutionTarget {
        match self.device {
            Device::Cpu => ExecutionTarget::LocalCpu,
            _ => ExecutionTarget::LocalGpu,
        }
    }

    fn collect_eos_ids(tokenizer: &Tokenizer, gguf_eos: Option<u32>) -> Vec<u32> {
        let mut ids = Vec::new();
        if let Some(id) = gguf_eos {
            ids.push(id);
        }
        for token in ["<|im_end|>", "<|endoftext|>", "<|eot_id|>", "</s>"] {
            if let Some(id) = tokenizer.token_to_id(token) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        ids
    }
}

#[async_trait]
impl BaseEngine for LocalEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::Local
    }

    fn name(&self) -> &str {
        "local"
    }

    fn status(&self) -> EngineStatus {
        EngineStatus::Ready
    }

    fn supports_model(&self, spec: &ModelSpec) -> bool {
        !spec.location.is_remote_endpoint()
            && matches!(
                spec.family,
                ModelFamily::Llama
                    | ModelFamily::SmolLm
                    | ModelFamily::Qwen2
                    | ModelFamily::Mistral
            )
    }

    async fn load_model(&self, artifact: &ModelArtifact) -> Result<LoadedModel> {
        let model_id = artifact.spec.id.clone();

        if let Some(existing) = self.models.read().await.get(&model_id) {
            return Ok(existing.handle.clone());
        }

        let weights_path = artifact
            .weights_path
            .clone()
            .ok_or_else(|| Error::Engine(format!("model '{model_id}' has no local weights path")))?;
        let tokenizer_path = artifact.tokenizer_path.clone().ok_or_else(|| {
            Error::Engine(format!("model '{model_id}' has no local tokenizer path"))
        })?;

        let family = artifact.spec.family.clone();
        let device = self.device.clone();
        let memory_bytes = artifact.spec.estimated_memory_bytes();
        let threads = self.threads;
        let target = self.target();

        let resident = tokio::task::spawn_blocking(move || -> Result<ResidentModel> {
            let mut file = File::open(&weights_path).map_err(|e| {
                Error::Engine(format!(
                    "failed to open GGUF weights '{}': {e}",
                    weights_path.display()
                ))
            })?;

            let content = gguf_file::Content::read(&mut file).map_err(|e| {
                Error::Engine(format!(
                    "failed to parse GGUF header '{}': {e}",
                    weights_path.display()
                ))
            })?;

            let arch = content
                .metadata
                .get("general.architecture")
                .and_then(|v| v.to_string().ok())
                .map(|s| s.to_ascii_lowercase());

            let gguf_eos = content
                .metadata
                .get("tokenizer.ggml.eos_token_id")
                .and_then(|v| v.to_u32().ok());

            let use_qwen2 = matches!(arch.as_deref(), Some("qwen2"))
                || (arch.is_none() && family == ModelFamily::Qwen2);

            let weights = if use_qwen2 {
                QuantizedWeights::Qwen2(quantized_qwen2::ModelWeights::from_gguf(
                    content, &mut file, &device,
                )?)
            } else {
                QuantizedWeights::Llama(quantized_llama::ModelWeights::from_gguf(
                    content, &mut file, &device,
                )?)
            };

            let tokenizer = Tokenizer::from_file(&tokenizer_path).map_err(|e| {
                Error::Engine(format!(
                    "failed to load tokenizer '{}': {e}",
                    tokenizer_path.display()
                ))
            })?;

            let eos_token_ids = Self::collect_eos_ids(&tokenizer, gguf_eos);
            let handle = LoadedModel {
                model_id: model_id.clone(),
                target,
                memory_bytes,
                threads,
            };

            Ok(ResidentModel {
                handle,
                weights: Arc::new(Mutex::new(weights)),
                tokenizer: Arc::new(tokenizer),
                eos_token_ids,
            })
        })
        .await
        .map_err(|e| Error::Engine(format!("model loader task panicked: {e}")))??;

        let handle = resident.handle.clone();
        self.models
            .write()
            .await
            .insert(artifact.spec.id.clone(), resident);
        Ok(handle)
    }

    async fn unload_model(&self, model_id: &str) -> Result<()> {
        self.models.write().await.remove(model_id);
        Ok(())
    }

    async fn loaded_models(&self) -> Vec<LoadedModel> {
        self.models
            .read()
            .await
            .values()
            .map(|m| m.handle.clone())
            .collect()
    }

    async fn generate(
        &self,
        spec: &ModelSpec,
        request: &GenerationRequest,
        on_chunk: Option<StreamCallback>,
    ) -> Result<GenerationResponse> {
        let (weights_arc, tokenizer_arc, eos_ids, target) = {
            let guard = self.models.read().await;
            let entry = guard.get(&spec.id).ok_or_else(|| {
                Error::Engine(format!("model '{}' is not loaded in local engine", spec.id))
            })?;
            (
                Arc::clone(&entry.weights),
                Arc::clone(&entry.tokenizer),
                entry.eos_token_ids.clone(),
                entry.handle.target,
            )
        };

        let prompt = format_prompt(&spec.family, &request.messages);
        let config = request.config.clone();
        let device = self.device.clone();
        let model_id = spec.id.clone();

        let started = Instant::now();
        let (content, prompt_tokens, completion_tokens, finish_reason) =
            tokio::task::spawn_blocking(move || -> Result<(String, usize, usize, FinishReason)> {
                let encoding = tokenizer_arc
                    .encode(prompt.as_str(), true)
                    .map_err(|e| Error::Engine(format!("tokenization failed: {e}")))?;
                let prompt_ids = encoding.get_ids().to_vec();
                if prompt_ids.is_empty() {
                    return Err(Error::Engine("encoded prompt is empty".to_string()));
                }
                let prompt_len = prompt_ids.len();

                let sampling = if config.temperature <= 1e-6 {
                    Sampling::ArgMax
                } else if config.top_p < 1.0 && config.top_p > 0.0 {
                    Sampling::TopP {
                        p: config.top_p,
                        temperature: config.temperature,
                    }
                } else {
                    Sampling::All {
                        temperature: config.temperature,
                    }
                };
                let mut logits_processor = LogitsProcessor::from_sampling(config.seed, sampling);

                let mut weights = weights_arc
                    .lock()
                    .map_err(|_| Error::Engine("model weights lock poisoned".to_string()))?;

                let input = Tensor::new(prompt_ids.as_slice(), &device)?.unsqueeze(0)?;
                let logits = weights.forward(&input, 0)?.squeeze(0)?;

                let mut all_tokens = prompt_ids;
                let mut generated_ids: Vec<u32> = Vec::with_capacity(config.max_tokens);
                let mut emitted_text = String::new();
                let mut finish_reason = FinishReason::Length;

                let mut next_token = logits_processor.sample(&logits)?;

                for step in 0..config.max_tokens {
                    if eos_ids.contains(&next_token) {
                        finish_reason = FinishReason::Stop;
                        break;
                    }

                    generated_ids.push(next_token);
                    all_tokens.push(next_token);

                    let decoded_so_far = tokenizer_arc
                        .decode(&generated_ids, true)
                        .unwrap_or_default();

                    if let Some(stop_hit) = config
                        .stop_sequences
                        .iter()
                        .find(|seq| !seq.is_empty() && decoded_so_far.contains(seq.as_str()))
                    {
                        if let Some(pos) = decoded_so_far.find(stop_hit.as_str()) {
                            let clean = &decoded_so_far[..pos];
                            if clean.len() > emitted_text.len() {
                                let delta = clean[emitted_text.len()..].to_string();
                                emitted_text.push_str(&delta);
                                if let Some(cb) = &on_chunk {
                                    cb(StreamChunk {
                                        delta,
                                        token_index: step,
                                        is_final: false,
                                    });
                                }
                            }
                        }
                        finish_reason = FinishReason::Stop;
                        break;
                    }

                    if decoded_so_far.len() > emitted_text.len() {
                        let delta = decoded_so_far[emitted_text.len()..].to_string();
                        emitted_text.push_str(&delta);
                        if let Some(cb) = &on_chunk {
                            cb(StreamChunk {
                                delta,
                                token_index: step,
                                is_final: false,
                            });
                        }
                    }

                    if step + 1 >= config.max_tokens {
                        break;
                    }

                    let next_input = Tensor::new(&[next_token], &device)?.unsqueeze(0)?;
                    let logits = weights.forward(&next_input, prompt_len + step)?.squeeze(0)?;

                    let logits = if (config.repeat_penalty - 1.0).abs() > f32::EPSILON {
                        let start_at = all_tokens.len().saturating_sub(config.repeat_last_n);
                        candle_transformers::utils::apply_repeat_penalty(
                            &logits,
                            config.repeat_penalty,
                            &all_tokens[start_at..],
                        )?
                    } else {
                        logits
                    };

                    next_token = logits_processor.sample(&logits)?;
                }

                if let Some(cb) = &on_chunk {
                    cb(StreamChunk {
                        delta: String::new(),
                        token_index: generated_ids.len(),
                        is_final: true,
                    });
                }

                Ok((
                    emitted_text.trim().to_string(),
                    prompt_len,
                    generated_ids.len(),
                    finish_reason,
                ))
            })
            .await
            .map_err(|e| Error::Engine(format!("inference task failed: {e}")))??;

        let latency_ms = started.elapsed().as_millis() as u64;
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        self.total_tokens_generated
            .fetch_add(completion_tokens as u64, Ordering::Relaxed);

        Ok(GenerationResponse {
            content,
            model_id,
            target,
            finish_reason,
            usage: TokenUsage::new(prompt_tokens, completion_tokens),
            latency_ms,
            cached: false,
        })
    }

    fn metrics(&self) -> EngineMetrics {
        let total = self.total_requests.load(Ordering::Relaxed);
        EngineMetrics {
            total_requests: total,
            local_requests: total,
            remote_requests: 0,
            cache_hits: 0,
            total_tokens_generated: self.total_tokens_generated.load(Ordering::Relaxed),
        }
    }
}
