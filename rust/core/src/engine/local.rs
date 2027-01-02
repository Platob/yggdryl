//! Pure-Rust `LocalEngine` running quantized GGUF models locally via Candle,
//! supervised by `EngineSupervisor` (`MemoryLedger` admission & LRU idle eviction,
//! `TieredExpertBank` GGUF slice indexing, `PromptLookupDrafter` speculative lookup telemetry,
//! embedded GGUF tokenizer reconstruction, `ContextLengthExceeded` guard, chunked
//! micro-batch prefill, and shared prefix KV-cache continuation).

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use candle_core::quantized::gguf_file;
use candle_core::{Device, Tensor};
use candle_transformers::generation::{LogitsProcessor, Sampling};
use candle_transformers::models::{quantized_llama, quantized_qwen2};
use serde_json::json;
use tokenizers::Tokenizer;

use crate::aws::{AwsSource, global_aws_context};
use crate::cache::{BaseCache, DiskCache};
use crate::config::CacheConfig;
use crate::engine::{
    AppliedWorkerBounds, BaseEngine, BaseSpeculativeDrafter, EngineKind, EngineMetrics,
    EngineStatus, EngineSupervisor, ExecutionTarget, LoadedModel, PromptLookupDrafter,
    SpeculativeVerifyStats, StreamCallback, TieredExpertBank, WorkerResourceBounds,
};
pub use crate::engine::LocalModelProfileReport;
use crate::error::{Error, Result};
use crate::hf::{HfConfig, HfSource};
use crate::iceberg::monotonic_now_ns;
use crate::llm::{
    ChatMessage, FinishReason, GenerationRequest, GenerationResponse, Role, StreamChunk,
    TokenUsage, format_prompt,
};
use crate::model::{ModelArtifact, ModelFamily, ModelLocation, ModelSpec};
use crate::source::{BaseSource, SourceRouter};
use crate::uri::{BaseURI, URL};

/// Default chunk size (in tokens) for micro-batch prefill so attention activation memory stays `O(chunk)`.
pub const DEFAULT_PREFILL_CHUNK_SIZE: usize = 512;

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

struct ResidentRuntimeState {
    weights: QuantizedWeights,
    /// Exact sequence of token IDs currently materialized inside Candle's internal layer `kv_cache`.
    cached_tokens: Vec<u32>,
    /// Unpenalized output logits from the final token in `cached_tokens`.
    cached_last_logits: Option<Tensor>,
}

struct ResidentModel {
    handle: LoadedModel,
    runtime: Arc<Mutex<ResidentRuntimeState>>,
    expert_bank: Option<Arc<Mutex<TieredExpertBank>>>,
    tokenizer: Arc<Tokenizer>,
    eos_token_ids: Vec<u32>,
    /// Negotiated served context length safe for current hardware & GGUF RoPE tables.
    served_context_tokens: usize,
    /// Native architectural context length of the model.
    native_context_tokens: usize,
    /// Self-contained project system prompt read directly from `yggdryl.project.system_prompt`
    /// in the GGUF header (used automatically when a caller omits a system prompt).
    embedded_system_prompt: Option<String>,
    /// Monotonic 64-bit nanosecond timestamp of last load/generation for LRU idle eviction.
    last_used_ns: Arc<AtomicI64>,
    /// `true` while an active `generate` forward pass holds this model.
    in_use: Arc<AtomicBool>,
}

fn gguf_meta_u64_any(
    metadata: &HashMap<String, gguf_file::Value>,
    arch: Option<&str>,
    suffix: &str,
) -> Option<u64> {
    let as_u64 = |val: &gguf_file::Value| -> Option<u64> {
        match val {
            gguf_file::Value::U8(v) => Some(*v as u64),
            gguf_file::Value::U16(v) => Some(*v as u64),
            gguf_file::Value::U32(v) => Some(*v as u64),
            gguf_file::Value::U64(v) => Some(*v),
            gguf_file::Value::I32(v) if *v >= 0 => Some(*v as u64),
            gguf_file::Value::I64(v) if *v >= 0 => Some(*v as u64),
            _ => None,
        }
    };
    if let Some(a) = arch {
        let key = format!("{a}.{suffix}");
        if let Some(v) = metadata.get(&key).and_then(as_u64) {
            return Some(v);
        }
    }
    metadata
        .iter()
        .find(|(k, _)| k.ends_with(&format!(".{suffix}")))
        .and_then(|(_, v)| as_u64(v))
}

/// Reconstructs a pure-Rust HuggingFace `Tokenizer` directly from embedded `tokenizer.ggml.*`
/// GGUF metadata so standalone `.gguf` files execute without requiring an external `tokenizer.json`.
pub fn build_tokenizer_from_gguf_metadata(content: &gguf_file::Content) -> Result<Tokenizer> {
    let raw_tokens = match content.metadata.get("tokenizer.ggml.tokens") {
        Some(gguf_file::Value::Array(arr)) if !arr.is_empty() => arr,
        _ => {
            return Err(Error::Engine(
                "GGUF has no external tokenizer.json and lacks embedded 'tokenizer.ggml.tokens'"
                    .to_string(),
            ));
        }
    };

    let mut tokens = Vec::with_capacity(raw_tokens.len());
    for (idx, item) in raw_tokens.iter().enumerate() {
        let s = item
            .to_string()
            .cloned()
            .unwrap_or_else(|_| format!("<|tok_{idx}|>"));
        tokens.push(s);
    }

    let token_types: Vec<i64> = match content.metadata.get("tokenizer.ggml.token_type") {
        Some(gguf_file::Value::Array(arr)) => arr
            .iter()
            .map(|v| match v {
                gguf_file::Value::I32(n) => *n as i64,
                gguf_file::Value::U32(n) => *n as i64,
                gguf_file::Value::I64(n) => *n,
                gguf_file::Value::U64(n) => *n as i64,
                _ => 1,
            })
            .collect(),
        _ => Vec::new(),
    };

    let model_kind = content
        .metadata
        .get("tokenizer.ggml.model")
        .and_then(|v| v.to_string().ok())
        .map(|s| s.to_ascii_lowercase());

    // Build bijective vocab map (disambiguating any duplicate GGUF placeholder strings).
    let mut vocab_map = serde_json::Map::with_capacity(tokens.len());
    let mut seen = HashSet::with_capacity(tokens.len());
    let mut resolved_tokens = Vec::with_capacity(tokens.len());
    for (idx, tok) in tokens.into_iter().enumerate() {
        let unique_tok = if seen.insert(tok.clone()) {
            tok
        } else {
            let fallback = format!("<|gguf_dup_{idx}|>");
            seen.insert(fallback.clone());
            fallback
        };
        vocab_map.insert(unique_tok.clone(), json!(idx as u32));
        resolved_tokens.push(unique_tok);
    }

    // Filter merges to strictly valid pairs `(a, b)` where `a`, `b`, and `ab` all exist in `vocab_map`.
    let mut valid_merges: Vec<String> = Vec::new();
    if let Some(gguf_file::Value::Array(raw_merges)) = content.metadata.get("tokenizer.ggml.merges")
    {
        for m in raw_merges {
            let Ok(s) = m.to_string() else {
                continue;
            };
            if let Some((a, b)) = s.split_once(' ') {
                if !a.is_empty()
                    && !b.is_empty()
                    && vocab_map.contains_key(a)
                    && vocab_map.contains_key(b)
                    && vocab_map.contains_key(&format!("{a}{b}"))
                {
                    valid_merges.push(format!("{a} {b}"));
                }
            }
        }
    }

    let unk_id = content
        .metadata
        .get("tokenizer.ggml.unknown_token_id")
        .and_then(|v| match v {
            gguf_file::Value::U32(n) => Some(*n as usize),
            gguf_file::Value::I32(n) if *n >= 0 => Some(*n as usize),
            gguf_file::Value::U64(n) => Some(*n as usize),
            _ => None,
        });
    let unk_token = unk_id
        .and_then(|id| resolved_tokens.get(id).cloned())
        .or_else(|| {
            for candidate in ["<unk>", "<|endoftext|>", "<|unk|>"] {
                if vocab_map.contains_key(candidate) {
                    return Some(candidate.to_string());
                }
            }
            resolved_tokens.first().cloned()
        });

    let mut added_tokens = Vec::new();
    for (idx, tok) in resolved_tokens.iter().enumerate() {
        let t_type = token_types.get(idx).copied().unwrap_or(1);
        let looks_special = t_type == 3
            || t_type == 4
            || (tok.starts_with("<|") && tok.ends_with("|>"))
            || (tok.starts_with("<｜") && tok.ends_with("｜>"))
            || matches!(
                tok.as_str(),
                "<s>"
                    | "</s>"
                    | "<unk>"
                    | "<bos>"
                    | "<eos>"
                    | "<pad>"
                    | "<start_of_turn>"
                    | "<end_of_turn>"
                    | "[INST]"
                    | "[/INST]"
            );
        if looks_special {
            added_tokens.push(json!({
                "id": idx as u32,
                "content": tok,
                "single_word": false,
                "lstrip": false,
                "rstrip": false,
                "normalized": false,
                "special": true
            }));
        }
    }

    let has_gpt2_byte_space =
        vocab_map.contains_key("Ġ") || matches!(model_kind.as_deref(), Some("gpt2"));
    let has_sp_space = !has_gpt2_byte_space && vocab_map.keys().any(|k| k.contains('▁'));

    let (normalizer, pre_tokenizer, decoder) = if has_gpt2_byte_space {
        (
            serde_json::Value::Null,
            json!({
                "type": "ByteLevel",
                "add_prefix_space": false,
                "trim_offsets": true,
                "use_regex": true
            }),
            json!({
                "type": "ByteLevel",
                "add_prefix_space": false,
                "trim_offsets": true,
                "use_regex": true
            }),
        )
    } else if has_sp_space {
        (
            json!({
                "type": "Sequence",
                "normalizers": [
                    { "type": "Prepend", "prepend": "▁" },
                    { "type": "Replace", "pattern": { "String": " " }, "content": "▁" }
                ]
            }),
            serde_json::Value::Null,
            json!({
                "type": "Replace",
                "pattern": { "String": "▁" },
                "content": " "
            }),
        )
    } else {
        (
            serde_json::Value::Null,
            json!({ "type": "Whitespace" }),
            serde_json::Value::Null,
        )
    };

    let tokenizer_doc = json!({
        "version": "1.0",
        "truncation": null,
        "padding": null,
        "added_tokens": added_tokens,
        "normalizer": normalizer,
        "pre_tokenizer": pre_tokenizer,
        "post_processor": null,
        "decoder": decoder,
        "model": {
            "type": "BPE",
            "dropout": null,
            "unk_token": unk_token,
            "continuing_subword_prefix": null,
            "end_of_word_suffix": null,
            "fuse_unk": false,
            "byte_fallback": false,
            "vocab": vocab_map,
            "merges": valid_merges
        }
    });

    let serialized = serde_json::to_vec(&tokenizer_doc)
        .map_err(|e| Error::Engine(format!("failed serializing GGUF tokenizer JSON: {e}")))?;
    Tokenizer::from_bytes(&serialized)
        .map_err(|e| Error::Engine(format!("failed building Tokenizer from GGUF metadata: {e}")))
}

#[derive(Debug, Clone, Copy)]
struct GenerationTiming {
    ttft_ns: i64,
    prefill_tok_per_sec: f64,
    decode_tok_per_sec: f64,
    worker_threads: usize,
    prefill_chunk_size: usize,
    served_context_tokens: usize,
}

/// Pure-Rust local GGUF inference engine powered by Candle and supervised by `EngineSupervisor`.
pub struct LocalEngine {
    device: Device,
    threads: AtomicUsize,
    prefill_chunk_size: AtomicUsize,
    explicit_prefill_override: AtomicBool,
    supervisor: Arc<EngineSupervisor>,
    drafter: PromptLookupDrafter,
    speculative_stats: Arc<Mutex<SpeculativeVerifyStats>>,
    models: tokio::sync::RwLock<HashMap<String, ResidentModel>>,
    total_requests: AtomicU64,
    total_tokens_generated: AtomicU64,
    prefix_cache_hits: AtomicU64,
    prefix_tokens_saved: AtomicU64,
}

impl LocalEngine {
    /// Creates a new `LocalEngine` configured with `threads` CPU threads and a live `EngineSupervisor`.
    pub fn new(threads: usize) -> Self {
        Self::with_supervisor(threads, Arc::new(EngineSupervisor::discover()))
    }

    /// Creates a `LocalEngine` bound to an explicit `EngineSupervisor` (for custom topologies or tests).
    pub fn with_supervisor(threads: usize, supervisor: Arc<EngineSupervisor>) -> Self {
        Self {
            device: Device::Cpu,
            threads: AtomicUsize::new(threads.max(1)),
            prefill_chunk_size: AtomicUsize::new(DEFAULT_PREFILL_CHUNK_SIZE),
            explicit_prefill_override: AtomicBool::new(false),
            supervisor,
            drafter: PromptLookupDrafter::default(),
            speculative_stats: Arc::new(Mutex::new(SpeculativeVerifyStats::default())),
            models: tokio::sync::RwLock::new(HashMap::new()),
            total_requests: AtomicU64::new(0),
            total_tokens_generated: AtomicU64::new(0),
            prefix_cache_hits: AtomicU64::new(0),
            prefix_tokens_saved: AtomicU64::new(0),
        }
    }

    /// Overrides the micro-batch prefill chunk size (minimum `1`, default `512`).
    pub fn with_prefill_chunk_size(self, chunk_size: usize) -> Self {
        self.prefill_chunk_size
            .store(chunk_size.max(1), Ordering::Relaxed);
        self.explicit_prefill_override
            .store(true, Ordering::Relaxed);
        self
    }

    /// Effective worker CPU thread count (reflecting any active `WorkerResourceBounds` on `EngineSupervisor`).
    pub fn effective_threads(&self) -> usize {
        self.supervisor
            .recommended_worker_threads()
            .unwrap_or_else(|| self.threads.load(Ordering::Relaxed))
            .max(1)
    }

    /// Effective micro-batch prefill chunk size in tokens (reflecting any active `WorkerResourceBounds`).
    pub fn effective_prefill_chunk_size(&self) -> usize {
        if self.explicit_prefill_override.load(Ordering::Relaxed) {
            return self.prefill_chunk_size.load(Ordering::Relaxed).max(1);
        }
        self.supervisor
            .recommended_prefill_chunk_size()
            .unwrap_or_else(|| self.prefill_chunk_size.load(Ordering::Relaxed))
            .max(1)
    }

    /// Applies `WorkerResourceBounds` to the attached `EngineSupervisor` and updates this engine's
    /// active worker threads and micro-batch prefill chunk size in place.
    pub fn apply_worker_bounds(&self, bounds: &WorkerResourceBounds) -> AppliedWorkerBounds {
        let applied = self.supervisor.apply_worker_bounds(bounds);
        self.threads
            .store(applied.recommended_threads.max(1), Ordering::Relaxed);
        self.prefill_chunk_size.store(
            applied.recommended_prefill_chunk_size.max(1),
            Ordering::Relaxed,
        );
        self.explicit_prefill_override
            .store(false, Ordering::Relaxed);
        applied
    }

    /// Profiles a local generation request end-to-end (cold-resolving & loading `spec` automatically if
    /// not yet resident), capturing 64-bit nanosecond `load_ns`, `ttft_ns`, `total_ns`, prefill/decode
    /// tokens/sec, worker thread & prefill chunk settings, negotiated context window, and `MemoryLedger` byte totals.
    pub async fn profile_generation(
        &self,
        spec: &ModelSpec,
        req: &GenerationRequest,
    ) -> Result<(GenerationResponse, LocalModelProfileReport)> {
        let call_start_ns = monotonic_now_ns();
        let already_loaded = self.models.read().await.contains_key(&spec.id);

        let load_ns = if already_loaded {
            0
        } else {
            let load_t0 = monotonic_now_ns();
            let artifact = self.resolve_artifact_for_profile(spec).await?;
            let _ = self.load_model(&artifact).await?;
            (monotonic_now_ns() - load_t0).max(0)
        };

        let (resp, timing) = self.generate_with_timing(spec, req, None).await?;
        let total_ns = (monotonic_now_ns() - call_start_ns).max(timing.ttft_ns);
        let (ledger_committed_bytes, ledger_cache_bytes) = self.supervisor.ledger_usage_totals();

        let report = LocalModelProfileReport {
            model_id: spec.id.clone(),
            load_ns,
            ttft_ns: timing.ttft_ns,
            total_ns,
            prompt_tokens: resp.usage.prompt_tokens,
            completion_tokens: resp.usage.completion_tokens,
            prefill_tok_per_sec: timing.prefill_tok_per_sec,
            decode_tok_per_sec: timing.decode_tok_per_sec,
            worker_threads: timing.worker_threads,
            prefill_chunk_size: timing.prefill_chunk_size,
            served_context_tokens: timing.served_context_tokens,
            ledger_committed_bytes,
            ledger_cache_bytes,
        };

        Ok((resp, report))
    }

    async fn resolve_artifact_for_profile(&self, spec: &ModelSpec) -> Result<ModelArtifact> {
        if let ModelLocation::Local {
            weights_path,
            tokenizer_path,
        } = &spec.location
        {
            return Ok(ModelArtifact {
                spec: spec.clone(),
                weights_path: Some(weights_path.clone()),
                tokenizer_path: tokenizer_path.clone(),
                from_cache: true,
            });
        }
        let cache: Arc<dyn BaseCache> = Arc::new(DiskCache::open(&CacheConfig::default())?);
        let hf_source: Arc<dyn BaseSource> =
            Arc::new(HfSource::new(HfConfig::default(), Arc::clone(&cache))?);
        let aws_source: Arc<dyn BaseSource> =
            Arc::new(AwsSource::with_context(global_aws_context(), Arc::clone(&cache)));
        let router = SourceRouter::new(vec![hf_source, aws_source]);
        router.resolve(spec, None).await
    }

    /// Returns a reference to the attached `EngineSupervisor`.
    pub fn supervisor(&self) -> &Arc<EngineSupervisor> {
        &self.supervisor
    }

    /// Returns a reference to the built-in zero-VRAM `PromptLookupDrafter`.
    pub fn drafter(&self) -> &PromptLookupDrafter {
        &self.drafter
    }

    /// Returns cumulative speculative draft-and-verify telemetry across decode turns.
    pub fn speculative_stats(&self) -> SpeculativeVerifyStats {
        self.speculative_stats
            .lock()
            .map(|s| *s)
            .unwrap_or_default()
    }

    /// Returns the indexed `TieredExpertBank` attached to a loaded model, if available.
    pub async fn expert_bank(&self, model_id: &str) -> Option<Arc<Mutex<TieredExpertBank>>> {
        self.models
            .read()
            .await
            .get(model_id)
            .and_then(|m| m.expert_bank.clone())
    }

    /// Returns `(prefix_kv_cache_hits, total_prefill_tokens_saved)` across multi-turn continuations.
    pub fn prefix_cache_stats(&self) -> (u64, u64) {
        (
            self.prefix_cache_hits.load(Ordering::Relaxed),
            self.prefix_tokens_saved.load(Ordering::Relaxed),
        )
    }

    /// Flexes idle sequence KV-cache state on `model_id` (`None` = all currently idle resident models)
    /// and notifies `EngineSupervisor::flex_idle`, returning the number of cached KV tokens released.
    pub async fn flex_idle_kv(&self, model_id: Option<&str>) -> usize {
        let mut tokens_released = 0usize;
        {
            let guard = self.models.read().await;
            for (id, entry) in guard.iter() {
                if let Some(target_id) = model_id {
                    if id != target_id {
                        continue;
                    }
                }
                if entry.in_use.load(Ordering::Acquire) {
                    continue;
                }
                if let Ok(mut rt) = entry.runtime.lock() {
                    tokens_released += rt.cached_tokens.len();
                    rt.cached_tokens.clear();
                    rt.cached_last_logits = None;
                }
                if let Some(ref bank_arc) = entry.expert_bank {
                    if let Ok(mut bank) = bank_arc.lock() {
                        let _ = bank.release_running(0);
                    }
                }
            }
        }
        let _ = self.supervisor.flex_idle(model_id);
        tokens_released
    }

    /// Unloads up to `max_to_evict` least-recently-used idle models from `self.models`
    /// and releases their reservations in `EngineSupervisor`.
    pub async fn unload_lru_idle_models(&self, max_to_evict: usize) -> Vec<String> {
        if max_to_evict == 0 {
            return Vec::new();
        }
        let mut guard = self.models.write().await;
        let mut idle_entries: Vec<(String, i64)> = guard
            .iter()
            .filter(|(_, m)| !m.in_use.load(Ordering::Acquire))
            .map(|(id, m)| (id.clone(), m.last_used_ns.load(Ordering::Relaxed)))
            .collect();
        idle_entries.sort_by_key(|(_, ts)| *ts);

        let mut evicted = Vec::new();
        for (id, _) in idle_entries.into_iter().take(max_to_evict) {
            if let Some(removed) = guard.remove(&id) {
                if let Some(ref bank_arc) = removed.expert_bank {
                    if let Ok(mut bank) = bank_arc.lock() {
                        bank.close_mmap();
                    }
                }
                self.supervisor.release_model(&id);
                evicted.push(id);
            }
        }
        evicted
    }

    async fn evict_models_by_ids(&self, model_ids: &[String]) {
        if model_ids.is_empty() {
            return;
        }
        let mut guard = self.models.write().await;
        for id in model_ids {
            let is_busy = guard
                .get(id)
                .map(|m| m.in_use.load(Ordering::Acquire))
                .unwrap_or(false);
            if !is_busy {
                if let Some(removed) = guard.remove(id) {
                    if let Some(ref bank_arc) = removed.expert_bank {
                        if let Ok(mut bank) = bank_arc.lock() {
                            bank.close_mmap();
                        }
                    }
                }
                self.supervisor.release_model(id);
            }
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
        for token in [
            "<|im_end|>",
            "<|endoftext|>",
            "<|eot_id|>",
            "</s>",
            "<end_of_turn>",
            "<｜end▁of▁sentence｜>",
        ] {
            if let Some(id) = tokenizer.token_to_id(token) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        ids
    }

    async fn generate_with_timing(
        &self,
        spec: &ModelSpec,
        request: &GenerationRequest,
        on_chunk: Option<StreamCallback>,
    ) -> Result<(GenerationResponse, GenerationTiming)> {
        let (
            runtime_arc,
            tokenizer_arc,
            eos_ids,
            target,
            embedded_sys,
            resident_served_ctx,
            resident_native_ctx,
            last_used_arc,
            in_use_arc,
        ) = {
            let guard = self.models.read().await;
            let entry = guard.get(&spec.id).ok_or_else(|| {
                Error::Engine(format!("model '{}' is not loaded in local engine", spec.id))
            })?;
            entry.in_use.store(true, Ordering::Release);
            entry
                .last_used_ns
                .store(monotonic_now_ns(), Ordering::Relaxed);
            (
                Arc::clone(&entry.runtime),
                Arc::clone(&entry.tokenizer),
                entry.eos_token_ids.clone(),
                entry.handle.target,
                entry.embedded_system_prompt.clone(),
                entry.served_context_tokens,
                entry.native_context_tokens,
                Arc::clone(&entry.last_used_ns),
                Arc::clone(&entry.in_use),
            )
        };
        self.supervisor.mark_model_idle(&spec.id, false);

        let has_system = request.messages.iter().any(|m| m.role == Role::System);
        let prompt = if !has_system {
            if let Some(sys) = embedded_sys {
                let mut msgs = Vec::with_capacity(request.messages.len() + 1);
                msgs.push(ChatMessage::system(sys));
                msgs.extend(request.messages.iter().cloned());
                format_prompt(&spec.family, &msgs)
            } else {
                format_prompt(&spec.family, &request.messages)
            }
        } else {
            format_prompt(&spec.family, &request.messages)
        };

        let config = request.config.clone();
        let device = self.device.clone();
        let model_id = spec.id.clone();
        let spec_ctx_cap = spec.capabilities.context_length.max(16);
        let bounds_ctx_cap = self
            .supervisor
            .worker_bounds()
            .and_then(|b| b.max_context_tokens);
        let served_ctx = match bounds_ctx_cap {
            Some(cap) => resident_served_ctx.min(spec_ctx_cap).min(cap.max(16)),
            None => resident_served_ctx.min(spec_ctx_cap),
        };
        let native_ctx = resident_native_ctx.max(served_ctx);
        let chunk_size = self.effective_prefill_chunk_size();
        let worker_threads = self.effective_threads();
        let drafter = self.drafter.clone();
        let spec_stats_arc = Arc::clone(&self.speculative_stats);

        let started = Instant::now();
        let gen_result = tokio::task::spawn_blocking(
            move || -> Result<(String, usize, usize, FinishReason, usize, i64, i64)> {
                let gen_start_ns = monotonic_now_ns();
                let encoding = tokenizer_arc
                    .encode(prompt.as_str(), true)
                    .map_err(|e| Error::Engine(format!("tokenization failed: {e}")))?;
                let prompt_ids = encoding.get_ids().to_vec();
                if prompt_ids.is_empty() {
                    return Err(Error::Engine("encoded prompt is empty".to_string()));
                }
                let prompt_len = prompt_ids.len();

                // Crash-proof served context window guard: reject oversized prompts cleanly instead of OOM/RoPE panic.
                if prompt_len >= served_ctx {
                    return Err(Error::ContextLengthExceeded {
                        prompt_tokens: prompt_len,
                        requested_max_tokens: config.max_tokens,
                        served_context_tokens: served_ctx,
                        native_context_tokens: native_ctx,
                    });
                }
                let effective_max_tokens = config.max_tokens.min(served_ctx - prompt_len);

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

                let mut state = runtime_arc
                    .lock()
                    .map_err(|_| Error::Engine("model runtime lock poisoned".to_string()))?;

                // Shared Prefix KV-Cache Continuation (`lcp`) + Chunked Micro-Batch Prefill (`chunk_size`).
                let raw_lcp = if config.use_cache {
                    state
                        .cached_tokens
                        .iter()
                        .zip(prompt_ids.iter())
                        .take_while(|(a, b)| a == b)
                        .count()
                } else {
                    0
                };
                let exact_prefix_hit = raw_lcp > 0 && raw_lcp == state.cached_tokens.len();

                let mut prefix_reused_tokens = 0usize;
                let logits = if exact_prefix_hit && raw_lcp == prompt_len {
                    if let Some(cached_logits) = state.cached_last_logits.clone() {
                        prefix_reused_tokens = raw_lcp;
                        cached_logits
                    } else {
                        state.cached_tokens.clear();
                        state.cached_last_logits = None;
                        prefill_from_zero(&mut state, &prompt_ids, chunk_size, &device)?
                    }
                } else if exact_prefix_hit && raw_lcp < prompt_len {
                    prefix_reused_tokens = raw_lcp;
                    let mut last_logits = None;
                    for chunk_start in (raw_lcp..prompt_len).step_by(chunk_size) {
                        let chunk_end = (chunk_start + chunk_size).min(prompt_len);
                        for (offset, &tok) in prompt_ids[chunk_start..chunk_end].iter().enumerate()
                        {
                            let pos = chunk_start + offset;
                            let step_in = Tensor::new(&[tok], &device)?.unsqueeze(0)?;
                            let out = state.weights.forward(&step_in, pos)?.squeeze(0)?;
                            state.cached_tokens.push(tok);
                            last_logits = Some(out);
                        }
                    }
                    let final_logits = last_logits
                        .ok_or_else(|| Error::Engine("empty suffix prefill".to_string()))?;
                    state.cached_last_logits = Some(final_logits.clone());
                    final_logits
                } else {
                    state.cached_tokens.clear();
                    state.cached_last_logits = None;
                    prefill_from_zero(&mut state, &prompt_ids, chunk_size, &device)?
                };

                let mut generated_ids: Vec<u32> = Vec::with_capacity(effective_max_tokens);
                let mut emitted_text = String::new();
                let mut finish_reason = FinishReason::Length;

                // O(1) amortized sliding-window BPE detokenization state.
                let mut window_start_tok = 0usize;
                let mut prefix_byte_len = 0usize;
                let max_stop_bytes = config
                    .stop_sequences
                    .iter()
                    .map(String::len)
                    .max()
                    .unwrap_or(0);

                let mut turn_spec_stats = SpeculativeVerifyStats::default();
                let initial_draft = drafter.draft_tokens(&state.cached_tokens, 1);
                let mut next_token = logits_processor.sample(&logits)?;
                let first_tok_ns = monotonic_now_ns();
                let ttft_ns = (first_tok_ns - gen_start_ns).max(1);
                if !initial_draft.is_empty() {
                    let _ = PromptLookupDrafter::verify_draft_round(
                        &initial_draft,
                        &[next_token],
                        &mut turn_spec_stats,
                    );
                }

                for step in 0..effective_max_tokens {
                    if eos_ids.contains(&next_token) {
                        finish_reason = FinishReason::Stop;
                        break;
                    }

                    generated_ids.push(next_token);

                    let window_text = tokenizer_arc
                        .decode(&generated_ids[window_start_tok..], true)
                        .unwrap_or_default();
                    let total_decoded_len = prefix_byte_len + window_text.len();

                    let check_tail_start = emitted_text.len().saturating_sub(max_stop_bytes);
                    let emitted_in_window = emitted_text.len().saturating_sub(prefix_byte_len);
                    let mut combined_tail = String::new();
                    let active_view = if check_tail_start < prefix_byte_len {
                        combined_tail.push_str(&emitted_text[check_tail_start..prefix_byte_len]);
                        combined_tail.push_str(&window_text);
                        combined_tail.as_str()
                    } else {
                        &window_text[check_tail_start - prefix_byte_len..]
                    };
                    let view_base_offset = check_tail_start;

                    if let Some(stop_hit) = config
                        .stop_sequences
                        .iter()
                        .find(|seq| !seq.is_empty() && active_view.contains(seq.as_str()))
                    {
                        if let Some(rel_pos) = active_view.find(stop_hit.as_str()) {
                            let abs_pos = view_base_offset + rel_pos;
                            if abs_pos > emitted_text.len() {
                                let win_end = abs_pos - prefix_byte_len;
                                let delta = window_text[emitted_in_window..win_end].to_string();
                                emitted_text.push_str(&delta);
                                if let Some(cb) = &on_chunk {
                                    cb(StreamChunk {
                                        delta,
                                        token_index: step,
                                        is_final: false,
                                    });
                                }
                            } else if abs_pos < emitted_text.len() {
                                emitted_text.truncate(abs_pos);
                            }
                        }
                        finish_reason = FinishReason::Stop;
                        break;
                    }

                    let safe_window_len = if window_text.ends_with('\u{FFFD}') {
                        window_text.len() - '\u{FFFD}'.len_utf8()
                    } else {
                        window_text.len()
                    };
                    if prefix_byte_len + safe_window_len > emitted_text.len() {
                        let delta = window_text[emitted_in_window..safe_window_len].to_string();
                        emitted_text.push_str(&delta);
                        if let Some(cb) = &on_chunk {
                            cb(StreamChunk {
                                delta,
                                token_index: step,
                                is_final: false,
                            });
                        }
                    }

                    if generated_ids.len() - window_start_tok >= 32
                        && !window_text.ends_with('\u{FFFD}')
                        && total_decoded_len == emitted_text.len()
                    {
                        let next_start = generated_ids.len() - 4;
                        if let Ok(next_win) =
                            tokenizer_arc.decode(&generated_ids[next_start..], true)
                        {
                            if emitted_text.ends_with(&next_win) {
                                window_start_tok = next_start;
                                prefix_byte_len = emitted_text.len() - next_win.len();
                            }
                        }
                    }

                    if step + 1 >= effective_max_tokens {
                        break;
                    }

                    let next_input = Tensor::new(&[next_token], &device)?.unsqueeze(0)?;
                    let raw_logits = state
                        .weights
                        .forward(&next_input, prompt_len + step)?
                        .squeeze(0)?;
                    state.cached_tokens.push(next_token);
                    state.cached_last_logits = Some(raw_logits.clone());
                    let step_draft = drafter.draft_tokens(&state.cached_tokens, 1);

                    let penalized_logits = if (config.repeat_penalty - 1.0).abs() > f32::EPSILON
                        && !generated_ids.is_empty()
                    {
                        let start_at = generated_ids.len().saturating_sub(config.repeat_last_n);
                        candle_transformers::utils::apply_repeat_penalty(
                            &raw_logits,
                            config.repeat_penalty,
                            &generated_ids[start_at..],
                        )?
                    } else {
                        raw_logits
                    };

                    next_token = logits_processor.sample(&penalized_logits)?;
                    if !step_draft.is_empty() {
                        let _ = PromptLookupDrafter::verify_draft_round(
                            &step_draft,
                            &[next_token],
                            &mut turn_spec_stats,
                        );
                    }
                }

                let decode_ns = (monotonic_now_ns() - first_tok_ns).max(1);

                if turn_spec_stats.rounds > 0 {
                    if let Ok(mut agg) = spec_stats_arc.lock() {
                        agg.drafted_tokens = agg
                            .drafted_tokens
                            .saturating_add(turn_spec_stats.drafted_tokens);
                        agg.accepted_tokens = agg
                            .accepted_tokens
                            .saturating_add(turn_spec_stats.accepted_tokens);
                        agg.rounds = agg.rounds.saturating_add(turn_spec_stats.rounds);
                    }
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
                    prefix_reused_tokens,
                    ttft_ns,
                    decode_ns,
                ))
            },
        )
        .await;

        last_used_arc.store(monotonic_now_ns(), Ordering::Relaxed);
        in_use_arc.store(false, Ordering::Release);
        self.supervisor.mark_model_idle(&spec.id, true);

        let (
            content,
            prompt_tokens,
            completion_tokens,
            finish_reason,
            prefix_reused_tokens,
            ttft_ns,
            decode_ns,
        ) = gen_result.map_err(|e| Error::Engine(format!("inference task failed: {e}")))??;

        let latency_ms = started.elapsed().as_millis() as u64;
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        self.total_tokens_generated
            .fetch_add(completion_tokens as u64, Ordering::Relaxed);
        if prefix_reused_tokens > 0 {
            self.prefix_cache_hits.fetch_add(1, Ordering::Relaxed);
            self.prefix_tokens_saved
                .fetch_add(prefix_reused_tokens as u64, Ordering::Relaxed);
        }

        let prefill_secs = (ttft_ns.max(1) as f64) / 1_000_000_000.0;
        let decode_secs = (decode_ns.max(1) as f64) / 1_000_000_000.0;
        let prefill_tok_per_sec = (prompt_tokens as f64) / prefill_secs;
        let decode_tok_per_sec = if completion_tokens == 0 {
            0.0
        } else {
            (completion_tokens as f64) / decode_secs
        };

        let timing = GenerationTiming {
            ttft_ns,
            prefill_tok_per_sec,
            decode_tok_per_sec,
            worker_threads,
            prefill_chunk_size: chunk_size,
            served_context_tokens: served_ctx,
        };

        Ok((
            GenerationResponse {
                content,
                model_id,
                target,
                finish_reason,
                usage: TokenUsage::new(prompt_tokens, completion_tokens),
                latency_ms,
                cached: false,
            },
            timing,
        ))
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
                    | ModelFamily::Qwen3
                    | ModelFamily::Qwen3Moe
                    | ModelFamily::Mistral
                    | ModelFamily::Mixtral
                    | ModelFamily::DeepSeek
                    | ModelFamily::Gemma
                    | ModelFamily::Glm
                    | ModelFamily::Nemotron
            )
    }

    async fn load_model(&self, artifact: &ModelArtifact) -> Result<LoadedModel> {
        let model_id = artifact.spec.id.clone();

        if let Some(existing) = self.models.read().await.get(&model_id) {
            existing
                .last_used_ns
                .store(monotonic_now_ns(), Ordering::Relaxed);
            return Ok(existing.handle.clone());
        }

        let weights_path = artifact
            .weights_path
            .clone()
            .ok_or_else(|| Error::Engine(format!("model '{model_id}' has no local weights path")))?;
        let tokenizer_path = artifact.tokenizer_path.clone();

        // Run transactional MemoryLedger admission (automatically evicting LRU idle models if needed).
        let reservation = match self.supervisor.admit_model(&artifact.spec, 0, 128) {
            Ok(res) => res,
            Err(Error::CapacityShortage { .. }) => {
                let evicted = self.unload_lru_idle_models(usize::MAX).await;
                if evicted.is_empty() {
                    return Err(self
                        .supervisor
                        .admit_model(&artifact.spec, 0, 128)
                        .expect_err("capacity shortage persists"));
                }
                self.supervisor.admit_model(&artifact.spec, 0, 128)?
            }
            Err(e) => return Err(e),
        };
        if !reservation.evicted_idle_models.is_empty() {
            self.evict_models_by_ids(&reservation.evicted_idle_models)
                .await;
        }

        let expert_budget = reservation.expert_cache_bytes.max(64 * 1024 * 1024);
        let expert_floor = (expert_budget / 8).max(4 * 1024 * 1024);
        let expert_bank = {
            let gguf_url = URL::from_local_path(&weights_path);
            match gguf_url.read_mmap().await {
                Ok(mapped) => match TieredExpertBank::from_mapped_gguf(mapped, expert_budget, expert_floor) {
                    Ok(mut bank) => {
                        // Drop read-only mmap immediately on dense models so Windows file mutations never contend,
                        // while preserving all indexed tensor slice descriptors and residency metadata.
                        if bank.routed_expert_total_bytes() == 0 {
                            bank.close_mmap();
                        }
                        Some(Arc::new(Mutex::new(bank)))
                    }
                    Err(_) => None,
                },
                Err(_) => None,
            }
        };

        let family = artifact.spec.family.clone();
        let spec_context_len = artifact.spec.capabilities.context_length.max(16);
        let negotiated_ctx = reservation.negotiated_context_tokens.max(16);
        let device = self.device.clone();
        let memory_bytes = artifact
            .spec
            .local_weight_bytes()
            .unwrap_or_else(|| artifact.spec.estimated_memory_bytes());
        let threads = self.effective_threads();
        let target = self.target();

        let load_res = tokio::task::spawn_blocking(move || -> Result<ResidentModel> {
            let raw_file = File::open(&weights_path).map_err(|e| {
                Error::Engine(format!(
                    "failed to open GGUF weights '{}': {e}",
                    weights_path.display()
                ))
            })?;
            let mut file = BufReader::with_capacity(2 * 1024 * 1024, raw_file);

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

            let gguf_rope_ctx =
                gguf_meta_u64_any(&content.metadata, arch.as_deref(), "context_length")
                    .map(|v| (v as usize).max(16));

            let embedded_system_prompt = content
                .metadata
                .get("yggdryl.project.system_prompt")
                .and_then(|v| v.to_string().ok())
                .cloned();

            // Load external `tokenizer.json` if provided, falling back to embedded `tokenizer.ggml.*` GGUF metadata!
            let tokenizer = match &tokenizer_path {
                Some(path) => match Tokenizer::from_file(path) {
                    Ok(tok) => tok,
                    Err(ext_err) => build_tokenizer_from_gguf_metadata(&content).map_err(|_| {
                        Error::Engine(format!(
                            "failed to load tokenizer '{}': {ext_err}",
                            path.display()
                        ))
                    })?,
                },
                None => build_tokenizer_from_gguf_metadata(&content)?,
            };

            let use_qwen2 = matches!(arch.as_deref(), Some("qwen2" | "qwen3"))
                || (arch.is_none()
                    && matches!(
                        family,
                        ModelFamily::Qwen2 | ModelFamily::Qwen3 | ModelFamily::Qwen3Moe
                    ));

            let weights = if use_qwen2 {
                QuantizedWeights::Qwen2(quantized_qwen2::ModelWeights::from_gguf(
                    content, &mut file, &device,
                )?)
            } else {
                QuantizedWeights::Llama(quantized_llama::ModelWeights::from_gguf(
                    content, &mut file, &device,
                )?)
            } ;

            let eos_token_ids = Self::collect_eos_ids(&tokenizer, gguf_eos);
            let native_context_tokens = gguf_rope_ctx.unwrap_or(spec_context_len);
            let rope_limit = gguf_rope_ctx.unwrap_or(4096);
            let served_context_tokens = negotiated_ctx
                .min(spec_context_len)
                .min(rope_limit)
                .max(16);

            let handle = LoadedModel {
                model_id: model_id.clone(),
                target,
                memory_bytes,
                threads,
            };

            Ok(ResidentModel {
                handle,
                runtime: Arc::new(Mutex::new(ResidentRuntimeState {
                    weights,
                    cached_tokens: Vec::new(),
                    cached_last_logits: None,
                })),
                expert_bank,
                tokenizer: Arc::new(tokenizer),
                eos_token_ids,
                served_context_tokens,
                native_context_tokens,
                embedded_system_prompt,
                last_used_ns: Arc::new(AtomicI64::new(monotonic_now_ns())),
                in_use: Arc::new(AtomicBool::new(false)),
            })
        })
        .await
        .map_err(|e| Error::Engine(format!("model loader task panicked: {e}")))?;

        let resident = match load_res {
            Ok(r) => r,
            Err(err) => {
                self.supervisor.release_model(&artifact.spec.id);
                return Err(err);
            }
        };

        let handle = resident.handle.clone();
        self.models
            .write()
            .await
            .insert(artifact.spec.id.clone(), resident);
        self.supervisor.mark_model_idle(&artifact.spec.id, true);
        Ok(handle)
    }

    async fn unload_model(&self, model_id: &str) -> Result<()> {
        if let Some(removed) = self.models.write().await.remove(model_id) {
            if let Some(ref bank_arc) = removed.expert_bank {
                if let Ok(mut bank) = bank_arc.lock() {
                    bank.close_mmap();
                }
            }
        }
        self.supervisor.release_model(model_id);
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
        self.generate_with_timing(spec, request, on_chunk)
            .await
            .map(|(resp, _)| resp)
    }

    fn metrics(&self) -> EngineMetrics {
        let total = self.total_requests.load(Ordering::Relaxed);
        EngineMetrics {
            total_requests: total,
            local_requests: total,
            remote_requests: 0,
            cache_hits: self.prefix_cache_hits.load(Ordering::Relaxed),
            total_tokens_generated: self.total_tokens_generated.load(Ordering::Relaxed),
        }
    }
}

fn prefill_from_zero(
    state: &mut ResidentRuntimeState,
    prompt_ids: &[u32],
    chunk_size: usize,
    device: &Device,
) -> Result<Tensor> {
    let prompt_len = prompt_ids.len();
    let first_end = prompt_len.min(chunk_size.max(1));
    let first_input = Tensor::new(&prompt_ids[..first_end], device)?.unsqueeze(0)?;
    let mut last_logits = state.weights.forward(&first_input, 0)?.squeeze(0)?;
    state
        .cached_tokens
        .extend_from_slice(&prompt_ids[..first_end]);

    if prompt_len > first_end {
        for chunk_start in (first_end..prompt_len).step_by(chunk_size.max(1)) {
            let chunk_end = (chunk_start + chunk_size.max(1)).min(prompt_len);
            for (offset, &tok) in prompt_ids[chunk_start..chunk_end].iter().enumerate() {
                let pos = chunk_start + offset;
                let step_in = Tensor::new(&[tok], device)?.unsqueeze(0)?;
                last_logits = state.weights.forward(&step_in, pos)?.squeeze(0)?;
                state.cached_tokens.push(tok);
            }
        }
    }

    state.cached_last_logits = Some(last_logits.clone());
    Ok(last_logits)
}
