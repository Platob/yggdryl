//! Isolated tests for Mixture-of-Experts (`MoeRouter`) and Self-Improvement model
//! vector refinement & weight shrinking (`SelfImprover`), stored via generic `URL`s
//! (local `.cache/yggdryl/ai` first and streaming export to any destination `URL`).

use std::sync::Arc;

use tempfile::TempDir;

use yggdryl::agent::{
    MoeRouter, QuantBits, RefinementConfig, SelfImprover,
    self_improve::dequantize_refined_tensor,
};
use yggdryl::hardware::{AcceleratorKind, ComputeTier, HardwareProfile, StaticProbe};
use yggdryl::memory::{
    ArrowMemoryConfig, ArrowMemoryStore, ContextCategory, DramConfig, DramPool, cosine_similarity,
};
use yggdryl::model::ModelRegistry;
use yggdryl::uri::{BaseURI, Lrl, Mrl, StreamBatchConfig, URI, URL};

#[tokio::test]
async fn moe_router_categorizes_selects_models_warms_memory_and_tracks_telemetry() {
    let tmp = TempDir::new().unwrap();
    let probe = Arc::new(StaticProbe::new(HardwareProfile {
        os: "windows".to_string(),
        arch: "x86_64".to_string(),
        cpu_brand: "Test Ryzen".to_string(),
        physical_cores: 6,
        logical_cores: 12,
        total_memory_bytes: 24 * 1024 * 1024 * 1024,
        available_memory_bytes: 12 * 1024 * 1024 * 1024,
        accelerator: AcceleratorKind::CpuOnly,
        gpu_vram_bytes: None,
        tier: ComputeTier::Workstation,
    }));

    let dram = Arc::new(
        DramPool::open(
            DramConfig {
                dram_dir: tmp.path().join("dram"),
                ..DramConfig::default()
            },
            probe,
        )
        .unwrap(),
    );
    let mem = Arc::new(
        ArrowMemoryStore::open(
            URI::from(Lrl::from_path(&tmp.path().join("ai").join("moe.arrow"))),
            ArrowMemoryConfig::default(),
            Some(Arc::clone(&dram)),
        )
        .await
        .unwrap(),
    );
    mem.remember(
        "Use `Result<T>` and `BaseURI` trait for Rust URI abstractions",
        Some(ContextCategory::Coding),
        0.95,
        None,
    )
    .await
    .unwrap();

    let registry = ModelRegistry::with_presets();
    let moe = MoeRouter::with_defaults();

    // Coding prompt -> routes to `code_architect`, picks `qwen2.5-0.5b-q4`, recalls Coding memory, warms DRAM
    let decision = moe
        .route(
            "Write a Rust struct and impl trait fn for URI parsing",
            "smollm2-135m-q4",
            &registry,
            12 * 1024 * 1024 * 1024,
            false,
            Some(&mem),
            Some(&dram),
        )
        .await;
    assert_eq!(decision.category, ContextCategory::Coding);
    assert_eq!(decision.expert.name, "code_architect");
    assert_eq!(decision.selected_model_id, "qwen2.5-0.5b-q4");
    assert_eq!(decision.recalled_memories.len(), 1);
    assert!(dram.get_mmap("moe_ctx_coding").await.unwrap().is_some());

    // Low-RAM host -> automatically picks lightweight `smollm2-135m-q4` for Knowledge
    let constrained = moe
        .route(
            "What is the capital of France?",
            "smollm2-135m-q4",
            &registry,
            300 * 1024 * 1024,
            false,
            Some(&mem),
            None,
        )
        .await;
    assert_eq!(constrained.category, ContextCategory::Knowledge);
    assert_eq!(constrained.selected_model_id, "smollm2-135m-q4");

    // Telemetry tracking
    moe.record_outcome(ContextCategory::Coding, 120, 48, 0.92);
    let snap = moe
        .snapshots()
        .into_iter()
        .find(|s| s.profile.category == ContextCategory::Coding)
        .unwrap();
    assert_eq!(snap.telemetry.requests, 1);
    assert_eq!(snap.telemetry.total_tokens, 48);
    assert!((snap.telemetry.ema_quality - 0.92).abs() < 1e-4);
}

#[tokio::test]
async fn self_improver_refines_shrinks_vectors_stores_arrow_url_and_exports() {
    let tmp = TempDir::new().unwrap();
    let mem = Arc::new(
        ArrowMemoryStore::open(
            URI::from(Lrl::from_path(&tmp.path().join("ai").join("self.arrow"))),
            ArrowMemoryConfig::default(),
            None,
        )
        .await
        .unwrap(),
    );
    let registry = Arc::new(ModelRegistry::with_presets());
    let improver = SelfImprover::new(Arc::clone(&mem), Arc::clone(&registry));

    // Synthesize realistic transformer weight vectors (mix of salient weights + near-zero dead weights)
    let mut layer0 = Vec::with_capacity(4096);
    let mut layer1 = Vec::with_capacity(4096);
    for i in 0..4096 {
        let angle = (i as f32) * 0.037;
        let v0 = if i % 7 == 0 { 0.001 * angle.sin() } else { angle.sin() * 0.8 };
        let v1 = if i % 5 == 0 { 0.0005 * angle.cos() } else { angle.cos() * 0.65 };
        layer0.push(v0);
        layer1.push(v1);
    }

    let source_url = URL::from_local_path(&tmp.path().join("base.gguf"));
    let target_url = URL::from_local_path(&tmp.path().join("ai").join("models").join("demo-refined.arrow"));

    let cfg = RefinementConfig {
        prune_threshold: 0.02,
        outlier_sigma_clip: 3.5,
        residual_gain: 0.02,
        quant_bits: QuantBits::Q4,
        block_size: 32,
        max_tensors: 8,
        stream_batch: StreamBatchConfig::small(),
        ..RefinementConfig::default()
    };

    let report = improver
        .refine_vectors_to_url(
            "demo-tiny",
            &source_url,
            &target_url,
            &[
                ("blk.0.attn_q.weight", layer0.as_slice()),
                ("blk.1.ffn_gate.weight", layer1.as_slice()),
            ],
            &cfg,
        )
        .await
        .unwrap();

    assert_eq!(report.tensors_refined, 2);
    assert_eq!(report.original_f32_bytes, (4096 * 2 * 4) as u64);
    assert!(
        report.compression_ratio > 3.5,
        "Q4 Arrow refined model must shrink significantly (got {:.2}x)",
        report.compression_ratio
    );
    assert!(
        report.mean_cosine_similarity > 0.985,
        "refined vectors must preserve high fidelity (got {:.4})",
        report.mean_cosine_similarity
    );
    assert!(report.mean_sparsity > 0.10, "magnitude pruning should prune dead weights");
    assert!(target_url.exists().await.unwrap());

    // Refined model is auto-registered in ModelRegistry & logged in Arrow AI memory
    assert!(registry.get("demo-tiny-refined").is_ok());
    let lessons = mem.recall("Refined demo-tiny", Some(ContextCategory::SelfImprovement), 3);
    assert!(!lessons.is_empty());

    // Reload via generic URL::read_mmap and verify dequantized vector fidelity
    let reloaded = SelfImprover::load_refined_model(&target_url).await.unwrap();
    assert_eq!(reloaded.len(), 2);
    let restored0 = dequantize_refined_tensor(&reloaded[0]).unwrap();
    assert_eq!(restored0.len(), layer0.len());
    assert!(cosine_similarity(&layer0, &restored0) > 0.985);

    // Export locally refined model via generic URL streaming (`read_stream` -> `write_stream`) to RAM URL
    // (same code path works seamlessly for AWS `URL::Arl("s3://bucket/models/demo-refined.arrow")`)
    let export_url = URL::Mrl(Mrl::new("exported_models", "demo-refined.arrow").unwrap());
    let exported_bytes = improver
        .export_model_url(&target_url, &export_url, &StreamBatchConfig::small())
        .await
        .unwrap();
    assert_eq!(exported_bytes, report.refined_bytes);
    assert_eq!(
        export_url.read_bytes().await.unwrap(),
        target_url.read_bytes().await.unwrap()
    );
    assert!(export_url.delete().await.unwrap());
}

#[tokio::test]
async fn unified_config_persists_via_url_and_supports_dot_key_editing() {
    use yggdryl::agent::RefinementPreset;
    use yggdryl::config::{Config, OptimizationGoal};

    let tmp = TempDir::new().unwrap();
    let cfg_url = URL::from_local_path(&tmp.path().join("yggdryl-config.json"));

    let mut cfg = Config::default();
    assert!(cfg.set_field("scheduler.goal", "low_latency").is_ok());
    assert!(cfg.set_field("generation.temperature", "0.25").is_ok());
    assert!(cfg.set_field("generation.max_tokens", "512").is_ok());
    assert!(cfg.set_field("refinement.preset", "compact").is_ok());
    assert!(cfg.set_field("refinement.prune_threshold", "0.03").is_ok());
    assert!(cfg.set_field("dram.ram_soft_ratio", "0.65").is_ok());

    cfg.save_to_url(&cfg_url).await.unwrap();
    let loaded = Config::load_from_url(&cfg_url).await.unwrap();

    assert_eq!(loaded.scheduler.goal, OptimizationGoal::LowLatency);
    assert!((loaded.generation.temperature - 0.25).abs() < 1e-6);
    assert_eq!(loaded.generation.max_tokens, 512);
    assert_eq!(loaded.refinement.preset, RefinementPreset::Compact);
    assert_eq!(loaded.refinement.quant_bits, QuantBits::Q3K);
    assert!((loaded.refinement.prune_threshold - 0.03).abs() < 1e-6);
    assert!((loaded.dram.ram_soft_ratio - 0.65).abs() < 1e-6);
}

#[tokio::test]
async fn self_improver_rewrites_shrinks_runnable_gguf_with_embedded_project_knowledge() {
    use std::io::Cursor;
    use candle_core::quantized::{GgmlDType, QTensor, gguf_file};
    use candle_core::{Device, Tensor};
    use yggdryl::agent::{RefinementPreset, YggdrylProjectProfile};

    let tmp = TempDir::new().unwrap();
    let mem = Arc::new(
        ArrowMemoryStore::open(
            URI::from(Lrl::from_path(&tmp.path().join("ai").join("gguf_mem.arrow"))),
            ArrowMemoryConfig::default(),
            None,
        )
        .await
        .unwrap(),
    );
    let registry = Arc::new(ModelRegistry::with_presets());
    let moe = MoeRouter::with_defaults();
    let improver = SelfImprover::new(Arc::clone(&mem), Arc::clone(&registry));

    // Create a valid synthetic F32 GGUF with a norm layer (sensitive), embedding layer, and FFN layer
    let norm_vals: Vec<f32> = (0..64).map(|i| 1.0 + (i as f32) * 0.001).collect();
    let emb_vals: Vec<f32> = (0..16 * 64)
        .map(|i| ((i as f32) * 0.07).sin() * 0.5)
        .collect();
    let ffn_vals: Vec<f32> = (0..64 * 256)
        .map(|i| {
            if i % 8 == 0 {
                0.0005
            } else {
                ((i as f32) * 0.03).cos() * 0.7
            }
        })
        .collect();

    let qt_norm = QTensor::quantize(
        &Tensor::from_vec(norm_vals, (64,), &Device::Cpu).unwrap(),
        GgmlDType::F32,
    )
    .unwrap();
    let qt_emb = QTensor::quantize(
        &Tensor::from_vec(emb_vals, (16, 64), &Device::Cpu).unwrap(),
        GgmlDType::F32,
    )
    .unwrap();
    let qt_ffn = QTensor::quantize(
        &Tensor::from_vec(ffn_vals, (64, 256), &Device::Cpu).unwrap(),
        GgmlDType::F32,
    )
    .unwrap();

    let arch_val = gguf_file::Value::String("llama".to_string());
    let mut raw_gguf = Cursor::new(Vec::new());
    gguf_file::write(
        &mut raw_gguf,
        &[("general.architecture", &arch_val)],
        &[
            ("blk.0.attn_norm.weight", &qt_norm),
            ("token_embd.weight", &qt_emb),
            ("blk.0.ffn_gate.weight", &qt_ffn),
        ],
    )
    .unwrap();

    let src_gguf_path = tmp.path().join("base.gguf");
    std::fs::write(&src_gguf_path, raw_gguf.into_inner()).unwrap();
    let src_url = URL::from_local_path(&src_gguf_path);

    let dst_gguf_path = tmp.path().join("models").join("yggdryl-local-q4.gguf");
    let dst_arrow_path = tmp.path().join("models").join("yggdryl-local-q4.arrow");
    let dst_gguf_url = URL::from_local_path(&dst_gguf_path);
    let dst_arrow_url = URL::from_local_path(&dst_arrow_path);

    let cfg = RefinementPreset::YggdrylTuned.to_config();
    let report = improver
        .rewrite_and_shrink_gguf(
            "demo-base",
            "yggdryl-local-q4",
            &src_url,
            None,
            &dst_gguf_url,
            &dst_arrow_url,
            None,
            &cfg,
            Some(&moe),
        )
        .await
        .unwrap();

    assert_eq!(report.refined_model_id, "yggdryl-local-q4");
    assert_eq!(report.total_gguf_tensors, 3);
    assert_eq!(report.tensors_refined, 2); // norm preserved, emb + ffn refined & shrunk
    assert!(report.project_knowledge_embedded);
    assert!(
        report.gguf_shrink_ratio > 3.0,
        "F32 GGUF -> Q4_0 GGUF must shrink significantly (got {:.2}x)",
        report.gguf_shrink_ratio
    );
    assert!(
        report.mean_cosine_similarity > 0.98,
        "rewritten GGUF must preserve fidelity (got {:.4})",
        report.mean_cosine_similarity
    );

    // Verify rewritten GGUF is a valid GGUF with embedded `yggdryl.project.system_prompt`
    let embedded_prompt = SelfImprover::read_gguf_project_prompt(&dst_gguf_path)
        .expect("embedded project system prompt");
    assert_eq!(embedded_prompt, YggdrylProjectProfile::system_prompt());

    // Verify model registered & prioritized in MoeRouter
    assert!(registry.get("yggdryl-local-q4").is_ok());
    let coding_expert = moe
        .snapshots()
        .into_iter()
        .find(|s| s.profile.category == ContextCategory::Coding)
        .unwrap();
    assert_eq!(
        coding_expert
            .profile
            .preferred_models
            .first()
            .map(String::as_str),
        Some("yggdryl-local-q4")
    );
}

#[tokio::test]
async fn adaptive_mixed_precision_shrinks_already_q4_gguf_and_benchmarks_project_context_vs_rewritten() {
    use std::io::Cursor;
    use async_trait::async_trait;
    use candle_core::quantized::{GgmlDType, QTensor, gguf_file};
    use candle_core::{Device, Tensor};
    use yggdryl::agent::{RefinementPreset, YggdrylProjectProfile};
    use yggdryl::engine::{
        BaseEngine, EngineKind, EngineMetrics, EngineStatus, ExecutionTarget, LoadedModel,
        StreamCallback,
    };
    use yggdryl::error::Result;
    use yggdryl::llm::{FinishReason, GenerationRequest, GenerationResponse, TokenUsage};
    use yggdryl::memory::{MemoryRecordKind, VariantValue};
    use yggdryl::model::{ModelArtifact, ModelSpec};

    struct ContextAwareMockEngine;

    #[async_trait]
    impl BaseEngine for ContextAwareMockEngine {
        fn name(&self) -> &str {
            "ctx-mock-engine"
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
                memory_bytes: artifact.spec.estimated_memory_bytes(),
                threads: 4,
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
            request: &GenerationRequest,
            _on_chunk: Option<StreamCallback>,
        ) -> Result<GenerationResponse> {
            let prompt_chars: usize = request.messages.iter().map(|m| m.content.len()).sum();
            let prompt_tokens = (prompt_chars / 4).max(1);
            let user_q = request
                .messages
                .last()
                .map(|m| m.content.to_ascii_lowercase())
                .unwrap_or_default();
            let answer = if user_q.contains("france") {
                "Paris is the capital of France."
            } else if user_q.contains("store") || user_q.contains("memory") {
                "Yggdryl stores AI memory in standardized Apache Arrow IPC and Iceberg v3 tables addressed via BaseURI."
            } else {
                "Yggdryl is a local-first Rust AI assistant."
            };
            // Latency scales realistically with prefill input tokens + model size
            let latency_ms = 8 + (prompt_tokens as u64) / 4;
            Ok(GenerationResponse {
                content: answer.to_string(),
                model_id: spec.id.clone(),
                target: ExecutionTarget::LocalCpu,
                finish_reason: FinishReason::Stop,
                usage: TokenUsage::new(prompt_tokens, 16),
                latency_ms,
                cached: false,
            })
        }
        fn metrics(&self) -> EngineMetrics {
            EngineMetrics::default()
        }
    }

    let tmp = TempDir::new().unwrap();
    let mem = Arc::new(
        ArrowMemoryStore::open(
            URI::from(Lrl::from_path(&tmp.path().join("ai").join("train_mem.arrow"))),
            ArrowMemoryConfig::default(),
            None,
        )
        .await
        .unwrap(),
    );

    // Seed pre-prepared SFT training pairs in Arrow memory (`TrainSplit::Train`)
    for i in 0..8 {
        let q = format!("Explain Yggdryl Iceberg v3 feature #{i}");
        let a = format!("Yggdryl Iceberg v3 feature #{i} uses hourly Arrow IPC chunks and branches.");
        let _ = mem
            .record_audit_fast(
                MemoryRecordKind::AssistantTurn,
                &a,
                Some(ContextCategory::Coding),
                "file:///agents/train",
                "smollm2-135m-q4",
                &format!("tr_{i}"),
                0.95,
                10,
                8,
                14,
                Some(&q),
                Some(&a),
                None,
                VariantValue::object().with("idx", i as i64),
            )
            .unwrap();
    }
    mem.flush().await.unwrap();

    let registry = Arc::new(ModelRegistry::with_presets());
    let improver = SelfImprover::new(Arc::clone(&mem), Arc::clone(&registry));

    // Synthesize an 8-block (`blk.0..7`) ALREADY-Q4_0 GGUF model with 256-aligned interior FFN matrices!
    let mut named_tensors: Vec<(String, QTensor)> = Vec::new();
    let emb_vals: Vec<f32> = (0..32 * 64).map(|i| ((i as f32) * 0.05).sin() * 0.4).collect();
    named_tensors.push((
        "token_embd.weight".to_string(),
        QTensor::quantize(
            &Tensor::from_vec(emb_vals, (32, 64), &Device::Cpu).unwrap(),
            GgmlDType::Q8_0,
        )
        .unwrap(),
    ));
    for blk in 0..8 {
        let ffn_vals: Vec<f32> = (0..64 * 256)
            .map(|i| ((i as f32 + blk as f32) * 0.031).cos() * 0.65)
            .collect();
        let qt = QTensor::quantize(
            &Tensor::from_vec(ffn_vals, (64, 256), &Device::Cpu).unwrap(),
            GgmlDType::Q4_0,
        )
        .unwrap();
        named_tensors.push((format!("blk.{blk}.ffn_down.weight"), qt));
    }

    let arch_val = gguf_file::Value::String("llama".to_string());
    let refs: Vec<(&str, &QTensor)> = named_tensors.iter().map(|(n, q)| (n.as_str(), q)).collect();
    let mut buf = Cursor::new(Vec::new());
    gguf_file::write(&mut buf, &[("general.architecture", &arch_val)], &refs).unwrap();

    let src_path = tmp.path().join("already_q4_base.gguf");
    std::fs::write(&src_path, buf.into_inner()).unwrap();
    let src_url = URL::from_local_path(&src_path);

    // Register base model at `src_path`
    registry.register(Arc::new(yggdryl::model::Model::new(ModelSpec {
        id: "demo-q4-base".to_string(),
        display_name: "Demo Q4 Base".to_string(),
        family: yggdryl::model::ModelFamily::SmolLm,
        precision: yggdryl::model::ModelPrecision::Q4_0,
        params_millions: 1,
        location: yggdryl::model::ModelLocation::Local {
            weights_path: src_path.clone(),
            tokenizer_path: None,
        },
        cloud_fallback_id: None,
        capabilities: yggdryl::model::ModelCapabilities::default(),
    })));

    let dst_gguf = URL::from_local_path(&tmp.path().join("demo-q4-rewritten.gguf"));
    let dst_arrow = URL::from_local_path(&tmp.path().join("demo-q4-rewritten.arrow"));

    let report = improver
        .rewrite_and_shrink_gguf_with_memory(
            "demo-q4-base",
            "demo-q4-rewritten",
            &src_url,
            None,
            &dst_gguf,
            &dst_arrow,
            None,
            &RefinementPreset::YggdrylTuned.to_config(),
            Some(&mem),
            None,
        )
        .await
        .unwrap();

    assert!(
        report.training_samples_used >= 4,
        "must stream pre-prepared TrainSplit::Train samples from ArrowMemoryStore (got {})",
        report.training_samples_used
    );
    assert!(
        report.rewritten_gguf_bytes < report.original_gguf_bytes,
        "adaptive mixed-precision must shrink even an already-Q4_0 multi-block GGUF ({} -> {})",
        report.original_gguf_bytes,
        report.rewritten_gguf_bytes
    );
    assert!(report.gguf_shrink_ratio > 1.05);
    assert!(report.mean_cosine_similarity >= 0.962);

    // Benchmark Base Model (+Full Project Context) vs Rewritten & Shrunk Model (baked compact prompt)
    let engine: Arc<dyn BaseEngine> = Arc::new(ContextAwareMockEngine);
    let bench = improver
        .benchmark_models(&engine, "demo-q4-base", "demo-q4-rewritten", &[])
        .await
        .unwrap();

    assert!(bench.size_saved_bytes > 0);
    assert!(bench.shrink_ratio > 1.05);
    assert!(
        bench.prompt_tokens_saved > 80,
        "rewritten model with baked prompt must save substantial input tokens vs full project context (saved {})",
        bench.prompt_tokens_saved
    );
    assert!(bench.input_token_reduction_pct > 50.0);
    assert_eq!(bench.refined.passed_cases, 3);
    assert!(bench.speed_ratio >= 1.0);
    assert!(
        YggdrylProjectProfile::full_project_context().len()
            > YggdrylProjectProfile::system_prompt().len() * 4
    );
}
