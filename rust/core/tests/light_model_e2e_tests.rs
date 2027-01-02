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
