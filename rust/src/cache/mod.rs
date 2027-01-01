//! Local cache abstraction (`BaseCache`), `Uri`-backed `CacheKey`, `DiskCache`, and `ResponseCache`.

pub mod disk;
pub mod response;

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::uri::URI;

pub use disk::DiskCache;
pub use response::{ResponseCache, ResponseCacheStats};

/// Cache keys are directly adaptive `URI` identifiers
/// (`Lri` disk/RAM, `Ari` ARN/ARL, `Url` HF/HTTP, `Urn`, or `Raw`).
pub type CacheKey = URI;

/// Cache replacement strategy when disk budget is exceeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EvictionPolicy {
    /// Evict least-recently-used unpinned entries first.
    #[default]
    Lru,
    /// Evict least-frequently-used unpinned entries first.
    Lfu,
    /// Evict largest unpinned entries first to quickly recover disk space.
    LargestFirst,
}

/// Metadata entry tracked in the local cache index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheEntry {
    /// Generic `Uri` cache key.
    pub key: CacheKey,
    /// Path to the materialized file on disk.
    pub local_path: PathBuf,
    /// Verified SHA-256 hex digest.
    pub sha256: String,
    /// File size in bytes.
    pub size_bytes: u64,
    /// Optional remote ETag for fast freshness checks.
    pub etag: Option<String>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last access timestamp (updated on cache hits for LRU).
    pub last_accessed: DateTime<Utc>,
    /// Total access count (used for LFU).
    pub hit_count: u64,
    /// Pinned entries are exempt from automatic eviction.
    pub pinned: bool,
}

/// Aggregate cache health and utilization metrics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheStats {
    /// Number of stored artifacts.
    pub entry_count: usize,
    /// Total bytes consumed on disk.
    pub total_bytes: u64,
    /// Configured maximum byte budget.
    pub max_bytes: u64,
    /// Cumulative cache hits.
    pub hits: u64,
    /// Cumulative cache misses.
    pub misses: u64,
    /// Cumulative evictions performed.
    pub evictions: u64,
}

impl CacheStats {
    /// Cache hit ratio in `0.0..=1.0`.
    pub fn hit_rate(&self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 {
            0.0
        } else {
            self.hits as f64 / total as f64
        }
    }
}

/// Core abstract `BaseCache` trait keyed directly by generic `Uri` (`CacheKey`).
pub trait BaseCache: Send + Sync {
    /// Looks up a valid cached entry by `Uri` and updates access telemetry.
    fn get(&self, key: &CacheKey) -> Result<Option<CacheEntry>>;

    /// Stores a byte payload atomically under `key`, enforcing eviction if needed.
    fn put_bytes(&self, key: &CacheKey, data: &[u8], etag: Option<String>) -> Result<CacheEntry>;

    /// Commits a pre-downloaded temporary `.part` file atomically into the cache.
    fn commit_file(
        &self,
        key: &CacheKey,
        temp_path: &Path,
        sha256: String,
        size_bytes: u64,
        etag: Option<String>,
    ) -> Result<CacheEntry>;

    /// Returns the deterministic disk path derived directly from `key: &Uri`.
    fn target_path(&self, key: &CacheKey) -> PathBuf;

    /// Removes a specific entry from disk and index.
    fn remove(&self, key: &CacheKey) -> Result<bool>;

    /// Pins or unpins an entry to protect it from automatic eviction.
    fn set_pinned(&self, key: &CacheKey, pinned: bool) -> Result<bool>;

    /// Runs eviction until total disk usage is within `max_bytes`.
    fn evict_if_needed(&self) -> Result<usize>;

    /// Lists all entries currently held in the cache.
    fn list(&self) -> Result<Vec<CacheEntry>>;

    /// Removes all unpinned entries (or all entries if `include_pinned` is true).
    fn clear(&self, include_pinned: bool) -> Result<usize>;

    /// Returns current utilization and hit/miss statistics.
    fn stats(&self) -> Result<CacheStats>;
}
