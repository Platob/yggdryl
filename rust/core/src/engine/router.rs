//! Dynamic live auto-adaptive `Engine` managing a unified pool of `BaseEngine` backends,
//! freely scoring, swapping, caching, and recovering in real time on every request.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::cache::ResponseCache;
use crate::config::OptimizationGoal;
use crate::engine::{
    BaseEngine, EngineKind, EngineMetrics, EngineStatus, EngineSupervisor, ExecutionTarget,
    LoadedModel, StreamCallback,
};
use crate::error::{Error, Result};
use crate::hardware::{
    BackendSnapshot, BaseHardwareProbe, HardwareProfile, Placement, Scheduler, SystemProbe,
};
use crate::llm::{ChatMessage, GenerationRequest, GenerationResponse, StreamChunk};
use crate::model::{ModelArtifact, ModelRegistry, ModelSpec};
use crate::source::{BaseSource, ProgressCallback};

#[derive(Debug, Default)]
struct LiveTelemetry {
    ema_latency_ms: Option<f64>,
    ema_tokens_per_sec: Option<f64>,
    consecutive_failures: u32,
    cooldown_until: Option<Instant>,
    total_requests: u64,
}

impl LiveTelemetry {
    fn record_success(&mut self, latency_ms: u64, completion_tokens: usize) {
        const ALPHA: f64 = 0.30;
        let lat = latency_ms.max(1) as f64;
        self.ema_latency_ms = Some(match self.ema_latency_ms {
            Some(prev) => ALPHA * lat + (1.0 - ALPHA) * prev,
            None => lat,
        });
        let tps = (completion_tokens as f64) / (lat / 1000.0);
        self.ema_tokens_per_sec = Some(match self.ema_tokens_per_sec {
            Some(prev) => ALPHA * tps + (1.0 - ALPHA) * prev,
            None => tps,
        });
        self.consecutive_failures = 0;
        self.cooldown_until = None;
        self.total_requests += 1;
    }

    fn record_failure(&mut self) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let backoff_secs = (2u64.saturating_pow(self.consecutive_failures.min(5))).min(60);
        self.cooldown_until = Some(Instant::now() + Duration::from_secs(backoff_secs));
    }

    fn in_cooldown(&self) -> bool {
        self.cooldown_until
            .is_some_and(|until| Instant::now() < until)
    }
}

/// Primary dynamic auto-adaptive `Engine` implementing `BaseEngine`.
///
/// Holds a live pool of heterogeneous backends (local Candle, AWS Bedrock/SageMaker,
/// or custom `BaseEngine`s) and dynamically scores and swaps across them on every turn
/// using live host hardware, warmness, rolling EMA speed, and circuit-breaker health.
pub struct Engine {
    backends: RwLock<Vec<Arc<dyn BaseEngine>>>,
    telemetry: RwLock<HashMap<String, LiveTelemetry>>,
    last_placement: RwLock<Option<Placement>>,
    source: Arc<dyn BaseSource>,
    registry: Arc<ModelRegistry>,
    scheduler: RwLock<Scheduler>,
    supervisor: Option<Arc<EngineSupervisor>>,
    response_cache: Arc<ResponseCache>,
    progress: Option<ProgressCallback>,
    cache_hits: AtomicU64,
    local_requests: AtomicU64,
    remote_requests: AtomicU64,
    total_tokens_generated: AtomicU64,
}

impl Engine {
    /// Creates a new dynamic `Engine` managing `backends`.
    pub fn new(
        backends: Vec<Arc<dyn BaseEngine>>,
        source: Arc<dyn BaseSource>,
        registry: Arc<ModelRegistry>,
        scheduler: Scheduler,
        response_cache: Arc<ResponseCache>,
    ) -> Self {
        Self {
            backends: RwLock::new(backends),
            telemetry: RwLock::new(HashMap::new()),
            last_placement: RwLock::new(None),
            source,
            registry,
            scheduler: RwLock::new(scheduler),
            supervisor: None,
            response_cache,
            progress: None,
            cache_hits: AtomicU64::new(0),
            local_requests: AtomicU64::new(0),
            remote_requests: AtomicU64::new(0),
            total_tokens_generated: AtomicU64::new(0),
        }
    }

    /// Attaches an `EngineSupervisor` governing 3-tier topology, `MemoryLedger`, and `MemoryLimits`.
    pub fn with_supervisor(mut self, supervisor: Arc<EngineSupervisor>) -> Self {
        self.supervisor = Some(supervisor);
        self
    }

    /// Returns a reference to the attached `EngineSupervisor`, if configured.
    pub fn supervisor(&self) -> Option<&Arc<EngineSupervisor>> {
        self.supervisor.as_ref()
    }

    /// Attaches an optional download progress callback for model fetches.
    pub fn with_progress(mut self, callback: ProgressCallback) -> Self {
        self.progress = Some(callback);
        self
    }

    /// Hot-registers a new compute backend (local GPU/CPU, AWS cloud, or custom) at runtime.
    pub fn register_backend(&self, backend: Arc<dyn BaseEngine>) {
        if let Ok(mut list) = self.backends.write() {
            list.retain(|b| b.name() != backend.name());
            list.push(backend);
        }
    }

    /// Hot-removes a backend by name at runtime.
    pub fn remove_backend(&self, name: &str) -> bool {
        if let Ok(mut list) = self.backends.write() {
            let before = list.len();
            list.retain(|b| b.name() != name);
            return list.len() < before;
        }
        false
    }

    /// Returns a fresh hardware profile from the scheduler's probe.
    pub fn hardware_profile(&self) -> HardwareProfile {
        self.scheduler
            .read()
            .map(|s| s.hardware_profile())
            .unwrap_or_else(|_| SystemProbe::new().probe())
    }

    /// Returns the active live optimization goal.
    pub fn goal(&self) -> OptimizationGoal {
        self.scheduler
            .read()
            .map(|s| s.goal())
            .unwrap_or(OptimizationGoal::Balanced)
    }

    /// Updates the live optimization goal at runtime.
    pub fn set_goal(&self, goal: OptimizationGoal) {
        if let Ok(mut s) = self.scheduler.write() {
            s.set_goal(goal);
        }
    }

    /// Returns the most recent live placement decision made by the engine.
    pub fn last_placement(&self) -> Option<Placement> {
        self.last_placement.read().ok().and_then(|g| g.clone())
    }

    /// Captures live health, warmness, and EMA speed snapshots across all registered backends.
    pub async fn live_snapshots(&self) -> Vec<BackendSnapshot> {
        let backends = self
            .backends
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();

        let mut snapshots = Vec::with_capacity(backends.len());
        for b in backends {
            let warm_models = b
                .loaded_models()
                .await
                .into_iter()
                .map(|m| m.model_id)
                .collect();
            let (ema_latency_ms, ema_tokens_per_sec, consecutive_failures, in_cooldown, total_requests) =
                self.telemetry
                    .read()
                    .ok()
                    .and_then(|map| {
                        map.get(b.name()).map(|t| {
                            (
                                t.ema_latency_ms,
                                t.ema_tokens_per_sec,
                                t.consecutive_failures,
                                t.in_cooldown(),
                                t.total_requests,
                            )
                        })
                    })
                    .unwrap_or((None, None, 0, false, 0));

            snapshots.push(BackendSnapshot {
                name: b.name().to_string(),
                kind: b.kind(),
                status: b.status(),
                warm_models,
                ema_latency_ms,
                ema_tokens_per_sec,
                consecutive_failures,
                in_cooldown,
                total_requests,
            });
        }
        snapshots
    }

    /// Computes ranked live backend candidates for `spec` right now.
    pub async fn rank_live(&self, spec: &ModelSpec, prompt_tokens: usize) -> Result<Vec<Placement>> {
        let snapshots = self.live_snapshots().await;
        let guard = self
            .scheduler
            .read()
            .map_err(|_| Error::Engine("scheduler lock poisoned".to_string()))?;
        Ok(guard.rank_backends(spec, prompt_tokens, &snapshots))
    }

    /// Returns the underlying `ResponseCache`.
    pub fn response_cache(&self) -> Arc<ResponseCache> {
        Arc::clone(&self.response_cache)
    }

    fn find_backend(&self, name: &str) -> Option<Arc<dyn BaseEngine>> {
        self.backends
            .read()
            .ok()?
            .iter()
            .find(|b| b.name() == name)
            .cloned()
    }

    async fn ensure_loaded(&self, backend: &Arc<dyn BaseEngine>, spec: &ModelSpec) -> Result<()> {
        if backend.kind() == EngineKind::Aws {
            return Ok(());
        }
        let already = backend
            .loaded_models()
            .await
            .into_iter()
            .any(|h| h.model_id == spec.id);
        if already {
            return Ok(());
        }
        let artifact = self.source.resolve(spec, self.progress.clone()).await?;
        backend.load_model(&artifact).await?;
        Ok(())
    }

    fn resolve_effective_spec(&self, requested: &ModelSpec, effective_id: &str) -> ModelSpec {
        if effective_id != requested.id {
            if let Ok(model) = self.registry.get(effective_id) {
                return model.spec().clone();
            }
        }
        requested.clone()
    }
}

#[async_trait]
impl BaseEngine for Engine {
    fn kind(&self) -> EngineKind {
        EngineKind::Hybrid
    }

    fn name(&self) -> &str {
        "engine"
    }

    fn status(&self) -> EngineStatus {
        let any_ready = self
            .backends
            .read()
            .map(|list| list.iter().any(|b| matches!(b.status(), EngineStatus::Ready)))
            .unwrap_or(false);
        if any_ready {
            EngineStatus::Ready
        } else {
            EngineStatus::Unavailable("no compute backend is currently ready".to_string())
        }
    }

    fn supports_model(&self, spec: &ModelSpec) -> bool {
        self.backends
            .read()
            .map(|list| list.iter().any(|b| b.supports_model(spec)))
            .unwrap_or(false)
    }

    async fn load_model(&self, artifact: &ModelArtifact) -> Result<LoadedModel> {
        let candidates = self.rank_live(&artifact.spec, 0).await?;
        let top = candidates.first().ok_or_else(|| {
            Error::InsufficientResources(format!(
                "no available backend can load '{}'",
                artifact.spec.id
            ))
        })?;
        let backend = self.find_backend(&top.backend_name).ok_or_else(|| {
            Error::Engine(format!("selected backend '{}' disappeared", top.backend_name))
        })?;
        backend.load_model(artifact).await
    }

    async fn unload_model(&self, model_id: &str) -> Result<()> {
        let list = self.backends.read().map(|g| g.clone()).unwrap_or_default();
        for b in list {
            let _ = b.unload_model(model_id).await;
        }
        Ok(())
    }

    async fn loaded_models(&self) -> Vec<LoadedModel> {
        let list = self.backends.read().map(|g| g.clone()).unwrap_or_default();
        let mut all = Vec::new();
        for b in list {
            all.extend(b.loaded_models().await);
        }
        all
    }

    async fn generate(
        &self,
        spec: &ModelSpec,
        request: &GenerationRequest,
        on_chunk: Option<StreamCallback>,
    ) -> Result<GenerationResponse> {
        // 1. Instant response cache check.
        if let Some(cached) = self.response_cache.get(&spec.id, request) {
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            if let Some(cb) = &on_chunk {
                cb(StreamChunk {
                    delta: cached.content.clone(),
                    token_index: 0,
                    is_final: false,
                });
                cb(StreamChunk {
                    delta: String::new(),
                    token_index: 1,
                    is_final: true,
                });
            }
            return Ok(cached);
        }

        // 2. Dynamically score & rank all live backends for this exact turn.
        let est_prompt_tokens: usize = request
            .messages
            .iter()
            .map(ChatMessage::estimated_tokens)
            .sum();
        let candidates = self.rank_live(spec, est_prompt_tokens).await?;
        if candidates.is_empty() {
            let profile = self.hardware_profile();
            return Err(Error::InsufficientResources(format!(
                "no live backend can serve '{}' (~{} MiB needed, {} MiB host RAM available)",
                spec.id,
                spec.estimated_memory_bytes() / (1024 * 1024),
                profile.available_memory_bytes / (1024 * 1024)
            )));
        }

        // 3. Execute on the highest-scoring backend, freely swapping to the next on runtime error.
        let mut last_err: Option<Error> = None;
        for candidate in candidates {
            let Some(backend) = self.find_backend(&candidate.backend_name) else {
                continue;
            };
            let effective_spec = self.resolve_effective_spec(spec, &candidate.effective_model_id);

            tracing::debug!(
                backend = %candidate.backend_name,
                score = candidate.score,
                target = %candidate.target,
                model = %effective_spec.id,
                rationale = %candidate.rationale,
                "live dynamic dispatch"
            );

            let attempt = async {
                self.ensure_loaded(&backend, &effective_spec).await?;
                backend
                    .generate(&effective_spec, request, on_chunk.clone())
                    .await
            }
            .await;

            match attempt {
                Ok(resp) => {
                    if let Ok(mut map) = self.telemetry.write() {
                        map.entry(candidate.backend_name.clone())
                            .or_default()
                            .record_success(resp.latency_ms, resp.usage.completion_tokens);
                    }
                    if let Ok(mut last) = self.last_placement.write() {
                        *last = Some(candidate.clone());
                    }
                    match resp.target {
                        ExecutionTarget::AwsBedrock | ExecutionTarget::AwsSageMaker => {
                            self.remote_requests.fetch_add(1, Ordering::Relaxed);
                        }
                        _ => {
                            self.local_requests.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    self.total_tokens_generated
                        .fetch_add(resp.usage.completion_tokens as u64, Ordering::Relaxed);
                    self.response_cache.put(&spec.id, request, &resp);
                    return Ok(resp);
                }
                Err(err) => {
                    tracing::warn!(
                        backend = %candidate.backend_name,
                        error = %err,
                        "backend failed; recording cooldown and dynamically swapping to next candidate"
                    );
                    if let Ok(mut map) = self.telemetry.write() {
                        map.entry(candidate.backend_name.clone())
                            .or_default()
                            .record_failure();
                    }
                    last_err = Some(err);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            Error::Engine(format!("all ranked backends failed for model '{}'", spec.id))
        }))
    }

    fn metrics(&self) -> EngineMetrics {
        let local = self.local_requests.load(Ordering::Relaxed);
        let remote = self.remote_requests.load(Ordering::Relaxed);
        let cache = self.cache_hits.load(Ordering::Relaxed);
        EngineMetrics {
            total_requests: local + remote + cache,
            local_requests: local,
            remote_requests: remote,
            cache_hits: cache,
            total_tokens_generated: self.total_tokens_generated.load(Ordering::Relaxed),
        }
    }
}
