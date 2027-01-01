//! Isolated tests for `yggdryl::engine` (live auto-adaptive `Engine` pool, free swapping, caching, circuit-breaker recovery).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;

use yggdryl::aws::{AwsBackend, AwsConfig};
use yggdryl::cache::ResponseCache;
use yggdryl::config::{OptimizationGoal, SchedulerConfig};
use yggdryl::engine::{
    BaseEngine, Engine, EngineKind, EngineMetrics, EngineStatus, ExecutionTarget, LoadedModel,
    StreamCallback,
};
use yggdryl::error::{Error, Result};
use yggdryl::hardware::{AcceleratorKind, ComputeTier, HardwareProfile, Scheduler, StaticProbe};
use yggdryl::llm::{
    ChatMessage, FinishReason, GenerationConfig, GenerationRequest, GenerationResponse, TokenUsage,
};
use yggdryl::model::{BaseModel, ModelArtifact, ModelPresets, ModelRegistry, ModelSpec};
use yggdryl::source::{BaseSource, ProgressCallback, RemoteModelInfo, SourceKind, SourceQuery};

struct StubSource;

#[async_trait]
impl BaseSource for StubSource {
    fn kind(&self) -> SourceKind {
        SourceKind::Hf
    }
    fn name(&self) -> &str {
        "stub"
    }
    fn supports(&self, _spec: &ModelSpec) -> bool {
        true
    }
    async fn resolve(
        &self,
        spec: &ModelSpec,
        _progress: Option<ProgressCallback>,
    ) -> Result<ModelArtifact> {
        Ok(ModelArtifact {
            spec: spec.clone(),
            weights_path: Some("stub.gguf".into()),
            tokenizer_path: Some("stub.json".into()),
            from_cache: true,
        })
    }
    async fn search(&self, _query: &SourceQuery) -> Result<Vec<RemoteModelInfo>> {
        Ok(vec![])
    }
}

struct StubBackend {
    kind: EngineKind,
    target: ExecutionTarget,
    name: String,
    fail: AtomicBool,
    calls: AtomicU64,
}

impl StubBackend {
    fn new(kind: EngineKind, target: ExecutionTarget, name: &str, fail: bool) -> Self {
        Self {
            kind,
            target,
            name: name.to_string(),
            fail: AtomicBool::new(fail),
            calls: AtomicU64::new(0),
        }
    }
}

#[async_trait]
impl BaseEngine for StubBackend {
    fn kind(&self) -> EngineKind {
        self.kind
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn status(&self) -> EngineStatus {
        EngineStatus::Ready
    }
    fn supports_model(&self, _spec: &ModelSpec) -> bool {
        true
    }
    async fn load_model(&self, artifact: &ModelArtifact) -> Result<LoadedModel> {
        Ok(LoadedModel {
            model_id: artifact.spec.id.clone(),
            target: self.target,
            memory_bytes: 0,
            threads: 1,
        })
    }
    async fn unload_model(&self, _model_id: &str) -> Result<()> {
        Ok(())
    }
    async fn loaded_models(&self) -> Vec<LoadedModel> {
        vec![]
    }
    async fn generate(
        &self,
        spec: &ModelSpec,
        _request: &GenerationRequest,
        _on_chunk: Option<StreamCallback>,
    ) -> Result<GenerationResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err(Error::Engine(format!("simulated failure on {}", self.name)));
        }
        Ok(GenerationResponse {
            content: format!("{}:{}", self.name, spec.id),
            model_id: spec.id.clone(),
            target: self.target,
            finish_reason: FinishReason::Stop,
            usage: TokenUsage::new(5, 7),
            latency_ms: 10,
            cached: false,
        })
    }
    fn metrics(&self) -> EngineMetrics {
        EngineMetrics::default()
    }
}

fn hw_profile(avail_gib: u64) -> HardwareProfile {
    const GIB: u64 = 1024 * 1024 * 1024;
    HardwareProfile {
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        cpu_brand: "Test".to_string(),
        physical_cores: 4,
        logical_cores: 8,
        total_memory_bytes: (avail_gib + 2) * GIB,
        available_memory_bytes: avail_gib * GIB,
        accelerator: AcceleratorKind::CpuOnly,
        gpu_vram_bytes: None,
        tier: ComputeTier::Laptop,
    }
}

#[tokio::test]
async fn live_engine_swaps_freely_between_local_cache_and_aws_based_on_model_and_goal() {
    let local = Arc::new(StubBackend::new(
        EngineKind::Local,
        ExecutionTarget::LocalCpu,
        "local",
        false,
    ));
    let aws = Arc::new(StubBackend::new(
        EngineKind::Aws,
        ExecutionTarget::AwsBedrock,
        "aws",
        false,
    ));

    let mut aws_cfg = AwsConfig::default();
    aws_cfg.enabled = true;
    aws_cfg.access_key_id = Some("AKIA".to_string());
    aws_cfg.secret_access_key = Some("SECRET".to_string());
    aws_cfg.backend = AwsBackend::Bedrock;

    let scheduler = Scheduler::new(
        Arc::new(StaticProbe::new(hw_profile(2))),
        SchedulerConfig::default(),
        aws_cfg,
    );

    let engine = Engine::new(
        vec![
            Arc::clone(&local) as Arc<dyn BaseEngine>,
            Arc::clone(&aws) as Arc<dyn BaseEngine>,
        ],
        Arc::new(StubSource),
        Arc::new(ModelRegistry::with_presets()),
        scheduler,
        Arc::new(ResponseCache::new(32, 300)),
    );

    let light = ModelPresets::smollm2_135m_q4();
    let req = GenerationRequest::new(vec![ChatMessage::user("hello")])
        .with_config(GenerationConfig::deterministic(16));

    // 1. Lightweight model -> dynamically runs on local CPU.
    let r1 = engine.generate(light.spec(), &req, None).await.expect("r1");
    assert_eq!(r1.target, ExecutionTarget::LocalCpu);
    assert!(!r1.cached);
    assert_eq!(local.calls.load(Ordering::SeqCst), 1);

    // 2. Identical prompt -> instant ResponseCache hit.
    let r2 = engine.generate(light.spec(), &req, None).await.expect("r2");
    assert!(r2.cached);
    assert_eq!(r2.target, ExecutionTarget::LocalCache);

    // 3. Large 8B model exceeds 2 GiB host RAM -> freely swaps to AWS Bedrock!
    let heavy = ModelPresets::llama3_8b_q4();
    let r3 = engine.generate(heavy.spec(), &req, None).await.expect("r3");
    assert_eq!(r3.target, ExecutionTarget::AwsBedrock);
    assert_eq!(r3.content, "aws:aws-claude-sonnet");
    assert_eq!(aws.calls.load(Ordering::SeqCst), 1);

    // 4. Changing live optimization goal to MaxQuality swaps even the light model to AWS on a new prompt!
    engine.set_goal(OptimizationGoal::MaxQuality);
    let req2 = GenerationRequest::new(vec![ChatMessage::user("deep reasoning prompt")]);
    let r4 = engine.generate(light.spec(), &req2, None).await.expect("r4");
    assert_eq!(r4.target, ExecutionTarget::AwsBedrock);
    assert_eq!(aws.calls.load(Ordering::SeqCst), 2);

    // 5. Live telemetry reflects EMA stats for both backends.
    let snaps = engine.live_snapshots().await;
    assert_eq!(snaps.len(), 2);
    assert!(snaps.iter().all(|s| s.ema_latency_ms.is_some()));
}

#[tokio::test]
async fn live_engine_cools_down_failing_backend_and_swaps_automatically() {
    let failing_local = Arc::new(StubBackend::new(
        EngineKind::Local,
        ExecutionTarget::LocalCpu,
        "local",
        true,
    ));
    let aws = Arc::new(StubBackend::new(
        EngineKind::Aws,
        ExecutionTarget::AwsBedrock,
        "aws",
        false,
    ));

    let mut aws_cfg = AwsConfig::default();
    aws_cfg.enabled = true;
    aws_cfg.access_key_id = Some("AKIA".to_string());
    aws_cfg.secret_access_key = Some("SECRET".to_string());

    let scheduler = Scheduler::new(
        Arc::new(StaticProbe::new(hw_profile(12))),
        SchedulerConfig::default(),
        aws_cfg,
    );

    let engine = Engine::new(
        vec![
            Arc::clone(&failing_local) as Arc<dyn BaseEngine>,
            Arc::clone(&aws) as Arc<dyn BaseEngine>,
        ],
        Arc::new(StubSource),
        Arc::new(ModelRegistry::with_presets()),
        scheduler,
        Arc::new(ResponseCache::new(16, 300)),
    );

    let light = ModelPresets::smollm2_135m_q4();
    let req1 = GenerationRequest::new(vec![ChatMessage::user("turn 1")]);
    let resp1 = engine.generate(light.spec(), &req1, None).await.expect("swap");
    assert_eq!(resp1.target, ExecutionTarget::AwsBedrock);
    assert_eq!(failing_local.calls.load(Ordering::SeqCst), 1);

    // Next turn immediately prefers AWS while local is in cooldown (0 extra wasted calls to failing local!).
    let req2 = GenerationRequest::new(vec![ChatMessage::user("turn 2")]);
    let resp2 = engine.generate(light.spec(), &req2, None).await.expect("cooldown");
    assert_eq!(resp2.target, ExecutionTarget::AwsBedrock);
    assert_eq!(failing_local.calls.load(Ordering::SeqCst), 1);
    assert_eq!(aws.calls.load(Ordering::SeqCst), 2);
}
