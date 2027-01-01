//! Isolated tests for `yggdryl::cache` (`URI`-backed `CacheKey`, `DiskCache`, `ResponseCache`).

use tempfile::TempDir;

use yggdryl::aws::Arn;
use yggdryl::cache::{BaseCache, CacheKey, DiskCache, EvictionPolicy, ResponseCache};
use yggdryl::config::CacheConfig;
use yggdryl::engine::ExecutionTarget;
use yggdryl::llm::{
    ChatMessage, FinishReason, GenerationConfig, GenerationRequest, GenerationResponse, TokenUsage,
};
use yggdryl::uri::{BaseURI, URI, URL};

fn test_cache_config(dir: &TempDir, max_bytes: u64, policy: EvictionPolicy) -> CacheConfig {
    CacheConfig {
        root_dir: dir.path().to_path_buf(),
        max_disk_bytes: max_bytes,
        eviction_policy: policy,
        response_cache_entries: 16,
        response_cache_ttl_secs: 60,
    }
}

#[test]
fn disk_cache_uses_adaptive_uri_enum_as_cache_key_and_persists_manifest() {
    let tmp = TempDir::new().expect("tempdir");
    let cfg = test_cache_config(&tmp, 1024 * 1024, EvictionPolicy::Lru);

    let hf_key: CacheKey = URL::hf_locator("org/model", "main", "weights.gguf")
        .expect("hf locator")
        .into();
    assert_eq!(
        hf_key.canonical_string(),
        "hf://org/model/weights.gguf?revision=main"
    );

    let s3_arn_key: CacheKey = Arn::s3("aws", "my-bucket", "models/tiny.gguf")
        .expect("arn")
        .into();

    let payload = b"synthetic-gguf-payload-bytes";
    let expected_sha = DiskCache::sha256_bytes(payload);

    {
        let cache = DiskCache::open(&cfg).expect("open cache");
        let entry = cache
            .put_bytes(&hf_key, payload, Some("etag-123".to_string()))
            .expect("put hf bytes");
        assert_eq!(entry.sha256, expected_sha);
        assert_eq!(entry.size_bytes, payload.len() as u64);
        assert!(entry.local_path.exists());

        let arn_entry = cache
            .put_bytes(&s3_arn_key, b"arn-data", None)
            .expect("put arn bytes");
        assert!(arn_entry.local_path.exists());
    }

    let reopened = DiskCache::open(&cfg).expect("reopen");
    let fetched = reopened
        .get(&hf_key)
        .expect("get")
        .expect("must hit after reopen");
    assert_eq!(fetched.sha256, expected_sha);
    assert_eq!(fetched.etag.as_deref(), Some("etag-123"));
    assert!(reopened.get(&s3_arn_key).expect("get arn").is_some());
    assert_eq!(reopened.stats().expect("stats").hits, 2);
}

#[test]
fn disk_cache_lru_eviction_respects_pinned_entries() {
    let tmp = TempDir::new().expect("tempdir");
    let cfg = test_cache_config(&tmp, 20, EvictionPolicy::Lru);
    let cache = DiskCache::open(&cfg).expect("open");

    let k1: CacheKey = URI::parse("hf://org/repo/a.bin?revision=main").expect("k1");
    let k2: CacheKey = URI::parse("hf://org/repo/b.bin?revision=main").expect("k2");
    let k3: CacheKey = URI::parse("hf://org/repo/c.bin?revision=main").expect("k3");

    cache.put_bytes(&k1, &[1u8; 10], None).expect("put k1");
    cache.set_pinned(&k1, true).expect("pin k1");
    cache.put_bytes(&k2, &[2u8; 10], None).expect("put k2");
    cache.put_bytes(&k3, &[3u8; 10], None).expect("put k3");

    assert!(cache.get(&k1).expect("get k1").is_some(), "pinned k1 must survive");
    assert!(cache.get(&k2).expect("get k2").is_none(), "unpinned LRU k2 must be evicted");
    assert!(cache.get(&k3).expect("get k3").is_some(), "new k3 must exist");
    assert!(cache.stats().expect("stats").evictions >= 1);
}

#[test]
fn response_cache_normalizes_whitespace_and_tracks_saved_tokens() {
    let cache = ResponseCache::new(4, 300);

    let req1 = GenerationRequest::new(vec![ChatMessage::user("What   is  Rust?")])
        .with_config(GenerationConfig::deterministic(64));
    let req2 = GenerationRequest::new(vec![ChatMessage::user("What is Rust?")])
        .with_config(GenerationConfig::deterministic(64));

    assert!(cache.get("smollm2-135m-q4", &req1).is_none());

    let response = GenerationResponse {
        content: "Rust is a systems programming language.".to_string(),
        model_id: "smollm2-135m-q4".to_string(),
        target: ExecutionTarget::LocalCpu,
        finish_reason: FinishReason::Stop,
        usage: TokenUsage::new(10, 12),
        latency_ms: 42,
        cached: false,
    };
    cache.put("smollm2-135m-q4", &req1, &response);

    let hit = cache
        .get("smollm2-135m-q4", &req2)
        .expect("normalized whitespace query must hit");
    assert!(hit.cached);
    assert_eq!(hit.target, ExecutionTarget::LocalCache);
    assert_eq!(hit.finish_reason, FinishReason::CacheHit);

    let stats = cache.stats();
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.tokens_saved, 12);
}
