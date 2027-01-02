//! Managed scalable auto-spilling memory (`DramPool`) spanning GPU VRAM budget,
//! fast in-process RAM (`Mrl`), and OS `mmap`-backed disk DRAM (`.cache/yggdryl/dram` via `Lrl`),
//! with automatic spilling/promotion and a dedicated Garbage Collector.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::hardware::BaseHardwareProbe;
use crate::memory::yggdryl_dram_dir;
use crate::uri::{BaseURI, ByteStream, MappedBytes, Mrl, StreamBatchConfig, URI};
#[cfg(not(target_arch = "wasm32"))]
use crate::uri::{Lrl, stream_from_bytes, stream_from_shared};

/// Active storage tier for a managed `DramPool` allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryTier {
    /// Accelerator / GPU VRAM tier budget (when a GPU is present).
    Gpu,
    /// Zero-copy in-process RAM (`Mrl` / `RamStore`).
    Ram,
    /// OS `mmap`-backed spilled disk memory (`.cache/yggdryl/dram/*.dram` via `Lrl`).
    DiskDram,
}

impl std::fmt::Display for MemoryTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gpu => write!(f, "gpu"),
            Self::Ram => write!(f, "ram"),
            Self::DiskDram => write!(f, "disk_dram"),
        }
    }
}

/// Configuration for the auto-spilling `DramPool` and its Garbage Collector.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DramConfig {
    /// Directory storing spilled `.dram` files (default: `$HOME/.cache/yggdryl/dram`).
    pub dram_dir: PathBuf,
    /// Fraction of live available RAM usable before spilling cold allocations to DiskDram.
    pub ram_soft_ratio: f32,
    /// Optional explicit RAM cap in bytes (auto-derived from live hardware probe when `None`).
    pub ram_cap_bytes: Option<u64>,
    /// Maximum disk budget for `.cache/yggdryl/dram` before GC evicts coldest entries (default: 16 GiB).
    pub disk_cap_bytes: u64,
    /// Default time-to-live for allocations in seconds before GC reclaims them (default: 3600).
    pub default_ttl_secs: u64,
    /// Access count threshold before a spilled DiskDram entry is promoted back to RAM on read.
    pub promote_after_hits: u32,
    /// Streaming batch configuration used for spilling & restoring blocks via `URI`.
    pub stream_batch: StreamBatchConfig,
}

impl Default for DramConfig {
    fn default() -> Self {
        Self {
            dram_dir: yggdryl_dram_dir(),
            ram_soft_ratio: 0.55,
            ram_cap_bytes: None,
            disk_cap_bytes: 16 * 1024 * 1024 * 1024,
            default_ttl_secs: 3600,
            promote_after_hits: 3,
            stream_batch: StreamBatchConfig::default(),
        }
    }
}

/// Snapshot of live `DramPool` memory utilization, tier capacities, and GC counters.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DramStats {
    /// Detected GPU VRAM budget in bytes (0 on CPU-only hosts).
    pub gpu_budget_bytes: u64,
    /// Live computed RAM soft cap in bytes.
    pub ram_cap_bytes: u64,
    /// Configured disk DRAM cap in bytes.
    pub disk_cap_bytes: u64,
    /// Active bytes currently held in RAM (`Mrl`).
    pub ram_used_bytes: u64,
    /// Active bytes currently spilled in `.cache/yggdryl/dram` (`Lrl`).
    pub disk_used_bytes: u64,
    /// Number of allocations resident in RAM.
    pub ram_entries: usize,
    /// Number of allocations spilled on DiskDram.
    pub disk_entries: usize,
    /// Cumulative number of spill-to-disk operations performed.
    pub total_spills: u64,
    /// Cumulative number of hot promotions back from DiskDram to RAM.
    pub total_promotions: u64,
    /// Cumulative GC sweeps executed.
    pub gc_runs: u64,
    /// Cumulative bytes reclaimed by GC.
    pub gc_reclaimed_bytes: u64,
}

/// Summary returned by `DramPool::gc()`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GcReport {
    /// Entries removed due to TTL expiration.
    pub expired_removed: usize,
    /// Entries evicted due to disk budget pressure.
    pub evicted_for_budget: usize,
    /// Orphaned `.dram` files swept from disk.
    pub orphans_swept: usize,
    /// Total bytes reclaimed across RAM and DiskDram.
    pub reclaimed_bytes: u64,
}

#[derive(Debug, Clone)]
struct DramEntry {
    key: String,
    tier: MemoryTier,
    uri: URI,
    size_bytes: u64,
    hits: u32,
    pinned: bool,
    last_accessed: Instant,
    expires_at: Option<Instant>,
}

#[derive(Debug, Default)]
struct DramState {
    entries: HashMap<String, DramEntry>,
    ram_used_bytes: u64,
    disk_used_bytes: u64,
    total_spills: u64,
    total_promotions: u64,
    gc_runs: u64,
    gc_reclaimed_bytes: u64,
}

/// Managed scalable auto-spilling memory pool routing allocations seamlessly across
/// GPU budget, zero-copy RAM (`Mrl`), and OS `mmap`-backed `.cache/yggdryl/dram` (`Lrl`).
pub struct DramPool {
    config: DramConfig,
    probe: Arc<dyn BaseHardwareProbe>,
    namespace: String,
    state: RwLock<DramState>,
}

impl DramPool {
    /// Opens or initializes a `DramPool` using `probe` for live GPU/RAM/CPU capacity awareness.
    pub fn open(config: DramConfig, probe: Arc<dyn BaseHardwareProbe>) -> Result<Self> {
        #[cfg(not(target_arch = "wasm32"))]
        std::fs::create_dir_all(&config.dram_dir)?;
        let ns = format!("dram_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        Ok(Self {
            config,
            probe,
            namespace: ns,
            state: RwLock::new(DramState::default()),
        })
    }

    /// Returns the configured `.cache/yggdryl/dram` root directory.
    pub fn dram_dir(&self) -> &PathBuf {
        &self.config.dram_dir
    }

    /// Live RAM soft budget computed from `DramConfig::ram_cap_bytes` or `BaseHardwareProbe`.
    pub fn live_ram_cap_bytes(&self) -> u64 {
        if let Some(cap) = self.config.ram_cap_bytes {
            return cap;
        }
        let profile = self.probe.probe();
        let ratio = self.config.ram_soft_ratio.clamp(0.10, 0.90) as f64;
        ((profile.available_memory_bytes as f64) * ratio) as u64
    }

    /// Detected GPU VRAM budget in bytes (0 on CPU-only machines).
    pub fn live_gpu_budget_bytes(&self) -> u64 {
        self.probe.probe().gpu_vram_bytes.unwrap_or(0)
    }

    /// Builds the RAM `Mrl` for `key`.
    fn ram_uri(&self, key: &str) -> Result<Mrl> {
        Mrl::new(&self.namespace, &sanitize_dram_key(key))
    }

    /// Builds the DiskDram `Lrl` inside `.cache/yggdryl/dram` for `key`.
    #[cfg(not(target_arch = "wasm32"))]
    fn disk_uri(&self, key: &str) -> Lrl {
        let filename = format!("{}.dram", sanitize_dram_key(key));
        Lrl::from_path(&self.config.dram_dir.join(filename))
    }

    /// Stores `data` in RAM when within live headroom, automatically spilling cold RAM blocks
    /// (or streaming directly to `.cache/yggdryl/dram` via `Lrl::write_stream`) under pressure.
    pub async fn put(&self, key: &str, data: &[u8], ttl_secs: Option<u64>) -> Result<URI> {
        let clean_key = key.trim();
        if clean_key.is_empty() {
            return Err(Error::Config("DramPool key cannot be empty".to_string()));
        }

        // Remove any previous entry under the same key first so counters stay exact.
        let _ = self.remove(clean_key).await?;

        let size = data.len() as u64;
        let ttl = ttl_secs.unwrap_or(self.config.default_ttl_secs);
        let expires_at = if ttl == 0 {
            None
        } else {
            Some(Instant::now() + Duration::from_secs(ttl))
        };

        #[cfg(not(target_arch = "wasm32"))]
        let (tier, uri) = {
            let ram_cap = self.live_ram_cap_bytes();
            // Ensure RAM headroom by spilling cold unpinned entries if needed.
            let current_ram = self.state.read().map(|s| s.ram_used_bytes).unwrap_or(0);
            if size <= ram_cap && current_ram.saturating_add(size) > ram_cap {
                let needed = current_ram.saturating_add(size).saturating_sub(ram_cap);
                let _ = self.spill_cold(needed).await?;
            }

            let after_spill_ram = self.state.read().map(|s| s.ram_used_bytes).unwrap_or(0);
            if size <= ram_cap && after_spill_ram.saturating_add(size) <= ram_cap {
                let mrl = self.ram_uri(clean_key)?;
                mrl.write_shared(Arc::new(data.to_vec()))?;
                (MemoryTier::Ram, URI::from(mrl))
            } else {
                let lrl = self.disk_uri(clean_key);
                let stream = stream_from_bytes(data.to_vec(), &self.config.stream_batch);
                lrl.write_stream(stream, &self.config.stream_batch).await?;
                (MemoryTier::DiskDram, URI::from(lrl))
            }
        };

        #[cfg(target_arch = "wasm32")]
        let (tier, uri) = {
            let mrl = self.ram_uri(clean_key)?;
            mrl.write_shared(Arc::new(data.to_vec()))?;
            (MemoryTier::Ram, URI::from(mrl))
        };

        {
            let mut guard = self
                .state
                .write()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            match tier {
                MemoryTier::Ram | MemoryTier::Gpu => guard.ram_used_bytes += size,
                MemoryTier::DiskDram => guard.disk_used_bytes += size,
            }
            guard.entries.insert(
                clean_key.to_string(),
                DramEntry {
                    key: clean_key.to_string(),
                    tier,
                    uri: uri.clone(),
                    size_bytes: size,
                    hits: 0,
                    pinned: false,
                    last_accessed: Instant::now(),
                    expires_at,
                },
            );
        }

        Ok(uri)
    }

    /// Streams arbitrary bytes directly into DiskDram (or RAM if small) using `StreamBatchConfig`.
    pub async fn put_stream(
        &self,
        key: &str,
        stream: ByteStream,
        ttl_secs: Option<u64>,
    ) -> Result<URI> {
        let clean_key = key.trim();
        let _ = self.remove(clean_key).await?;

        #[cfg(not(target_arch = "wasm32"))]
        let (tier, size, uri) = {
            // Stream directly to DiskDram via generic `Lrl::write_stream` for bounded memory usage!
            let lrl = self.disk_uri(clean_key);
            let size = lrl.write_stream(stream, &self.config.stream_batch).await?;
            (MemoryTier::DiskDram, size, URI::from(lrl))
        };

        #[cfg(target_arch = "wasm32")]
        let (tier, size, uri) = {
            let mrl = self.ram_uri(clean_key)?;
            let size = mrl.write_stream(stream, &self.config.stream_batch).await?;
            (MemoryTier::Ram, size, URI::from(mrl))
        };

        let ttl = ttl_secs.unwrap_or(self.config.default_ttl_secs);
        let expires_at = if ttl == 0 {
            None
        } else {
            Some(Instant::now() + Duration::from_secs(ttl))
        };

        {
            let mut guard = self
                .state
                .write()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            match tier {
                MemoryTier::Ram | MemoryTier::Gpu => guard.ram_used_bytes += size,
                MemoryTier::DiskDram => guard.disk_used_bytes += size,
            }
            guard.entries.insert(
                clean_key.to_string(),
                DramEntry {
                    key: clean_key.to_string(),
                    tier,
                    uri: uri.clone(),
                    size_bytes: size,
                    hits: 0,
                    pinned: false,
                    last_accessed: Instant::now(),
                    expires_at,
                },
            );
        }

        Ok(uri)
    }

    /// Zero-copy read via `URI::read_mmap()` (`MappedBytes::Shared` in RAM or OS `MappedBytes::Mmap`
    /// on DiskDram). Hot DiskDram entries automatically promote back to RAM when headroom allows.
    pub async fn get_mmap(&self, key: &str) -> Result<Option<MappedBytes>> {
        let clean_key = key.trim();
        let (uri, tier, size, hits, expired) = {
            let mut guard = self
                .state
                .write()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            let Some(entry) = guard.entries.get_mut(clean_key) else {
                return Ok(None);
            };
            let is_expired = entry
                .expires_at
                .map(|exp| Instant::now() >= exp)
                .unwrap_or(false);
            if !is_expired {
                entry.hits = entry.hits.saturating_add(1);
                entry.last_accessed = Instant::now();
            }
            (
                entry.uri.clone(),
                entry.tier,
                entry.size_bytes,
                entry.hits,
                is_expired,
            )
        };

        if expired {
            let _ = self.remove(clean_key).await?;
            return Ok(None);
        }

        let mapped = match uri.read_mmap().await {
            Ok(m) => m,
            Err(_) => {
                let _ = self.remove(clean_key).await?;
                return Ok(None);
            }
        };

        // Auto-promote hot DiskDram entries back to RAM if headroom allows.
        if tier == MemoryTier::DiskDram && hits >= self.config.promote_after_hits {
            let ram_cap = self.live_ram_cap_bytes();
            let current_ram = self.state.read().map(|s| s.ram_used_bytes).unwrap_or(0);
            if current_ram.saturating_add(size) <= ram_cap {
                let _ = self.promote_to_ram(clean_key, &mapped).await;
            }
        }

        Ok(Some(mapped))
    }

    /// Reads an allocation as a batched `ByteStream` via generic `URI::read_stream()`.
    pub async fn get_stream(
        &self,
        key: &str,
        config: &StreamBatchConfig,
    ) -> Result<Option<ByteStream>> {
        let Some(mapped) = self.get_mmap(key).await? else {
            return Ok(None);
        };
        Ok(Some(mapped.into_stream(config)))
    }

    /// Stores standardized Apache Arrow `RecordBatch`es in tiered DRAM (`Ram` or spilled `DiskDram`)
    /// chunked cleanly according to `chunk_rows`.
    pub async fn put_arrow_batches(
        &self,
        key: &str,
        schema: &Arc<arrow_schema::Schema>,
        batches: &[arrow_array::RecordBatch],
        chunk_rows: usize,
        ttl_secs: Option<u64>,
    ) -> Result<URI> {
        let ipc_bytes =
            crate::memory::variant::encode_batches_arrow_file(schema, batches, chunk_rows)?;
        self.put(key, &ipc_bytes, ttl_secs).await
    }

    /// Zero-copy reads standardized Apache Arrow `RecordBatch`es from tiered DRAM with optional
    /// **columnar projection pushdown** (`projection`).
    pub async fn get_arrow_batches(
        &self,
        key: &str,
        projection: Option<Vec<usize>>,
    ) -> Result<Option<Vec<arrow_array::RecordBatch>>> {
        let Some(mapped) = self.get_mmap(key).await? else {
            return Ok(None);
        };
        let batches = crate::memory::variant::decode_mapped_arrow_batches(&mapped, projection)?;
        drop(mapped);
        Ok(Some(batches))
    }

    /// Returns the current storage tier (`Ram` or `DiskDram`) for `key`, if present.
    pub fn tier_of(&self, key: &str) -> Option<MemoryTier> {
        self.state.read().ok()?.entries.get(key.trim()).map(|e| e.tier)
    }

    /// Pins or unpins an entry so spill/GC won't evict it prematurely.
    pub fn set_pinned(&self, key: &str, pinned: bool) -> bool {
        if let Ok(mut guard) = self.state.write() {
            if let Some(entry) = guard.entries.get_mut(key.trim()) {
                entry.pinned = pinned;
                return true;
            }
        }
        false
    }

    /// Spills least-recently-used RAM allocations to `.cache/yggdryl/dram` via `Lrl::write_stream`
    /// until at least `target_free_bytes` have been freed from RAM. Returns bytes spilled.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn spill_cold(&self, target_free_bytes: u64) -> Result<u64> {
        let victims: Vec<(String, URI, u64)> = {
            let guard = self
                .state
                .read()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            let mut ram_items: Vec<&DramEntry> = guard
                .entries
                .values()
                .filter(|e| e.tier == MemoryTier::Ram && !e.pinned)
                .collect();
            ram_items.sort_by_key(|e| (e.hits, e.last_accessed));
            ram_items
                .into_iter()
                .map(|e| (e.key.clone(), e.uri.clone(), e.size_bytes))
                .collect()
        };

        let mut spilled: u64 = 0;
        for (key, old_uri, size) in victims {
            if spilled >= target_free_bytes {
                break;
            }
            let Ok(mapped) = old_uri.read_mmap().await else {
                continue;
            };
            let disk_lrl = self.disk_uri(&key);
            let stream = match mapped {
                MappedBytes::Shared(arc) => stream_from_shared(arc, &self.config.stream_batch),
                other => other.into_stream(&self.config.stream_batch),
            };
            disk_lrl
                .write_stream(stream, &self.config.stream_batch)
                .await?;
            let _ = old_uri.delete().await;

            if let Ok(mut guard) = self.state.write() {
                if let Some(entry) = guard.entries.get_mut(&key) {
                    entry.tier = MemoryTier::DiskDram;
                    entry.uri = URI::from(disk_lrl);
                    guard.ram_used_bytes = guard.ram_used_bytes.saturating_sub(size);
                    guard.disk_used_bytes = guard.disk_used_bytes.saturating_add(size);
                    guard.total_spills += 1;
                    spilled += size;
                }
            }
        }
        Ok(spilled)
    }

    /// Pure-RAM mode on WebAssembly: no disk DRAM spill tier.
    #[cfg(target_arch = "wasm32")]
    pub async fn spill_cold(&self, _target_free_bytes: u64) -> Result<u64> {
        Ok(0)
    }

    async fn promote_to_ram(&self, key: &str, mapped: &MappedBytes) -> Result<()> {
        let mrl = self.ram_uri(key)?;
        mrl.write_shared(Arc::new(mapped.to_vec()))?;
        let old_disk_uri = {
            let mut guard = self
                .state
                .write()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            let Some(entry) = guard.entries.get_mut(key) else {
                return Ok(());
            };
            if entry.tier != MemoryTier::DiskDram {
                return Ok(());
            }
            let old = entry.uri.clone();
            let sz = entry.size_bytes;
            entry.tier = MemoryTier::Ram;
            entry.uri = URI::from(mrl);
            guard.disk_used_bytes = guard.disk_used_bytes.saturating_sub(sz);
            guard.ram_used_bytes = guard.ram_used_bytes.saturating_add(sz);
            guard.total_promotions += 1;
            old
        };
        let _ = old_disk_uri.delete().await;
        Ok(())
    }

    /// Removes `key` from whichever tier currently holds it (best-effort idempotent).
    pub async fn remove(&self, key: &str) -> Result<bool> {
        let clean_key = key.trim();
        let removed = {
            let mut guard = self
                .state
                .write()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            if let Some(entry) = guard.entries.remove(clean_key) {
                match entry.tier {
                    MemoryTier::Ram | MemoryTier::Gpu => {
                        guard.ram_used_bytes = guard.ram_used_bytes.saturating_sub(entry.size_bytes);
                    }
                    MemoryTier::DiskDram => {
                        guard.disk_used_bytes =
                            guard.disk_used_bytes.saturating_sub(entry.size_bytes);
                    }
                }
                Some(entry)
            } else {
                None
            }
        };

        if let Some(entry) = removed {
            let _ = entry.uri.delete().await;
            return Ok(true);
        }
        Ok(false)
    }

    /// Dedicated Garbage Collector:
    /// 1. Reclaims all TTL-expired entries across RAM and DiskDram.
    /// 2. Enforces `disk_cap_bytes` by evicting coldest unpinned DiskDram entries.
    /// 3. Sweeps orphaned `.dram` files in `.cache/yggdryl/dram` via `Lrl::delete()`.
    pub async fn gc(&self) -> Result<GcReport> {
        let now = Instant::now();
        let mut report = GcReport::default();

        // 1. Collect TTL-expired keys.
        let expired_keys: Vec<(String, u64)> = {
            let guard = self
                .state
                .read()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            guard
                .entries
                .values()
                .filter(|e| !e.pinned && e.expires_at.map(|exp| now >= exp).unwrap_or(false))
                .map(|e| (e.key.clone(), e.size_bytes))
                .collect()
        };

        for (key, sz) in expired_keys {
            if self.remove(&key).await.unwrap_or(false) {
                report.expired_removed += 1;
                report.reclaimed_bytes += sz;
            }
        }

        // 2. Enforce disk DRAM capacity cap via LRU eviction.
        let over_budget_victims: Vec<(String, u64)> = {
            let guard = self
                .state
                .read()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            if guard.disk_used_bytes > self.config.disk_cap_bytes {
                let mut disk_entries: Vec<&DramEntry> = guard
                    .entries
                    .values()
                    .filter(|e| e.tier == MemoryTier::DiskDram && !e.pinned)
                    .collect();
                disk_entries.sort_by_key(|e| (e.hits, e.last_accessed));
                let mut to_free = guard.disk_used_bytes - self.config.disk_cap_bytes;
                let mut list = Vec::new();
                for e in disk_entries {
                    if to_free == 0 {
                        break;
                    }
                    list.push((e.key.clone(), e.size_bytes));
                    to_free = to_free.saturating_sub(e.size_bytes);
                }
                list
            } else {
                Vec::new()
            }
        };

        for (key, sz) in over_budget_victims {
            if self.remove(&key).await.unwrap_or(false) {
                report.evicted_for_budget += 1;
                report.reclaimed_bytes += sz;
            }
        }

        // 3. Sweep orphaned `.dram` files on disk not referenced by any active entry.
        #[cfg(not(target_arch = "wasm32"))]
        {
            let active_paths: std::collections::HashSet<PathBuf> = {
                let guard = self
                    .state
                    .read()
                    .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
                guard
                    .entries
                    .values()
                    .filter(|e| e.tier == MemoryTier::DiskDram)
                    .filter_map(|e| e.uri.as_lri().and_then(|l| l.to_path().ok()))
                    .collect()
            };

            if let Ok(mut rd) = tokio::fs::read_dir(&self.config.dram_dir).await {
                while let Ok(Some(ent)) = rd.next_entry().await {
                    let path = ent.path();
                    if path.extension().and_then(|s| s.to_str()) == Some("dram")
                        && !active_paths.contains(&path)
                    {
                        let sz = ent.metadata().await.map(|m| m.len()).unwrap_or(0);
                        if Lrl::from_path(&path).delete().await.unwrap_or(false) {
                            report.orphans_swept += 1;
                            report.reclaimed_bytes += sz;
                        }
                    }
                }
            }
        }

        if let Ok(mut guard) = self.state.write() {
            guard.gc_runs += 1;
            guard.gc_reclaimed_bytes += report.reclaimed_bytes;
        }

        Ok(report)
    }

    /// Returns a live telemetry snapshot of `DramPool`.
    pub fn stats(&self) -> DramStats {
        let gpu_budget_bytes = self.live_gpu_budget_bytes();
        let ram_cap_bytes = self.live_ram_cap_bytes();
        let Ok(guard) = self.state.read() else {
            return DramStats::default();
        };
        let ram_entries = guard
            .entries
            .values()
            .filter(|e| e.tier == MemoryTier::Ram)
            .count();
        let disk_entries = guard
            .entries
            .values()
            .filter(|e| e.tier == MemoryTier::DiskDram)
            .count();
        DramStats {
            gpu_budget_bytes,
            ram_cap_bytes,
            disk_cap_bytes: self.config.disk_cap_bytes,
            ram_used_bytes: guard.ram_used_bytes,
            disk_used_bytes: guard.disk_used_bytes,
            ram_entries,
            disk_entries,
            total_spills: guard.total_spills,
            total_promotions: guard.total_promotions,
            gc_runs: guard.gc_runs,
            gc_reclaimed_bytes: guard.gc_reclaimed_bytes,
        }
    }
}

fn sanitize_dram_key(key: &str) -> String {
    let cleaned: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "entry".to_string()
    } else {
        cleaned
    }
}
