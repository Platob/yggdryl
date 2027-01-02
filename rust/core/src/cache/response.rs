//! In-memory bounded LRU + TTL `ResponseCache` eliminating redundant LLM calls.

use std::collections::HashMap;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::engine::ExecutionTarget;
use crate::llm::{FinishReason, GenerationRequest, GenerationResponse};

/// Telemetry snapshot for `ResponseCache`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseCacheStats {
    /// Current number of cached responses.
    pub entries: usize,
    /// Maximum configured capacity.
    pub capacity: usize,
    /// Cumulative cache hits.
    pub hits: u64,
    /// Cumulative cache misses.
    pub misses: u64,
    /// Estimated completion tokens saved by serving cached answers.
    pub tokens_saved: u64,
}

struct CachedItem {
    response: GenerationResponse,
    inserted_at: Instant,
    last_used: Instant,
}

struct Inner {
    map: HashMap<String, CachedItem>,
    hits: u64,
    misses: u64,
    tokens_saved: u64,
}

/// Fast prompt/response cache with whitespace normalization, TTL expiration, and LRU eviction.
pub struct ResponseCache {
    capacity: usize,
    ttl: Duration,
    inner: RwLock<Inner>,
}

impl ResponseCache {
    /// Creates a new `ResponseCache`.
    pub fn new(capacity: usize, ttl_secs: u64) -> Self {
        Self {
            capacity: capacity.max(1),
            ttl: Duration::from_secs(ttl_secs.max(1)),
            inner: RwLock::new(Inner {
                map: HashMap::new(),
                hits: 0,
                misses: 0,
                tokens_saved: 0,
            }),
        }
    }

    /// Computes a deterministic whitespace-normalized fingerprint for `(model_id, request)`.
    pub fn fingerprint(model_id: &str, request: &GenerationRequest) -> String {
        let mut hasher = Sha256::new();
        hasher.update(model_id.as_bytes());
        hasher.update(b"|");
        for msg in &request.messages {
            hasher.update(msg.role.to_string().as_bytes());
            hasher.update(b":");
            for word in msg.content.split_whitespace() {
                hasher.update(word.as_bytes());
                hasher.update(b" ");
            }
            hasher.update(b"\n");
        }
        hasher.update(format!(
            "|max={}|temp={:.3}|top_p={:.3}",
            request.config.max_tokens, request.config.temperature, request.config.top_p
        ));
        hex::encode(hasher.finalize())
    }

    /// Looks up a fresh cached response.
    pub fn get(&self, model_id: &str, request: &GenerationRequest) -> Option<GenerationResponse> {
        if !request.config.use_cache {
            return None;
        }
        let key = Self::fingerprint(model_id, request);
        let mut guard = self.inner.write().ok()?;

        if let Some(item) = guard.map.get_mut(&key) {
            if item.inserted_at.elapsed() <= self.ttl {
                item.last_used = Instant::now();
                let mut response = item.response.clone();
                response.cached = true;
                response.target = ExecutionTarget::LocalCache;
                response.finish_reason = FinishReason::CacheHit;
                response.latency_ms = 0;

                let saved = response.usage.completion_tokens as u64;
                guard.hits += 1;
                guard.tokens_saved += saved;
                return Some(response);
            }
            guard.map.remove(&key);
        }

        guard.misses += 1;
        None
    }

    /// Stores a generated response, evicting the least-recently-used entry if full.
    pub fn put(&self, model_id: &str, request: &GenerationRequest, response: &GenerationResponse) {
        if !request.config.use_cache {
            return;
        }
        let key = Self::fingerprint(model_id, request);
        let Ok(mut guard) = self.inner.write() else {
            return;
        };

        if guard.map.len() >= self.capacity && !guard.map.contains_key(&key) {
            if let Some(oldest) = guard
                .map
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            {
                guard.map.remove(&oldest);
            }
        }

        let now = Instant::now();
        guard.map.insert(
            key,
            CachedItem {
                response: response.clone(),
                inserted_at: now,
                last_used: now,
            },
        );
    }

    /// Clears all cached responses.
    pub fn clear(&self) {
        if let Ok(mut guard) = self.inner.write() {
            guard.map.clear();
        }
    }

    /// Returns current cache statistics.
    pub fn stats(&self) -> ResponseCacheStats {
        let Ok(guard) = self.inner.read() else {
            return ResponseCacheStats::default();
        };
        ResponseCacheStats {
            entries: guard.map.len(),
            capacity: self.capacity,
            hits: guard.hits,
            misses: guard.misses,
            tokens_saved: guard.tokens_saved,
        }
    }
}
