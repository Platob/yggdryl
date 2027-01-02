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

    let aws_cfg = AwsConfig {
        enabled: true,
        access_key_id: Some("AKIA".to_string()),
        secret_access_key: Some("SECRET".to_string()),
        backend: AwsBackend::Bedrock,
        ..Default::default()
    };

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

    let aws_cfg = AwsConfig {
        enabled: true,
        access_key_id: Some("AKIA".to_string()),
        secret_access_key: Some("SECRET".to_string()),
        ..Default::default()
    };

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

#[tokio::test]
async fn tiered_expert_bank_safetensors_inspector_and_moe_router_protection_work() {
    use std::io::Cursor;
    use candle_core::quantized::{GgmlDType, QTensor, gguf_file};
    use candle_core::{Device, Tensor};
    use tempfile::TempDir;
    use yggdryl::agent::{SelfImprover, self_improve::is_protected_tensor};
    use yggdryl::engine::{ExpertResidency, TieredExpertBank, WeightRole};
    use yggdryl::memory::{ArrowMemoryConfig, ArrowMemoryStore};
    use yggdryl::model::{GgufHeaderSummary, SafetensorsHeaderSummary};
    use yggdryl::uri::{Lrl, URI, URL};

    let tmp = TempDir::new().expect("tempdir");

    // 1. Verify `SafetensorsHeaderSummary` parses 8-byte header length + JSON tensor map via zero-copy mmap.
    let st_header = serde_json::json!({
        "__metadata__": { "format": "pt", "architecture": "Qwen3MoeForCausalLM" },
        "model.embed_tokens.weight": { "dtype": "BF16", "shape": [151936, 2048], "data_offsets": [0, 128] },
        "model.layers.0.mlp.gate.weight": { "dtype": "BF16", "shape": [128, 2048], "data_offsets": [128, 192] },
        "model.layers.0.mlp.experts.3.up_proj.weight": { "dtype": "BF16", "shape": [768, 2048], "data_offsets": [192, 256] },
        "model.layers.11.self_attn.q_proj.weight": { "dtype": "BF16", "shape": [2048, 2048], "data_offsets": [256, 320] }
    });
    let st_json_bytes = serde_json::to_vec(&st_header).unwrap();
    let mut st_file = Vec::with_capacity(8 + st_json_bytes.len() + 320);
    st_file.extend_from_slice(&(st_json_bytes.len() as u64).to_le_bytes());
    st_file.extend_from_slice(&st_json_bytes);
    st_file.resize(8 + st_json_bytes.len() + 320, 0xAB);

    let st_path = tmp.path().join("model.safetensors");
    std::fs::write(&st_path, &st_file).unwrap();
    let st_url = URL::from_local_path(&st_path);
    let st_summary = SafetensorsHeaderSummary::inspect_url(&st_url).await.unwrap();
    assert_eq!(st_summary.tensor_count, 4);
    assert_eq!(st_summary.inferred_layers, 12);
    assert!(st_summary.is_moe);
    assert_eq!(st_summary.dtype_distribution.get("BF16"), Some(&4));
    assert_eq!(
        st_summary.metadata.get("architecture").map(String::as_str),
        Some("Qwen3MoeForCausalLM")
    );

    // 2. Verify `WeightRole::classify` and `is_protected_tensor` on MoE router gates & MTP heads.
    assert_eq!(
        WeightRole::classify("blk.4.ffn_gate_inp.weight"),
        WeightRole::MoeRouterGate
    );
    assert_eq!(
        WeightRole::classify("model.layers.2.mlp.gate.weight"),
        WeightRole::MoeRouterGate
    );
    assert_eq!(
        WeightRole::classify("blk.7.ffn_up.19.weight"),
        WeightRole::MoeRoutedExpert {
            layer: 7,
            expert: 19
        }
    );
    assert_eq!(
        WeightRole::classify("mtp.0.eh_proj.weight"),
        WeightRole::MtpHead
    );
    assert!(is_protected_tensor("blk.0.ffn_gate_inp.weight", &[8, 64]));
    assert!(is_protected_tensor("blk.0.shared_expert_gate.weight", &[1, 64]));
    assert!(is_protected_tensor("model.layers.0.mlp.gate.weight", &[128, 2048]));
    assert!(!is_protected_tensor("blk.0.ffn_gate.weight", &[256, 64]));

    // 3. Build a real synthetic sparse-MoE GGUF containing packed 3D expert tensors (`ffn_gate_exps`)
    //    across 2 layers (4 experts/layer) + router gates + embeddings!
    let emb = QTensor::quantize(
        &Tensor::from_vec(vec![0.25f32; 32 * 64], (32, 64), &Device::Cpu).unwrap(),
        GgmlDType::Q8_0,
    )
    .unwrap();
    let gate_inp0 = QTensor::quantize(
        &Tensor::from_vec(vec![0.5f32; 4 * 64], (4, 64), &Device::Cpu).unwrap(),
        GgmlDType::F32,
    )
    .unwrap();
    let gate_inp1 = QTensor::quantize(
        &Tensor::from_vec(vec![0.5f32; 4 * 64], (4, 64), &Device::Cpu).unwrap(),
        GgmlDType::F32,
    )
    .unwrap();
    let exps0_vals: Vec<f32> = (0..(4 * 64 * 64))
        .map(|i| ((i as f32) * 0.013).sin())
        .collect();
    let exps1_vals: Vec<f32> = (0..(4 * 64 * 64))
        .map(|i| ((i as f32) * 0.017).cos())
        .collect();
    let qt_exps0 = QTensor::quantize(
        &Tensor::from_vec(exps0_vals, (4, 64, 64), &Device::Cpu).unwrap(),
        GgmlDType::Q4_0,
    )
    .unwrap();
    let qt_exps1 = QTensor::quantize(
        &Tensor::from_vec(exps1_vals, (4, 64, 64), &Device::Cpu).unwrap(),
        GgmlDType::Q4_0,
    )
    .unwrap();

    let arch_val = gguf_file::Value::String("qwen3moe".to_string());
    let blocks_val = gguf_file::Value::U32(2);
    let exp_cnt_val = gguf_file::Value::U32(4);
    let exp_used_val = gguf_file::Value::U32(2);

    let mut gguf_cursor = Cursor::new(Vec::new());
    gguf_file::write(
        &mut gguf_cursor,
        &[
            ("general.architecture", &arch_val),
            ("qwen3moe.block_count", &blocks_val),
            ("qwen3moe.expert_count", &exp_cnt_val),
            ("qwen3moe.expert_used_count", &exp_used_val),
        ],
        &[
            ("token_embd.weight", &emb),
            ("blk.0.ffn_gate_inp.weight", &gate_inp0),
            ("blk.0.ffn_gate_exps.weight", &qt_exps0),
            ("blk.1.ffn_gate_inp.weight", &gate_inp1),
            ("blk.1.ffn_gate_exps.weight", &qt_exps1),
        ],
    )
    .unwrap();

    let moe_gguf_path = tmp.path().join("sparse_moe.gguf");
    std::fs::write(&moe_gguf_path, gguf_cursor.into_inner()).unwrap();
    let moe_url = URL::from_local_path(&moe_gguf_path);

    let header = GgufHeaderSummary::inspect_url(&moe_url).await.unwrap();
    assert_eq!(header.block_count, Some(2));
    assert_eq!(header.expert_count, Some(4));
    assert_eq!(header.expert_used_count, Some(2));

    let mut bank = TieredExpertBank::open_gguf_url(&moe_url, 64 * 1024, 2 * 1024)
        .await
        .unwrap();
    let routed_descs: Vec<_> = bank
        .descriptors()
        .iter()
        .filter(|d| matches!(d.role, WeightRole::MoeRoutedExpert { .. }))
        .collect();
    assert_eq!(routed_descs.len(), 8);
    assert!(routed_descs.iter().all(|d| d.residency == ExpertResidency::SsdMmap));
    assert!(bank.shared_pinned_bytes() > 0);

    bank.prefetcher_mut().observe_activation(0, &[1]);
    bank.prefetcher_mut().observe_activation(1, &[3]);
    let promoted = bank.observe_and_prefetch(0, &[1], 1);
    assert_eq!(promoted, 1, "Markov prefetcher must promote predicted (layer=1, expert=3) into HostRam");
    assert!(bank.host_ram_cached_bytes() > 0);

    let (_, faults_before) = bank.cache_telemetry();
    let slice_bytes = bank.fetch_expert_bytes(1, 3).unwrap();
    assert!(!slice_bytes.is_empty());
    let (hits_after, faults_after) = bank.cache_telemetry();
    assert_eq!(hits_after, 1);
    assert_eq!(faults_after, faults_before);

    let _ = bank.fetch_expert_bytes(0, 0).unwrap();
    let _ = bank.fetch_expert_bytes(0, 2).unwrap();
    let cached_peak = bank.host_ram_cached_bytes();
    let released = bank.release_running(2 * 1024);
    assert!(released > 0);
    assert!(bank.host_ram_cached_bytes() < cached_peak);

    // Close mmap cleanly before rewriting the MoE GGUF out-of-core on Windows!
    bank.close_mmap();

    let mem = Arc::new(
        ArrowMemoryStore::open(
            URI::from(Lrl::from_path(&tmp.path().join("mem.arrow"))),
            ArrowMemoryConfig::default(),
            None,
        )
        .await
        .unwrap(),
    );
    let registry = Arc::new(ModelRegistry::with_presets());
    let improver = SelfImprover::new(mem, registry);
    let rewritten_gguf_path = tmp.path().join("sparse_moe_rewritten.gguf");
    let rewritten_url = URL::from_local_path(&rewritten_gguf_path);
    let arrow_url = URL::from_local_path(&tmp.path().join("sparse_moe.arrow"));

    let rep = improver
        .rewrite_gguf_streaming_out_of_core(
            "moe-src",
            "moe-dst",
            &moe_url,
            None,
            &rewritten_url,
            &arrow_url,
            None,
            &yggdryl::agent::RefinementConfig::default(),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(rep.total_gguf_tensors, 5);
    let rewritten_summary = GgufHeaderSummary::inspect_url(&rewritten_url).await.unwrap();
    assert_eq!(
        rewritten_summary.dtype_distribution.get("F32"),
        Some(&2),
        "both blk.0 and blk.1 MoE router gate tensors (ffn_gate_inp) must remain protected F32"
    );
}

fn write_mini_runnable_llama_gguf(path: &std::path::Path, rope_context_len: u32) {
    use std::io::Cursor;
    use candle_core::quantized::{GgmlDType, QTensor, gguf_file};
    use candle_core::{Device, Tensor};

    let vocab_tokens: [&str; 32] = [
        "<unk>",
        "<s>",
        "</s>",
        "<|im_start|>",
        "<|im_end|>",
        "<|begin_of_text|>",
        "<|start_header_id|>",
        "<|end_header_id|>",
        "<|eot_id|>",
        "system",
        "user",
        "assistant",
        "hello",
        "world",
        "rust",
        "yggdryl",
        "tiered",
        "moe",
        "k",
        "v",
        "kv",
        "cache",
        "prefill",
        "chunk",
        "alpha",
        "beta",
        "gamma",
        "delta",
        "one",
        "two",
        "three",
        "<|custom_eos|>",
    ];

    let tok_values: Vec<gguf_file::Value> = vocab_tokens
        .iter()
        .map(|s| gguf_file::Value::String((*s).to_string()))
        .collect();
    let tok_types: Vec<gguf_file::Value> = (0..32)
        .map(|idx| {
            if idx <= 8 || idx == 31 {
                gguf_file::Value::I32(3)
            } else {
                gguf_file::Value::I32(1)
            }
        })
        .collect();
    let merges = vec![gguf_file::Value::String("k v".to_string())];

    let mk_f32_1d = |n: usize| -> QTensor {
        QTensor::quantize(
            &Tensor::from_vec(vec![1.0f32; n], (n,), &Device::Cpu).unwrap(),
            GgmlDType::F32,
        )
        .unwrap()
    };
    let mk_q4_2d = |rows: usize, cols: usize, seed: f32| -> QTensor {
        let vals: Vec<f32> = (0..(rows * cols))
            .map(|i| (((i as f32) * 0.029 + seed).sin()) * 0.15)
            .collect();
        QTensor::quantize(
            &Tensor::from_vec(vals, (rows, cols), &Device::Cpu).unwrap(),
            GgmlDType::Q4_0,
        )
        .unwrap()
    };
    let mk_q4_zero_2d = |rows: usize, cols: usize| -> QTensor {
        QTensor::quantize(
            &Tensor::from_vec(vec![0.0f32; rows * cols], (rows, cols), &Device::Cpu).unwrap(),
            GgmlDType::Q4_0,
        )
        .unwrap()
    };

    let mut emb_vals = vec![0.0f32; 32 * 64];
    for r in 0..32 {
        emb_vals[r * 64] = 1.0;
    }
    let qt_emb = QTensor::quantize(
        &Tensor::from_vec(emb_vals, (32, 64), &Device::Cpu).unwrap(),
        GgmlDType::Q8_0,
    )
    .unwrap();

    let mut out_vals = vec![0.0f32; 32 * 64];
    out_vals[14 * 64] = 1.0; // Row 14 = "rust"
    let qt_output = QTensor::quantize(
        &Tensor::from_vec(out_vals, (32, 64), &Device::Cpu).unwrap(),
        GgmlDType::Q8_0,
    )
    .unwrap();
    let qt_out_norm = mk_f32_1d(64);

    let mut block_tensors: Vec<(String, QTensor)> = Vec::new();
    for b in 0..2 {
        let s = (b as f32) * 0.5;
        block_tensors.push((format!("blk.{b}.attn_norm.weight"), mk_f32_1d(64)));
        block_tensors.push((format!("blk.{b}.attn_q.weight"), mk_q4_2d(64, 64, s + 0.2)));
        block_tensors.push((format!("blk.{b}.attn_k.weight"), mk_q4_2d(32, 64, s + 0.3)));
        block_tensors.push((format!("blk.{b}.attn_v.weight"), mk_q4_2d(32, 64, s + 0.4)));
        block_tensors.push((
            format!("blk.{b}.attn_output.weight"),
            mk_q4_zero_2d(64, 64),
        ));
        block_tensors.push((format!("blk.{b}.ffn_norm.weight"), mk_f32_1d(64)));
        block_tensors.push((
            format!("blk.{b}.ffn_gate.weight"),
            mk_q4_2d(128, 64, s + 0.6),
        ));
        block_tensors.push((
            format!("blk.{b}.ffn_down.weight"),
            mk_q4_zero_2d(64, 128),
        ));
        block_tensors.push((format!("blk.{b}.ffn_up.weight"), mk_q4_2d(128, 64, s + 0.8)));
    }

    let v_arch = gguf_file::Value::String("llama".to_string());
    let v_blocks = gguf_file::Value::U32(2);
    let v_emb = gguf_file::Value::U32(64);
    let v_heads = gguf_file::Value::U32(4);
    let v_kv_heads = gguf_file::Value::U32(2);
    let v_ff = gguf_file::Value::U32(128);
    let v_eps = gguf_file::Value::F32(1e-5);
    let v_rope_dim = gguf_file::Value::U32(16);
    let v_ctx = gguf_file::Value::U32(rope_context_len);
    let v_tok_model = gguf_file::Value::String("ascii_bpe".to_string());
    let v_tok_arr = gguf_file::Value::Array(tok_values);
    let v_type_arr = gguf_file::Value::Array(tok_types);
    let v_merges_arr = gguf_file::Value::Array(merges);
    let v_eos = gguf_file::Value::U32(31);

    let mut tensor_refs: Vec<(&str, &QTensor)> = vec![
        ("token_embd.weight", &qt_emb),
        ("output_norm.weight", &qt_out_norm),
        ("output.weight", &qt_output),
    ];
    for (name, qt) in &block_tensors {
        tensor_refs.push((name.as_str(), qt));
    }

    let mut out = Cursor::new(Vec::new());
    gguf_file::write(
        &mut out,
        &[
            ("general.architecture", &v_arch),
            ("llama.block_count", &v_blocks),
            ("llama.embedding_length", &v_emb),
            ("llama.attention.head_count", &v_heads),
            ("llama.attention.head_count_kv", &v_kv_heads),
            ("llama.feed_forward_length", &v_ff),
            ("llama.attention.layer_norm_rms_epsilon", &v_eps),
            ("llama.rope.dimension_count", &v_rope_dim),
            ("llama.context_length", &v_ctx),
            ("tokenizer.ggml.model", &v_tok_model),
            ("tokenizer.ggml.tokens", &v_tok_arr),
            ("tokenizer.ggml.token_type", &v_type_arr),
            ("tokenizer.ggml.merges", &v_merges_arr),
            ("tokenizer.ggml.eos_token_id", &v_eos),
        ],
        &tensor_refs,
    )
    .unwrap();
    std::fs::write(path, out.into_inner()).unwrap();
}

#[tokio::test]
async fn speculative_drafter_local_engine_gguf_tokenizer_chunked_prefill_prefix_kv_and_agent_compaction() {
    use tempfile::TempDir;
    use yggdryl::agent::{AgentKind, AgentManager, AgentMode, BaseAgent, MoeRouter, ReflectionHub, SelfImprover};
    use yggdryl::engine::{
        BaseSpeculativeDrafter, EngineSupervisor, LocalEngine, PromptLookupDrafter,
        SpeculativeVerifyStats,
    };
    use yggdryl::hardware::DeviceTopology;
    use yggdryl::llm::format_prompt;
    use yggdryl::memory::{ArrowMemoryConfig, ArrowMemoryStore, DramConfig, DramPool, MemoryLimits};
    use yggdryl::model::{
        ModelCapabilities, ModelFamily, ModelLocation, ModelPrecision, SpeculativeMethod,
    };
    use yggdryl::source::SourceRouter;
    use yggdryl::uri::{Lrl, URI};

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;

    // 1. PromptLookupDrafter proposes zero-VRAM N-gram continuations and tracks verification speedup.
    let drafter = PromptLookupDrafter::new(4, 2, 4);
    assert_eq!(drafter.method(), SpeculativeMethod::PromptLookup);
    let history = vec![7, 10, 20, 30, 40, 50, 60, 99, 10, 20, 30];
    let drafted = drafter.draft_tokens(&history, 4);
    assert_eq!(drafted, vec![40, 50, 60, 99]);

    let mut stats = SpeculativeVerifyStats::default();
    let (emitted, accepted) =
        PromptLookupDrafter::verify_draft_round(&drafted, &[40, 50, 60, 88, 12], &mut stats);
    assert_eq!(accepted, 3);
    assert_eq!(emitted, vec![40, 50, 60, 88]);
    assert!((stats.acceptance_rate() - 0.75).abs() < 1e-6);
    assert!((stats.effective_speedup() - 4.0).abs() < 1e-6);

    // 2. Prompt templates for modern dense & MoE families format turns cleanly.
    let sample_turns = vec![
        ChatMessage::system("Be concise."),
        ChatMessage::user("Query table"),
        ChatMessage::assistant("Running SQL"),
        ChatMessage::tool("sql", "42 rows"),
    ];
    let mixtral_p = format_prompt(&ModelFamily::Mixtral, &sample_turns);
    assert!(mixtral_p.contains("[INST] Be concise.\n\nQuery table [/INST]"));
    assert!(mixtral_p.contains("[Tool Result: sql]"));
    let gemma_p = format_prompt(&ModelFamily::Gemma, &sample_turns);
    assert!(gemma_p.contains("<start_of_turn>user\nBe concise.\n\nQuery table<end_of_turn>"));
    assert!(gemma_p.ends_with("<start_of_turn>model\n"));
    let deepseek_p = format_prompt(&ModelFamily::DeepSeek, &sample_turns);
    assert!(deepseek_p.starts_with("<｜begin▁of▁sentence｜>Be concise.<｜User｜>Query table"));
    let qwen3_p = format_prompt(&ModelFamily::Qwen3Moe, &sample_turns);
    assert!(qwen3_p.contains("<|im_start|>system\nBe concise.<|im_end|>"));

    // 3. LocalEngine + EngineSupervisor: standalone `.gguf` WITHOUT `tokenizer.json`, indexed `TieredExpertBank`,
    //    `speculative_stats()`, micro-batch chunked prefill (`chunk=3`), shared prefix KV continuation,
    //    `flex_idle_kv`, `MemoryLimits`, `set_active_devices`, and `ContextLengthExceeded` guard!
    let tmp = TempDir::new().expect("tempdir");
    let gguf_path = tmp.path().join("mini_standalone.gguf");
    write_mini_runnable_llama_gguf(&gguf_path, 256);

    let spec = ModelSpec {
        id: "mini-standalone-q4".to_string(),
        display_name: "Mini Standalone GGUF".to_string(),
        family: ModelFamily::SmolLm,
        precision: ModelPrecision::Q4_0,
        params_millions: 1,
        location: ModelLocation::Local {
            weights_path: gguf_path.clone(),
            tokenizer_path: None,
        },
        cloud_fallback_id: None,
        capabilities: ModelCapabilities {
            chat: true,
            streaming: true,
            tool_calling: true,
            context_length: 128,
        },
    };
    let artifact = ModelArtifact {
        spec: spec.clone(),
        weights_path: Some(gguf_path),
        tokenizer_path: None,
        from_cache: true,
    };

    let topo = DeviceTopology::synthetic_cpu_only(8 * GIB, 6 * GIB, 48.0, 128 * GIB, 4.0);
    let supervisor = Arc::new(EngineSupervisor::with_topology(topo));
    supervisor.set_memory_limits(MemoryLimits {
        ram_max_bytes: Some(4 * GIB),
        ..Default::default()
    });
    assert_eq!(supervisor.topology().host_ram_available_bytes(), 4 * GIB);
    supervisor.reset_memory_limits(None);
    assert_eq!(supervisor.topology().host_ram_available_bytes(), 6 * GIB);

    let local_engine =
        LocalEngine::with_supervisor(2, Arc::clone(&supervisor)).with_prefill_chunk_size(3);

    let loaded = local_engine
        .load_model(&artifact)
        .await
        .expect("standalone GGUF must load using embedded tokenizer metadata");
    assert_eq!(loaded.model_id, "mini-standalone-q4");
    assert!(
        local_engine.expert_bank("mini-standalone-q4").await.is_some(),
        "LocalEngine must index TieredExpertBank slice descriptors for loaded GGUF models"
    );

    let turn1_msgs = vec![
        ChatMessage::system("rust yggdryl"),
        ChatMessage::user("hello world k v rust"),
    ];
    let req1 = GenerationRequest::new(turn1_msgs.clone())
        .with_config(GenerationConfig::deterministic(1));
    let resp1 = local_engine.generate(&spec, &req1, None).await.expect("turn 1");
    assert!(!resp1.content.is_empty());
    assert!(resp1.usage.prompt_tokens > 3);
    assert_eq!(local_engine.prefix_cache_stats().0, 0);

    // Turn 2: multi-turn continuation shares Turn 1's entire cached KV prefix and exercises speculative lookup!
    let mut turn2_msgs = turn1_msgs;
    turn2_msgs.push(ChatMessage::assistant(resp1.content.clone()));
    turn2_msgs.push(ChatMessage::user("hello world k v"));
    let req2 = GenerationRequest::new(turn2_msgs).with_config(GenerationConfig::deterministic(3));
    let resp2 = local_engine.generate(&spec, &req2, None).await.expect("turn 2");
    assert_eq!(resp2.usage.completion_tokens, 3);
    let (hits, saved_tokens) = local_engine.prefix_cache_stats();
    assert_eq!(
        hits, 1,
        "Turn 2 must hit shared prefix KV cache continuation without full re-prefill"
    );
    assert!(saved_tokens >= resp1.usage.prompt_tokens as u64);
    let _spec_stats = local_engine.speculative_stats();

    let released_toks = local_engine.flex_idle_kv(Some("mini-standalone-q4")).await;
    assert!(released_toks > 0);

    // Oversized prompt (>= served_context_tokens = 128) returns typed `Error::ContextLengthExceeded` cleanly!
    let huge_words = ["hello world rust yggdryl tiered moe cache"; 20].join(" ");
    let huge_req = GenerationRequest::new(vec![ChatMessage::user(huge_words)])
        .with_config(GenerationConfig::deterministic(4));
    let err = local_engine
        .generate(&spec, &huge_req, None)
        .await
        .expect_err("prompt exceeding served_context_tokens must return ContextLengthExceeded");
    assert!(matches!(
        err,
        Error::ContextLengthExceeded {
            served_context_tokens: 128,
            ..
        }
    ));

    // Tight-budget LocalEngine automatically evicts LRU idle resident models to admit a newly requested model!
    let tight_topo = DeviceTopology::synthetic_cpu_only(120 * MIB, 90 * MIB, 32.0, 16 * GIB, 3.0);
    let tight_engine =
        LocalEngine::with_supervisor(1, Arc::new(EngineSupervisor::with_topology(tight_topo)));
    let _ = tight_engine.load_model(&artifact).await.expect("load first");
    assert_eq!(tight_engine.loaded_models().await.len(), 1);

    let mut second_artifact = artifact.clone();
    second_artifact.spec.id = "mini-standalone-second-q4".to_string();
    let _ = tight_engine
        .load_model(&second_artifact)
        .await
        .expect("loading second model under 90 MiB budget must auto-evict first idle model");
    let loaded_ids: Vec<String> = tight_engine
        .loaded_models()
        .await
        .into_iter()
        .map(|m| m.model_id)
        .collect();
    assert_eq!(loaded_ids, vec!["mini-standalone-second-q4".to_string()]);

    // 4. Agent synthesizes `[Compacted History Summary]` and scales context to topology natively.
    struct FastMockEngine;
    #[async_trait]
    impl BaseEngine for FastMockEngine {
        fn name(&self) -> &str {
            "fast-mock"
        }
        fn kind(&self) -> EngineKind {
            EngineKind::Local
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
                target: ExecutionTarget::LocalCpu,
                memory_bytes: 1024,
                threads: 1,
            })
        }
        async fn unload_model(&self, _model_id: &str) -> Result<()> {
            Ok(())
        }
        async fn loaded_models(&self) -> Vec<LoadedModel> {
            Vec::new()
        }
        async fn generate(
            &self,
            spec: &ModelSpec,
            _request: &GenerationRequest,
            _on_chunk: Option<StreamCallback>,
        ) -> Result<GenerationResponse> {
            Ok(GenerationResponse {
                content: "Acknowledged architectural detail for Yggdryl 3-tier inference."
                    .to_string(),
                model_id: spec.id.clone(),
                target: ExecutionTarget::LocalCpu,
                finish_reason: FinishReason::Stop,
                usage: TokenUsage::new(24, 12),
                latency_ms: 2,
                cached: false,
            })
        }
        fn metrics(&self) -> EngineMetrics {
            EngineMetrics::default()
        }
    }

    let workstation_profile = HardwareProfile {
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        cpu_brand: "Test Workstation".to_string(),
        physical_cores: 8,
        logical_cores: 16,
        total_memory_bytes: 32 * GIB,
        available_memory_bytes: 24 * GIB,
        accelerator: AcceleratorKind::Cuda,
        gpu_vram_bytes: Some(24 * GIB),
        tier: ComputeTier::Server,
    };
    let probe = Arc::new(StaticProbe::new(workstation_profile));
    let registry = Arc::new(ModelRegistry::with_presets());
    let dram = Arc::new(
        DramPool::open(
            DramConfig {
                dram_dir: tmp.path().join("dram"),
                ..Default::default()
            },
            probe.clone(),
        )
        .unwrap(),
    );
    let global_mem = Arc::new(
        ArrowMemoryStore::open_sync(
            URI::from(Lrl::from_path(&tmp.path().join("global.arrow"))),
            ArrowMemoryConfig::default(),
            Some(Arc::clone(&dram)),
        )
        .unwrap(),
    );
    let mgr = AgentManager::open(
        URI::from(Lrl::from_path(&tmp.path().join("agents"))),
        Arc::new(FastMockEngine),
        registry,
        probe,
        dram,
        Arc::new(MoeRouter::with_defaults()),
        Arc::new(SelfImprover::new(
            global_mem,
            Arc::new(ModelRegistry::with_presets()),
        )),
        Arc::new(SourceRouter::new(vec![])),
        Arc::new(ReflectionHub::default()),
        ArrowMemoryConfig::default(),
        GenerationConfig::default(),
        "You are Yggdryl.".to_string(),
        140,
        vec![],
        "smollm2-135m-q4",
    )
    .unwrap();

    let agent = mgr
        .create_agent("compact-lab", Some("smollm2-135m-q4"), None, AgentKind::Custom)
        .await
        .unwrap();
    agent.set_mode(AgentMode::Autonomous);

    for idx in 0..12 {
        let _ = agent
            .respond(&format!(
                "Turn {idx}: Design Yggdryl MemoryLedger step {idx} for sparse MoE expert streaming across NVMe SSD, Host DRAM, and Device VRAM with power-of-two KV cache quantization negotiation, Markov/EMA expert prefetching, and chunked prefill safety guards."
            ))
            .await
            .unwrap();
    }
    let hist = agent.history().await;
    assert!(
        hist.first()
            .map(|m| m.content.starts_with("[Compacted History Summary]"))
            .unwrap_or(false),
        "compacted history must retain a leading [Compacted History Summary] note instead of silently dropping early context"
    );

    let scaled_ctx = agent.scale_context_to_topology(Some(&DeviceTopology::synthetic_discrete_gpu(
        "RTX 4090",
        24 * GIB,
        936.0,
        64 * GIB,
        56 * GIB,
        90.0,
        24.0,
        1024 * GIB,
        7.0,
    )));
    assert!(scaled_ctx >= 1536);
}
