//! Real end-to-end test using lightweight HuggingFace model (`smollm2-135m-q4`)
//! through the full Yggdryl core stack:
//!   HfSource -> DiskCache (Uri CacheKey) -> LocalEngine (Candle) -> live Engine -> Llm -> Agent.

use std::sync::{Arc, Mutex};

use yggdryl::Runtime;
use yggdryl::agent::BaseAgent;
use yggdryl::config::{Config, OptimizationGoal};
use yggdryl::engine::{BaseEngine, ExecutionTarget, StreamCallback};
use yggdryl::llm::GenerationConfig;

#[tokio::test]
async fn light_model_e2e_hf_cache_candle_chat_and_cache_hit() {
    let mut config = Config {
        default_model: "smollm2-135m-q4".to_string(),
        ..Default::default()
    };
    config.scheduler.goal = OptimizationGoal::Balanced;

    let runtime = Runtime::build(config, None).expect("build core Runtime");
    // Reset any resumed persisted session history so turn 1 and turn 2 send identical single-turn prompts
    runtime.agent.clear_history().await;
    runtime
        .agent
        .set_generation_config(GenerationConfig::deterministic(24));

    let streamed = Arc::new(Mutex::new(String::new()));
    let streamed_clone = Arc::clone(&streamed);
    let on_chunk: StreamCallback = Arc::new(move |chunk| {
        streamed_clone.lock().unwrap().push_str(&chunk.delta);
    });

    let first = runtime
        .agent
        .respond_stream(
            "What is the capital of France? Answer in one short sentence.",
            on_chunk,
        )
        .await
        .expect("real light-model inference must succeed");

    println!("[E2E Light Model Reply]: {}", first.content);
    println!(
        "[E2E Stats]: model={} target={} tokens={}+{} latency={}ms",
        first.model_id,
        first.target,
        first.usage.prompt_tokens,
        first.usage.completion_tokens,
        first.latency_ms
    );

    assert_eq!(first.model_id, "smollm2-135m-q4");
    assert_eq!(first.target, ExecutionTarget::LocalCpu);
    assert!(
        !first.content.trim().is_empty(),
        "model must generate non-empty text"
    );
    assert!(first.usage.prompt_tokens > 0);
    assert!(first.usage.completion_tokens > 0);
    assert!(
        !streamed.lock().unwrap().trim().is_empty(),
        "stream callback must receive tokens"
    );

    let cache_stats = runtime.cache.stats().expect("cache stats");
    assert!(
        cache_stats.entry_count >= 2,
        "expected weights + tokenizer in DiskCache, got {}",
        cache_stats.entry_count
    );

    // Live telemetry must now report measured EMA latency & throughput for local backend.
    let snaps = runtime.engine.live_snapshots().await;
    assert!(!snaps.is_empty());
    assert!(snaps[0].ema_latency_ms.is_some());
    assert!(snaps[0].ema_tokens_per_sec.is_some());
    assert!(runtime.engine.last_placement().is_some());

    runtime.agent.clear_history().await;
    let second = runtime
        .agent
        .respond("What is the capital of France? Answer in one short sentence.")
        .await
        .expect("cached turn");

    assert!(
        second.cached,
        "repeated deterministic prompt must hit ResponseCache"
    );
    assert_eq!(second.target, ExecutionTarget::LocalCache);
    assert_eq!(second.content, first.content);

    let metrics = runtime.engine.metrics();
    assert_eq!(metrics.local_requests, 1);
    assert_eq!(metrics.cache_hits, 1);
}

#[tokio::test]
async fn larger_local_model_qwen25_0_5b_profiled_within_worker_resource_bounds() {
    use yggdryl::engine::{EngineSupervisor, LocalEngine, WorkerResourceBounds};
    use yggdryl::llm::{ChatMessage, GenerationRequest};
    use yggdryl::model::{BaseModel, ModelPresets};

    if std::env::var("YGGDRYL_PROFILE_LARGER_LOCAL_MODEL")
        .ok()
        .as_deref()
        != Some("1")
    {
        return;
    }

    let supervisor = Arc::new(EngineSupervisor::discover());
    let bounds = WorkerResourceBounds::default();
    let local_engine = LocalEngine::with_supervisor(4, Arc::clone(&supervisor));
    let applied = local_engine.apply_worker_bounds(&bounds);

    let qwen_05b = ModelPresets::qwen25_0_5b_q4();
    let req = GenerationRequest::new(vec![ChatMessage::user(
        "Explain Apache Arrow zero-copy columnar memory in one concise sentence.",
    )])
    .with_config(GenerationConfig::deterministic(28));

    let (cold_resp, cold_prof) = local_engine
        .profile_generation(qwen_05b.spec(), &req)
        .await
        .expect("cold-load & profile larger 500M local Qwen2.5-0.5B-Instruct Q4_K_M model");

    println!(
        "[LARGER MODEL COLD PROFILE] {}\n  Applied Bounds: threads={} prefill_chunk={} high_ram_pressure={}\n  Reply: {}",
        serde_json::to_string_pretty(&cold_prof).unwrap(),
        applied.recommended_threads,
        applied.recommended_prefill_chunk_size,
        applied.high_ram_pressure,
        cold_resp.content.trim()
    );

    // Run warm second pass to measure pure resident prefill + decode throughput (`load_ns == 0`)!
    let warm_req = GenerationRequest::new(vec![ChatMessage::user(
        "What is 12 * 12? Answer briefly.",
    )])
    .with_config(GenerationConfig::deterministic(16));
    let (warm_resp, warm_prof) = local_engine
        .profile_generation(qwen_05b.spec(), &warm_req)
        .await
        .expect("warm resident profile on Qwen2.5-0.5B-Instruct Q4_K_M");

    println!(
        "[LARGER MODEL WARM PROFILE] {}\n  Warm Reply: {}",
        serde_json::to_string_pretty(&warm_prof).unwrap(),
        warm_resp.content.trim()
    );

    assert!(!cold_resp.content.trim().is_empty());
    assert!(!warm_resp.content.trim().is_empty());
    assert!(cold_prof.decode_tok_per_sec > 0.0);
    assert_eq!(warm_prof.load_ns, 0);
    assert!(warm_prof.decode_tok_per_sec > 0.0);
    assert!(warm_prof.ledger_committed_bytes > 200 * 1024 * 1024);
}
