//! Managed scalable 3-tier auto-spilling memory (`DramPool`) spanning GPU VRAM budget,
//! fast in-process RAM (`Mrl`), OS `mmap`-backed disk DRAM (`.cache/yggdryl/dram` via `Lrl`),
//! and compressed `xxh3_64`-verified remote/cloud S3 spill (`RemoteS3` via `URI`),
//! with session-isolated startup/shutdown Garbage Collection and an internal Defragmenter & Rebalancer.

use std::collections::{HashMap, HashSet};
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicU64};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, RwLock};
use std::time::{Duration, Instant};
#[cfg(not(target_arch = "wasm32"))]
use std::time::SystemTime;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

use crate::compression::{BaseCompressor, CompressionCodec, CompressionOptions};
use crate::error::{Error, Result};
use crate::hardware::BaseHardwareProbe;
use crate::iceberg::monotonic_now_ns;
use crate::memory::yggdryl_dram_dir;
use crate::uri::{BaseURI, ByteStream, MappedBytes, Mrl, StreamBatchConfig, URI, ram_store};
#[cfg(not(target_arch = "wasm32"))]
use crate::uri::{Lrl, stream_from_bytes, stream_from_shared};
use crate::uuid_ext::uuid_v7_now;
use crate::xxhash::xxh3_64;

/// 8-byte wire magic header prefixing remote/S3 DRAM spill frames (`YGGDRAM1`).
pub const YGGDRAM_REMOTE_MAGIC: [u8; 8] = *b"YGGDRAM1";

/// Fixed 24-byte header size: `YGGDRAM1` (8B) + `uncompressed_len: u64` LE (8B) + `xxh3_64: u64` LE (8B).
const REMOTE_SPILL_HEADER_BYTES: usize = 24;

/// TTL in nanoseconds (2s) for cached local filesystem free-space probes.
#[cfg(not(target_arch = "wasm32"))]
const DISK_PROBE_CACHE_TTL_NS: i64 = 2_000_000_000;

/// Process-wide registry of live `DramPool` `session_id`s so concurrent pools sharing a `dram_dir`
/// never sweep each other's active `.dram` spill files during `startup_gc_cleanup` or `gc`.
static ACTIVE_DRAM_SESSIONS: LazyLock<RwLock<HashSet<String>>> =
    LazyLock::new(|| RwLock::new(HashSet::new()));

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
    /// Compressed `xxh3_64`-verified remote/cloud object spill (`s3://...` or any `BaseURI`).
    RemoteS3,
}

impl std::fmt::Display for MemoryTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gpu => write!(f, "gpu"),
            Self::Ram => write!(f, "ram"),
            Self::DiskDram => write!(f, "disk_dram"),
            Self::RemoteS3 => write!(f, "remote_s3"),
        }
    }
}

fn default_min_free_disk_bytes() -> u64 {
    512 * 1024 * 1024
}

fn default_remote_spill_uri() -> Option<String> {
    std::env::var("YGGDRYL_DRAM_S3_SPILL_URI")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

const fn default_true() -> bool {
    true
}

const fn default_startup_gc_stale_secs() -> u64 {
    7200
}

const fn default_defrag_slack_threshold_ratio() -> f64 {
    0.25
}

/// Configuration for the 3-tier auto-spilling `DramPool`, remote S3 spill, defragmenter, and Garbage Collector.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DramConfig {
    /// Directory storing spilled `.dram` files (default: `$HOME/.cache/yggdryl/dram`).
    pub dram_dir: PathBuf,
    /// Fraction of live available RAM usable before spilling cold allocations to DiskDram.
    pub ram_soft_ratio: f32,
    /// Optional explicit RAM cap in bytes (auto-derived from live hardware probe when `None`).
    pub ram_cap_bytes: Option<u64>,
    /// Maximum disk budget for `.cache/yggdryl/dram` before spilling to `RemoteS3` or GC eviction (default: 16 GiB).
    pub disk_cap_bytes: u64,
    /// Default time-to-live for allocations in seconds before GC reclaims them (default: 3600).
    pub default_ttl_secs: u64,
    /// Access count threshold before a spilled DiskDram / RemoteS3 entry is promoted back to RAM on read.
    pub promote_after_hits: u32,
    /// Streaming batch configuration used for spilling & restoring blocks via `URI`.
    pub stream_batch: StreamBatchConfig,
    /// Safety floor of free local disk bytes below which DiskDram evicts cold entries to `RemoteS3` (default: 512 MiB).
    #[serde(default = "default_min_free_disk_bytes")]
    pub min_free_disk_bytes: u64,
    /// Optional remote spill URI prefix (`s3://bucket/prefix`, `file:///...`, `mem://...`; auto-populated from `YGGDRYL_DRAM_S3_SPILL_URI`).
    #[serde(default = "default_remote_spill_uri")]
    pub remote_spill_uri: Option<String>,
    /// Compress remote spill frames with fast LZ4 alongside `xxh3_64` verification header (default: `true`).
    #[serde(default = "default_true")]
    pub compress_remote_spill: bool,
    /// Automatically sweep orphaned `.dram` files and stale spill directories when opening `DramPool` (default: `true`).
    #[serde(default = "default_true")]
    pub startup_gc_on_open: bool,
    /// Stale age threshold in seconds for sweeping stale spill directories / files on startup (default: `7200` — 2 hours).
    #[serde(default = "default_startup_gc_stale_secs")]
    pub startup_gc_stale_secs: u64,
    /// Excess `Vec` capacity slack ratio (`(capacity - len) / capacity`) above which defragmentation repacks RAM buffers (default: `0.25`).
    #[serde(default = "default_defrag_slack_threshold_ratio")]
    pub defrag_slack_threshold_ratio: f64,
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
            min_free_disk_bytes: default_min_free_disk_bytes(),
            remote_spill_uri: default_remote_spill_uri(),
            compress_remote_spill: true,
            startup_gc_on_open: true,
            startup_gc_stale_secs: default_startup_gc_stale_secs(),
            defrag_slack_threshold_ratio: default_defrag_slack_threshold_ratio(),
        }
    }
}

/// Snapshot of live `DramPool` memory utilization, 3-tier capacities, S3 spill activity, defragmentation, and GC counters.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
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
    /// Active logical bytes currently spilled to `RemoteS3`.
    pub s3_bytes: u64,
    /// Number of allocations resident in RAM.
    pub ram_entries: usize,
    /// Number of allocations spilled on DiskDram.
    pub disk_entries: usize,
    /// Number of allocations spilled to `RemoteS3`.
    pub s3_entries: usize,
    /// Cumulative number of spill-to-disk operations performed.
    pub total_spills: u64,
    /// Cumulative number of hot promotions back to RAM.
    pub total_promotions: u64,
    /// Cumulative number of spills to `RemoteS3`.
    pub s3_spills: u64,
    /// Cumulative number of promotions out of `RemoteS3` (to `DiskDram` or `Ram`).
    pub s3_promotions: u64,
    /// Cumulative `defragment_and_rebalance` passes executed.
    pub defragmentations: u64,
    /// Cumulative bytes compacted or rebalanced across tiers by `defragment_and_rebalance`.
    pub rebalanced_bytes: u64,
    /// Bytes reclaimed by `startup_gc_cleanup`.
    pub startup_gc_reclaimed_bytes: u64,
    /// Files removed by `startup_gc_cleanup`.
    pub startup_gc_files_removed: usize,
    /// Cumulative GC sweeps executed.
    pub gc_runs: u64,
    /// Cumulative bytes reclaimed by GC.
    pub gc_reclaimed_bytes: u64,
}

/// Summary returned by `DramPool::gc()`, `DramPool::startup_gc_cleanup()`, and `DramPool::shutdown_cleanup()`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GcReport {
    /// Entries removed due to TTL expiration.
    pub expired_removed: usize,
    /// Entries evicted due to disk budget pressure.
    pub evicted_for_budget: usize,
    /// Orphaned or session-owned local `.dram` files swept from disk.
    pub orphans_swept: usize,
    /// Total bytes reclaimed across RAM, DiskDram, and RemoteS3.
    pub reclaimed_bytes: u64,
    /// Remote S3 spill objects removed.
    pub remote_removed: usize,
    /// Stale temporary spill subdirectories (`duckdb_tmp`) cleaned.
    pub temp_dirs_cleaned: usize,
}

/// Summary returned by `DramPool::defragment_and_rebalance()`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DefragReport {
    /// TTL-expired entries reclaimed during the pass.
    pub expired_reclaimed: usize,
    /// Fragmented/oversized `RamStore` entries compacted in place.
    pub compacted_ram_entries: usize,
    /// Excess `Vec` capacity slack bytes released from `RamStore`.
    pub compacted_ram_slack_bytes: u64,
    /// Cold `Ram` entries demoted to `DiskDram` (or `RemoteS3`).
    pub demoted_ram_to_disk: usize,
    /// Cold `DiskDram` entries demoted to `RemoteS3`.
    pub demoted_disk_to_s3: usize,
    /// Warm `RemoteS3` entries promoted to `DiskDram`.
    pub promoted_s3_to_disk: usize,
    /// Hot `DiskDram` or `RemoteS3` entries promoted to `Ram`.
    pub promoted_to_ram: usize,
    /// Total bytes compacted, demoted, or promoted across tiers.
    pub rebalanced_bytes: u64,
    /// 64-bit nanosecond duration of the defragmentation & rebalance pass.
    pub elapsed_ns: i64,
}

/// Encodes `raw` bytes into a `YGGDRAM1` remote spill frame:
/// `[b"YGGDRAM1" (8B)][uncompressed_len: u64 LE (8B)][xxh3_64(raw): u64 LE (8B)][LZ4 or raw payload]`.
pub fn encode_remote_spill_frame(raw: &[u8], compress: bool) -> Result<Vec<u8>> {
    let uncompressed_len = raw.len() as u64;
    let checksum = xxh3_64(raw);
    let body = if compress {
        CompressionCodec::Lz4.compress(raw, &CompressionOptions::lz4())?
    } else {
        raw.to_vec()
    };

    let mut frame = Vec::with_capacity(REMOTE_SPILL_HEADER_BYTES + body.len());
    frame.extend_from_slice(&YGGDRAM_REMOTE_MAGIC);
    frame.extend_from_slice(&uncompressed_len.to_le_bytes());
    frame.extend_from_slice(&checksum.to_le_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// Decodes and verifies a `YGGDRAM1` remote spill frame, validating the 8-byte magic header,
/// LZ4 decompression (when `compressed == true`), `uncompressed_len`, and `xxh3_64` checksum.
pub fn decode_remote_spill_frame(frame: &[u8], compressed: bool) -> Result<Vec<u8>> {
    if frame.len() < REMOTE_SPILL_HEADER_BYTES || frame[..8] != YGGDRAM_REMOTE_MAGIC {
        return Err(Error::Cache(
            "invalid RemoteS3 DRAM spill frame: missing YGGDRAM1 magic header".to_string(),
        ));
    }
    let mut len_bytes = [0u8; 8];
    len_bytes.copy_from_slice(&frame[8..16]);
    let expected_len = u64::from_le_bytes(len_bytes) as usize;

    let mut hash_bytes = [0u8; 8];
    hash_bytes.copy_from_slice(&frame[16..24]);
    let expected_hash = u64::from_le_bytes(hash_bytes);

    let payload = &frame[REMOTE_SPILL_HEADER_BYTES..];
    let raw = if compressed {
        CompressionCodec::Lz4.decompress(payload)?
    } else {
        payload.to_vec()
    };

    if raw.len() != expected_len {
        return Err(Error::Cache(format!(
            "RemoteS3 DRAM frame length mismatch: expected {expected_len} bytes, decoded {} bytes",
            raw.len()
        )));
    }
    let actual_hash = xxh3_64(&raw);
    if actual_hash != expected_hash {
        return Err(Error::Cache(format!(
            "RemoteS3 DRAM frame xxh3_64 checksum mismatch: expected 0x{expected_hash:016x}, got 0x{actual_hash:016x}"
        )));
    }
    Ok(raw)
}

#[derive(Debug, Clone)]
struct DramEntry {
    key: String,
    tier: MemoryTier,
    uri: URI,
    size_bytes: u64,
    remote_compressed: bool,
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
    s3_bytes: u64,
    total_spills: u64,
    total_promotions: u64,
    s3_spills: u64,
    s3_promotions: u64,
    defragmentations: u64,
    rebalanced_bytes: u64,
    startup_gc_reclaimed_bytes: u64,
    startup_gc_files_removed: usize,
    gc_runs: u64,
    gc_reclaimed_bytes: u64,
}

/// Managed scalable 3-tier auto-spilling memory pool routing allocations seamlessly across
/// GPU budget, zero-copy RAM (`Mrl`), OS `mmap`-backed `.cache/yggdryl/dram` (`Lrl`), and `RemoteS3`.
pub struct DramPool {
    config: DramConfig,
    probe: Arc<dyn BaseHardwareProbe>,
    session_id: String,
    namespace: String,
    state: RwLock<DramState>,
    cached_disk_free_bytes: AtomicU64,
    cached_disk_probed_at_ns: AtomicI64,
}

impl DramPool {
    /// Creates and opens a new session-isolated `DramPool` (alias for [`DramPool::open`]).
    pub fn new(config: DramConfig, probe: Arc<dyn BaseHardwareProbe>) -> Result<Self> {
        Self::open(config, probe)
    }

    /// Opens or initializes a session-isolated `DramPool` using `probe` for live GPU/RAM/CPU capacity awareness.
    pub fn open(config: DramConfig, probe: Arc<dyn BaseHardwareProbe>) -> Result<Self> {
        let session_uuid = uuid_v7_now();
        let session_id = session_uuid.to_string();
        let ns = format!("dram_{}", session_uuid.simple());
        if let Ok(mut sessions) = ACTIVE_DRAM_SESSIONS.write() {
            sessions.insert(session_id.clone());
        }

        let pool = Self {
            config,
            probe,
            session_id,
            namespace: ns,
            state: RwLock::new(DramState::default()),
            cached_disk_free_bytes: AtomicU64::new(u64::MAX),
            cached_disk_probed_at_ns: AtomicI64::new(0),
        };

        #[cfg(not(target_arch = "wasm32"))]
        {
            if pool.config.startup_gc_on_open {
                let _ = pool.startup_gc_cleanup()?;
            }
            std::fs::create_dir_all(&pool.config.dram_dir)?;
        }

        Ok(pool)
    }

    /// Unique RFC 9562 UUIDv7 session identifier isolating this `DramPool`'s local and remote spill artifacts.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Returns a reference to the pool's `DramConfig`.
    pub fn config(&self) -> &DramConfig {
        &self.config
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

    /// Probes available free bytes on the local disk hosting `dram_dir` (TTL-cached for 2s via `sysinfo::Disks`,
    /// honoring injected host hardware overrides).
    pub fn live_available_disk_bytes(&self) -> u64 {
        if let Some((_, _, _, avail, _)) = crate::hardware::probe::injected_host_disk() {
            return avail;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let now_ns = monotonic_now_ns();
            let prev_ns = self.cached_disk_probed_at_ns.load(Ordering::Relaxed);
            if prev_ns > 0 && now_ns.saturating_sub(prev_ns) < DISK_PROBE_CACHE_TTL_NS {
                return self.cached_disk_free_bytes.load(Ordering::Relaxed);
            }
            let avail = probe_disk_free_space(&self.config.dram_dir);
            self.cached_disk_free_bytes.store(avail, Ordering::Relaxed);
            self.cached_disk_probed_at_ns.store(now_ns, Ordering::Relaxed);
            avail
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (&self.cached_disk_free_bytes, &self.cached_disk_probed_at_ns);
            u64::MAX
        }
    }

    fn remote_spill_configured(&self) -> Option<&str> {
        self.config
            .remote_spill_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Builds the RAM `Mrl` for `key`.
    fn ram_uri(&self, key: &str) -> Result<Mrl> {
        Mrl::new(&self.namespace, &sanitize_dram_key(key))
    }

    /// Builds the session-isolated DiskDram `Lrl` inside `.cache/yggdryl/dram` for `key`.
    #[cfg(not(target_arch = "wasm32"))]
    fn disk_uri(&self, key: &str) -> Lrl {
        let filename = format!("{}__{}.dram", self.session_id, sanitize_dram_key(key));
        Lrl::from_path(&self.config.dram_dir.join(filename))
    }

    /// Builds the session-isolated `RemoteS3` `URI` (`<remote_spill_uri>/<session_id>/<safe_key>.dram.lz4` or `.dram`).
    fn remote_uri(&self, key: &str, compress: bool) -> Result<URI> {
        let prefix = self.remote_spill_configured().ok_or_else(|| {
            Error::Config("DramConfig::remote_spill_uri is not configured".to_string())
        })?;
        let base = URI::parse(prefix)?;
        let ext = if compress { "dram.lz4" } else { "dram" };
        let filename = format!("{}.{ext}", sanitize_dram_key(key));
        base.join_all(&[&self.session_id, &filename])
    }

    /// Optimistic startup Garbage Collector (no preflight `exists()` — handles `NotFound` on `read_dir` as 0 files):
    /// 1. Sweeps orphaned `*.dram` files in `dram_dir` not owned by any live session (or older than `startup_gc_stale_secs`).
    /// 2. Cleans stale temporary spill subdirectories (`duckdb_tmp` older than `startup_gc_stale_secs`).
    pub fn startup_gc_cleanup(&self) -> Result<GcReport> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut report = GcReport::default();
            let mut files_removed = 0usize;

            let active_paths: HashSet<PathBuf> = self
                .state
                .read()
                .map(|guard| {
                    guard
                        .entries
                        .values()
                        .filter(|e| e.tier == MemoryTier::DiskDram)
                        .filter_map(|e| e.uri.as_lri().and_then(|l| l.to_path().ok()))
                        .collect()
                })
                .unwrap_or_default();

            let live_sessions: HashSet<String> = ACTIVE_DRAM_SESSIONS
                .read()
                .map(|s| s.clone())
                .unwrap_or_default();

            let rd = match std::fs::read_dir(&self.config.dram_dir) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(report);
                }
                Err(e) => return Err(Error::Io(e)),
            };

            let now_sys = SystemTime::now();
            let stale_threshold = self.config.startup_gc_stale_secs;

            for ent_res in rd {
                let Ok(ent) = ent_res else {
                    continue;
                };
                let path = ent.path();
                let Ok(meta) = ent.metadata() else {
                    continue;
                };
                let age_secs = meta
                    .modified()
                    .ok()
                    .and_then(|m| now_sys.duration_since(m).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(u64::MAX);
                let is_stale = age_secs >= stale_threshold;

                if meta.is_file() {
                    if path.extension().and_then(|s| s.to_str()) == Some("dram")
                        && !active_paths.contains(&path)
                    {
                        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                        let owned_by_live = fname
                            .split_once("__")
                            .is_some_and(|(sid, _)| live_sessions.contains(sid));
                        if !owned_by_live || is_stale {
                            let sz = meta.len();
                            if std::fs::remove_file(&path).is_ok() {
                                report.orphans_swept += 1;
                                report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(sz);
                                files_removed += 1;
                            }
                        }
                    }
                } else if meta.is_dir() {
                    let dir_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    if dir_name == "duckdb_tmp"
                        || dir_name.starts_with("duckdb_tmp")
                        || dir_name.starts_with("spill_tmp")
                    {
                        if is_stale {
                            let (bytes, count) = measure_dir_tree(&path);
                            if std::fs::remove_dir_all(&path).is_ok() {
                                report.temp_dirs_cleaned += 1;
                                report.reclaimed_bytes =
                                    report.reclaimed_bytes.saturating_add(bytes);
                                files_removed += count.max(1);
                            }
                        } else {
                            let (bytes, count) =
                                sweep_stale_children_in_dir(&path, now_sys, stale_threshold);
                            if count > 0 {
                                report.temp_dirs_cleaned += 1;
                                report.reclaimed_bytes =
                                    report.reclaimed_bytes.saturating_add(bytes);
                                files_removed += count;
                            }
                        }
                    }
                }
            }

            if let Ok(mut guard) = self.state.write() {
                guard.startup_gc_reclaimed_bytes = guard
                    .startup_gc_reclaimed_bytes
                    .saturating_add(report.reclaimed_bytes);
                guard.startup_gc_files_removed =
                    guard.startup_gc_files_removed.saturating_add(files_removed);
                if report.reclaimed_bytes > 0 || files_removed > 0 {
                    guard.gc_runs += 1;
                    guard.gc_reclaimed_bytes = guard
                        .gc_reclaimed_bytes
                        .saturating_add(report.reclaimed_bytes);
                }
            }

            Ok(report)
        }
        #[cfg(target_arch = "wasm32")]
        {
            Ok(GcReport::default())
        }
    }

    /// Gracefully deletes all session-owned RAM allocations, local `.dram` spill files,
    /// and remote `<remote_spill_uri>/<session_id>/*` S3 spill objects.
    pub async fn shutdown_cleanup(&self) -> Result<GcReport> {
        let mut report = GcReport::default();

        let drained: Vec<DramEntry> = {
            let mut guard = self
                .state
                .write()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            guard.ram_used_bytes = 0;
            guard.disk_used_bytes = 0;
            guard.s3_bytes = 0;
            guard.entries.drain().map(|(_, v)| v).collect()
        };

        for entry in drained {
            if entry.uri.delete().await.unwrap_or(false) {
                report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(entry.size_bytes);
                match entry.tier {
                    MemoryTier::DiskDram => report.orphans_swept += 1,
                    MemoryTier::RemoteS3 => report.remote_removed += 1,
                    MemoryTier::Ram | MemoryTier::Gpu => {}
                }
            }
        }

        let _ = ram_store().remove_prefix(&format!("mem://{}/", self.namespace));

        #[cfg(not(target_arch = "wasm32"))]
        {
            let session_prefix = format!("{}__", self.session_id);
            if let Ok(mut rd) = tokio::fs::read_dir(&self.config.dram_dir).await {
                while let Ok(Some(ent)) = rd.next_entry().await {
                    let path = ent.path();
                    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    if fname.starts_with(&session_prefix) && fname.ends_with(".dram") {
                        let sz = ent.metadata().await.map(|m| m.len()).unwrap_or(0);
                        if Lrl::from_path(&path).delete().await.unwrap_or(false) {
                            report.orphans_swept += 1;
                            report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(sz);
                        }
                    }
                }
            }
        }

        if let Some(prefix) = self.remote_spill_configured() {
            if let Ok(base) = URI::parse(prefix) {
                if let Ok(session_remote_dir) = base.join(&format!("{}/", self.session_id)) {
                    if let Ok(mut stream) = session_remote_dir.ls(true).await {
                        let mut children = Vec::new();
                        while let Some(item) = stream.next().await {
                            if let Ok(u) = item {
                                children.push(u);
                            }
                        }
                        for child in children {
                            if child.delete().await.unwrap_or(false) {
                                report.remote_removed += 1;
                            }
                        }
                    }
                    let _ = session_remote_dir.delete().await;
                }
            }
        }

        Ok(report)
    }

    async fn write_remote_block(&self, key: &str, raw: &[u8]) -> Result<(URI, bool)> {
        let compress = self.config.compress_remote_spill;
        let remote = self.remote_uri(key, compress)?;
        let frame = encode_remote_spill_frame(raw, compress)?;
        remote.write_bytes(&frame).await?;
        Ok((remote, compress))
    }

    fn disk_needs_remote_spill(&self, current_disk_bytes: u64, needed_bytes: u64) -> bool {
        if self.remote_spill_configured().is_none() {
            return false;
        }
        let exceeds_cap = current_disk_bytes.saturating_add(needed_bytes) > self.config.disk_cap_bytes;
        let below_free_floor = self.live_available_disk_bytes() < self.config.min_free_disk_bytes;
        exceeds_cap || below_free_floor
    }

    async fn ensure_disk_headroom(&self, needed_bytes: u64) -> Result<()> {
        if self.remote_spill_configured().is_none() {
            return Ok(());
        }
        let current_disk = self.state.read().map(|s| s.disk_used_bytes).unwrap_or(0);
        if !self.disk_needs_remote_spill(current_disk, needed_bytes) {
            return Ok(());
        }
        let target_free = if self.live_available_disk_bytes() < self.config.min_free_disk_bytes {
            current_disk.max(needed_bytes)
        } else {
            current_disk
                .saturating_add(needed_bytes)
                .saturating_sub(self.config.disk_cap_bytes)
        };
        if target_free > 0 {
            let _ = self.spill_disk_to_remote(target_free).await?;
        }
        Ok(())
    }

    /// Evicts coldest unpinned `DiskDram` allocations to `MemoryTier::RemoteS3`
    /// (`<remote_spill_uri>/<session_id>/<safe_key>.dram.lz4` with `YGGDRAM1` + `uncompressed_len` + `xxh3_64` header),
    /// deleting local `.dram` files immediately until `target_free_bytes` of local disk are freed.
    pub async fn spill_disk_to_remote(&self, target_free_bytes: u64) -> Result<u64> {
        if self.remote_spill_configured().is_none() || target_free_bytes == 0 {
            return Ok(0);
        }

        let victims: Vec<(String, URI, u64)> = {
            let guard = self
                .state
                .read()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            let mut disk_items: Vec<&DramEntry> = guard
                .entries
                .values()
                .filter(|e| e.tier == MemoryTier::DiskDram && !e.pinned)
                .collect();
            disk_items.sort_by_key(|e| (e.hits, e.last_accessed));
            disk_items
                .into_iter()
                .map(|e| (e.key.clone(), e.uri.clone(), e.size_bytes))
                .collect()
        };

        let mut spilled: u64 = 0;
        for (key, old_disk_uri, size) in victims {
            if spilled >= target_free_bytes {
                break;
            }
            let Ok(mapped) = old_disk_uri.read_mmap().await else {
                continue;
            };
            let compress = self.config.compress_remote_spill;
            let frame = encode_remote_spill_frame(mapped.as_slice(), compress)?;
            drop(mapped);

            let remote_uri = self.remote_uri(&key, compress)?;
            remote_uri.write_bytes(&frame).await?;
            let _ = old_disk_uri.delete().await;

            if let Ok(mut guard) = self.state.write() {
                if let Some(entry) = guard.entries.get_mut(&key) {
                    if entry.tier == MemoryTier::DiskDram {
                        entry.tier = MemoryTier::RemoteS3;
                        entry.uri = remote_uri;
                        entry.remote_compressed = compress;
                        guard.disk_used_bytes = guard.disk_used_bytes.saturating_sub(size);
                        guard.s3_bytes = guard.s3_bytes.saturating_add(size);
                        guard.s3_spills += 1;
                        spilled = spilled.saturating_add(size);
                    }
                }
            }
        }

        Ok(spilled)
    }

    /// Stores `data` in RAM when within live headroom, automatically cascading cold blocks
    /// across `Ram -> DiskDram -> RemoteS3` under capacity pressure.
    pub async fn put(&self, key: &str, data: &[u8], ttl_secs: Option<u64>) -> Result<URI> {
        self.put_owned(key, data.to_vec(), ttl_secs).await
    }

    /// Zero-copy owned-vector variant of [`DramPool::put`] preserving the caller's `Vec<u8>` allocation in `Ram`.
    pub async fn put_owned(&self, key: &str, data: Vec<u8>, ttl_secs: Option<u64>) -> Result<URI> {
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
        let (tier, uri, remote_compressed) = {
            let ram_cap = self.live_ram_cap_bytes();
            let current_ram = self.state.read().map(|s| s.ram_used_bytes).unwrap_or(0);
            if size <= ram_cap && current_ram.saturating_add(size) > ram_cap {
                let needed = current_ram.saturating_add(size).saturating_sub(ram_cap);
                let _ = self.spill_cold(needed).await?;
            }

            let after_spill_ram = self.state.read().map(|s| s.ram_used_bytes).unwrap_or(0);
            if size <= ram_cap && after_spill_ram.saturating_add(size) <= ram_cap {
                let mrl = self.ram_uri(clean_key)?;
                mrl.write_shared(Arc::new(data))?;
                (MemoryTier::Ram, URI::from(mrl), false)
            } else {
                self.ensure_disk_headroom(size).await?;
                let current_disk = self.state.read().map(|s| s.disk_used_bytes).unwrap_or(0);
                if self.disk_needs_remote_spill(current_disk, size) {
                    let (r_uri, comp) = self.write_remote_block(clean_key, &data).await?;
                    (MemoryTier::RemoteS3, r_uri, comp)
                } else {
                    let lrl = self.disk_uri(clean_key);
                    let stream = stream_from_bytes(data, &self.config.stream_batch);
                    lrl.write_stream(stream, &self.config.stream_batch).await?;
                    (MemoryTier::DiskDram, URI::from(lrl), false)
                }
            }
        };

        #[cfg(target_arch = "wasm32")]
        let (tier, uri, remote_compressed) = {
            let ram_cap = self.live_ram_cap_bytes();
            let current_ram = self.state.read().map(|s| s.ram_used_bytes).unwrap_or(0);
            if self.remote_spill_configured().is_some()
                && size <= ram_cap
                && current_ram.saturating_add(size) > ram_cap
            {
                let needed = current_ram.saturating_add(size).saturating_sub(ram_cap);
                let _ = self.spill_cold(needed).await?;
            }
            let after_spill_ram = self.state.read().map(|s| s.ram_used_bytes).unwrap_or(0);
            if self.remote_spill_configured().is_some()
                && (size > ram_cap || after_spill_ram.saturating_add(size) > ram_cap)
            {
                let (r_uri, comp) = self.write_remote_block(clean_key, &data).await?;
                (MemoryTier::RemoteS3, r_uri, comp)
            } else {
                let mrl = self.ram_uri(clean_key)?;
                mrl.write_shared(Arc::new(data))?;
                (MemoryTier::Ram, URI::from(mrl), false)
            }
        };

        {
            let mut guard = self
                .state
                .write()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            match tier {
                MemoryTier::Ram | MemoryTier::Gpu => guard.ram_used_bytes += size,
                MemoryTier::DiskDram => {
                    guard.disk_used_bytes += size;
                    guard.total_spills += 1;
                }
                MemoryTier::RemoteS3 => {
                    guard.s3_bytes += size;
                    guard.s3_spills += 1;
                }
            }
            guard.entries.insert(
                clean_key.to_string(),
                DramEntry {
                    key: clean_key.to_string(),
                    tier,
                    uri: uri.clone(),
                    size_bytes: size,
                    remote_compressed,
                    hits: 0,
                    pinned: false,
                    last_accessed: Instant::now(),
                    expires_at,
                },
            );
        }

        Ok(uri)
    }

    /// Streams arbitrary bytes directly into DiskDram (or RAM on WASM), cascading cold DiskDram blocks to `RemoteS3` if needed.
    pub async fn put_stream(
        &self,
        key: &str,
        stream: ByteStream,
        ttl_secs: Option<u64>,
    ) -> Result<URI> {
        let clean_key = key.trim();
        if clean_key.is_empty() {
            return Err(Error::Config("DramPool key cannot be empty".to_string()));
        }
        let _ = self.remove(clean_key).await?;

        #[cfg(not(target_arch = "wasm32"))]
        let (tier, size, uri) = {
            self.ensure_disk_headroom(self.config.stream_batch.batch_bytes as u64)
                .await?;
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
                MemoryTier::RemoteS3 => guard.s3_bytes += size,
            }
            guard.entries.insert(
                clean_key.to_string(),
                DramEntry {
                    key: clean_key.to_string(),
                    tier,
                    uri: uri.clone(),
                    size_bytes: size,
                    remote_compressed: false,
                    hits: 0,
                    pinned: false,
                    last_accessed: Instant::now(),
                    expires_at,
                },
            );
        }

        // If streaming exceeded `disk_cap_bytes` and `remote_spill_uri` is configured, rebalance excess to `RemoteS3`.
        self.ensure_disk_headroom(0).await?;

        Ok(uri)
    }

    /// Zero-copy read via `URI::read_mmap()` (`MappedBytes::Shared` in RAM, OS `MappedBytes::Mmap`
    /// on DiskDram, or verified LZ4-decompressed `MappedBytes::Shared` from `RemoteS3`).
    /// Automatically promotes `RemoteS3 -> DiskDram` / `Ram` and hot `DiskDram -> Ram` when headroom allows.
    pub async fn get_mmap(&self, key: &str) -> Result<Option<MappedBytes>> {
        let clean_key = key.trim();
        let (uri, tier, size, remote_compressed, hits, expired) = {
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
                entry.remote_compressed,
                entry.hits,
                is_expired,
            )
        };

        if expired {
            let _ = self.remove(clean_key).await?;
            return Ok(None);
        }

        if tier == MemoryTier::RemoteS3 {
            let frame = match uri.read_bytes().await {
                Ok(b) => b,
                Err(Error::Io(ref io_err)) if io_err.kind() == std::io::ErrorKind::NotFound => {
                    let _ = self.remove(clean_key).await?;
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };
            let is_compressed = remote_compressed || uri.path().ends_with(".lz4");
            let raw = decode_remote_spill_frame(&frame, is_compressed)?;
            let shared = Arc::new(raw);

            let ram_cap = self.live_ram_cap_bytes();
            let current_ram = self.state.read().map(|s| s.ram_used_bytes).unwrap_or(0);
            if hits >= self.config.promote_after_hits
                && size <= ram_cap
                && current_ram.saturating_add(size) <= ram_cap
            {
                let _ = self
                    .promote_remote_to_ram(clean_key, Arc::clone(&shared))
                    .await;
            } else {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let current_disk = self.state.read().map(|s| s.disk_used_bytes).unwrap_or(0);
                    if size <= self.config.disk_cap_bytes
                        && current_disk.saturating_add(size) <= self.config.disk_cap_bytes
                        && self.live_available_disk_bytes() >= self.config.min_free_disk_bytes
                    {
                        let _ = self
                            .promote_remote_to_disk(clean_key, Arc::clone(&shared))
                            .await;
                    }
                }
            }

            return Ok(Some(MappedBytes::Shared(shared)));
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
            if size <= ram_cap && current_ram.saturating_add(size) <= ram_cap {
                let shared = Arc::new(mapped.to_vec());
                drop(mapped); // Release OS mmap file lock before unlinking `.dram` file on Windows!
                let _ = self
                    .promote_disk_to_ram_shared(clean_key, Arc::clone(&shared))
                    .await;
                return Ok(Some(MappedBytes::Shared(shared)));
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

    /// Stores standardized Apache Arrow `RecordBatch`es in tiered DRAM (`Ram`, `DiskDram`, or `RemoteS3`)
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
        self.put_owned(key, ipc_bytes, ttl_secs).await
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

    /// Returns the current storage tier (`Ram`, `DiskDram`, or `RemoteS3`) for `key`, if present.
    pub fn tier_of(&self, key: &str) -> Option<MemoryTier> {
        self.state.read().ok()?.entries.get(key.trim()).map(|e| e.tier)
    }

    /// Returns the active backing `URI` for `key`, if present.
    pub fn uri_of(&self, key: &str) -> Option<URI> {
        self.state
            .read()
            .ok()?
            .entries
            .get(key.trim())
            .map(|e| e.uri.clone())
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

    /// Spills least-recently-used RAM allocations to `.cache/yggdryl/dram` (cascading cold DiskDram
    /// blocks to `RemoteS3` when disk budget or `min_free_disk_bytes` requires) until at least
    /// `target_free_bytes` have been freed from RAM. Returns bytes spilled from RAM.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn spill_cold(&self, target_free_bytes: u64) -> Result<u64> {
        if target_free_bytes == 0 {
            return Ok(0);
        }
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

            self.ensure_disk_headroom(size).await?;
            let current_disk = self.state.read().map(|s| s.disk_used_bytes).unwrap_or(0);

            if self.disk_needs_remote_spill(current_disk, size) {
                let (remote_uri, compress) =
                    self.write_remote_block(&key, mapped.as_slice()).await?;
                drop(mapped);
                let _ = old_uri.delete().await;

                if let Ok(mut guard) = self.state.write() {
                    if let Some(entry) = guard.entries.get_mut(&key) {
                        if entry.tier == MemoryTier::Ram {
                            entry.tier = MemoryTier::RemoteS3;
                            entry.uri = remote_uri;
                            entry.remote_compressed = compress;
                            guard.ram_used_bytes = guard.ram_used_bytes.saturating_sub(size);
                            guard.s3_bytes = guard.s3_bytes.saturating_add(size);
                            guard.s3_spills += 1;
                            guard.total_spills += 1;
                            spilled = spilled.saturating_add(size);
                        }
                    }
                }
            } else {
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
                        if entry.tier == MemoryTier::Ram {
                            entry.tier = MemoryTier::DiskDram;
                            entry.uri = URI::from(disk_lrl);
                            entry.remote_compressed = false;
                            guard.ram_used_bytes = guard.ram_used_bytes.saturating_sub(size);
                            guard.disk_used_bytes = guard.disk_used_bytes.saturating_add(size);
                            guard.total_spills += 1;
                            spilled = spilled.saturating_add(size);
                        }
                    }
                }
            }
        }
        Ok(spilled)
    }

    /// WebAssembly mode: spills cold RAM entries directly to `RemoteS3` when `remote_spill_uri` is configured, else no-op.
    #[cfg(target_arch = "wasm32")]
    pub async fn spill_cold(&self, target_free_bytes: u64) -> Result<u64> {
        if self.remote_spill_configured().is_none() || target_free_bytes == 0 {
            return Ok(0);
        }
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

        let mut spilled = 0u64;
        for (key, old_uri, size) in victims {
            if spilled >= target_free_bytes {
                break;
            }
            let Ok(mapped) = old_uri.read_mmap().await else {
                continue;
            };
            let (remote_uri, compress) = self.write_remote_block(&key, mapped.as_slice()).await?;
            drop(mapped);
            let _ = old_uri.delete().await;

            if let Ok(mut guard) = self.state.write() {
                if let Some(entry) = guard.entries.get_mut(&key) {
                    if entry.tier == MemoryTier::Ram {
                        entry.tier = MemoryTier::RemoteS3;
                        entry.uri = remote_uri;
                        entry.remote_compressed = compress;
                        guard.ram_used_bytes = guard.ram_used_bytes.saturating_sub(size);
                        guard.s3_bytes = guard.s3_bytes.saturating_add(size);
                        guard.s3_spills += 1;
                        guard.total_spills += 1;
                        spilled = spilled.saturating_add(size);
                    }
                }
            }
        }
        Ok(spilled)
    }

    async fn promote_disk_to_ram_shared(&self, key: &str, shared: Arc<Vec<u8>>) -> Result<bool> {
        let mrl = self.ram_uri(key)?;
        mrl.write_shared(shared)?;
        let old_disk_uri = {
            let mut guard = self
                .state
                .write()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            match guard.entries.get_mut(key) {
                Some(entry) if entry.tier == MemoryTier::DiskDram => {
                    let old = entry.uri.clone();
                    let sz = entry.size_bytes;
                    entry.tier = MemoryTier::Ram;
                    entry.uri = URI::from(mrl.clone());
                    entry.remote_compressed = false;
                    guard.disk_used_bytes = guard.disk_used_bytes.saturating_sub(sz);
                    guard.ram_used_bytes = guard.ram_used_bytes.saturating_add(sz);
                    guard.total_promotions += 1;
                    Some(old)
                }
                _ => None,
            }
        };
        let Some(old_disk_uri) = old_disk_uri else {
            let _ = mrl.delete().await;
            return Ok(false);
        };
        let _ = old_disk_uri.delete().await;
        Ok(true)
    }

    async fn promote_remote_to_ram(&self, key: &str, shared: Arc<Vec<u8>>) -> Result<bool> {
        let mrl = self.ram_uri(key)?;
        mrl.write_shared(shared)?;
        let old_remote_uri = {
            let mut guard = self
                .state
                .write()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            match guard.entries.get_mut(key) {
                Some(entry) if entry.tier == MemoryTier::RemoteS3 => {
                    let old = entry.uri.clone();
                    let sz = entry.size_bytes;
                    entry.tier = MemoryTier::Ram;
                    entry.uri = URI::from(mrl.clone());
                    entry.remote_compressed = false;
                    guard.s3_bytes = guard.s3_bytes.saturating_sub(sz);
                    guard.ram_used_bytes = guard.ram_used_bytes.saturating_add(sz);
                    guard.s3_promotions += 1;
                    guard.total_promotions += 1;
                    Some(old)
                }
                _ => None,
            }
        };
        let Some(old_remote_uri) = old_remote_uri else {
            let _ = mrl.delete().await;
            return Ok(false);
        };
        let _ = old_remote_uri.delete().await;
        Ok(true)
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn promote_remote_to_disk(&self, key: &str, shared: Arc<Vec<u8>>) -> Result<bool> {
        let disk_lrl = self.disk_uri(key);
        let stream = stream_from_shared(shared, &self.config.stream_batch);
        disk_lrl
            .write_stream(stream, &self.config.stream_batch)
            .await?;
        let old_remote_uri = {
            let mut guard = self
                .state
                .write()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            match guard.entries.get_mut(key) {
                Some(entry) if entry.tier == MemoryTier::RemoteS3 => {
                    let old = entry.uri.clone();
                    let sz = entry.size_bytes;
                    entry.tier = MemoryTier::DiskDram;
                    entry.uri = URI::from(disk_lrl.clone());
                    entry.remote_compressed = false;
                    guard.s3_bytes = guard.s3_bytes.saturating_sub(sz);
                    guard.disk_used_bytes = guard.disk_used_bytes.saturating_add(sz);
                    guard.s3_promotions += 1;
                    Some(old)
                }
                _ => None,
            }
        };
        let Some(old_remote_uri) = old_remote_uri else {
            let _ = disk_lrl.delete().await;
            return Ok(false);
        };
        let _ = old_remote_uri.delete().await;
        Ok(true)
    }

    /// Internal Defragmenter & 3-Tier Rebalancer:
    /// 1. Reclaims TTL-expired allocations across all 3 tiers.
    /// 2. Compacts fragmented / oversized `RamStore` `Vec<u8>` buffers exceeding `defrag_slack_threshold_ratio`.
    /// 3. Demotes excess cold `Ram` blocks to `DiskDram` and excess cold `DiskDram` blocks to `RemoteS3`.
    /// 4. Resolves hot-vs-cold cross-tier inversions, demoting colder fast-tier blocks when needed
    ///    and promoting hot `RemoteS3` / `DiskDram` blocks (`hits >= promote_after_hits`) upward.
    pub async fn defragment_and_rebalance(&self) -> Result<DefragReport> {
        let t0 = monotonic_now_ns();
        let now = Instant::now();
        let mut report = DefragReport::default();

        // 1. Reclaim TTL-expired entries across all tiers.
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
                report.expired_reclaimed += 1;
                report.rebalanced_bytes = report.rebalanced_bytes.saturating_add(sz);
            }
        }

        // 2. Compact oversized / fragmented `RamStore` buffers (`(capacity - len) / capacity >= defrag_slack_threshold_ratio`).
        let slack_threshold = self.config.defrag_slack_threshold_ratio.clamp(0.0, 1.0);
        let ram_keys: Vec<String> = {
            let guard = self
                .state
                .read()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            guard
                .entries
                .values()
                .filter(|e| e.tier == MemoryTier::Ram)
                .map(|e| e.key.clone())
                .collect()
        };
        for key in ram_keys {
            if let Ok(mrl) = self.ram_uri(&key) {
                if let Some(shared) = mrl.read_shared() {
                    let cap = shared.capacity();
                    let len = shared.len();
                    if cap > len {
                        let slack = cap - len;
                        let ratio = (slack as f64) / (cap as f64);
                        if ratio >= slack_threshold {
                            let mut tight = Vec::with_capacity(len);
                            tight.extend_from_slice(&shared);
                            drop(shared);
                            if mrl.write_shared(Arc::new(tight)).is_ok() {
                                report.compacted_ram_entries += 1;
                                report.compacted_ram_slack_bytes = report
                                    .compacted_ram_slack_bytes
                                    .saturating_add(slack as u64);
                                report.rebalanced_bytes =
                                    report.rebalanced_bytes.saturating_add(slack as u64);
                            }
                        }
                    }
                }
            }
        }

        // 3. Enforce RAM soft cap & Disk cap by demoting cold blocks downward.
        let ram_cap = self.live_ram_cap_bytes();
        let current_ram = self.state.read().map(|s| s.ram_used_bytes).unwrap_or(0);
        if current_ram > ram_cap {
            let excess = current_ram - ram_cap;
            let ram_before_count = self
                .state
                .read()
                .map(|s| {
                    s.entries
                        .values()
                        .filter(|e| e.tier == MemoryTier::Ram)
                        .count()
                })
                .unwrap_or(0);
            let spilled_bytes = self.spill_cold(excess).await?;
            let ram_after_count = self
                .state
                .read()
                .map(|s| {
                    s.entries
                        .values()
                        .filter(|e| e.tier == MemoryTier::Ram)
                        .count()
                })
                .unwrap_or(0);
            report.demoted_ram_to_disk += ram_before_count.saturating_sub(ram_after_count);
            report.rebalanced_bytes = report.rebalanced_bytes.saturating_add(spilled_bytes);
        }

        if self.remote_spill_configured().is_some() {
            let current_disk = self.state.read().map(|s| s.disk_used_bytes).unwrap_or(0);
            if self.disk_needs_remote_spill(current_disk, 0) {
                let target_free =
                    if self.live_available_disk_bytes() < self.config.min_free_disk_bytes {
                        current_disk
                    } else {
                        current_disk.saturating_sub(self.config.disk_cap_bytes)
                    };
                if target_free > 0 {
                    let disk_before_count = self
                        .state
                        .read()
                        .map(|s| {
                            s.entries
                                .values()
                                .filter(|e| e.tier == MemoryTier::DiskDram)
                                .count()
                        })
                        .unwrap_or(0);
                    let s3_spilled = self.spill_disk_to_remote(target_free).await?;
                    let disk_after_count = self
                        .state
                        .read()
                        .map(|s| {
                            s.entries
                                .values()
                                .filter(|e| e.tier == MemoryTier::DiskDram)
                                .count()
                        })
                        .unwrap_or(0);
                    report.demoted_disk_to_s3 += disk_before_count.saturating_sub(disk_after_count);
                    report.rebalanced_bytes = report.rebalanced_bytes.saturating_add(s3_spilled);
                }
            }
        }

        // 4. Promote hot `RemoteS3` & `DiskDram` blocks (`hits >= promote_after_hits`) to `Ram`
        // (evicting colder unpinned `Ram` blocks with `hits < promote_after_hits && hits < hot.hits` when needed).
        let hot_for_ram: Vec<(String, MemoryTier, URI, u64, bool, u32)> = {
            let guard = self
                .state
                .read()
                .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
            let mut candidates: Vec<&DramEntry> = guard
                .entries
                .values()
                .filter(|e| {
                    matches!(e.tier, MemoryTier::DiskDram | MemoryTier::RemoteS3)
                        && e.hits >= self.config.promote_after_hits
                        && e.size_bytes <= ram_cap
                })
                .collect();
            candidates.sort_by(|a, b| {
                b.hits
                    .cmp(&a.hits)
                    .then_with(|| b.last_accessed.cmp(&a.last_accessed))
            });
            candidates
                .into_iter()
                .map(|e| {
                    (
                        e.key.clone(),
                        e.tier,
                        e.uri.clone(),
                        e.size_bytes,
                        e.remote_compressed,
                        e.hits,
                    )
                })
                .collect()
        };

        for (key, from_tier, uri, size, remote_comp, hot_hits) in hot_for_ram {
            let cur_ram = self.state.read().map(|s| s.ram_used_bytes).unwrap_or(0);
            if cur_ram.saturating_add(size) > ram_cap {
                let needed = cur_ram.saturating_add(size).saturating_sub(ram_cap);
                let cold_ram_available: u64 = self
                    .state
                    .read()
                    .map(|g| {
                        g.entries
                            .values()
                            .filter(|e| {
                                e.tier == MemoryTier::Ram
                                    && !e.pinned
                                    && e.hits < self.config.promote_after_hits
                                    && e.hits < hot_hits
                            })
                            .map(|e| e.size_bytes)
                            .sum()
                    })
                    .unwrap_or(0);
                if cold_ram_available < needed {
                    continue;
                }
                let ram_before = self
                    .state
                    .read()
                    .map(|s| {
                        s.entries
                            .values()
                            .filter(|e| e.tier == MemoryTier::Ram)
                            .count()
                    })
                    .unwrap_or(0);
                let s3_before = self
                    .state
                    .read()
                    .map(|s| {
                        s.entries
                            .values()
                            .filter(|e| e.tier == MemoryTier::RemoteS3)
                            .count()
                    })
                    .unwrap_or(0);
                let demoted_bytes = self.spill_cold(needed).await?;
                let ram_after = self
                    .state
                    .read()
                    .map(|s| {
                        s.entries
                            .values()
                            .filter(|e| e.tier == MemoryTier::Ram)
                            .count()
                    })
                    .unwrap_or(0);
                let s3_after = self
                    .state
                    .read()
                    .map(|s| {
                        s.entries
                            .values()
                            .filter(|e| e.tier == MemoryTier::RemoteS3)
                            .count()
                    })
                    .unwrap_or(0);
                report.demoted_ram_to_disk += ram_before.saturating_sub(ram_after);
                report.demoted_disk_to_s3 += s3_after.saturating_sub(s3_before);
                report.rebalanced_bytes = report.rebalanced_bytes.saturating_add(demoted_bytes);
            }

            let cur_ram_after = self.state.read().map(|s| s.ram_used_bytes).unwrap_or(0);
            if cur_ram_after.saturating_add(size) > ram_cap {
                continue;
            }

            match from_tier {
                MemoryTier::RemoteS3 => {
                    let Ok(frame) = uri.read_bytes().await else {
                        continue;
                    };
                    let is_comp = remote_comp || uri.path().ends_with(".lz4");
                    let Ok(raw) = decode_remote_spill_frame(&frame, is_comp) else {
                        continue;
                    };
                    if self
                        .promote_remote_to_ram(&key, Arc::new(raw))
                        .await
                        .unwrap_or(false)
                    {
                        report.promoted_to_ram += 1;
                        report.rebalanced_bytes = report.rebalanced_bytes.saturating_add(size);
                    }
                }
                MemoryTier::DiskDram => {
                    let Ok(mapped) = uri.read_mmap().await else {
                        continue;
                    };
                    let shared = Arc::new(mapped.to_vec());
                    drop(mapped);
                    if self
                        .promote_disk_to_ram_shared(&key, shared)
                        .await
                        .unwrap_or(false)
                    {
                        report.promoted_to_ram += 1;
                        report.rebalanced_bytes = report.rebalanced_bytes.saturating_add(size);
                    }
                }
                MemoryTier::Ram | MemoryTier::Gpu => {}
            }
        }

        // 5. Promote remaining warm/hot `RemoteS3` entries (`hits > 0`) up into `DiskDram` when disk headroom permits.
        #[cfg(not(target_arch = "wasm32"))]
        {
            let warm_remote: Vec<(String, URI, u64, bool, u32)> = {
                let guard = self
                    .state
                    .read()
                    .map_err(|_| Error::Cache("DramPool lock poisoned".to_string()))?;
                let mut candidates: Vec<&DramEntry> = guard
                    .entries
                    .values()
                    .filter(|e| {
                        e.tier == MemoryTier::RemoteS3
                            && e.hits > 0
                            && e.size_bytes <= self.config.disk_cap_bytes
                    })
                    .collect();
                candidates.sort_by(|a, b| {
                    b.hits
                        .cmp(&a.hits)
                        .then_with(|| b.last_accessed.cmp(&a.last_accessed))
                });
                candidates
                    .into_iter()
                    .map(|e| {
                        (
                            e.key.clone(),
                            e.uri.clone(),
                            e.size_bytes,
                            e.remote_compressed,
                            e.hits,
                        )
                    })
                    .collect()
            };

            for (key, uri, size, remote_comp, warm_hits) in warm_remote {
                if self.live_available_disk_bytes() < self.config.min_free_disk_bytes {
                    break;
                }
                let cur_disk = self.state.read().map(|s| s.disk_used_bytes).unwrap_or(0);
                if cur_disk.saturating_add(size) > self.config.disk_cap_bytes {
                    let needed = cur_disk
                        .saturating_add(size)
                        .saturating_sub(self.config.disk_cap_bytes);
                    let colder_disk_bytes: u64 = self
                        .state
                        .read()
                        .map(|g| {
                            g.entries
                                .values()
                                .filter(|e| {
                                    e.tier == MemoryTier::DiskDram
                                        && !e.pinned
                                        && e.hits < warm_hits
                                })
                                .map(|e| e.size_bytes)
                                .sum()
                        })
                        .unwrap_or(0);
                    if colder_disk_bytes < needed || self.remote_spill_configured().is_none() {
                        continue;
                    }
                    let disk_before = self
                        .state
                        .read()
                        .map(|s| {
                            s.entries
                                .values()
                                .filter(|e| e.tier == MemoryTier::DiskDram)
                                .count()
                        })
                        .unwrap_or(0);
                    let s3_spilled = self.spill_disk_to_remote(needed).await?;
                    let disk_after = self
                        .state
                        .read()
                        .map(|s| {
                            s.entries
                                .values()
                                .filter(|e| e.tier == MemoryTier::DiskDram)
                                .count()
                        })
                        .unwrap_or(0);
                    report.demoted_disk_to_s3 += disk_before.saturating_sub(disk_after);
                    report.rebalanced_bytes = report.rebalanced_bytes.saturating_add(s3_spilled);
                }

                let cur_disk_after = self.state.read().map(|s| s.disk_used_bytes).unwrap_or(0);
                if cur_disk_after.saturating_add(size) > self.config.disk_cap_bytes {
                    continue;
                }

                let Ok(frame) = uri.read_bytes().await else {
                    continue;
                };
                let is_comp = remote_comp || uri.path().ends_with(".lz4");
                let Ok(raw) = decode_remote_spill_frame(&frame, is_comp) else {
                    continue;
                };
                if self
                    .promote_remote_to_disk(&key, Arc::new(raw))
                    .await
                    .unwrap_or(false)
                {
                    report.promoted_s3_to_disk += 1;
                    report.rebalanced_bytes = report.rebalanced_bytes.saturating_add(size);
                }
            }
        }

        report.elapsed_ns = (monotonic_now_ns() - t0).max(0);
        if let Ok(mut guard) = self.state.write() {
            guard.defragmentations += 1;
            guard.rebalanced_bytes = guard
                .rebalanced_bytes
                .saturating_add(report.rebalanced_bytes);
        }

        Ok(report)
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
                    MemoryTier::RemoteS3 => {
                        guard.s3_bytes = guard.s3_bytes.saturating_sub(entry.size_bytes);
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
    /// 1. Reclaims all TTL-expired entries across RAM, DiskDram, and RemoteS3.
    /// 2. Enforces `disk_cap_bytes` (spilling to `RemoteS3` if configured, otherwise evicting coldest unpinned DiskDram entries).
    /// 3. Sweeps orphaned `.dram` files in `.cache/yggdryl/dram` not owned by any live session via `Lrl::delete()`.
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

        // 2. Enforce disk DRAM capacity cap (offloading to RemoteS3 first if configured, else LRU eviction).
        let current_disk = self.state.read().map(|s| s.disk_used_bytes).unwrap_or(0);
        if current_disk > self.config.disk_cap_bytes && self.remote_spill_configured().is_some() {
            let _ = self
                .spill_disk_to_remote(current_disk - self.config.disk_cap_bytes)
                .await?;
        }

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

        // 3. Sweep orphaned `.dram` files on disk not referenced by any active entry or sibling live session.
        #[cfg(not(target_arch = "wasm32"))]
        {
            let active_paths: HashSet<PathBuf> = {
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
            let live_sessions: HashSet<String> = ACTIVE_DRAM_SESSIONS
                .read()
                .map(|s| s.clone())
                .unwrap_or_default();

            if let Ok(mut rd) = tokio::fs::read_dir(&self.config.dram_dir).await {
                while let Ok(Some(ent)) = rd.next_entry().await {
                    let path = ent.path();
                    if path.extension().and_then(|s| s.to_str()) == Some("dram")
                        && !active_paths.contains(&path)
                    {
                        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                        let owned_by_other_live = fname
                            .split_once("__")
                            .is_some_and(|(sid, _)| sid != self.session_id && live_sessions.contains(sid));
                        if !owned_by_other_live {
                            let sz = ent.metadata().await.map(|m| m.len()).unwrap_or(0);
                            if Lrl::from_path(&path).delete().await.unwrap_or(false) {
                                report.orphans_swept += 1;
                                report.reclaimed_bytes += sz;
                            }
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
        let mut ram_entries = 0usize;
        let mut disk_entries = 0usize;
        let mut s3_entries = 0usize;
        for entry in guard.entries.values() {
            match entry.tier {
                MemoryTier::Ram | MemoryTier::Gpu => ram_entries += 1,
                MemoryTier::DiskDram => disk_entries += 1,
                MemoryTier::RemoteS3 => s3_entries += 1,
            }
        }
        DramStats {
            gpu_budget_bytes,
            ram_cap_bytes,
            disk_cap_bytes: self.config.disk_cap_bytes,
            ram_used_bytes: guard.ram_used_bytes,
            disk_used_bytes: guard.disk_used_bytes,
            s3_bytes: guard.s3_bytes,
            ram_entries,
            disk_entries,
            s3_entries,
            total_spills: guard.total_spills,
            total_promotions: guard.total_promotions,
            s3_spills: guard.s3_spills,
            s3_promotions: guard.s3_promotions,
            defragmentations: guard.defragmentations,
            rebalanced_bytes: guard.rebalanced_bytes,
            startup_gc_reclaimed_bytes: guard.startup_gc_reclaimed_bytes,
            startup_gc_files_removed: guard.startup_gc_files_removed,
            gc_runs: guard.gc_runs,
            gc_reclaimed_bytes: guard.gc_reclaimed_bytes,
        }
    }
}

impl Drop for DramPool {
    fn drop(&mut self) {
        if let Ok(mut sessions) = ACTIVE_DRAM_SESSIONS.write() {
            sessions.remove(&self.session_id);
        }
        let _ = ram_store().remove_prefix(&format!("mem://{}/", self.namespace));

        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Ok(guard) = self.state.read() {
                for entry in guard.entries.values() {
                    if entry.tier == MemoryTier::DiskDram {
                        if let Some(path) = entry.uri.as_lri().and_then(|l| l.to_path().ok()) {
                            let _ = std::fs::remove_file(path);
                        }
                    }
                }
            }
            let session_prefix = format!("{}__", self.session_id);
            if let Ok(rd) = std::fs::read_dir(&self.config.dram_dir) {
                for ent in rd.flatten() {
                    let path = ent.path();
                    if path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n.starts_with(&session_prefix) && n.ends_with(".dram"))
                    {
                        let _ = std::fs::remove_file(path);
                    }
                }
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn probe_disk_free_space(target_dir: &Path) -> u64 {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    if disks.list().is_empty() {
        return u64::MAX;
    }
    let resolved = std::fs::canonicalize(target_dir).unwrap_or_else(|_| target_dir.to_path_buf());
    let mut best_mount_len = 0usize;
    let mut matched_avail: Option<u64> = None;

    for disk in disks.list() {
        let mount = disk.mount_point();
        let mount_canon = std::fs::canonicalize(mount).unwrap_or_else(|_| mount.to_path_buf());
        if resolved.starts_with(&mount_canon) || target_dir.starts_with(mount) {
            let m_len = mount_canon.as_os_str().len().max(mount.as_os_str().len());
            if m_len >= best_mount_len {
                best_mount_len = m_len;
                matched_avail = Some(disk.available_space());
            }
        }
    }

    matched_avail.unwrap_or_else(|| {
        disks
            .list()
            .iter()
            .map(sysinfo::Disk::available_space)
            .max()
            .unwrap_or(u64::MAX)
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn measure_dir_tree(dir: &Path) -> (u64, usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut total_bytes = 0u64;
    let mut total_files = 0usize;
    for ent in rd.flatten() {
        let Ok(meta) = ent.metadata() else {
            continue;
        };
        if meta.is_dir() {
            let (b, c) = measure_dir_tree(&ent.path());
            total_bytes = total_bytes.saturating_add(b);
            total_files = total_files.saturating_add(c);
        } else {
            total_bytes = total_bytes.saturating_add(meta.len());
            total_files += 1;
        }
    }
    (total_bytes, total_files)
}

#[cfg(not(target_arch = "wasm32"))]
fn sweep_stale_children_in_dir(dir: &Path, now_sys: SystemTime, stale_secs: u64) -> (u64, usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut reclaimed_bytes = 0u64;
    let mut removed_files = 0usize;
    for ent in rd.flatten() {
        let path = ent.path();
        let Ok(meta) = ent.metadata() else {
            continue;
        };
        let age_secs = meta
            .modified()
            .ok()
            .and_then(|m| now_sys.duration_since(m).ok())
            .map(|d| d.as_secs())
            .unwrap_or(u64::MAX);
        if age_secs < stale_secs {
            continue;
        }
        if meta.is_dir() {
            let (b, c) = measure_dir_tree(&path);
            if std::fs::remove_dir_all(&path).is_ok() {
                reclaimed_bytes = reclaimed_bytes.saturating_add(b);
                removed_files = removed_files.saturating_add(c.max(1));
            }
        } else {
            let sz = meta.len();
            if std::fs::remove_file(&path).is_ok() {
                reclaimed_bytes = reclaimed_bytes.saturating_add(sz);
                removed_files += 1;
            }
        }
    }
    (reclaimed_bytes, removed_files)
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
