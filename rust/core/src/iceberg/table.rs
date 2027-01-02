//! Realtime Read/Write Optimized Apache Iceberg v3 Table Engine (`IcebergTable`).
//!
//! Features:
//! - Full Iceberg v3 (`format-version: 3`) commits with optimistic concurrency control (OCC)
//! - Standardized Apache Arrow IPC data files chunked to `chunk_size_rows`
//! - Default **Hourly Partitioning** (`data/branch=<b>/hour=YYYY-MM-DD-HH/part-<seq>.arrow`)
//! - Per-branch realtime `BranchMemTable` + crash-safe Arrow IPC WAL for sub-millisecond writes
//!   and Read-Your-Own-Writes consistency
//! - Zero-IO hourly partition + zone-map + category/kind bitmap pruning & Arrow projection pushdown
//! - Iceberg v3 unified binary Deletion Vectors (`DeletionVector`, single active DV per data file)
//! - Named Branches & Tags (`create_branch`, `merge_branch`, `rollback_branch`, `scan_as_of`)
//! - Compaction (`compact_branch`) & multi-branch-aware Snapshot Expiration (`expire_snapshots`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, RwLock};

use arrow_array::{
    Array, ArrayRef, BooleanArray, Float32Array, Float64Array, Int8Array, Int16Array, Int32Array,
    Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampNanosecondArray, TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array,
    UInt64Array,
};
use arrow_schema::{DataType, Schema};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::expr::{BaseExpression, Expression};
use crate::iceberg::spec::{
    ChunkZoneStats, DataFileContent, DeletionVector, IcebergDataFile, IcebergManifest,
    IcebergManifestList, IcebergPartitionSpec, IcebergSchema, IcebergSnapshot, IcebergSnapshotRef,
    IcebergTableMetadata, IcebergTableProperties, IsolationLevel, MAIN_BRANCH, ManifestEntry,
    ManifestEntryStatus, ManifestListEntry, MetadataLogEntry, NANOS_PER_MILLI, NANOS_PER_SEC,
    PROP_COMMIT_RETRY_MAX_WAIT_MS, PROP_COMMIT_RETRY_MIN_WAIT_MS, PROP_COMMIT_RETRY_NUM_RETRIES,
    PROP_COMMIT_RETRY_TOTAL_TIMEOUT_MS, PROP_HISTORY_EXPIRE_MIN_SNAPSHOTS_TO_KEEP,
    PROP_ISOLATION_LEVEL, PROP_READ_RETRY_MAX_WAIT_MS, PROP_READ_RETRY_MIN_WAIT_MS,
    PROP_READ_RETRY_NUM_RETRIES, PartitionTransform, SnapshotLogEntry, SnapshotRefType,
    compute_literal_partition_value, compute_partition_transform_value, epoch_hour_from_nanos,
    hive_escape_partition_value, hour_bucket_from_epoch_hour, monotonic_now_ns, normalize_to_nanos,
};
use crate::memory::variant::{
    RecordBatchStream, chunk_record_batch, decode_mapped_arrow_batches, encode_batches_arrow_file,
};
use crate::uri::{BaseURI, MappedBytes, StreamBatchConfig, URI, URL, stream_from_bytes};

fn default_commit_min_wait_ms() -> u64 {
    10
}
fn default_commit_max_wait_ms() -> u64 {
    1_000
}
fn default_commit_total_timeout_ms() -> u64 {
    30_000
}
fn default_read_retries() -> usize {
    4
}
fn default_read_min_wait_ms() -> u64 {
    5
}
fn default_read_max_wait_ms() -> u64 {
    250
}

/// Tuning configuration for `IcebergTable` chunking, realtime buffering, partitioning,
/// `Snapshot` / `Serializable` isolation, and best-effort read/write concurrency retries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IcebergConfig {
    /// Target rows per persisted Arrow IPC data file chunk (default: `128`).
    pub chunk_size_rows: usize,
    /// Buffered rows per branch in `BranchMemTable` before auto-committing a snapshot (default: `128`).
    pub auto_commit_rows: usize,
    /// Partition data files by hour (`hour=YYYY-MM-DD-HH`) using `timestamp_column` when `partition_spec` is `None` (default: `true`).
    pub hourly_partitioned: bool,
    /// Column name carrying 64-bit UTC nanosecond timestamps (default: `"created_at_ns"`).
    pub timestamp_column: String,
    /// Persist uncommitted realtime rows to `wal/<branch>.wal.arrow` for crash recovery (default: `true`).
    pub enable_wal: bool,
    /// Minimum snapshots kept per branch during `expire_snapshots` (default: `4`).
    pub min_snapshots_to_keep: usize,
    /// Maximum optimistic concurrency control (OCC) commit retries on concurrent writers (default: `8`).
    pub max_commit_retries: usize,
    /// Default transaction isolation level (default: [`IsolationLevel::Snapshot`]).
    #[serde(default)]
    pub isolation_level: IsolationLevel,
    /// Minimum exponential backoff wait in milliseconds on OCC commit retry (default: `10`).
    #[serde(default = "default_commit_min_wait_ms")]
    pub commit_min_wait_ms: u64,
    /// Maximum exponential backoff wait in milliseconds on OCC commit retry (default: `1000`).
    #[serde(default = "default_commit_max_wait_ms")]
    pub commit_max_wait_ms: u64,
    /// Total timeout budget in milliseconds across OCC commit retries (default: `30000`).
    #[serde(default = "default_commit_total_timeout_ms")]
    pub commit_total_timeout_ms: u64,
    /// Best-effort read retry count on transient metadata/manifest/chunk races (default: `4`).
    #[serde(default = "default_read_retries")]
    pub read_retries: usize,
    /// Minimum wait in milliseconds between transient read retries (default: `5`).
    #[serde(default = "default_read_min_wait_ms")]
    pub read_min_wait_ms: u64,
    /// Maximum wait in milliseconds between transient read retries (default: `250`).
    #[serde(default = "default_read_max_wait_ms")]
    pub read_max_wait_ms: u64,
    /// Optional explicit multi-transform [`IcebergPartitionSpec`] (`Identity`, `Hour`, `Day`, `Month`,
    /// `Year`, `Bucket(N)`, `Truncate(W)`). Overrides `hourly_partitioned` when `Some(...)`.
    #[serde(default)]
    pub partition_spec: Option<IcebergPartitionSpec>,
    /// Initial Apache Iceberg v3 table properties merged into `metadata.properties` on table creation.
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
    /// Streaming batch size configuration for `BaseURI` reads/writes.
    pub stream_batch: StreamBatchConfig,
}

impl Default for IcebergConfig {
    fn default() -> Self {
        Self {
            chunk_size_rows: 128,
            auto_commit_rows: 128,
            hourly_partitioned: true,
            timestamp_column: "created_at_ns".to_string(),
            enable_wal: true,
            min_snapshots_to_keep: 4,
            max_commit_retries: 8,
            isolation_level: IsolationLevel::Snapshot,
            commit_min_wait_ms: default_commit_min_wait_ms(),
            commit_max_wait_ms: default_commit_max_wait_ms(),
            commit_total_timeout_ms: default_commit_total_timeout_ms(),
            read_retries: default_read_retries(),
            read_min_wait_ms: default_read_min_wait_ms(),
            read_max_wait_ms: default_read_max_wait_ms(),
            partition_spec: None,
            properties: BTreeMap::new(),
            stream_batch: StreamBatchConfig::default(),
        }
    }
}

impl IcebergConfig {
    fn initial_properties_map(&self) -> BTreeMap<String, String> {
        let mut props = BTreeMap::new();
        props.insert(
            PROP_ISOLATION_LEVEL.to_string(),
            self.isolation_level.to_string(),
        );
        props.insert(
            PROP_COMMIT_RETRY_NUM_RETRIES.to_string(),
            self.max_commit_retries.to_string(),
        );
        props.insert(
            PROP_COMMIT_RETRY_MIN_WAIT_MS.to_string(),
            self.commit_min_wait_ms.to_string(),
        );
        props.insert(
            PROP_COMMIT_RETRY_MAX_WAIT_MS.to_string(),
            self.commit_max_wait_ms.to_string(),
        );
        props.insert(
            PROP_COMMIT_RETRY_TOTAL_TIMEOUT_MS.to_string(),
            self.commit_total_timeout_ms.to_string(),
        );
        props.insert(
            PROP_READ_RETRY_NUM_RETRIES.to_string(),
            self.read_retries.to_string(),
        );
        props.insert(
            PROP_READ_RETRY_MIN_WAIT_MS.to_string(),
            self.read_min_wait_ms.to_string(),
        );
        props.insert(
            PROP_READ_RETRY_MAX_WAIT_MS.to_string(),
            self.read_max_wait_ms.to_string(),
        );
        props.insert(
            PROP_HISTORY_EXPIRE_MIN_SNAPSHOTS_TO_KEEP.to_string(),
            self.min_snapshots_to_keep.to_string(),
        );
        for (k, v) in &self.properties {
            props.insert(k.clone(), v.clone());
        }
        props
    }
}

/// Predicate and projection plan for streaming reads from `IcebergTable`.
#[derive(Debug, Clone)]
pub struct IcebergScanRequest {
    /// Branch or tag name to scan (default: `"main"`).
    pub branch: String,
    /// Optional explicit snapshot ID override (time-travel).
    pub snapshot_id: Option<i64>,
    /// Optional 64-bit UTC nanosecond timestamp override (`as_of_ns` time-travel).
    pub as_of_timestamp_ns: Option<i64>,
    /// Optional inclusive lower bound in 64-bit UTC nanoseconds (drives hourly partition & zone-map pruning).
    pub min_timestamp_ns: Option<i64>,
    /// Optional inclusive upper bound in 64-bit UTC nanoseconds (drives hourly partition & zone-map pruning).
    pub max_timestamp_ns: Option<i64>,
    /// Optional `ContextCategory` code filter (`0..31`, drives chunk bitmap pruning).
    pub category_code: Option<u8>,
    /// Optional bitmask of `MemoryRecordKind` codes (`1 << code`, drives chunk bitmap pruning).
    pub kinds_mask: Option<u32>,
    /// When `true`, skips chunks with zero `is_training_ready == true` rows.
    pub training_only: bool,
    /// Optional column indices for zero-copy Arrow projection pushdown.
    pub projection: Option<Vec<usize>>,
    /// Include uncommitted realtime `BranchMemTable` rows (auto-disabled when time-traveling).
    pub include_realtime_buffer: bool,
    /// Scan newest hourly partitions first (ideal for recent context/audit lookups).
    pub newest_hours_first: bool,
}

impl Default for IcebergScanRequest {
    fn default() -> Self {
        Self {
            branch: MAIN_BRANCH.to_string(),
            snapshot_id: None,
            as_of_timestamp_ns: None,
            min_timestamp_ns: None,
            max_timestamp_ns: None,
            category_code: None,
            kinds_mask: None,
            training_only: false,
            projection: None,
            include_realtime_buffer: true,
            newest_hours_first: true,
        }
    }
}

impl IcebergScanRequest {
    /// Creates a scan request targeting `branch`.
    pub fn on_branch(branch: impl Into<String>) -> Self {
        Self {
            branch: normalize_branch_name(&branch.into()),
            ..Self::default()
        }
    }
}

/// Pushdown & pruning telemetry collected when executing an `Expression` / SQL query on `IcebergTable`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IcebergQueryPlanStats {
    pub branch: String,
    pub snapshot_id: Option<i64>,
    pub files_total: usize,
    pub files_pruned: usize,
    pub pruned_rows: u64,
    pub files_always_true: usize,
    pub files_scanned: usize,
    pub projected_columns: Vec<String>,
    pub pushed_filter_sql: Option<String>,
    pub early_limit_rows: Option<usize>,
    pub realtime_memtable_rows: usize,
    pub planning_elapsed_ns: u64,
}

/// Summary returned by `IcebergTable::compact_branch()`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IcebergCompactionReport {
    pub branch: String,
    pub files_before: usize,
    pub files_after: usize,
    pub deletion_vectors_applied: usize,
    pub rows_compacted: u64,
    pub new_snapshot_id: Option<i64>,
}

/// Summary returned by `IcebergTable::expire_snapshots()`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SnapshotCleanupReport {
    pub snapshots_before: usize,
    pub snapshots_retained: usize,
    pub snapshots_expired: usize,
    pub data_files_deleted: usize,
    pub metadata_files_deleted: usize,
}

/// Summary telemetry for an `IcebergTable`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IcebergTableStats {
    pub table_uuid: String,
    pub format_version: i32,
    pub location: String,
    pub version_number: u64,
    pub last_sequence_number: u64,
    pub next_row_id: u64,
    pub snapshot_count: usize,
    pub branches: Vec<(String, i64)>,
    pub tags: Vec<(String, i64)>,
    pub buffered_realtime_rows: usize,
}

#[derive(Default)]
struct BranchMemTable {
    batches: Vec<RecordBatch>,
    /// In-flight batches currently being committed (`(base_snapshot_id, batches)`), kept visible
    /// to `scan_stream` strictly while `target_snap == base_snapshot_id` for zero-gap MVCC reads!
    flushing: Option<(Option<i64>, Vec<RecordBatch>)>,
    buffered_rows: usize,
}

/// Resolved live state of a single Iceberg snapshot (active data files + active v3 Deletion Vectors).
#[derive(Debug, Clone, Default)]
struct ResolvedSnapshotFiles {
    data_files: Vec<IcebergDataFile>,
    /// Map from `referenced_data_file` relative path -> `(dv_data_file, DeletionVector)`.
    deletion_vectors: HashMap<String, (IcebergDataFile, DeletionVector)>,
}

/// Full Read/Write Realtime Apache Iceberg v3 Table backed by any `URL` (`Lrl`, `Mrl`, `Arl`, `HttpUri`).
pub struct IcebergTable {
    root_url: URL,
    arrow_schema: Arc<Schema>,
    config: IcebergConfig,
    metadata: RwLock<IcebergTableMetadata>,
    memtables: RwLock<HashMap<String, BranchMemTable>>,
    /// Serializes MemTable -> Snapshot flush transitions while preserving non-blocking realtime appends.
    flush_lock: tokio::sync::Mutex<()>,
    /// Serializes intra-process commits while OCC version-hint handles cross-handle/cross-process concurrency.
    commit_lock: tokio::sync::Mutex<()>,
}

impl IcebergTable {
    /// Synchronously opens an existing Iceberg v3 table at `root_url` or initializes a new v3 table
    /// in memory (persisting metadata on first flush/commit), recovering any local WAL files best-effort.
    pub fn open_or_create_sync(
        root_url: URL,
        arrow_schema: Arc<Schema>,
        config: IcebergConfig,
    ) -> Result<Self> {
        let mut loaded_meta: Option<IcebergTableMetadata> = None;

        if let Some(lrl) = root_url.as_lrl() {
            if let Ok(root_path) = lrl.to_path() {
                let _ = std::fs::create_dir_all(root_path.join("metadata"));
                let hint_path = root_path.join("metadata").join("version-hint.text");
                if let Ok(hint_raw) = std::fs::read_to_string(&hint_path) {
                    if let Ok(ver) = hint_raw.trim().parse::<u64>() {
                        let meta_path = root_path
                            .join("metadata")
                            .join(format!("v{ver}.metadata.json"));
                        if let Ok(bytes) = std::fs::read(&meta_path) {
                            loaded_meta = serde_json::from_slice(&bytes).ok();
                        }
                    }
                }
            }
        } else if let Some(mrl) = root_url.as_mrl() {
            if let Ok(hint_mrl) = mrl.join("metadata/version-hint.text") {
                if let Some(shared) = hint_mrl.read_shared() {
                    if let Ok(s) = std::str::from_utf8(&shared) {
                        if let Ok(ver) = s.trim().parse::<u64>() {
                            if let Ok(meta_mrl) =
                                mrl.join(&format!("metadata/v{ver}.metadata.json"))
                            {
                                if let Some(mbytes) = meta_mrl.read_shared() {
                                    loaded_meta = serde_json::from_slice(&mbytes).ok();
                                }
                            }
                        }
                    }
                }
            }
        }

        let ts_field_id = find_timestamp_field_id(&arrow_schema, &config.timestamp_column);
        let meta = loaded_meta.unwrap_or_else(|| {
            let pspec = config.partition_spec.clone().unwrap_or_else(|| {
                if config.hourly_partitioned {
                    IcebergPartitionSpec::hourly(ts_field_id)
                } else {
                    IcebergPartitionSpec::unpartitioned()
                }
            });
            IcebergTableMetadata::new_v3_with_spec_and_props(
                root_url.canonical_string(),
                &arrow_schema,
                pspec,
                config.initial_properties_map(),
            )
        });

        let resolved_schema = meta
            .active_arrow_schema()
            .filter(|s| s.fields().len() == arrow_schema.fields().len())
            .unwrap_or(arrow_schema);
        let mut config = config;
        align_config_timestamp_column(&resolved_schema, &mut config);

        let mut memtables: HashMap<String, BranchMemTable> = HashMap::new();
        // Best-effort WAL recovery on local disk
        if config.enable_wal {
            if let Some(lrl) = root_url.as_lrl() {
                if let Ok(root_path) = lrl.to_path() {
                    let wal_dir = root_path.join("wal");
                    if let Ok(entries) = std::fs::read_dir(&wal_dir) {
                        for ent in entries.flatten() {
                            let p = ent.path();
                            if p.extension().and_then(|e| e.to_str()) == Some("arrow") {
                                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                                    let branch = stem.strip_suffix(".wal").unwrap_or(stem);
                                    if let Ok(bytes) = std::fs::read(&p) {
                                        let mapped =
                                            crate::uri::MappedBytes::Owned(bytes::Bytes::from(bytes));
                                        if let Ok(batches) =
                                            decode_mapped_arrow_batches(&mapped, None)
                                        {
                                            let rows: usize =
                                                batches.iter().map(RecordBatch::num_rows).sum();
                                            if rows > 0 {
                                                memtables.insert(
                                                    branch.to_string(),
                                                    BranchMemTable {
                                                        batches,
                                                        flushing: None,
                                                        buffered_rows: rows,
                                                    },
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(Self {
            root_url,
            arrow_schema: resolved_schema,
            config,
            metadata: RwLock::new(meta),
            memtables: RwLock::new(memtables),
            flush_lock: tokio::sync::Mutex::new(()),
            commit_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// Asynchronously opens an existing Iceberg v3 table at `root_url` without creating it,
    /// using optimistic direct metadata reads with best-effort read retries on transient races.
    pub async fn open_existing(root_url: URL, mut config: IcebergConfig) -> Result<Self> {
        let raw = read_url_bytes_with_retry(
            &root_url,
            "metadata/version-hint.text",
            config.read_retries,
            config.read_min_wait_ms,
            config.read_max_wait_ms,
            false,
        )
        .await
        .map_err(|_| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("Iceberg table at '{root_url}' does not exist"),
            ))
        })?;
        let ver_str = std::str::from_utf8(&raw).map_err(|e| {
            Error::Cache(format!("invalid Iceberg version-hint UTF-8 at '{root_url}': {e}"))
        })?;
        let ver = ver_str.trim().parse::<u64>().map_err(|e| {
            Error::Cache(format!("invalid Iceberg version-hint integer at '{root_url}': {e}"))
        })?;
        let mbytes = read_url_bytes_with_retry(
            &root_url,
            &format!("metadata/v{ver}.metadata.json"),
            config.read_retries,
            config.read_min_wait_ms,
            config.read_max_wait_ms,
            true,
        )
        .await?;
        let meta: IcebergTableMetadata = serde_json::from_slice(&mbytes)?;
        let arrow_schema = meta
            .active_arrow_schema()
            .unwrap_or_else(|| Arc::new(Schema::empty()));
        align_config_timestamp_column(&arrow_schema, &mut config);

        if root_url.as_lrl().is_some() || root_url.as_mrl().is_some() {
            return Self::open_or_create_sync(root_url, arrow_schema, config);
        }

        Ok(Self {
            root_url,
            arrow_schema,
            config,
            metadata: RwLock::new(meta),
            memtables: RwLock::new(HashMap::new()),
            flush_lock: tokio::sync::Mutex::new(()),
            commit_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// Asynchronously opens an existing Iceberg v3 table at `root_url` (local, RAM, S3, or HTTP)
    /// or creates a new v3 table on storage (optimistic direct read — zero preflight `exists()`).
    pub async fn open_or_create(
        root_url: URL,
        arrow_schema: Arc<Schema>,
        mut config: IcebergConfig,
    ) -> Result<Self> {
        if root_url.as_lrl().is_some() || root_url.as_mrl().is_some() {
            return Self::open_or_create_sync(root_url, arrow_schema, config);
        }

        let mut loaded_meta = None;
        if let Ok(raw) = read_url_bytes_with_retry(
            &root_url,
            "metadata/version-hint.text",
            config.read_retries,
            config.read_min_wait_ms,
            config.read_max_wait_ms,
            false,
        )
        .await
        {
            if let Ok(s) = std::str::from_utf8(&raw) {
                if let Ok(ver) = s.trim().parse::<u64>() {
                    if let Ok(mbytes) = read_url_bytes_with_retry(
                        &root_url,
                        &format!("metadata/v{ver}.metadata.json"),
                        config.read_retries,
                        config.read_min_wait_ms,
                        config.read_max_wait_ms,
                        true,
                    )
                    .await
                    {
                        loaded_meta = serde_json::from_slice(&mbytes).ok();
                    }
                }
            }
        }

        let is_fresh = loaded_meta.is_none();
        let ts_field_id = find_timestamp_field_id(&arrow_schema, &config.timestamp_column);
        let meta = loaded_meta.unwrap_or_else(|| {
            let pspec = config.partition_spec.clone().unwrap_or_else(|| {
                if config.hourly_partitioned {
                    IcebergPartitionSpec::hourly(ts_field_id)
                } else {
                    IcebergPartitionSpec::unpartitioned()
                }
            });
            IcebergTableMetadata::new_v3_with_spec_and_props(
                root_url.canonical_string(),
                &arrow_schema,
                pspec,
                config.initial_properties_map(),
            )
        });
        let resolved_schema = meta
            .active_arrow_schema()
            .filter(|s| s.fields().len() == arrow_schema.fields().len())
            .unwrap_or(arrow_schema);
        align_config_timestamp_column(&resolved_schema, &mut config);

        let table = Self {
            root_url,
            arrow_schema: resolved_schema,
            config,
            metadata: RwLock::new(meta),
            memtables: RwLock::new(HashMap::new()),
            flush_lock: tokio::sync::Mutex::new(()),
            commit_lock: tokio::sync::Mutex::new(()),
        };
        if is_fresh {
            // Persist initial v1.metadata.json & version-hint.text
            let _ = table.persist_current_metadata_initial().await;
        }
        Ok(table)
    }

    /// Root `URL` of this Iceberg v3 table.
    pub fn root_url(&self) -> &URL {
        &self.root_url
    }

    /// Active Apache Arrow `Schema`.
    pub fn arrow_schema(&self) -> &Arc<Schema> {
        &self.arrow_schema
    }

    /// Active `IcebergConfig`.
    pub fn config(&self) -> &IcebergConfig {
        &self.config
    }

    /// Snapshot of the current `IcebergTableMetadata` (`format-version: 3`).
    pub fn metadata(&self) -> IcebergTableMetadata {
        self.metadata
            .read()
            .map(|g| g.clone())
            .expect("IcebergTable metadata lock poisoned")
    }

    /// Returns the raw Iceberg v3 table properties map (`metadata.properties`).
    pub fn properties(&self) -> BTreeMap<String, String> {
        self.metadata().properties
    }

    /// Returns the parsed, typed [`IcebergTableProperties`] currently governing isolation levels,
    /// read/write retries, file targeting, and snapshot expiration!
    pub fn effective_properties(&self) -> IcebergTableProperties {
        self.metadata().effective_properties()
    }

    /// Atomically sets or updates table properties in Iceberg v3 metadata via OCC commit!
    pub async fn set_properties(&self, updates: BTreeMap<String, String>) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let _guard = self.commit_lock.lock().await;
        self.occ_commit_loop(|meta| {
            let now_ns = monotonic_now_ns();
            meta.last_updated_ns = now_ns;
            meta.last_updated_ms = now_ns / NANOS_PER_MILLI;
            for (k, v) in &updates {
                meta.properties.insert(k.clone(), v.clone());
            }
            Ok(())
        })
        .await
    }

    /// Atomically removes table property keys from Iceberg v3 metadata via OCC commit!
    pub async fn remove_properties(&self, keys: &[String]) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let _guard = self.commit_lock.lock().await;
        self.occ_commit_loop(|meta| {
            let now_ns = monotonic_now_ns();
            meta.last_updated_ns = now_ns;
            meta.last_updated_ms = now_ns / NANOS_PER_MILLI;
            for k in keys {
                meta.properties.remove(k);
            }
            Ok(())
        })
        .await
    }

    /// Returns the currently active [`IcebergPartitionSpec`] (`default_spec_id`).
    pub fn partition_spec(&self) -> IcebergPartitionSpec {
        self.metadata().active_partition_spec()
    }

    /// Evolves the table's [`IcebergPartitionSpec`] in Iceberg v3 metadata (without rewriting
    /// historical snapshots — full Iceberg partition evolution!), returning the new `spec_id`.
    pub async fn update_partition_spec(
        &self,
        columns: Vec<(String, PartitionTransform)>,
    ) -> Result<i32> {
        let _guard = self.commit_lock.lock().await;
        self.occ_commit_loop(|meta| {
            let ice_schema = meta
                .active_iceberg_schema()
                .cloned()
                .ok_or_else(|| Error::Cache("Iceberg table has no active schema".to_string()))?;
            let next_spec_id = meta
                .partition_specs
                .iter()
                .map(|s| s.spec_id)
                .max()
                .unwrap_or(-1)
                + 1;
            let start_pid = meta.last_partition_id.max(999) + 1;
            let new_spec = if columns.is_empty() {
                IcebergPartitionSpec {
                    spec_id: next_spec_id,
                    fields: Vec::new(),
                }
            } else {
                IcebergPartitionSpec::from_columns(next_spec_id, start_pid, &ice_schema, &columns)?
            };
            if let Some(max_pid) = new_spec.fields.iter().map(|f| f.field_id).max() {
                meta.last_partition_id = meta.last_partition_id.max(max_pid);
            }
            meta.default_spec_id = next_spec_id;
            meta.partition_specs.push(new_spec);
            let now_ns = monotonic_now_ns();
            meta.last_updated_ns = now_ns;
            meta.last_updated_ms = now_ns / NANOS_PER_MILLI;
            Ok(next_spec_id)
        })
        .await
    }

    /// Summary statistics across snapshots, branches, tags, and realtime buffers.
    pub fn stats(&self) -> IcebergTableStats {
        let meta = self.metadata();
        let mut branches = Vec::new();
        let mut tags = Vec::new();
        for (name, r) in &meta.refs {
            match r.ref_type {
                SnapshotRefType::Branch => branches.push((name.clone(), r.snapshot_id)),
                SnapshotRefType::Tag => tags.push((name.clone(), r.snapshot_id)),
            }
        }
        if !branches.iter().any(|(b, _)| b == MAIN_BRANCH) {
            branches.insert(0, (MAIN_BRANCH.to_string(), meta.current_snapshot_id.unwrap_or(0)));
        }
        let buffered_realtime_rows = self
            .memtables
            .read()
            .map(|m| m.values().map(|b| b.buffered_rows).sum())
            .unwrap_or(0);

        IcebergTableStats {
            table_uuid: meta.table_uuid,
            format_version: meta.format_version,
            location: meta.location,
            version_number: meta.version_number,
            last_sequence_number: meta.last_sequence_number,
            next_row_id: meta.next_row_id,
            snapshot_count: meta.snapshots.len(),
            branches,
            tags,
            buffered_realtime_rows,
        }
    }

    // =========================================================================
    // Realtime Write Path (MemTable + WAL + Chunked Hourly Snapshot Commits)
    // =========================================================================

    /// Appends a `RecordBatch` into `branch`'s in-memory realtime `BranchMemTable` in sub-millisecond
    /// time (immediately visible to `scan_stream`!).
    /// Returns `true` if `buffered_rows >= auto_commit_rows` (signaling caller/auto-saver to flush).
    pub fn append_realtime_memory(&self, branch: &str, batch: RecordBatch) -> Result<bool> {
        if batch.num_rows() == 0 {
            return Ok(false);
        }
        let bname = normalize_branch_name(branch);
        let mut guard = self
            .memtables
            .write()
            .map_err(|_| Error::Cache("IcebergTable memtable lock poisoned".to_string()))?;
        let entry = guard.entry(bname).or_default();
        entry.buffered_rows += batch.num_rows();
        entry.batches.push(batch);
        Ok(entry.buffered_rows >= self.config.auto_commit_rows)
    }

    /// Appends a `RecordBatch` to `branch`, writing WAL if below `auto_commit_rows`, or automatically
    /// flushing & committing a new hourly-partitioned Iceberg v3 snapshot when `>= auto_commit_rows`!
    pub async fn append_batch(&self, branch: &str, batch: RecordBatch) -> Result<Option<i64>> {
        let should_commit = self.append_realtime_memory(branch, batch)?;
        if should_commit {
            self.flush_branch(branch).await
        } else {
            if self.config.enable_wal {
                let _ = self.write_branch_wal(branch).await;
            }
            Ok(None)
        }
    }

    /// Fully streamed append: consumes an arbitrary `RecordBatchStream`, buffers & chunks by hour
    /// partition into `chunk_size_rows` Arrow IPC data files, and commits cleanly onto `branch`!
    pub async fn append_stream(
        &self,
        branch: &str,
        mut stream: RecordBatchStream,
    ) -> Result<Option<i64>> {
        let mut last_snap = None;
        while let Some(batch_res) = stream.next().await {
            let batch = batch_res?;
            if let Some(sid) = self.append_batch(branch, batch).await? {
                last_snap = Some(sid);
            }
        }
        if let Some(sid) = self.flush_branch(branch).await? {
            last_snap = Some(sid);
        }
        Ok(last_snap)
    }

    /// Flushes any buffered realtime rows on `branch` into hourly-partitioned, chunked
    /// Apache Arrow IPC data files and commits an atomic Iceberg v3 snapshot!
    pub async fn flush_branch(&self, branch: &str) -> Result<Option<i64>> {
        let _flush_guard = self.flush_lock.lock().await;
        let bname = normalize_branch_name(branch);
        let base_snap = self.metadata().ref_snapshot_id(&bname);

        let pending_batches: Vec<RecordBatch> = {
            let mut guard = self
                .memtables
                .write()
                .map_err(|_| Error::Cache("IcebergTable memtable lock poisoned".to_string()))?;
            let Some(mt) = guard.get_mut(&bname) else {
                return Ok(None);
            };
            if mt.batches.is_empty() || mt.buffered_rows == 0 {
                return Ok(None);
            }
            mt.buffered_rows = 0;
            let taken = std::mem::take(&mut mt.batches);
            mt.flushing = Some((base_snap, taken.clone()));
            taken
        };

        let commit_res = self
            .commit_batches_to_branch(&bname, &pending_batches, "append")
            .await;

        match commit_res {
            Ok(snap_id) => {
                let has_newer_uncommitted = if let Ok(mut guard) = self.memtables.write() {
                    if let Some(mt) = guard.get_mut(&bname) {
                        mt.flushing = None;
                        mt.buffered_rows > 0
                    } else {
                        false
                    }
                } else {
                    false
                };

                // Preserve WAL if concurrent realtime writers appended new rows while this flush committed!
                if self.config.enable_wal {
                    if has_newer_uncommitted {
                        let _ = self.write_branch_wal(&bname).await;
                    } else if let Ok(wal_url) = self.wal_url(&bname) {
                        let _ = wal_url.delete().await;
                    }
                }
                Ok(snap_id)
            }
            Err(err) => {
                // Re-queue batches back into MemTable so zero data is ever lost on transient I/O errors!
                if let Ok(mut guard) = self.memtables.write() {
                    let entry = guard.entry(bname).or_default();
                    entry.flushing = None;
                    let restored_rows: usize =
                        pending_batches.iter().map(RecordBatch::num_rows).sum();
                    let mut combined = pending_batches;
                    combined.append(&mut entry.batches);
                    entry.batches = combined;
                    entry.buffered_rows += restored_rows;
                }
                Err(err)
            }
        }
    }

    /// Flushes all branches that currently hold uncommitted realtime rows.
    pub async fn flush_all_branches(&self) -> Result<Vec<(String, i64)>> {
        let branches: Vec<String> = self
            .memtables
            .read()
            .map(|m| {
                m.iter()
                    .filter(|(_, mt)| mt.buffered_rows > 0)
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default();

        let mut committed = Vec::new();
        for b in branches {
            if let Some(sid) = self.flush_branch(&b).await? {
                committed.push((b, sid));
            }
        }
        Ok(committed)
    }

    // =========================================================================
    // Branches, Tags, Merging, Time-Travel & v3 Deletion Vectors
    // =========================================================================

    /// Creates a named Iceberg branch pointing at `from_branch`'s tip (or empty if table has no snapshots yet).
    /// Instant O(1) zero-copy metadata operation!
    pub async fn create_branch(
        &self,
        branch_name: &str,
        from_branch: Option<&str>,
    ) -> Result<i64> {
        let target = normalize_branch_name(branch_name);
        let src = normalize_branch_name(from_branch.unwrap_or(MAIN_BRANCH));
        // Flush source branch first so the new branch captures all live records!
        let _ = self.flush_branch(&src).await?;

        let _guard = self.commit_lock.lock().await;
        self.occ_commit_loop(|meta| {
            let base_snap = meta.ref_snapshot_id(&src).unwrap_or(0);
            meta.refs.insert(
                target.clone(),
                IcebergSnapshotRef::branch(base_snap, Some(self.config.min_snapshots_to_keep)),
            );
            Ok(base_snap)
        })
        .await
    }

    /// Creates an immutable named Iceberg tag pointing at `snapshot_id` (or `MAIN_BRANCH` tip when `None`).
    pub async fn create_tag(&self, tag_name: &str, snapshot_id: Option<i64>) -> Result<i64> {
        let clean_tag = normalize_branch_name(tag_name);
        let _ = self.flush_branch(MAIN_BRANCH).await?;

        let _guard = self.commit_lock.lock().await;
        self.occ_commit_loop(|meta| {
            let sid = snapshot_id
                .or_else(|| meta.ref_snapshot_id(MAIN_BRANCH))
                .ok_or_else(|| Error::Cache("cannot create tag on empty Iceberg table".to_string()))?;
            if meta.snapshot(sid).is_none() {
                return Err(Error::Cache(format!("snapshot {sid} does not exist")));
            }
            meta.refs.insert(clean_tag.clone(), IcebergSnapshotRef::tag(sid));
            Ok(sid)
        })
        .await
    }

    /// Lists all active branches `(branch_name, tip_snapshot_id)`. Always includes `"main"`.
    pub fn list_branches(&self) -> Vec<(String, i64)> {
        let meta = self.metadata();
        let mut out: Vec<(String, i64)> = meta
            .refs
            .iter()
            .filter(|(_, r)| r.ref_type == SnapshotRefType::Branch)
            .map(|(k, r)| (k.clone(), r.snapshot_id))
            .collect();
        if !out.iter().any(|(b, _)| b == MAIN_BRANCH) {
            out.insert(0, (MAIN_BRANCH.to_string(), meta.current_snapshot_id.unwrap_or(0)));
        }
        out
    }

    /// Deletes a non-`main` branch reference from Iceberg metadata.
    pub async fn delete_branch(&self, branch_name: &str) -> Result<bool> {
        let target = normalize_branch_name(branch_name);
        if target == MAIN_BRANCH {
            return Err(Error::Config("cannot delete primary 'main' Iceberg branch".to_string()));
        }
        if let Ok(mut guard) = self.memtables.write() {
            guard.remove(&target);
        }
        if let Ok(wal) = self.wal_url(&target) {
            let _ = wal.delete().await;
        }
        let _guard = self.commit_lock.lock().await;
        self.occ_commit_loop(|meta| Ok(meta.refs.remove(&target).is_some()))
            .await
    }

    /// Rolls `branch` back to an existing historical `snapshot_id`.
    pub async fn rollback_branch(&self, branch: &str, snapshot_id: i64) -> Result<()> {
        let bname = normalize_branch_name(branch);
        if let Ok(mut guard) = self.memtables.write() {
            guard.remove(&bname);
        }
        let _guard = self.commit_lock.lock().await;
        self.occ_commit_loop(|meta| {
            if meta.snapshot(snapshot_id).is_none() {
                return Err(Error::Cache(format!(
                    "cannot rollback branch '{bname}': snapshot {snapshot_id} not found"
                )));
            }
            meta.refs.insert(
                bname.clone(),
                IcebergSnapshotRef::branch(snapshot_id, Some(self.config.min_snapshots_to_keep)),
            );
            if bname == MAIN_BRANCH {
                meta.current_snapshot_id = Some(snapshot_id);
            }
            Ok(())
        })
        .await
    }

    /// Merges `source_branch` into `target_branch`:
    /// - Performs an O(1) fast-forward if `target_branch` is empty or a direct ancestor of `source_branch`.
    /// - Performs a 3-way manifest + v3 Deletion Vector merge commit when both branches diverged!
    pub async fn merge_branch(
        &self,
        source_branch: &str,
        target_branch: &str,
    ) -> Result<Option<i64>> {
        let src = normalize_branch_name(source_branch);
        let dst = normalize_branch_name(target_branch);
        if src == dst {
            return Ok(self.metadata().ref_snapshot_id(&dst));
        }

        let _ = self.flush_branch(&src).await?;
        let _ = self.flush_branch(&dst).await?;

        let meta_snap = self.metadata();
        let Some(src_tip) = meta_snap.ref_snapshot_id(&src) else {
            return Ok(meta_snap.ref_snapshot_id(&dst));
        };
        let dst_tip_opt = meta_snap.ref_snapshot_id(&dst);

        // Case 1: target has no commits yet OR target is an ancestor of source -> Fast-Forward!
        if dst_tip_opt.is_none()
            || meta_snap
                .snapshot_ancestry(src_tip)
                .contains(&dst_tip_opt.unwrap())
        {
            let _guard = self.commit_lock.lock().await;
            let ff = self
                .occ_commit_loop(|meta| {
                    meta.refs.insert(
                        dst.clone(),
                        IcebergSnapshotRef::branch(
                            src_tip,
                            Some(self.config.min_snapshots_to_keep),
                        ),
                    );
                    if dst == MAIN_BRANCH {
                        meta.current_snapshot_id = Some(src_tip);
                    }
                    Ok(src_tip)
                })
                .await?;
            return Ok(Some(ff));
        }

        let dst_tip = dst_tip_opt.unwrap();
        // Case 2: source is already an ancestor of target -> already merged!
        if meta_snap.snapshot_ancestry(dst_tip).contains(&src_tip) {
            return Ok(Some(dst_tip));
        }

        // Case 3: Divergent branches -> 3-way manifest & v3 Deletion Vector merge commit!
        let src_resolved = self.resolve_snapshot_files(&meta_snap, src_tip).await?;
        let dst_resolved = self.resolve_snapshot_files(&meta_snap, dst_tip).await?;

        let existing_paths: BTreeSet<String> = dst_resolved
            .data_files
            .iter()
            .map(|f| f.file_path.clone())
            .collect();

        let mut merged_data_files = dst_resolved.data_files.clone();
        let mut added_rows = 0u64;
        for df in src_resolved.data_files {
            if !existing_paths.contains(&df.file_path) {
                added_rows += df.record_count;
                merged_data_files.push(df);
            }
        }

        // Merge v3 Deletion Vectors ensuring at most ONE active DV per referenced data file!
        let mut merged_dvs = dst_resolved.deletion_vectors;
        for (ref_path, (src_dv_file, src_dv)) in src_resolved.deletion_vectors {
            if let Some((_, existing_dv)) = merged_dvs.get_mut(&ref_path) {
                existing_dv.merge(&src_dv);
            } else {
                merged_dvs.insert(ref_path, (src_dv_file, src_dv));
            }
        }

        let _guard = self.commit_lock.lock().await;
        let snap_id = self
            .write_resolved_snapshot_locked(
                &dst,
                "merge",
                Some(dst_tip),
                Some(src_tip),
                merged_data_files,
                merged_dvs,
                0,
                added_rows,
            )
            .await?;
        Ok(Some(snap_id))
    }

    /// Cherry-picks newly added data files from `snapshot_id` onto `target_branch`.
    pub async fn cherry_pick(&self, snapshot_id: i64, target_branch: &str) -> Result<i64> {
        let dst = normalize_branch_name(target_branch);
        let _ = self.flush_branch(&dst).await?;

        let meta_snap = self.metadata();
        let pick_snap = meta_snap
            .snapshot(snapshot_id)
            .ok_or_else(|| Error::Cache(format!("snapshot {snapshot_id} not found")))?
            .clone();
        let pick_files = self.resolve_snapshot_files(&meta_snap, snapshot_id).await?;
        let parent_paths: BTreeSet<String> = if let Some(pid) = pick_snap.parent_snapshot_id {
            self.resolve_snapshot_files(&meta_snap, pid)
                .await?
                .data_files
                .into_iter()
                .map(|f| f.file_path)
                .collect()
        } else {
            BTreeSet::new()
        };

        let delta_files: Vec<IcebergDataFile> = pick_files
            .data_files
            .into_iter()
            .filter(|f| !parent_paths.contains(&f.file_path))
            .collect();

        let dst_tip = meta_snap.ref_snapshot_id(&dst);
        let mut dst_resolved = match dst_tip {
            Some(tid) => self.resolve_snapshot_files(&meta_snap, tid).await?,
            None => ResolvedSnapshotFiles::default(),
        };
        let dst_paths: BTreeSet<String> = dst_resolved
            .data_files
            .iter()
            .map(|f| f.file_path.clone())
            .collect();
        let mut added_rows = 0u64;
        for f in delta_files {
            if !dst_paths.contains(&f.file_path) {
                added_rows += f.record_count;
                dst_resolved.data_files.push(f);
            }
        }

        let _guard = self.commit_lock.lock().await;
        self.write_resolved_snapshot_locked(
            &dst,
            "cherry-pick",
            dst_tip,
            None,
            dst_resolved.data_files,
            dst_resolved.deletion_vectors,
            0,
            added_rows,
        )
        .await
    }

    /// Deletes rows matching `target_ids` (checked against UTF-8 column `id_col_idx`, typically `0 = "id"`)
    /// on `branch` using **Iceberg v3 binary Deletion Vectors** (zero data-file rewrite!).
    pub async fn delete_by_ids(
        &self,
        branch: &str,
        id_col_idx: usize,
        target_ids: &BTreeSet<String>,
    ) -> Result<u64> {
        if target_ids.is_empty() {
            return Ok(0);
        }
        let _flush_guard = self.flush_lock.lock().await;
        let bname = normalize_branch_name(branch);
        let mut deleted_count = 0u64;

        // 1. Filter uncommitted realtime MemTable rows in place first.
        {
            let mut guard = self
                .memtables
                .write()
                .map_err(|_| Error::Cache("IcebergTable memtable lock poisoned".to_string()))?;
            if let Some(mt) = guard.get_mut(&bname) {
                let mut kept_batches = Vec::with_capacity(mt.batches.len());
                let mut new_total = 0usize;
                for batch in mt.batches.drain(..) {
                    if let Some(ids) = batch.column(id_col_idx).as_any().downcast_ref::<StringArray>()
                    {
                        let mut keep_indices = Vec::with_capacity(batch.num_rows());
                        for row in 0..batch.num_rows() {
                            if target_ids.contains(ids.value(row)) {
                                deleted_count += 1;
                            } else {
                                keep_indices.push(row as u32);
                            }
                        }
                        if keep_indices.len() == batch.num_rows() {
                            new_total += batch.num_rows();
                            kept_batches.push(batch);
                        } else if !keep_indices.is_empty() {
                            let filtered = take_batch_rows(&batch, &keep_indices)?;
                            new_total += filtered.num_rows();
                            kept_batches.push(filtered);
                        }
                    } else {
                        new_total += batch.num_rows();
                        kept_batches.push(batch);
                    }
                }
                mt.batches = kept_batches;
                mt.buffered_rows = new_total;
            }
        }

        // 2. Scan committed data files on `bname` projecting ONLY `[id_col_idx]` and emit/merge v3 DVs!
        self.reload_latest_metadata_if_newer().await;
        let meta_snap = self.metadata();
        let Some(tip_id) = meta_snap.ref_snapshot_id(&bname) else {
            return Ok(deleted_count);
        };
        let resolved = self.resolve_snapshot_files(&meta_snap, tip_id).await?;
        let mut delta_dvs: HashMap<String, (IcebergDataFile, DeletionVector)> = HashMap::new();

        for df in &resolved.data_files {
            let Ok(mapped) = self.read_mmap_with_retry(&df.file_path).await else {
                continue;
            };
            let batches = decode_mapped_arrow_batches(&mapped, Some(vec![id_col_idx]))?;
            drop(mapped); // Release mmap handle immediately for Windows safety!

            let existing_dv = resolved
                .deletion_vectors
                .get(&df.file_path)
                .map(|(_, dv)| dv.clone());
            let mut updated_dv = existing_dv
                .clone()
                .unwrap_or_else(|| DeletionVector::new(df.file_path.clone()));

            let mut global_row_pos = 0u32;
            for b in batches {
                if let Some(ids) = b.column(0).as_any().downcast_ref::<StringArray>() {
                    for r in 0..b.num_rows() {
                        if !updated_dv.is_deleted(global_row_pos)
                            && !ids.is_null(r)
                            && target_ids.contains(ids.value(r))
                        {
                            updated_dv.insert(global_row_pos);
                            deleted_count += 1;
                        }
                        global_row_pos += 1;
                    }
                } else {
                    let col0 = b.column(0).as_ref();
                    for r in 0..b.num_rows() {
                        if !updated_dv.is_deleted(global_row_pos) {
                            if let Some(u) = crate::uuid_ext::extract_uuid_at(col0, r) {
                                if target_ids.contains(&u.to_string()) {
                                    updated_dv.insert(global_row_pos);
                                    deleted_count += 1;
                                }
                            }
                        }
                        global_row_pos += 1;
                    }
                }
            }

            if !updated_dv.is_empty()
                && existing_dv.as_ref().map(DeletionVector::len) != Some(updated_dv.len())
            {
                let dv_file = self.write_deletion_vector_file(&updated_dv).await?;
                delta_dvs.insert(df.file_path.clone(), (dv_file, updated_dv));
            }
        }

        if !delta_dvs.is_empty() {
            let _guard = self.commit_lock.lock().await;
            let _ = self
                .commit_dv_delta_locked(&bname, tip_id, delta_dvs)
                .await?;
        }

        Ok(deleted_count)
    }

    /// Deletes rows matching any SQL / eval [`Expression`] on `branch` using **Iceberg v3 binary
    /// Deletion Vectors** (zero data-file rewrite, with partition & zone-map pruning skipping non-matching chunks!).
    pub async fn delete_where(&self, branch: &str, filter: &Expression) -> Result<u64> {
        use crate::expr::PruningVerdict;

        let _flush_guard = self.flush_lock.lock().await;
        let bname = normalize_branch_name(branch);
        let mut deleted_count = 0u64;

        // 1. Filter uncommitted realtime MemTable rows in place first.
        {
            let mut guard = self
                .memtables
                .write()
                .map_err(|_| Error::Cache("IcebergTable memtable lock poisoned".to_string()))?;
            if let Some(mt) = guard.get_mut(&bname) {
                let mut kept_batches = Vec::with_capacity(mt.batches.len());
                let mut new_total = 0usize;
                for batch in mt.batches.drain(..) {
                    let mask = crate::expr::evaluate_boolean_mask(filter, &batch)?;
                    let matched = mask.true_count();
                    if matched == 0 {
                        new_total += batch.num_rows();
                        kept_batches.push(batch);
                    } else {
                        deleted_count += matched as u64;
                        if matched < batch.num_rows() {
                            let mut keep_idx = Vec::with_capacity(batch.num_rows() - matched);
                            for r in 0..batch.num_rows() {
                                if mask.is_null(r) || !mask.value(r) {
                                    keep_idx.push(r as u32);
                                }
                            }
                            let filtered = take_batch_rows(&batch, &keep_idx)?;
                            new_total += filtered.num_rows();
                            kept_batches.push(filtered);
                        }
                    }
                }
                mt.batches = kept_batches;
                mt.buffered_rows = new_total;
            }
        }

        // 2. Scan committed data files on `bname` with partition + zone-map pruning & minimal column projection!
        self.reload_latest_metadata_if_newer().await;
        let meta_snap = self.metadata();
        let Some(tip_id) = meta_snap.ref_snapshot_id(&bname) else {
            return Ok(deleted_count);
        };
        let pspec = meta_snap.active_partition_spec();
        let ice_schema = meta_snap.active_iceberg_schema();
        let resolved = self.resolve_snapshot_files(&meta_snap, tip_id).await?;
        let mut delta_dvs: HashMap<String, (IcebergDataFile, DeletionVector)> = HashMap::new();

        let ref_cols = filter.referenced_columns();
        let mut proj_indices: Vec<usize> = Vec::new();
        for rc in &ref_cols {
            if let Some(idx) =
                crate::table::schema_ops::resolve_column_index(&self.arrow_schema, rc)
            {
                if !proj_indices.contains(&idx) {
                    proj_indices.push(idx);
                }
            }
        }
        proj_indices.sort_unstable();
        if proj_indices.is_empty() && !self.arrow_schema.fields().is_empty() {
            proj_indices.push(0);
        }

        for df in &resolved.data_files {
            if !df.partition.is_empty()
                && !partition_map_matches_expression(
                    filter,
                    &pspec,
                    ice_schema,
                    &self.arrow_schema,
                    &df.partition,
                )
            {
                continue;
            }
            if crate::expr::prune_chunk_stats(filter, &df.stats, &self.arrow_schema)
                == PruningVerdict::AlwaysFalse
            {
                continue;
            }
            let Ok(mapped) = self.read_mmap_with_retry(&df.file_path).await else {
                continue;
            };
            let batches = decode_mapped_arrow_batches(&mapped, Some(proj_indices.clone()))?;
            drop(mapped);

            let existing_dv = resolved
                .deletion_vectors
                .get(&df.file_path)
                .map(|(_, dv)| dv.clone());
            let mut updated_dv = existing_dv
                .clone()
                .unwrap_or_else(|| DeletionVector::new(df.file_path.clone()));

            let mut global_row_pos = 0u32;
            for b in batches {
                let mask = crate::expr::evaluate_boolean_mask(filter, &b)?;
                for r in 0..b.num_rows() {
                    if !updated_dv.is_deleted(global_row_pos) && !mask.is_null(r) && mask.value(r) {
                        updated_dv.insert(global_row_pos);
                        deleted_count += 1;
                    }
                    global_row_pos += 1;
                }
            }

            if !updated_dv.is_empty()
                && existing_dv.as_ref().map(DeletionVector::len) != Some(updated_dv.len())
            {
                let dv_file = self.write_deletion_vector_file(&updated_dv).await?;
                delta_dvs.insert(df.file_path.clone(), (dv_file, updated_dv));
            }
        }

        if !delta_dvs.is_empty() {
            let _guard = self.commit_lock.lock().await;
            let _ = self
                .commit_dv_delta_locked(&bname, tip_id, delta_dvs)
                .await?;
        }

        Ok(deleted_count)
    }

    // =========================================================================
    // Streaming Read Path (Hourly Pruning + Zone Maps + Projection + v3 DVs)
    // =========================================================================

    /// Plans and streams Arrow `RecordBatch`es matching `req` with:
    /// 1. Branch / Snapshot / `as_of_timestamp_ns` time-travel resolution,
    /// 2. Hourly partition & zone-map pruning (zero I/O on skipped hours/categories/kinds!),
    /// 3. Zero-copy Arrow columnar projection pushdown,
    /// 4. Iceberg v3 Deletion Vector row filtering,
    /// 5. Seamless Read-Your-Own-Writes merge of live `BranchMemTable` batches.
    pub async fn scan_stream(&self, req: IcebergScanRequest) -> Result<RecordBatchStream> {
        let bname = normalize_branch_name(&req.branch);
        if req.snapshot_id.is_none() {
            self.reload_latest_metadata_if_newer().await;
        }
        let meta = self.metadata();
        let eff_props = meta.effective_properties();
        let r_retries = eff_props.read_num_retries;
        let r_min_ms = eff_props.read_min_wait_ms;
        let r_max_ms = eff_props.read_max_wait_ms;

        let target_snap = if let Some(explicit) = req.snapshot_id {
            Some(explicit)
        } else if let Some(as_of) = req.as_of_timestamp_ns {
            meta.snapshot_as_of(&bname, as_of)
        } else {
            meta.ref_snapshot_id(&bname)
        };

        let is_time_travel = req.snapshot_id.is_some() || req.as_of_timestamp_ns.is_some();

        // Collect live uncommitted MemTable slices (plus MVCC in-flight flushing slices if
        // `target_snap` has not yet advanced past `base_snap`!) when scanning the live tip.
        let mem_batches: Vec<RecordBatch> = if req.include_realtime_buffer && !is_time_travel {
            self.memtables
                .read()
                .ok()
                .and_then(|m| {
                    m.get(&bname).map(|mt| {
                        let mut out = Vec::new();
                        if let Some((base_snap, ref flushing)) = mt.flushing {
                            if target_snap == base_snap {
                                out.extend(flushing.iter().cloned());
                            }
                        }
                        out.extend(mt.batches.iter().cloned());
                        out
                    })
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let mut planned_files: Vec<(IcebergDataFile, Option<DeletionVector>, bool)> = Vec::new();
        if let Some(sid) = target_snap {
            let resolved = self.resolve_snapshot_files(&meta, sid).await?;
            for df in resolved.data_files {
                // 1. Hourly partition & timestamp zone-map pruning!
                if !df
                    .stats
                    .matches_time_range(req.min_timestamp_ns, req.max_timestamp_ns)
                {
                    continue;
                }
                // 2. Category bitmap pruning!
                if let Some(cat_code) = req.category_code {
                    if !df.stats.has_category_code(cat_code) {
                        continue;
                    }
                }
                // 3. RecordKind bitmap pruning!
                if let Some(kmask) = req.kinds_mask {
                    if !df.stats.has_any_kind_mask(kmask) {
                        continue;
                    }
                }
                // 4. Training-ready count pruning!
                if req.training_only && df.stats.training_ready_count == 0 {
                    continue;
                }
                // O(1) check whether every row in `df` already satisfies all predicates (`!needs_row_filter`)
                // or whether `df` contains mixed rows / boundary timestamps requiring row-level filtering.
                let fully_matches = req
                    .min_timestamp_ns
                    .map(|lo| df.stats.effective_min_ns() >= normalize_to_nanos(lo))
                    .unwrap_or(true)
                    && req
                        .max_timestamp_ns
                        .map(|hi| df.stats.effective_max_ns() <= normalize_to_nanos(hi))
                        .unwrap_or(true)
                    && req
                        .category_code
                        .map(|c| c < 32 && df.stats.categories_mask == (1u32 << c))
                        .unwrap_or(true)
                    && req
                        .kinds_mask
                        .map(|km| (df.stats.kinds_mask & !km) == 0)
                        .unwrap_or(true)
                    && (!req.training_only || df.stats.training_ready_count == df.stats.record_count);
                let dv = resolved
                    .deletion_vectors
                    .get(&df.file_path)
                    .map(|(_, d)| d.clone());
                planned_files.push((df, dv, !fully_matches));
            }
        }

        if req.newest_hours_first {
            planned_files.sort_by(|a, b| {
                b.0.stats
                    .partition_hour
                    .cmp(&a.0.stats.partition_hour)
                    .then_with(|| {
                        b.0.stats
                            .effective_max_ns()
                            .cmp(&a.0.stats.effective_max_ns())
                    })
            });
        } else {
            planned_files.sort_by(|a, b| {
                a.0.stats
                    .partition_hour
                    .cmp(&b.0.stats.partition_hour)
                    .then_with(|| {
                        a.0.stats
                            .effective_min_ns()
                            .cmp(&b.0.stats.effective_min_ns())
                    })
            });
        }

        let root_url = self.root_url.clone();
        let projection = req.projection.clone();
        let chunk_rows = self.config.chunk_size_rows.max(1);
        let ts_col_owned = self.config.timestamp_column.clone();

        // Precompute extended projection (appending only missing predicate columns) for mixed committed files
        let extended_projection = projection.as_ref().map(|user_proj| {
            let mut ext = user_proj.clone();
            let mut need_col = |name: &str| {
                if let Ok(idx) = self.arrow_schema.index_of(name) {
                    if !ext.contains(&idx) {
                        ext.push(idx);
                    }
                }
            };
            if req.min_timestamp_ns.is_some() || req.max_timestamp_ns.is_some() {
                need_col(&ts_col_owned);
                need_col("created_at_us");
            }
            if req.category_code.is_some() {
                need_col("category");
            }
            if req.kinds_mask.is_some() {
                need_col("record_kind");
            }
            if req.training_only {
                need_col("is_training_ready");
            }
            ext
        });
        let req_for_stream = req.clone();
        let ts_for_stream = ts_col_owned.clone();

        // Stream committed data files lazily one chunk file at a time!
        let file_stream = stream::unfold(
            (
                planned_files.into_iter(),
                std::collections::VecDeque::<RecordBatch>::new(),
                root_url,
                projection.clone(),
                extended_projection,
                req_for_stream,
                ts_for_stream,
            ),
            move |(
                mut files_iter,
                mut pending_batches,
                root,
                proj,
                ext_proj,
                scan_req,
                ts_col,
            )| async move {
                loop {
                    if let Some(b) = pending_batches.pop_front() {
                        return Some((
                            Ok(b),
                            (
                                files_iter,
                                pending_batches,
                                root,
                                proj,
                                ext_proj,
                                scan_req,
                                ts_col,
                            ),
                        ));
                    }
                    let (df, dv_opt, needs_row_filter) = files_iter.next()?;
                    let mapped = match read_url_mmap_with_retry(
                        &root,
                        &df.file_path,
                        r_retries,
                        r_min_ms,
                        r_max_ms,
                    )
                    .await
                    {
                        Ok(m) => m,
                        Err(e) => {
                            return Some((
                                Err(e),
                                (
                                    files_iter,
                                    pending_batches,
                                    root,
                                    proj,
                                    ext_proj,
                                    scan_req,
                                    ts_col,
                                ),
                            ));
                        }
                    };
                    let decode_proj = if needs_row_filter {
                        ext_proj.clone()
                    } else {
                        proj.clone()
                    };
                    let decoded_res = decode_mapped_arrow_batches(&mapped, decode_proj);
                    drop(mapped); // Immediately release OS mmap!

                    match decoded_res {
                        Ok(batches) => {
                            let mut global_offset = 0u32;
                            for batch in batches {
                                let nrows = batch.num_rows() as u32;
                                let live_batch = if let Some(dv) = &dv_opt {
                                    let mut keep = Vec::with_capacity(batch.num_rows());
                                    for local_idx in 0..nrows {
                                        if !dv.is_deleted(global_offset + local_idx) {
                                            keep.push(local_idx);
                                        }
                                    }
                                    global_offset += nrows;
                                    if keep.is_empty() {
                                        continue;
                                    }
                                    if keep.len() < batch.num_rows() {
                                        match take_batch_rows(&batch, &keep) {
                                            Ok(filtered) => filtered,
                                            Err(e) => {
                                                return Some((
                                                    Err(e),
                                                    (
                                                        files_iter,
                                                        pending_batches,
                                                        root,
                                                        proj,
                                                        ext_proj,
                                                        scan_req,
                                                        ts_col,
                                                    ),
                                                ));
                                            }
                                        }
                                    } else {
                                        batch
                                    }
                                } else {
                                    global_offset += nrows;
                                    batch
                                };

                                let final_batch = if needs_row_filter {
                                    match filter_memtable_batch(&live_batch, &scan_req, &ts_col) {
                                        Ok(Some(fb)) => {
                                            if let Some(ref user_p) = proj {
                                                if fb.num_columns() > user_p.len() {
                                                    let indices: Vec<usize> =
                                                        (0..user_p.len()).collect();
                                                    match fb.project(&indices) {
                                                        Ok(pb) => pb,
                                                        Err(e) => {
                                                            return Some((
                                                                Err(Error::Cache(format!(
                                                                    "projection trim error: {e}"
                                                                ))),
                                                                (
                                                                    files_iter,
                                                                    pending_batches,
                                                                    root,
                                                                    proj,
                                                                    ext_proj,
                                                                    scan_req,
                                                                    ts_col,
                                                                ),
                                                            ));
                                                        }
                                                    }
                                                } else {
                                                    fb
                                                }
                                            } else {
                                                fb
                                            }
                                        }
                                        Ok(None) => continue,
                                        Err(e) => {
                                            return Some((
                                                Err(e),
                                                (
                                                    files_iter,
                                                    pending_batches,
                                                    root,
                                                    proj,
                                                    ext_proj,
                                                    scan_req,
                                                    ts_col,
                                                ),
                                            ));
                                        }
                                    }
                                } else {
                                    live_batch
                                };
                                pending_batches.push_back(final_batch);
                            }
                        }
                        Err(e) => {
                            return Some((
                                Err(e),
                                (
                                    files_iter,
                                    pending_batches,
                                    root,
                                    proj,
                                    ext_proj,
                                    scan_req,
                                    ts_col,
                                ),
                            ));
                        }
                    }
                }
            },
        );

        // Apply row-level predicate filters, project, and chunk uncommitted realtime MemTable slices
        let ts_col_name = &self.config.timestamp_column;
        let mut projected_mem = Vec::new();
        for mb in mem_batches {
            if mb.num_rows() == 0 {
                continue;
            }
            let Some(filtered_mb) = filter_memtable_batch(&mb, &req, ts_col_name)? else {
                continue;
            };
            let pb = if let Some(ref p) = projection {
                filtered_mb
                    .project(p)
                    .map_err(|e| Error::Cache(format!("MemTable projection error: {e}")))?
            } else {
                filtered_mb
            };
            for slice in chunk_record_batch(&pb, chunk_rows) {
                projected_mem.push(Ok(slice));
            }
        }

        if req.newest_hours_first {
            // Live newest uncommitted rows first, then newest-to-oldest committed hourly chunks!
            Ok(Box::pin(stream::iter(projected_mem).chain(file_stream)))
        } else {
            Ok(Box::pin(file_stream.chain(stream::iter(projected_mem))))
        }
    }

    /// Convenience helper collecting all batches from `scan_stream(req)`.
    pub async fn scan_batches(&self, req: IcebergScanRequest) -> Result<Vec<RecordBatch>> {
        let mut st = self.scan_stream(req).await?;
        let mut out = Vec::new();
        while let Some(b) = st.next().await {
            let batch = b?;
            if batch.num_rows() > 0 {
                out.push(batch);
            }
        }
        Ok(out)
    }

    // =========================================================================
    // SQL & Expression Pushdown Query Engine (`query_stream`, `explain_query`)
    // =========================================================================

    /// Computes zero-I/O pushdown & zone-map pruning statistics for an `Expression` on `MAIN_BRANCH`
    /// (or the `@branch` / `FOR VERSION AS OF` specified inside the SQL `FROM` clause).
    pub async fn explain_query(&self, expr: &Expression) -> Result<IcebergQueryPlanStats> {
        self.explain_query_on_branch(expr, MAIN_BRANCH).await
    }

    /// Parses `sql` and computes zero-I/O pushdown & zone-map pruning statistics.
    pub async fn explain_sql(&self, sql: &str) -> Result<IcebergQueryPlanStats> {
        let expr = Expression::parse(sql)?;
        self.explain_query(&expr).await
    }

    /// Computes zero-I/O pushdown & zone-map pruning statistics using `default_branch` when the
    /// expression does not explicitly specify `FROM table@branch`.
    pub async fn explain_query_on_branch(
        &self,
        expr: &Expression,
        default_branch: &str,
    ) -> Result<IcebergQueryPlanStats> {
        let t0 = std::time::Instant::now();
        let plan = crate::expr::plan_iceberg_pushdown(
            expr,
            &self.arrow_schema,
            default_branch,
            &self.config.timestamp_column,
        );
        let prepared = self.prepare_expression_scan(&plan).await?;
        let elapsed_ns = t0.elapsed().as_nanos() as u64;

        Ok(IcebergQueryPlanStats {
            branch: plan.scan.branch.clone(),
            snapshot_id: prepared.target_snap,
            files_total: prepared.files_total,
            files_pruned: prepared.files_pruned,
            pruned_rows: prepared.pruned_rows,
            files_always_true: prepared.files_always_true,
            files_scanned: prepared.planned_files.len(),
            projected_columns: plan.projected_columns.clone(),
            pushed_filter_sql: plan.filter.as_ref().map(|f| f.to_sql()),
            early_limit_rows: plan
                .unordered_early_limit
                .or_else(|| plan.timestamp_top_k_early_limit.map(|(_, k)| k)),
            realtime_memtable_rows: prepared.realtime_memtable_rows,
            planning_elapsed_ns: elapsed_ns,
        })
    }

    /// Executes a SQL query or eval filter string (`SELECT ... WHERE ... GROUP BY ... ORDER BY ... LIMIT ...`)
    /// with full hourly partition, bitmap, zone-map, projection, and Top-K/LIMIT early-stop pushdown!
    pub async fn query_sql(&self, sql: &str) -> Result<RecordBatchStream> {
        let expr = Expression::parse(sql)?;
        self.query_stream(&expr).await
    }

    /// Executes an [`Expression`] on `MAIN_BRANCH` (or the `@branch` specified in `FROM`) as a fully
    /// streamed [`RecordBatchStream`] annotated with Arrow `Schema` & `Field` pushdown statistics metadata!
    pub async fn query_stream(&self, expr: &Expression) -> Result<RecordBatchStream> {
        self.query_stream_on_branch(expr, MAIN_BRANCH).await
    }

    /// Convenience helper collecting all non-empty Arrow `RecordBatch`es from [`Self::query_stream`].
    pub async fn query_batches(&self, expr: &Expression) -> Result<Vec<RecordBatch>> {
        let mut st = self.query_stream(expr).await?;
        let mut out = Vec::new();
        while let Some(item) = st.next().await {
            let b = item?;
            if b.num_rows() > 0 {
                out.push(b);
            }
        }
        Ok(out)
    }

    /// Executes an [`Expression`] with `default_branch` fallback, pushing down:
    /// 1. Three-valued `ChunkZoneStats` pruning (`AlwaysFalse` skips I/O; `AlwaysTrue` skips row-level `WHERE`!),
    /// 2. Minimal Arrow column projection (even projecting 1 lightweight column for `SELECT COUNT(*)`!),
    /// 3. Monotonic Top-K timestamp watermark & unordered `LIMIT` early file termination,
    /// 4. Live `BranchMemTable` Read-Your-Own-Writes consistency, and
    /// 5. Centralized Arrow `Schema` & `Field` statistics metadata collection.
    pub async fn query_stream_on_branch(
        &self,
        expr: &Expression,
        default_branch: &str,
    ) -> Result<RecordBatchStream> {
        use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

        use crate::expr::{
            ARROW_STATS_PRUNED_FILES_META_KEY, ARROW_STATS_PRUNED_ROWS_META_KEY,
            ARROW_STATS_SCANNED_FILES_META_KEY,
        };

        let mut plan = crate::expr::plan_iceberg_pushdown(
            expr,
            &self.arrow_schema,
            default_branch,
            &self.config.timestamp_column,
        );

        // If `timestamp_top_k_early_limit` is active, ensure the timestamp column is included in `projected_indices`
        // so the chunk reader can update the Top-K watermark heap!
        if plan.timestamp_top_k_early_limit.is_some() {
            if let Ok(ts_idx) = self.arrow_schema.index_of(&self.config.timestamp_column) {
                if let Some(ref mut indices) = plan.projected_indices {
                    if !indices.contains(&ts_idx) {
                        indices.push(ts_idx);
                        indices.sort_unstable();
                        plan.projected_columns = indices
                            .iter()
                            .map(|&i| self.arrow_schema.field(i).name().clone())
                            .collect();
                        plan.scan.projection = Some(indices.clone());
                    }
                }
            }
        }

        let mut prepared = self.prepare_expression_scan(&plan).await?;

        // Sort `planned_files` strictly monotonically by max/min timestamp when Top-K watermark is active!
        if let Some((desc, _)) = plan.timestamp_top_k_early_limit {
            if desc {
                prepared.planned_files.sort_by(|a, b| {
                    b.0.stats
                        .effective_max_ns()
                        .cmp(&a.0.stats.effective_max_ns())
                });
            } else {
                prepared.planned_files.sort_by(|a, b| {
                    a.0.stats
                        .effective_min_ns()
                        .cmp(&b.0.stats.effective_min_ns())
                });
            }
        }

        let projected_schema: Arc<Schema> = match &plan.projected_indices {
            Some(indices) => Arc::new(
                self.arrow_schema
                    .project(indices)
                    .map_err(|e| Error::Cache(format!("Iceberg query schema projection failed: {e}")))?,
            ),
            None => Arc::clone(&self.arrow_schema),
        };

        // Strip top-level `WHERE` filter since `prefiltered_stream` evaluates it inside the chunk reader
        // (and skips row-level evaluation completely on `PruningVerdict::AlwaysTrue` chunks)!
        let post_scan_expr = strip_pushed_top_filter(&plan.simplified_expr);
        let needs_all_post = crate::expr::query_requires_all_columns(&post_scan_expr);
        let post_ref_cols = post_scan_expr.referenced_columns();

        // When `post_scan_expr` references ZERO physical columns (e.g. `SELECT COUNT(*) FROM tbl [WHERE ...]`)
        // and no Top-K timestamp watermark needs row timestamps, `AlwaysTrue` chunks require ZERO `.arrow`
        // data-file reads — exact live row counts come straight from Iceberg v3 manifests + Deletion Vectors!
        let can_synthesize_always_true_count =
            !needs_all_post && post_ref_cols.is_empty() && plan.timestamp_top_k_early_limit.is_none();

        // Narrow `AlwaysTrue` disk decoding & post-filter batches to ONLY columns needed after `WHERE`!
        let (always_true_proj, post_schema, maybe_to_post_map) = if can_synthesize_always_true_count
        {
            let carrier_schema = Arc::new(Schema::new(vec![arrow_schema::Field::new(
                "__count_carrier",
                arrow_schema::DataType::Null,
                true,
            )]));
            (None, carrier_schema, None)
        } else if needs_all_post {
            (
                plan.projected_indices.clone(),
                Arc::clone(&projected_schema),
                None,
            )
        } else {
            let mut post_ix: Vec<usize> = self
                .arrow_schema
                .fields()
                .iter()
                .enumerate()
                .filter_map(|(idx, f)| {
                    (post_ref_cols.contains(f.name())
                        || post_ref_cols
                            .iter()
                            .any(|c| crate::expr::column_names_match_or_ts_alias(c, f.name())))
                    .then_some(idx)
                })
                .collect();

            if plan.timestamp_top_k_early_limit.is_some() {
                if let Ok(ts_idx) = self.arrow_schema.index_of(&self.config.timestamp_column) {
                    if !post_ix.contains(&ts_idx) {
                        post_ix.push(ts_idx);
                    }
                }
            }
            if post_ix.is_empty() && !self.arrow_schema.fields().is_empty() {
                let fallback = plan
                    .projected_indices
                    .as_ref()
                    .and_then(|v| v.first().copied())
                    .unwrap_or(0);
                post_ix.push(fallback);
            }
            post_ix.sort_unstable();
            post_ix.dedup();

            let at_proj = if post_ix.len() == self.arrow_schema.fields().len() {
                None
            } else {
                Some(post_ix.clone())
            };
            let p_schema = match &at_proj {
                Some(ix) => Arc::new(
                    self.arrow_schema
                        .project(ix)
                        .map_err(|e| Error::Cache(format!("Iceberg post-filter projection failed: {e}")))?,
                ),
                None => Arc::clone(&self.arrow_schema),
            };
            let map_opt = if at_proj == plan.projected_indices {
                None
            } else if let Some(ref ix) = at_proj {
                match &plan.projected_indices {
                    Some(maybe_ix) => {
                        let mapped: Option<Vec<usize>> = ix
                            .iter()
                            .map(|target| maybe_ix.iter().position(|m| m == target))
                            .collect();
                        mapped
                    }
                    None => Some(ix.clone()),
                }
            } else {
                None
            };
            (at_proj, p_schema, map_opt)
        };

        let ts_post_col_idx: Option<usize> = post_schema
            .index_of(&self.config.timestamp_column)
            .ok();

        // Pre-project & pre-filter live uncommitted `BranchMemTable` batches
        let chunk_rows = self.config.chunk_size_rows.max(1);
        let mut watermark = TopKTimestampWatermark::new(plan.timestamp_top_k_early_limit);
        let mut projected_mem: Vec<Result<RecordBatch>> = Vec::new();

        for mb in prepared.mem_batches {
            if mb.num_rows() == 0 {
                continue;
            }
            let pb = match &plan.projected_indices {
                Some(indices) => mb
                    .project(indices)
                    .map_err(|e| Error::Cache(format!("MemTable query projection failed: {e}")))?,
                None => mb,
            };
            let fb = match &plan.filter {
                Some(pred) => crate::expr::filter_record_batch(pred, &pb)?,
                None => pb,
            };
            if fb.num_rows() == 0 {
                continue;
            }
            if can_synthesize_always_true_count {
                let synth = RecordBatch::try_new(
                    Arc::clone(&post_schema),
                    vec![Arc::new(arrow_array::NullArray::new(fb.num_rows()))],
                )
                .map_err(|e| Error::Cache(format!("MemTable count carrier failed: {e}")))?;
                projected_mem.push(Ok(synth));
                continue;
            }
            let narrowed = match &maybe_to_post_map {
                Some(map) => fb
                    .project(map)
                    .map_err(|e| Error::Cache(format!("MemTable post-filter projection failed: {e}")))?,
                None => fb,
            };
            if let Some(t_idx) = ts_post_col_idx {
                watermark.observe_batch_timestamps(narrowed.column(t_idx).as_ref());
            }
            for slice in chunk_record_batch(&narrowed, chunk_rows) {
                projected_mem.push(Ok(slice));
            }
        }

        let mem_matched_rows: usize = projected_mem
            .iter()
            .filter_map(|r| r.as_ref().ok())
            .map(RecordBatch::num_rows)
            .sum();

        let live_scanned_files = Arc::new(AtomicU64::new(0));
        let live_pruned_files = Arc::new(AtomicU64::new(prepared.files_pruned as u64));
        let live_pruned_rows = Arc::new(AtomicU64::new(prepared.pruned_rows));

        struct IcebergChunkStreamConfig {
            root_url: URL,
            maybe_proj: Option<Vec<usize>>,
            always_true_proj: Option<Vec<usize>>,
            maybe_to_post_map: Option<Vec<usize>>,
            post_schema: Arc<Schema>,
            can_synthesize_always_true_count: bool,
            filter_pred: Option<Expression>,
            unordered_budget: Option<usize>,
            ts_post_col_idx: Option<usize>,
            read_retries: usize,
            read_min_ms: u64,
            read_max_ms: u64,
            scanned_cnt: Arc<AtomicU64>,
            pruned_cnt: Arc<AtomicU64>,
            pruned_rows_cnt: Arc<AtomicU64>,
        }

        let eff_props = self.effective_properties();
        let stream_cfg = Arc::new(IcebergChunkStreamConfig {
            root_url: self.root_url.clone(),
            maybe_proj: plan.projected_indices.clone(),
            always_true_proj,
            maybe_to_post_map,
            post_schema: Arc::clone(&post_schema),
            can_synthesize_always_true_count,
            filter_pred: plan.filter.clone(),
            unordered_budget: plan.unordered_early_limit,
            ts_post_col_idx,
            read_retries: eff_props.read_num_retries,
            read_min_ms: eff_props.read_min_wait_ms,
            read_max_ms: eff_props.read_max_wait_ms,
            scanned_cnt: Arc::clone(&live_scanned_files),
            pruned_cnt: Arc::clone(&live_pruned_files),
            pruned_rows_cnt: Arc::clone(&live_pruned_rows),
        });

        let initial_emitted = if plan.scan.newest_hours_first {
            mem_matched_rows
        } else {
            0usize
        };

        let file_stream = stream::unfold(
            (
                prepared.planned_files.into_iter(),
                std::collections::VecDeque::<RecordBatch>::new(),
                initial_emitted,
                watermark,
                stream_cfg,
            ),
            move |(mut files_iter, mut pending, mut emitted_rows, mut wm, cfg)| async move {
                loop {
                    if let Some(b) = pending.pop_front() {
                        emitted_rows += b.num_rows();
                        return Some((Ok(b), (files_iter, pending, emitted_rows, wm, cfg)));
                    }

                    // 1. Unordered `LIMIT` early-stop before opening the next data file!
                    if let Some(budget) = cfg.unordered_budget {
                        if emitted_rows >= budget {
                            let mut rem_files = 0u64;
                            let mut rem_rows = 0u64;
                            for (rem_df, _, _) in files_iter.by_ref() {
                                rem_files += 1;
                                rem_rows += rem_df.stats.record_count;
                            }
                            if rem_files > 0 {
                                cfg.pruned_cnt.fetch_add(rem_files, AtomicOrdering::Relaxed);
                                cfg.pruned_rows_cnt
                                    .fetch_add(rem_rows, AtomicOrdering::Relaxed);
                            }
                            return None;
                        }
                    }

                    let (df, dv_opt, needs_row_filter) = files_iter.next()?;

                    // 2. Monotonic Top-K timestamp watermark early-stop before opening `df`!
                    if wm.can_skip_remaining_monotonic(&df.stats) {
                        let mut rem_files = 1u64;
                        let mut rem_rows = df.stats.record_count;
                        for (rem_df, _, _) in files_iter.by_ref() {
                            rem_files += 1;
                            rem_rows += rem_df.stats.record_count;
                        }
                        cfg.pruned_cnt.fetch_add(rem_files, AtomicOrdering::Relaxed);
                        cfg.pruned_rows_cnt
                            .fetch_add(rem_rows, AtomicOrdering::Relaxed);
                        return None;
                    }

                    // 3. ZERO-I/O Metadata-Only Synthesis for `COUNT(*)` on `AlwaysTrue` chunks!
                    if !needs_row_filter && cfg.can_synthesize_always_true_count {
                        let total_r = df.stats.record_count as u32;
                        let live_rows = match &dv_opt {
                            Some(dv) => (0..total_r).filter(|&i| !dv.is_deleted(i)).count(),
                            None => total_r as usize,
                        };
                        if live_rows > 0 {
                            match RecordBatch::try_new(
                                Arc::clone(&cfg.post_schema),
                                vec![Arc::new(arrow_array::NullArray::new(live_rows))],
                            ) {
                                Ok(synth) => {
                                    pending.push_back(synth);
                                    continue;
                                }
                                Err(e) => {
                                    return Some((
                                        Err(Error::Cache(format!(
                                            "metadata count batch synthesis failed: {e}"
                                        ))),
                                        (files_iter, pending, emitted_rows, wm, cfg),
                                    ));
                                }
                            }
                        } else {
                            continue;
                        }
                    }

                    cfg.scanned_cnt.fetch_add(1, AtomicOrdering::Relaxed);

                    let mapped = match read_url_mmap_with_retry(
                        &cfg.root_url,
                        &df.file_path,
                        cfg.read_retries,
                        cfg.read_min_ms,
                        cfg.read_max_ms,
                    )
                    .await
                    {
                        Ok(m) => m,
                        Err(e) => {
                            return Some((Err(e), (files_iter, pending, emitted_rows, wm, cfg)));
                        }
                    };
                    let decode_proj = if needs_row_filter {
                        cfg.maybe_proj.clone()
                    } else {
                        cfg.always_true_proj.clone()
                    };
                    let decoded_res = decode_mapped_arrow_batches(&mapped, decode_proj);
                    drop(mapped); // Immediately release OS mmap!

                    match decoded_res {
                        Ok(batches) => {
                            let mut global_offset = 0u32;
                            for batch in batches {
                                let nrows = batch.num_rows() as u32;
                                let live_batch = if let Some(ref dv) = dv_opt {
                                    let mut keep = Vec::with_capacity(batch.num_rows());
                                    for local_idx in 0..nrows {
                                        if !dv.is_deleted(global_offset + local_idx) {
                                            keep.push(local_idx);
                                        }
                                    }
                                    global_offset += nrows;
                                    if keep.is_empty() {
                                        continue;
                                    }
                                    if keep.len() < batch.num_rows() {
                                        match take_batch_rows(&batch, &keep) {
                                            Ok(tb) => tb,
                                            Err(e) => {
                                                return Some((
                                                    Err(e),
                                                    (files_iter, pending, emitted_rows, wm, cfg),
                                                ));
                                            }
                                        }
                                    } else {
                                        batch
                                    }
                                } else {
                                    global_offset += nrows;
                                    batch
                                };

                                // Skip row-level WHERE evaluation completely when `PruningVerdict::AlwaysTrue`,
                                // and drop `WHERE`-only columns immediately on `Maybe` batches!
                                let post_batch = if needs_row_filter {
                                    let fb = if let Some(ref pred) = cfg.filter_pred {
                                        match crate::expr::filter_record_batch(pred, &live_batch) {
                                            Ok(fb) if fb.num_rows() == 0 => continue,
                                            Ok(fb) => fb,
                                            Err(e) => {
                                                return Some((
                                                    Err(e),
                                                    (files_iter, pending, emitted_rows, wm, cfg),
                                                ));
                                            }
                                        }
                                    } else {
                                        live_batch
                                    };
                                    if cfg.can_synthesize_always_true_count {
                                        match RecordBatch::try_new(
                                            Arc::clone(&cfg.post_schema),
                                            vec![Arc::new(arrow_array::NullArray::new(
                                                fb.num_rows(),
                                            ))],
                                        ) {
                                            Ok(nb) => nb,
                                            Err(e) => {
                                                return Some((
                                                    Err(Error::Cache(format!(
                                                        "post-filter count carrier failed: {e}"
                                                    ))),
                                                    (files_iter, pending, emitted_rows, wm, cfg),
                                                ));
                                            }
                                        }
                                    } else {
                                        match &cfg.maybe_to_post_map {
                                            Some(map) => match fb.project(map) {
                                                Ok(nb) => nb,
                                                Err(e) => {
                                                    return Some((
                                                        Err(Error::Cache(format!(
                                                            "post-filter batch projection failed: {e}"
                                                        ))),
                                                        (files_iter, pending, emitted_rows, wm, cfg),
                                                    ));
                                                }
                                            },
                                            None => fb,
                                        }
                                    }
                                } else {
                                    live_batch
                                };

                                if let Some(t_i) = cfg.ts_post_col_idx {
                                    wm.observe_batch_timestamps(post_batch.column(t_i).as_ref());
                                }
                                pending.push_back(post_batch);
                            }
                        }
                        Err(e) => {
                            return Some((Err(e), (files_iter, pending, emitted_rows, wm, cfg)));
                        }
                    }
                }
            },
        );

        let prefiltered_stream: RecordBatchStream = if plan.scan.newest_hours_first {
            Box::pin(stream::iter(projected_mem).chain(file_stream))
        } else {
            Box::pin(file_stream.chain(stream::iter(projected_mem)))
        };

        let base_exec_stream = crate::expr::execute_expression_stream_with_meta(
            &post_scan_expr,
            prefiltered_stream,
            post_schema,
            plan.simplified_expr.to_arrow_metadata(),
        )?;

        // Stamp live atomic `scanned_files`, `pruned_files`, and `pruned_rows` onto every yielded batch's Arrow Schema!
        Ok(Box::pin(base_exec_stream.map(move |item| {
            let batch = item?;
            let mut smeta = batch.schema().metadata().clone();
            smeta.insert(
                ARROW_STATS_SCANNED_FILES_META_KEY.to_string(),
                live_scanned_files.load(AtomicOrdering::Relaxed).to_string(),
            );
            smeta.insert(
                ARROW_STATS_PRUNED_FILES_META_KEY.to_string(),
                live_pruned_files.load(AtomicOrdering::Relaxed).to_string(),
            );
            smeta.insert(
                ARROW_STATS_PRUNED_ROWS_META_KEY.to_string(),
                live_pruned_rows.load(AtomicOrdering::Relaxed).to_string(),
            );
            let updated_schema =
                Arc::new(Schema::new_with_metadata(batch.schema().fields().to_vec(), smeta));
            let mut opts = arrow_array::RecordBatchOptions::new();
            opts = opts.with_row_count(Some(batch.num_rows()));
            RecordBatch::try_new_with_options(updated_schema, batch.columns().to_vec(), &opts)
                .map_err(|e| Error::Cache(format!("Iceberg query schema stats attach failed: {e}")))
        })))
    }

    async fn prepare_expression_scan(
        &self,
        plan: &crate::expr::IcebergPushdownPlan,
    ) -> Result<PreparedExpressionScan> {
        use crate::expr::PruningVerdict;

        let req = &plan.scan;
        let bname = normalize_branch_name(&req.branch);
        if req.snapshot_id.is_none() {
            self.reload_latest_metadata_if_newer().await;
        }
        let meta = self.metadata();
        let active_pspec = meta.active_partition_spec();
        let active_ice_schema = meta.active_iceberg_schema();

        let target_snap = if let Some(explicit) = req.snapshot_id {
            Some(explicit)
        } else if let Some(as_of) = req.as_of_timestamp_ns {
            meta.snapshot_as_of(&bname, as_of)
        } else {
            meta.ref_snapshot_id(&bname)
        };

        let is_time_travel = req.snapshot_id.is_some() || req.as_of_timestamp_ns.is_some();
        let mem_batches: Vec<RecordBatch> = if req.include_realtime_buffer && !is_time_travel {
            self.memtables
                .read()
                .ok()
                .and_then(|m| {
                    m.get(&bname).map(|mt| {
                        let mut out = Vec::new();
                        if let Some((base_snap, ref flushing)) = mt.flushing {
                            if target_snap == base_snap {
                                out.extend(flushing.iter().cloned());
                            }
                        }
                        out.extend(mt.batches.iter().cloned());
                        out
                    })
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let realtime_memtable_rows: usize = mem_batches.iter().map(RecordBatch::num_rows).sum();

        let mut files_total = 0usize;
        let mut files_pruned = 0usize;
        let mut pruned_rows = 0u64;
        let mut files_always_true = 0usize;
        let mut planned_files: Vec<(IcebergDataFile, Option<DeletionVector>, bool)> = Vec::new();

        if let Some(sid) = target_snap {
            let resolved = self.resolve_snapshot_files(&meta, sid).await?;
            files_total = resolved.data_files.len();

            for df in resolved.data_files {
                // 0. O(1) Multi-Transform Partition Spec Pruning (`Identity`, `Hour`, `Day`, `Month`, `Year`, `Bucket(N)`, `Truncate(W)`)!
                if let Some(ref pred) = plan.filter {
                    if !df.partition.is_empty()
                        && !partition_map_matches_expression(
                            pred,
                            &active_pspec,
                            active_ice_schema,
                            &self.arrow_schema,
                            &df.partition,
                        )
                    {
                        files_pruned += 1;
                        pruned_rows += df.stats.record_count;
                        continue;
                    }
                }

                // 1. Fast hourly/bitmap check
                let fast_ok = df
                    .stats
                    .matches_time_range(req.min_timestamp_ns, req.max_timestamp_ns)
                    && req
                        .category_code
                        .is_none_or(|c| df.stats.has_category_code(c))
                    && req
                        .kinds_mask
                        .is_none_or(|km| df.stats.has_any_kind_mask(km))
                    && (!req.training_only || df.stats.training_ready_count > 0);

                if !fast_ok {
                    files_pruned += 1;
                    pruned_rows += df.stats.record_count;
                    continue;
                }

                let verdict = match &plan.filter {
                    Some(pred) => {
                        crate::expr::prune_chunk_stats(pred, &df.stats, &self.arrow_schema)
                    }
                    None => PruningVerdict::AlwaysTrue,
                };

                match verdict {
                    PruningVerdict::AlwaysFalse => {
                        files_pruned += 1;
                        pruned_rows += df.stats.record_count;
                    }
                    PruningVerdict::AlwaysTrue => {
                        files_always_true += 1;
                        let dv = resolved
                            .deletion_vectors
                            .get(&df.file_path)
                            .map(|(_, d)| d.clone());
                        planned_files.push((df, dv, false));
                    }
                    PruningVerdict::Maybe => {
                        let dv = resolved
                            .deletion_vectors
                            .get(&df.file_path)
                            .map(|(_, d)| d.clone());
                        planned_files.push((df, dv, true));
                    }
                }
            }
        }

        if req.newest_hours_first {
            planned_files.sort_by(|a, b| {
                b.0.stats
                    .partition_hour
                    .cmp(&a.0.stats.partition_hour)
                    .then_with(|| {
                        b.0.stats
                            .effective_max_ns()
                            .cmp(&a.0.stats.effective_max_ns())
                    })
            });
        } else {
            planned_files.sort_by(|a, b| {
                a.0.stats
                    .partition_hour
                    .cmp(&b.0.stats.partition_hour)
                    .then_with(|| {
                        a.0.stats
                            .effective_min_ns()
                            .cmp(&b.0.stats.effective_min_ns())
                    })
            });
        }

        Ok(PreparedExpressionScan {
            target_snap,
            files_total,
            files_pruned,
            pruned_rows,
            files_always_true,
            realtime_memtable_rows,
            mem_batches,
            planned_files,
        })
    }

    // =========================================================================
    // Compaction, Snapshot Expiration & Orphan Cleanup
    // =========================================================================

    /// Compacts `branch` by bin-packing small partition chunks into optimal `chunk_size_rows`
    /// Arrow IPC files (preserving exact multi-transform partition specs!), physically removing
    /// DV-deleted rows, and committing a `"replace"` snapshot!
    pub async fn compact_branch(&self, branch: &str) -> Result<IcebergCompactionReport> {
        let bname = normalize_branch_name(branch);
        let _ = self.flush_branch(&bname).await?;

        self.reload_latest_metadata_if_newer().await;
        let meta_snap = self.metadata();
        let Some(tip_id) = meta_snap.ref_snapshot_id(&bname) else {
            return Ok(IcebergCompactionReport {
                branch: bname,
                ..Default::default()
            });
        };

        let resolved = self.resolve_snapshot_files(&meta_snap, tip_id).await?;
        let files_before = resolved.data_files.len();
        let dvs_before = resolved.deletion_vectors.len();

        // Group files by `(partition_map, partition_hour)` so multi-column partitions stay strictly isolated!
        let mut by_part: BTreeMap<(BTreeMap<String, String>, i32), Vec<IcebergDataFile>> =
            BTreeMap::new();
        for df in &resolved.data_files {
            by_part
                .entry((df.partition.clone(), df.stats.partition_hour))
                .or_default()
                .push(df.clone());
        }

        let needs_work = dvs_before > 0 || by_part.values().any(|group| group.len() > 1);
        if !needs_work {
            return Ok(IcebergCompactionReport {
                branch: bname,
                files_before,
                files_after: files_before,
                deletion_vectors_applied: 0,
                rows_compacted: 0,
                new_snapshot_id: Some(tip_id),
            });
        }

        let mut final_data_files: Vec<IcebergDataFile> = Vec::new();
        let mut rows_compacted = 0u64;
        let seq_hint = meta_snap.last_sequence_number + 1;
        let active_spec = meta_snap.active_partition_spec();
        let active_ice_schema = meta_snap.active_iceberg_schema();

        for ((_part_key, _hour), group) in by_part {
            let group_has_dv = group
                .iter()
                .any(|f| resolved.deletion_vectors.contains_key(&f.file_path));
            if group.len() == 1 && !group_has_dv {
                final_data_files.push(group.into_iter().next().unwrap());
                continue;
            }

            let mut live_batches = Vec::new();
            for df in &group {
                let mapped = self.read_mmap_with_retry(&df.file_path).await?;
                let batches = decode_mapped_arrow_batches(&mapped, None)?;
                drop(mapped);

                let dv_opt = resolved.deletion_vectors.get(&df.file_path).map(|(_, d)| d);
                let mut offset = 0u32;
                for b in batches {
                    let nrows = b.num_rows() as u32;
                    if let Some(dv) = dv_opt {
                        let keep: Vec<u32> = (0..nrows)
                            .filter(|&i| !dv.is_deleted(offset + i))
                            .collect();
                        offset += nrows;
                        if !keep.is_empty() {
                            live_batches.push(take_batch_rows(&b, &keep)?);
                        }
                    } else {
                        offset += nrows;
                        if b.num_rows() > 0 {
                            live_batches.push(b);
                        }
                    }
                }
            }

            if !live_batches.is_empty() {
                let merged = concat_record_batches(&self.arrow_schema, &live_batches)?;
                rows_compacted += merged.num_rows() as u64;
                let part_groups = partition_batch_by_spec(
                    &merged,
                    &active_spec,
                    active_ice_schema,
                    &self.config.timestamp_column,
                )?;
                for (part_map, hive_segments, part_batch) in part_groups {
                    for slice in chunk_record_batch(&part_batch, self.config.chunk_size_rows) {
                        let df = self
                            .write_partitioned_chunk_file(
                                &bname,
                                seq_hint,
                                &slice,
                                None,
                                part_map.clone(),
                                &hive_segments,
                            )
                            .await?;
                        final_data_files.push(df);
                    }
                }
            }
        }

        let files_after = final_data_files.len();
        let _guard = self.commit_lock.lock().await;
        let new_snap = self
            .write_resolved_snapshot_locked(
                &bname,
                "replace",
                Some(tip_id),
                None,
                final_data_files,
                HashMap::new(), // All DVs physically applied and cleared!
                0,
                0,
            )
            .await?;

        Ok(IcebergCompactionReport {
            branch: bname,
            files_before,
            files_after,
            deletion_vectors_applied: dvs_before,
            rows_compacted,
            new_snapshot_id: Some(new_snap),
        })
    }

    /// Expires historical snapshots using the table's configured Iceberg v3 retention properties
    /// (`history.expire.min-snapshots-to-keep` and `history.expire.max-snapshot-age-ms`).
    pub async fn expire_snapshots_default(&self) -> Result<SnapshotCleanupReport> {
        let props = self.effective_properties();
        self.expire_snapshots(
            props.history_min_snapshots_to_keep,
            Some(props.history_max_snapshot_age_ms),
        )
        .await
    }

    /// Expires historical snapshots older than `max_age_ms` while keeping at least `retain_per_branch`
    /// snapshots per active branch and ALL tagged snapshots, then sweeps unreferenced data, DV,
    /// and manifest files from storage!
    pub async fn expire_snapshots(
        &self,
        retain_per_branch: usize,
        max_age_ms: Option<i64>,
    ) -> Result<SnapshotCleanupReport> {
        let _ = self.flush_all_branches().await?;
        let _guard = self.commit_lock.lock().await;

        let meta_before = self.metadata();
        let snapshots_before = meta_before.snapshots.len();
        if snapshots_before == 0 {
            return Ok(SnapshotCleanupReport::default());
        }

        let now_ms = monotonic_now_ns() / NANOS_PER_MILLI;
        let keep_floor = retain_per_branch.max(1);

        // 1. Mark all protected snapshot IDs across every Branch, Tag, and `current_snapshot_id`.
        let mut protected_snaps = BTreeSet::new();
        if let Some(curr) = meta_before.current_snapshot_id {
            for id in meta_before.snapshot_ancestry(curr).into_iter().take(keep_floor) {
                protected_snaps.insert(id);
            }
        }
        for r in meta_before.refs.values() {
            if r.snapshot_id <= 0 {
                continue;
            }
            match r.ref_type {
                SnapshotRefType::Tag => {
                    protected_snaps.insert(r.snapshot_id);
                }
                SnapshotRefType::Branch => {
                    let min_keep = r.min_snapshots_to_keep.unwrap_or(keep_floor).max(keep_floor);
                    for id in meta_before
                        .snapshot_ancestry(r.snapshot_id)
                        .into_iter()
                        .take(min_keep)
                    {
                        protected_snaps.insert(id);
                    }
                }
            }
        }

        // Also retain snapshots younger than `max_age_ms` when specified.
        if let Some(age_limit) = max_age_ms {
            for s in &meta_before.snapshots {
                if now_ms.saturating_sub(s.timestamp_ms) < age_limit {
                    protected_snaps.insert(s.snapshot_id);
                }
            }
        }

        // 2. Collect all files referenced by PROTECTED snapshots vs EXPIRED snapshots.
        let mut live_manifest_lists = BTreeSet::new();
        let mut live_manifests = BTreeSet::new();
        let mut live_data_and_dvs = BTreeSet::new();

        let mut candidate_manifest_lists = BTreeSet::new();
        let mut candidate_manifests = BTreeSet::new();
        let mut candidate_data_and_dvs = BTreeSet::new();

        for snap in &meta_before.snapshots {
            let is_live = protected_snaps.contains(&snap.snapshot_id);
            if is_live {
                live_manifest_lists.insert(snap.manifest_list.clone());
            } else {
                candidate_manifest_lists.insert(snap.manifest_list.clone());
            }

            if let Ok(ml) = self.read_manifest_list(&snap.manifest_list).await {
                for mle in ml.manifests {
                    if is_live {
                        live_manifests.insert(mle.manifest_path.clone());
                    } else {
                        candidate_manifests.insert(mle.manifest_path.clone());
                    }
                    if let Ok(man) = self.read_manifest(&mle.manifest_path).await {
                        for entry in man.entries {
                            if entry.status != ManifestEntryStatus::Deleted {
                                if is_live {
                                    live_data_and_dvs.insert(entry.data_file.file_path);
                                } else {
                                    candidate_data_and_dvs.insert(entry.data_file.file_path);
                                }
                            }
                        }
                    }
                }
            }
        }

        let expired_count = snapshots_before.saturating_sub(protected_snaps.len());
        if expired_count == 0 {
            return Ok(SnapshotCleanupReport {
                snapshots_before,
                snapshots_retained: snapshots_before,
                snapshots_expired: 0,
                data_files_deleted: 0,
                metadata_files_deleted: 0,
            });
        }

        // 3. Commit updated metadata pruning expired snapshots cleanly via OCC.
        let protected_clone = protected_snaps.clone();
        self.occ_commit_loop(|meta| {
            meta.snapshots
                .retain(|s| protected_clone.contains(&s.snapshot_id));
            for s in &mut meta.snapshots {
                if let Some(pid) = s.parent_snapshot_id {
                    if !protected_clone.contains(&pid) {
                        s.parent_snapshot_id = None;
                    }
                }
            }
            meta.snapshot_log
                .retain(|e| protected_clone.contains(&e.snapshot_id));
            Ok(())
        })
        .await?;

        // 4. Delete unreferenced data files, DVs, manifests, and manifest lists!
        let mut data_deleted = 0usize;
        for path in candidate_data_and_dvs.difference(&live_data_and_dvs) {
            if let Ok(u) = self.root_url.join(path) {
                if u.delete().await.unwrap_or(false) {
                    data_deleted += 1;
                }
            }
        }

        let mut meta_deleted = 0usize;
        for path in candidate_manifests.difference(&live_manifests) {
            if let Ok(u) = self.root_url.join(path) {
                if u.delete().await.unwrap_or(false) {
                    meta_deleted += 1;
                }
            }
        }
        for path in candidate_manifest_lists.difference(&live_manifest_lists) {
            if let Ok(u) = self.root_url.join(path) {
                if u.delete().await.unwrap_or(false) {
                    meta_deleted += 1;
                }
            }
        }

        Ok(SnapshotCleanupReport {
            snapshots_before,
            snapshots_retained: protected_snaps.len(),
            snapshots_expired: expired_count,
            data_files_deleted: data_deleted,
            metadata_files_deleted: meta_deleted,
        })
    }

    /// Deep-copies this entire Iceberg v3 table (active branch snapshots + live MemTables)
    /// into a brand-new `IcebergTable` at `dest_url`.
    pub async fn clone_to_url(&self, dest_url: URL) -> Result<Self> {
        let dest = Self::open_or_create(
            dest_url,
            Arc::clone(&self.arrow_schema),
            self.config.clone(),
        )
        .await?;

        for (branch, _) in self.list_branches() {
            let batches = self
                .scan_batches(IcebergScanRequest {
                    branch: branch.clone(),
                    newest_hours_first: false,
                    ..IcebergScanRequest::default()
                })
                .await?;
            for b in batches {
                let _ = dest.append_batch(&branch, b).await?;
            }
            let _ = dest.flush_branch(&branch).await?;
        }
        Ok(dest)
    }

    // =========================================================================
    // Internal Commit, Partitioning, Zone-Map & Manifest Engine
    // =========================================================================

    fn wal_url(&self, branch: &str) -> Result<URL> {
        self.root_url
            .join(&format!("wal/{}.wal.arrow", normalize_branch_name(branch)))
    }

    async fn write_branch_wal(&self, branch: &str) -> Result<()> {
        let bname = normalize_branch_name(branch);
        let batches = {
            let Ok(guard) = self.memtables.read() else {
                return Ok(());
            };
            let Some(mt) = guard.get(&bname) else {
                return Ok(());
            };
            if mt.batches.is_empty() {
                return Ok(());
            }
            mt.batches.clone()
        };
        let bytes =
            encode_batches_arrow_file(&self.arrow_schema, &batches, self.config.chunk_size_rows)?;
        let wal = self.wal_url(&bname)?;
        let stream = stream_from_bytes(bytes, &self.config.stream_batch);
        let _ = wal.write_stream(stream, &self.config.stream_batch).await?;
        Ok(())
    }

    async fn commit_batches_to_branch(
        &self,
        branch: &str,
        batches: &[RecordBatch],
        operation: &str,
    ) -> Result<Option<i64>> {
        let combined = concat_record_batches(&self.arrow_schema, batches)?;
        if combined.num_rows() == 0 {
            return Ok(None);
        }

        let _guard = self.commit_lock.lock().await;
        self.reload_latest_metadata_if_newer().await;

        let meta_snap = self.metadata();
        let next_seq = meta_snap.last_sequence_number + 1;
        let mut next_row_id = meta_snap.next_row_id;
        let first_row_id_of_snap = next_row_id;
        let total_added_rows = combined.num_rows() as u64;
        let active_spec = meta_snap.active_partition_spec();
        let active_ice_schema = meta_snap.active_iceberg_schema();

        // Partition rows according to the table's active `IcebergPartitionSpec`
        // (`Identity`, `Hour`, `Day`, `Month`, `Year`, `Bucket(N)`, `Truncate(W)`, or unpartitioned)!
        let part_groups = partition_batch_by_spec(
            &combined,
            &active_spec,
            active_ice_schema,
            &self.config.timestamp_column,
        )?;

        let mut new_data_files = Vec::new();
        for (part_map, hive_segments, part_batch) in part_groups {
            for slice in chunk_record_batch(&part_batch, self.config.chunk_size_rows) {
                let start_rid = next_row_id;
                next_row_id += slice.num_rows() as u64;
                let stamped = stamp_iceberg_v3_lineage(&slice, start_rid, next_seq)?;
                let df = self
                    .write_partitioned_chunk_file(
                        branch,
                        next_seq,
                        &stamped,
                        Some(start_rid),
                        part_map.clone(),
                        &hive_segments,
                    )
                    .await?;
                new_data_files.push(df);
            }
        }

        let base_parent_snap = meta_snap.ref_snapshot_id(branch);
        let sid = self
            .commit_append_files_locked(
                branch,
                operation,
                base_parent_snap,
                new_data_files,
                first_row_id_of_snap,
                total_added_rows,
            )
            .await?;
        Ok(Some(sid))
    }

    async fn write_partitioned_chunk_file(
        &self,
        branch: &str,
        seq: u64,
        batch: &RecordBatch,
        first_row_id: Option<u64>,
        part_map: BTreeMap<String, String>,
        hive_segments: &[(String, String)],
    ) -> Result<IcebergDataFile> {
        let stats = compute_chunk_zone_stats(batch, &self.config.timestamp_column);
        let short_id = &crate::uuid_ext::uuid_v7_now().simple().to_string()[..16];
        let rel_path = if hive_segments.is_empty() {
            format!("data/branch={branch}/part-{seq:06}-{short_id}.arrow")
        } else {
            let mut dir = format!("data/branch={branch}");
            for (k, v) in hive_segments {
                dir.push('/');
                dir.push_str(k);
                dir.push('=');
                dir.push_str(&hive_escape_partition_value(v));
            }
            format!("{dir}/part-{seq:06}-{short_id}.arrow")
        };

        let bytes = encode_batches_arrow_file(
            &self.arrow_schema,
            std::slice::from_ref(batch),
            self.config.chunk_size_rows,
        )?;
        let target_url = self.root_url.join(&rel_path)?;
        let stream = stream_from_bytes(bytes, &self.config.stream_batch);
        let written = target_url
            .write_stream(stream, &self.config.stream_batch)
            .await?;

        Ok(IcebergDataFile {
            content: DataFileContent::Data,
            file_path: rel_path,
            file_format: "ARROW_IPC".to_string(),
            partition: part_map,
            record_count: batch.num_rows() as u64,
            file_size_in_bytes: written,
            first_row_id,
            referenced_data_file: None,
            stats,
        })
    }

    async fn write_deletion_vector_file(&self, dv: &DeletionVector) -> Result<IcebergDataFile> {
        let short_id = &crate::uuid_ext::uuid_v7_now().simple().to_string()[..16];
        let rel_path = format!("deletes/dv-{short_id}.arrow");
        let bytes = dv.encode_arrow_bytes()?;
        let target_url = self.root_url.join(&rel_path)?;
        let stream = stream_from_bytes(bytes, &self.config.stream_batch);
        let written = target_url
            .write_stream(stream, &self.config.stream_batch)
            .await?;

        Ok(IcebergDataFile {
            content: DataFileContent::DeletionVector,
            file_path: rel_path,
            file_format: "ARROW_IPC".to_string(),
            partition: BTreeMap::new(),
            record_count: dv.len() as u64,
            file_size_in_bytes: written,
            first_row_id: None,
            referenced_data_file: Some(dv.referenced_data_file.clone()),
            stats: ChunkZoneStats::default(),
        })
    }

    /// Commits newly appended data files onto `branch` with full OCC rebasing under default
    /// [`IsolationLevel::Snapshot`] (automatically merging onto concurrent commits so zero data
    /// files are ever lost!) and strict branch conflict checking under [`IsolationLevel::Serializable`].
    async fn commit_append_files_locked(
        &self,
        branch: &str,
        operation: &str,
        expected_base_snap: Option<i64>,
        added_files: Vec<IcebergDataFile>,
        first_row_id_hint: u64,
        added_rows: u64,
    ) -> Result<i64> {
        let props = self.effective_properties();
        let retries = props.commit_num_retries.max(1);
        let min_wait_ms = props.commit_min_wait_ms;
        let max_wait_ms = props.commit_max_wait_ms;
        let timeout_ms = props.commit_total_timeout_ms;
        let isolation = props.isolation_for_operation(operation);
        let started = std::time::Instant::now();

        for attempt in 0..retries {
            if attempt > 0 {
                if timeout_ms > 0 && started.elapsed().as_millis() as u64 >= timeout_ms {
                    return Err(Error::Cache(format!(
                        "Iceberg v3 append commit exceeded total timeout ({timeout_ms} ms) after {attempt} retries"
                    )));
                }
                let wait_ms = IcebergTableProperties::compute_retry_backoff_ms(
                    attempt - 1,
                    min_wait_ms,
                    max_wait_ms,
                );
                if wait_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
                }
            }

            self.reload_latest_metadata_if_newer().await;
            let meta_snap = self.metadata();
            let current_tip = meta_snap.ref_snapshot_id(branch);

            if isolation == IsolationLevel::Serializable
                && expected_base_snap.is_some()
                && current_tip != expected_base_snap
            {
                return Err(Error::Cache(format!(
                    "Iceberg v3 Serializable isolation conflict on branch '{branch}': expected base snapshot {:?}, found {:?}",
                    expected_base_snap, current_tip
                )));
            }

            let mut resolved = match current_tip {
                Some(pid) => self.resolve_snapshot_files(&meta_snap, pid).await?,
                None => ResolvedSnapshotFiles::default(),
            };
            let existing_paths: BTreeSet<String> = resolved
                .data_files
                .iter()
                .map(|f| f.file_path.clone())
                .collect();
            for df in &added_files {
                if !existing_paths.contains(&df.file_path) {
                    resolved.data_files.push(df.clone());
                }
            }

            match self
                .try_write_and_cas_snapshot_once(
                    &meta_snap,
                    branch,
                    operation,
                    current_tip,
                    None,
                    &resolved.data_files,
                    &resolved.deletion_vectors,
                    first_row_id_hint,
                    added_rows,
                )
                .await
            {
                Ok(Some(snap_id)) => return Ok(snap_id),
                Ok(None) => continue, // CAS race detected -> backoff & rebase onto newer tip!
                Err(e) => return Err(e),
            }
        }

        Err(Error::Cache(format!(
            "Iceberg v3 append commit exceeded {retries} OCC retries under heavy concurrent contention"
        )))
    }

    /// Commits v3 Deletion Vector deltas onto `branch`:
    /// - Under [`IsolationLevel::Snapshot`] (default): rebases onto concurrent commits and merges DVs!
    /// - Under [`IsolationLevel::Serializable`]: detects write-write conflicts if a concurrent commit
    ///   compacted/deleted one of the target data files or mutated an overlapping Deletion Vector!
    async fn commit_dv_delta_locked(
        &self,
        branch: &str,
        base_tip_id: i64,
        delta_dvs: HashMap<String, (IcebergDataFile, DeletionVector)>,
    ) -> Result<i64> {
        let props = self.effective_properties();
        let retries = props.commit_num_retries.max(1);
        let min_wait_ms = props.commit_min_wait_ms;
        let max_wait_ms = props.commit_max_wait_ms;
        let timeout_ms = props.commit_total_timeout_ms;
        let isolation = props.isolation_for_operation("delete");
        let started = std::time::Instant::now();

        let base_meta = self.metadata();
        let base_resolved = self.resolve_snapshot_files(&base_meta, base_tip_id).await?;

        for attempt in 0..retries {
            if attempt > 0 {
                if timeout_ms > 0 && started.elapsed().as_millis() as u64 >= timeout_ms {
                    return Err(Error::Cache(format!(
                        "Iceberg v3 delete commit exceeded total timeout ({timeout_ms} ms) after {attempt} retries"
                    )));
                }
                let wait_ms = IcebergTableProperties::compute_retry_backoff_ms(
                    attempt - 1,
                    min_wait_ms,
                    max_wait_ms,
                );
                if wait_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
                }
            }

            self.reload_latest_metadata_if_newer().await;
            let meta_snap = self.metadata();
            let current_tip = meta_snap.ref_snapshot_id(branch).unwrap_or(base_tip_id);
            let mut resolved = self.resolve_snapshot_files(&meta_snap, current_tip).await?;

            if current_tip != base_tip_id {
                let current_paths: BTreeSet<&str> = resolved
                    .data_files
                    .iter()
                    .map(|f| f.file_path.as_str())
                    .collect();

                if isolation == IsolationLevel::Serializable {
                    for ref_path in delta_dvs.keys() {
                        if !current_paths.contains(ref_path.as_str()) {
                            return Err(Error::Cache(format!(
                                "Iceberg v3 Serializable delete conflict: target data file '{ref_path}' was concurrently replaced"
                            )));
                        }
                        let base_dv_len = base_resolved
                            .deletion_vectors
                            .get(ref_path)
                            .map_or(0, |(_, d)| d.len());
                        let curr_dv_len = resolved
                            .deletion_vectors
                            .get(ref_path)
                            .map_or(0, |(_, d)| d.len());
                        if curr_dv_len != base_dv_len {
                            return Err(Error::Cache(format!(
                                "Iceberg v3 Serializable delete conflict: concurrent delete modified DV on '{ref_path}'"
                            )));
                        }
                    }
                }

                // Rebase & merge DVs onto `current_tip` (only for files still live in `current_tip`)
                for (ref_path, (dv_file, delta_dv)) in &delta_dvs {
                    if !current_paths.contains(ref_path.as_str()) {
                        continue;
                    }
                    if let Some((existing_file, existing_dv)) =
                        resolved.deletion_vectors.get_mut(ref_path)
                    {
                        let before = existing_dv.len();
                        existing_dv.merge(delta_dv);
                        if existing_dv.len() != before {
                            *existing_file = self.write_deletion_vector_file(existing_dv).await?;
                        }
                    } else {
                        resolved
                            .deletion_vectors
                            .insert(ref_path.clone(), (dv_file.clone(), delta_dv.clone()));
                    }
                }
            } else {
                for (ref_path, pair) in &delta_dvs {
                    resolved
                        .deletion_vectors
                        .insert(ref_path.clone(), pair.clone());
                }
            }

            match self
                .try_write_and_cas_snapshot_once(
                    &meta_snap,
                    branch,
                    "delete",
                    Some(current_tip),
                    None,
                    &resolved.data_files,
                    &resolved.deletion_vectors,
                    0,
                    0,
                )
                .await
            {
                Ok(Some(snap_id)) => return Ok(snap_id),
                Ok(None) => continue,
                Err(e) => return Err(e),
            }
        }

        Err(Error::Cache(format!(
            "Iceberg v3 delete commit exceeded {retries} OCC retries under concurrent contention"
        )))
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_resolved_snapshot_locked(
        &self,
        branch: &str,
        operation: &str,
        parent_snapshot_id: Option<i64>,
        merge_parent_snapshot_id: Option<i64>,
        data_files: Vec<IcebergDataFile>,
        deletion_vectors: HashMap<String, (IcebergDataFile, DeletionVector)>,
        first_row_id: u64,
        added_rows: u64,
    ) -> Result<i64> {
        let props = self.effective_properties();
        let retries = props.commit_num_retries.max(1);
        let min_wait_ms = props.commit_min_wait_ms;
        let max_wait_ms = props.commit_max_wait_ms;

        for attempt in 0..retries {
            if attempt > 0 {
                let wait_ms = IcebergTableProperties::compute_retry_backoff_ms(
                    attempt - 1,
                    min_wait_ms,
                    max_wait_ms,
                );
                if wait_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
                }
            }
            self.reload_latest_metadata_if_newer().await;
            let cur_meta = self.metadata();
            let eff_parent = cur_meta.ref_snapshot_id(branch).or(parent_snapshot_id);
            match self
                .try_write_and_cas_snapshot_once(
                    &cur_meta,
                    branch,
                    operation,
                    eff_parent,
                    merge_parent_snapshot_id,
                    &data_files,
                    &deletion_vectors,
                    first_row_id,
                    added_rows,
                )
                .await
            {
                Ok(Some(snap_id)) => return Ok(snap_id),
                Ok(None) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(Error::Cache(format!(
            "Iceberg v3 '{operation}' commit exceeded {retries} OCC retries"
        )))
    }

    #[allow(clippy::too_many_arguments)]
    async fn try_write_and_cas_snapshot_once(
        &self,
        cur_meta: &IcebergTableMetadata,
        branch: &str,
        operation: &str,
        parent_snapshot_id: Option<i64>,
        merge_parent_snapshot_id: Option<i64>,
        data_files: &[IcebergDataFile],
        deletion_vectors: &HashMap<String, (IcebergDataFile, DeletionVector)>,
        first_row_id: u64,
        added_rows: u64,
    ) -> Result<Option<i64>> {
        let now_ns = monotonic_now_ns();
        let now_ms = now_ns / NANOS_PER_MILLI;
        let snap_id = (now_ns & 0x7FFF_FFFF_FFFF_FFFF).max(1);
        let short_uuid = &crate::uuid_ext::uuid_v7_now().simple().to_string()[..12];
        let seq = cur_meta.last_sequence_number + 1;

        // 1. Write Data Manifest
        let data_manifest_rel = format!("metadata/manifest-data-{seq:06}-{short_uuid}.json");
        let mut min_hour = i32::MAX;
        let mut max_hour = i32::MIN;
        let mut min_ts = i64::MAX;
        let mut max_ts = i64::MIN;
        let mut total_records = 0u64;
        let mut total_bytes = 0u64;

        let mut data_entries = Vec::with_capacity(data_files.len());
        for df in data_files {
            min_hour = min_hour.min(df.stats.partition_hour);
            max_hour = max_hour.max(df.stats.partition_hour);
            min_ts = min_ts.min(df.stats.effective_min_ns());
            max_ts = max_ts.max(df.stats.effective_max_ns());
            total_records += df.record_count;
            total_bytes += df.file_size_in_bytes;
            data_entries.push(ManifestEntry {
                status: ManifestEntryStatus::Added,
                snapshot_id: snap_id,
                sequence_number: seq,
                file_sequence_number: seq,
                data_file: df.clone(),
            });
        }
        if data_files.is_empty() {
            min_hour = 0;
            max_hour = 0;
            min_ts = 0;
            max_ts = 0;
        }

        let data_manifest = IcebergManifest {
            format_version: 3,
            manifest_path: data_manifest_rel.clone(),
            schema_id: cur_meta.current_schema_id,
            partition_spec_id: cur_meta.default_spec_id,
            content: DataFileContent::Data,
            entries: data_entries,
        };
        let dm_bytes = serde_json::to_vec(&data_manifest)?;
        self.root_url
            .join(&data_manifest_rel)?
            .write_bytes(&dm_bytes)
            .await?;

        let mut manifest_list_entries = vec![ManifestListEntry {
            manifest_path: data_manifest_rel.clone(),
            manifest_length: dm_bytes.len() as u64,
            partition_spec_id: cur_meta.default_spec_id,
            content: DataFileContent::Data,
            sequence_number: seq,
            min_sequence_number: 1,
            added_snapshot_id: snap_id,
            added_files_count: data_files.len() as u32,
            existing_files_count: 0,
            deleted_files_count: 0,
            added_rows_count: total_records,
            min_partition_hour: min_hour,
            max_partition_hour: max_hour,
            min_timestamp_ns: min_ts,
            max_timestamp_ns: max_ts,
        }];

        // 2. Write v3 Deletion Vector Manifest (if any active DVs exist)
        let mut dv_manifest_opt: Option<String> = None;
        if !deletion_vectors.is_empty() {
            let dv_manifest_rel = format!("metadata/manifest-dv-{seq:06}-{short_uuid}.json");
            let mut dv_entries = Vec::with_capacity(deletion_vectors.len());
            let mut dv_rows = 0u64;
            for (dv_df_orig, dv) in deletion_vectors.values() {
                let dv_df = if dv_df_orig.record_count != dv.len() as u64 {
                    self.write_deletion_vector_file(dv).await?
                } else {
                    dv_df_orig.clone()
                };
                dv_rows += dv_df.record_count;
                dv_entries.push(ManifestEntry {
                    status: ManifestEntryStatus::Added,
                    snapshot_id: snap_id,
                    sequence_number: seq,
                    file_sequence_number: seq,
                    data_file: dv_df,
                });
            }
            let dv_manifest = IcebergManifest {
                format_version: 3,
                manifest_path: dv_manifest_rel.clone(),
                schema_id: cur_meta.current_schema_id,
                partition_spec_id: cur_meta.default_spec_id,
                content: DataFileContent::DeletionVector,
                entries: dv_entries,
            };
            let dvm_bytes = serde_json::to_vec(&dv_manifest)?;
            self.root_url
                .join(&dv_manifest_rel)?
                .write_bytes(&dvm_bytes)
                .await?;
            dv_manifest_opt = Some(dv_manifest_rel.clone());

            manifest_list_entries.push(ManifestListEntry {
                manifest_path: dv_manifest_rel,
                manifest_length: dvm_bytes.len() as u64,
                partition_spec_id: cur_meta.default_spec_id,
                content: DataFileContent::DeletionVector,
                sequence_number: seq,
                min_sequence_number: 1,
                added_snapshot_id: snap_id,
                added_files_count: dv_manifest.entries.len() as u32,
                existing_files_count: 0,
                deleted_files_count: 0,
                added_rows_count: dv_rows,
                min_partition_hour: 0,
                max_partition_hour: 0,
                min_timestamp_ns: 0,
                max_timestamp_ns: 0,
            });
        }

        // 3. Write Manifest List
        let mlist_rel = format!("metadata/snap-{snap_id}-{short_uuid}.manifest-list.json");
        let mlist = IcebergManifestList {
            snapshot_id: snap_id,
            sequence_number: seq,
            manifests: manifest_list_entries,
        };
        let ml_bytes = serde_json::to_vec(&mlist)?;
        self.root_url.join(&mlist_rel)?.write_bytes(&ml_bytes).await?;

        // 4. Attempt single atomic CAS metadata commit expecting `cur_meta.version_number`!
        let mut summary = BTreeMap::new();
        summary.insert("operation".to_string(), operation.to_string());
        summary.insert("branch".to_string(), branch.to_string());
        summary.insert("total-data-files".to_string(), data_files.len().to_string());
        summary.insert("total-records".to_string(), total_records.to_string());
        summary.insert("total-files-size".to_string(), total_bytes.to_string());
        summary.insert("added-records".to_string(), added_rows.to_string());

        let branch_owned = branch.to_string();
        let min_keep = cur_meta
            .effective_properties()
            .history_min_snapshots_to_keep
            .max(self.config.min_snapshots_to_keep);

        let mut candidate = cur_meta.clone();
        let eff_seq = candidate.last_sequence_number + 1;
        let eff_first_row = if first_row_id > 0 {
            first_row_id.max(candidate.next_row_id)
        } else {
            candidate.next_row_id
        };
        candidate.last_sequence_number = eff_seq;
        candidate.next_row_id = eff_first_row + added_rows;
        candidate.last_updated_ms = now_ms;
        candidate.last_updated_ns = now_ns;

        let snapshot = IcebergSnapshot {
            snapshot_id: snap_id,
            parent_snapshot_id,
            merge_parent_snapshot_id,
            sequence_number: eff_seq,
            timestamp_ms: now_ms,
            timestamp_ns: now_ns,
            manifest_list: mlist_rel.clone(),
            summary,
            schema_id: candidate.current_schema_id,
            first_row_id: eff_first_row,
            added_rows,
        };
        candidate.snapshots.push(snapshot);
        candidate.snapshot_log.push(SnapshotLogEntry {
            timestamp_ms: now_ms,
            timestamp_ns: now_ns,
            snapshot_id: snap_id,
            branch: branch_owned.clone(),
        });
        candidate.refs.insert(
            branch_owned.clone(),
            IcebergSnapshotRef::branch(snap_id, Some(min_keep)),
        );
        if branch_owned == MAIN_BRANCH || candidate.current_snapshot_id.is_none() {
            candidate.current_snapshot_id = Some(snap_id);
            if !candidate.refs.contains_key(MAIN_BRANCH) {
                candidate.refs.insert(
                    MAIN_BRANCH.to_string(),
                    IcebergSnapshotRef::branch(snap_id, Some(min_keep)),
                );
            }
        }

        if self
            .try_cas_metadata_version(cur_meta.version_number, candidate)
            .await?
        {
            Ok(Some(snap_id))
        } else {
            // Clean up unreferenced attempt manifest files before rebasing!
            if let Ok(u) = self.root_url.join(&mlist_rel) {
                let _ = u.delete().await;
            }
            if let Ok(u) = self.root_url.join(&data_manifest_rel) {
                let _ = u.delete().await;
            }
            if let Some(dvm) = dv_manifest_opt {
                if let Ok(u) = self.root_url.join(&dvm) {
                    let _ = u.delete().await;
                }
            }
            Ok(None)
        }
    }

    async fn resolve_snapshot_files(
        &self,
        meta: &IcebergTableMetadata,
        snapshot_id: i64,
    ) -> Result<ResolvedSnapshotFiles> {
        let Some(snap) = meta.snapshot(snapshot_id) else {
            return Ok(ResolvedSnapshotFiles::default());
        };
        let mlist = self.read_manifest_list(&snap.manifest_list).await?;
        let mut data_files = Vec::new();
        let mut deletion_vectors = HashMap::new();

        for mle in mlist.manifests {
            let man = self.read_manifest(&mle.manifest_path).await?;
            for entry in man.entries {
                if entry.status == ManifestEntryStatus::Deleted {
                    continue;
                }
                match entry.data_file.content {
                    DataFileContent::Data => data_files.push(entry.data_file),
                    DataFileContent::DeletionVector => {
                        if let Some(ref_path) = entry.data_file.referenced_data_file.clone() {
                            if let Ok(mapped) =
                                self.read_mmap_with_retry(&entry.data_file.file_path).await
                            {
                                if let Ok(dv) = DeletionVector::decode_arrow_bytes(&mapped) {
                                    drop(mapped);
                                    deletion_vectors.insert(ref_path, (entry.data_file, dv));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(ResolvedSnapshotFiles {
            data_files,
            deletion_vectors,
        })
    }

    async fn read_bytes_with_retry(&self, rel_path: &str, retry_not_found: bool) -> Result<Vec<u8>> {
        let props = self.effective_properties();
        read_url_bytes_with_retry(
            &self.root_url,
            rel_path,
            props.read_num_retries,
            props.read_min_wait_ms,
            props.read_max_wait_ms,
            retry_not_found,
        )
        .await
    }

    async fn read_mmap_with_retry(&self, rel_path: &str) -> Result<MappedBytes> {
        let props = self.effective_properties();
        read_url_mmap_with_retry(
            &self.root_url,
            rel_path,
            props.read_num_retries,
            props.read_min_wait_ms,
            props.read_max_wait_ms,
        )
        .await
    }

    async fn read_manifest_list(&self, rel_path: &str) -> Result<IcebergManifestList> {
        let bytes = self.read_bytes_with_retry(rel_path, true).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn read_manifest(&self, rel_path: &str) -> Result<IcebergManifest> {
        let bytes = self.read_bytes_with_retry(rel_path, true).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn persist_current_metadata_initial(&self) -> Result<()> {
        let meta = self.metadata();
        let cas_lock = global_iceberg_cas_lock(&self.root_url);
        let _cas_guard = cas_lock.lock().await;
        let meta_rel = format!("metadata/v{}.metadata.json", meta.version_number);
        let bytes = serde_json::to_vec_pretty(&meta)?;
        if let Some(lrl) = self.root_url.as_lrl() {
            if let Ok(root_path) = lrl.to_path() {
                let meta_dir = root_path.join("metadata");
                let _ = std::fs::create_dir_all(&meta_dir);
                let target = meta_dir.join(format!("v{}.metadata.json", meta.version_number));
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                {
                    Ok(mut f) => {
                        use std::io::Write;
                        f.write_all(&bytes)?;
                        atomic_write_version_hint_local(&meta_dir, meta.version_number)?;
                        return Ok(());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        return Ok(());
                    }
                    Err(e) => return Err(Error::Io(e)),
                }
            }
        }
        self.root_url.join(&meta_rel)?.write_bytes(&bytes).await?;
        self.root_url
            .join("metadata/version-hint.text")?
            .write_bytes(meta.version_number.to_string().as_bytes())
            .await?;
        Ok(())
    }

    async fn reload_latest_metadata_if_newer(&self) {
        let Ok(raw) = self
            .read_bytes_with_retry("metadata/version-hint.text", false)
            .await
        else {
            return;
        };
        let Ok(s) = std::str::from_utf8(&raw) else {
            return;
        };
        let Ok(remote_ver) = s.trim().parse::<u64>() else {
            return;
        };
        let local_ver = self.metadata().version_number;
        let local_snaps = self.metadata().snapshots.len();
        if remote_ver > local_ver || (remote_ver == 1 && local_ver == 1 && local_snaps == 0) {
            if let Ok(mbytes) = self
                .read_bytes_with_retry(&format!("metadata/v{remote_ver}.metadata.json"), true)
                .await
            {
                if let Ok(remote_meta) = serde_json::from_slice::<IcebergTableMetadata>(&mbytes) {
                    if remote_meta.version_number > local_ver
                        || remote_meta.snapshots.len() > local_snaps
                    {
                        if let Ok(mut guard) = self.metadata.write() {
                            *guard = remote_meta;
                        }
                    }
                }
            }
        }
    }

    /// Attempts a single atomic Compare-And-Swap metadata commit from `base_ver` -> `next_ver`.
    /// Returns `Ok(true)` if committed, or `Ok(false)` if another concurrent writer beat us!
    async fn try_cas_metadata_version(
        &self,
        base_ver: u64,
        mut candidate: IcebergTableMetadata,
    ) -> Result<bool> {
        let cas_lock = global_iceberg_cas_lock(&self.root_url);
        let _cas_guard = cas_lock.lock().await;

        let hint_url = self.root_url.join("metadata/version-hint.text")?;
        let actual_ver_opt = hint_url
            .read_bytes()
            .await
            .ok()
            .and_then(|raw| {
                std::str::from_utf8(&raw)
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok())
            });

        if let Some(actual_ver) = actual_ver_opt {
            if actual_ver > base_ver {
                return Ok(false);
            }
        }

        let props = candidate.effective_properties();
        let max_prev_versions = props.metadata_previous_versions_max.max(1);
        let delete_old_meta = props.metadata_delete_after_commit;
        let mut evicted_meta_files = Vec::new();

        let prev_file = format!("metadata/v{base_ver}.metadata.json");
        let next_ver = if base_ver == 1
            && candidate.snapshots.len() <= 1
            && candidate.metadata_log.is_empty()
            && actual_ver_opt.is_none()
        {
            1
        } else {
            candidate.metadata_log.push(MetadataLogEntry {
                timestamp_ms: candidate.last_updated_ms,
                metadata_file: prev_file,
            });
            if candidate.metadata_log.len() > max_prev_versions {
                let drain_cnt = candidate.metadata_log.len() - max_prev_versions;
                for old in candidate.metadata_log.drain(0..drain_cnt) {
                    evicted_meta_files.push(old.metadata_file);
                }
            }
            base_ver + 1
        };
        candidate.version_number = next_ver;

        let next_rel = format!("metadata/v{next_ver}.metadata.json");
        let json_bytes = serde_json::to_vec_pretty(&candidate)?;

        // Kernel-atomic `create_new(true)` (`O_CREAT | O_EXCL`) on local disk so multi-process
        // and multi-handle concurrent writers can NEVER overwrite the same `v{N}.metadata.json`!
        if let Some(lrl) = self.root_url.as_lrl() {
            if let Ok(root_path) = lrl.to_path() {
                let meta_dir = root_path.join("metadata");
                let _ = std::fs::create_dir_all(&meta_dir);
                let target_file = meta_dir.join(format!("v{next_ver}.metadata.json"));
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target_file)
                {
                    Ok(mut file) => {
                        use std::io::Write;
                        file.write_all(&json_bytes)?;
                        atomic_write_version_hint_local(&meta_dir, next_ver)?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        return Ok(false);
                    }
                    Err(e) => return Err(Error::Io(e)),
                }
            } else {
                self.root_url
                    .join(&next_rel)?
                    .write_bytes(&json_bytes)
                    .await?;
                hint_url
                    .write_bytes(next_ver.to_string().as_bytes())
                    .await?;
            }
        } else {
            self.root_url
                .join(&next_rel)?
                .write_bytes(&json_bytes)
                .await?;
            hint_url
                .write_bytes(next_ver.to_string().as_bytes())
                .await?;
        }

        if delete_old_meta {
            for old_rel in evicted_meta_files {
                if let Ok(u) = self.root_url.join(&old_rel) {
                    let _ = u.delete().await;
                }
            }
        }

        if let Ok(mut guard) = self.metadata.write() {
            *guard = candidate;
        }
        Ok(true)
    }

    /// Optimistic Concurrency Control (OCC) metadata commit loop honoring Iceberg v3
    /// `commit.retry.num-retries`, `min-wait-ms`, `max-wait-ms`, and `total-timeout-ms` properties.
    async fn occ_commit_loop<T, F>(&self, mut mutator: F) -> Result<T>
    where
        F: FnMut(&mut IcebergTableMetadata) -> Result<T>,
    {
        let props = self.effective_properties();
        let retries = props.commit_num_retries.max(1);
        let min_wait_ms = props.commit_min_wait_ms;
        let max_wait_ms = props.commit_max_wait_ms;
        let timeout_ms = props.commit_total_timeout_ms;
        let started = std::time::Instant::now();

        for attempt in 0..retries {
            if attempt > 0 {
                if timeout_ms > 0 && started.elapsed().as_millis() as u64 >= timeout_ms {
                    return Err(Error::Cache(format!(
                        "Iceberg v3 OCC commit exceeded total timeout ({timeout_ms} ms) after {attempt} retries"
                    )));
                }
                let wait_ms = IcebergTableProperties::compute_retry_backoff_ms(
                    attempt - 1,
                    min_wait_ms,
                    max_wait_ms,
                );
                if wait_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
                }
            }

            self.reload_latest_metadata_if_newer().await;
            let mut candidate = self.metadata();
            let base_ver = candidate.version_number;
            let out = mutator(&mut candidate)?;

            if self.try_cas_metadata_version(base_ver, candidate).await? {
                return Ok(out);
            }
        }
        Err(Error::Cache(format!(
            "Iceberg v3 OCC commit exceeded {retries} retries under concurrent contention"
        )))
    }
}

/// Process-wide per-table-root CAS mutex ensuring linearizable `version-hint.text` swaps across
/// multiple `IcebergTable` handles addressing the same `mem://`, `file://`, or `s3://` root!
static GLOBAL_ICEBERG_CAS_LOCKS: std::sync::LazyLock<
    std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn global_iceberg_cas_lock(root_url: &URL) -> Arc<tokio::sync::Mutex<()>> {
    let key = root_url.canonical_string();
    let mut guard = GLOBAL_ICEBERG_CAS_LOCKS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        guard
            .entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

fn atomic_write_version_hint_local(meta_dir: &std::path::Path, next_ver: u64) -> Result<()> {
    let hint_path = meta_dir.join("version-hint.text");
    if let Ok(existing) = std::fs::read_to_string(&hint_path) {
        if let Ok(cur_v) = existing.trim().parse::<u64>() {
            if cur_v > next_ver {
                return Ok(());
            }
        }
    }
    let tmp_name = format!(
        ".version-hint.tmp.{}",
        &crate::uuid_ext::uuid_v7_now().simple().to_string()[..12]
    );
    let tmp_path = meta_dir.join(tmp_name);
    std::fs::write(&tmp_path, next_ver.to_string().as_bytes())?;
    if std::fs::rename(&tmp_path, &hint_path).is_err() {
        // Fallback on Windows if a reader briefly holds a handle on `version-hint.text`
        let _ = std::fs::write(&hint_path, next_ver.to_string().as_bytes());
        let _ = std::fs::remove_file(&tmp_path);
    }
    Ok(())
}

async fn read_url_bytes_with_retry(
    root_url: &URL,
    rel_path: &str,
    max_retries: usize,
    min_wait_ms: u64,
    max_wait_ms: u64,
    retry_not_found: bool,
) -> Result<Vec<u8>> {
    let target = root_url.join(rel_path)?;
    let attempts = max_retries.saturating_add(1).max(1);
    let mut last_err = None;
    for attempt in 0..attempts {
        match target.read_bytes().await {
            Ok(bytes) => return Ok(bytes),
            Err(e) => {
                let is_nf = crate::table::formats::is_not_found_error(&e);
                if is_nf && !retry_not_found {
                    return Err(e);
                }
                last_err = Some(e);
                if attempt + 1 < attempts {
                    let wait_ms = IcebergTableProperties::compute_retry_backoff_ms(
                        attempt,
                        min_wait_ms,
                        max_wait_ms,
                    );
                    if wait_ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
                    }
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Cache(format!("failed reading '{rel_path}'"))))
}

async fn read_url_mmap_with_retry(
    root_url: &URL,
    rel_path: &str,
    max_retries: usize,
    min_wait_ms: u64,
    max_wait_ms: u64,
) -> Result<MappedBytes> {
    let target = root_url.join(rel_path)?;
    let attempts = max_retries.saturating_add(1).max(1);
    let mut last_err = None;
    for attempt in 0..attempts {
        match target.read_mmap().await {
            Ok(mapped) => return Ok(mapped),
            Err(e) => {
                last_err = Some(e);
                if attempt + 1 < attempts {
                    let wait_ms = IcebergTableProperties::compute_retry_backoff_ms(
                        attempt,
                        min_wait_ms,
                        max_wait_ms,
                    );
                    if wait_ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
                    }
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Cache(format!("failed mmap-reading '{rel_path}'"))))
}

/// Splits `batch` into distinct partition sub-batches `(partition_map, hive_dir_segments, sub_batch)`
/// according to `spec` (supporting `Identity`, `Hour`, `Day`, `Month`, `Year`, `Bucket(N)`, `Truncate(W)`, and `Void`!).
#[allow(clippy::type_complexity)]
fn partition_batch_by_spec(
    batch: &RecordBatch,
    spec: &IcebergPartitionSpec,
    ice_schema: Option<&IcebergSchema>,
    ts_col_name: &str,
) -> Result<Vec<(BTreeMap<String, String>, Vec<(String, String)>, RecordBatch)>> {
    let n = batch.num_rows();
    if n == 0 {
        return Ok(Vec::new());
    }
    if !spec.is_partitioned() {
        return Ok(vec![(BTreeMap::new(), Vec::new(), batch.clone())]);
    }

    // Fast path for default single-field `created_at_hour` `Hour` transform (preserves `hour=YYYY-MM-DD-HH` layout!)
    if spec.fields.len() == 1
        && spec.fields[0].name == "created_at_hour"
        && spec.fields[0].transform == PartitionTransform::Hour
    {
        let hour_groups = partition_batch_by_hour(batch, ts_col_name)?;
        let mut out = Vec::with_capacity(hour_groups.len());
        for (ep_hour, sub) in hour_groups {
            let bucket = hour_bucket_from_epoch_hour(ep_hour);
            let mut pmap = BTreeMap::new();
            pmap.insert("created_at_hour".to_string(), bucket.clone());
            out.push((pmap, vec![("hour".to_string(), bucket)], sub));
        }
        return Ok(out);
    }

    // Resolve each partition field's source Arrow column index
    let batch_schema = batch.schema();
    let mut resolved_pfields = Vec::with_capacity(spec.fields.len());
    for pf in &spec.fields {
        if matches!(pf.transform, PartitionTransform::Void) {
            continue;
        }
        let col_idx_opt = ice_schema
            .and_then(|isch| isch.fields.iter().find(|f| f.id == pf.source_id))
            .and_then(|ifield| {
                crate::table::schema_ops::resolve_column_index(batch_schema.as_ref(), &ifield.name)
            })
            .or_else(|| {
                if pf.source_id >= 1 && (pf.source_id as usize) <= batch_schema.fields().len() {
                    Some((pf.source_id - 1) as usize)
                } else {
                    None
                }
            });
        resolved_pfields.push((pf, col_idx_opt));
    }

    if resolved_pfields.is_empty() {
        return Ok(vec![(BTreeMap::new(), Vec::new(), batch.clone())]);
    }

    // Group row indices by evaluated partition key tuple
    let mut groups: BTreeMap<Vec<String>, Vec<u32>> = BTreeMap::new();
    for row in 0..n {
        let mut tuple = Vec::with_capacity(resolved_pfields.len());
        for (pf, col_idx_opt) in &resolved_pfields {
            let val = match col_idx_opt {
                Some(cidx) => {
                    compute_partition_transform_value(pf.transform, batch.column(*cidx).as_ref(), row)
                }
                None => "__HIVE_DEFAULT_PARTITION__".to_string(),
            };
            tuple.push(val);
        }
        groups.entry(tuple).or_default().push(row as u32);
    }

    let mut out = Vec::with_capacity(groups.len());
    for (tuple, indices) in groups {
        let mut pmap = BTreeMap::new();
        let mut segments = Vec::with_capacity(resolved_pfields.len());
        for ((pf, _), val) in resolved_pfields.iter().zip(tuple) {
            pmap.insert(pf.name.clone(), val.clone());
            segments.push((pf.name.clone(), val));
        }
        let sub = take_batch_rows(batch, &indices)?;
        out.push((pmap, segments, sub));
    }
    Ok(out)
}

/// Evaluates whether a data file's `partition_map` can possibly satisfy `expr` (`false` = 100% safe
/// to prune in O(1) without opening the data file!).
fn partition_map_matches_expression(
    expr: &Expression,
    spec: &IcebergPartitionSpec,
    ice_schema: Option<&IcebergSchema>,
    arrow_schema: &Schema,
    partition_map: &BTreeMap<String, String>,
) -> bool {
    use crate::expr::{BinaryOp, LiteralValue};

    if partition_map.is_empty() || !spec.is_partitioned() {
        return true;
    }

    let find_pfields_for_col = |col_query: &str| -> Option<(DataType, Vec<&crate::iceberg::spec::IcebergPartitionField>)> {
        let col_idx = crate::table::schema_ops::resolve_column_index(arrow_schema, col_query)?;
        let arrow_field = arrow_schema.field(col_idx);
        let source_id = ice_schema
            .and_then(|isch| {
                isch.fields
                    .iter()
                    .find(|f| f.name == *arrow_field.name())
                    .map(|f| f.id)
            })
            .unwrap_or((col_idx + 1) as i32);
        let matching: Vec<_> = spec
            .fields
            .iter()
            .filter(|pf| {
                pf.source_id == source_id && !matches!(pf.transform, PartitionTransform::Void)
            })
            .collect();
        if matching.is_empty() {
            None
        } else {
            Some((arrow_field.data_type().clone(), matching))
        }
    };

    match expr {
        Expression::Filter(f) => partition_map_matches_expression(
            &f.predicate,
            spec,
            ice_schema,
            arrow_schema,
            partition_map,
        ),
        Expression::Binary { op, left, right } => match op {
            BinaryOp::And => {
                partition_map_matches_expression(left, spec, ice_schema, arrow_schema, partition_map)
                    && partition_map_matches_expression(
                        right,
                        spec,
                        ice_schema,
                        arrow_schema,
                        partition_map,
                    )
            }
            BinaryOp::Or => {
                partition_map_matches_expression(left, spec, ice_schema, arrow_schema, partition_map)
                    || partition_map_matches_expression(
                        right,
                        spec,
                        ice_schema,
                        arrow_schema,
                        partition_map,
                    )
            }
            BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq => {
                let (col_name, lit, eff_op) = match (left.as_ref(), right.as_ref()) {
                    (Expression::Column { name: c }, Expression::Literal { value: l }) => {
                        (c.as_str(), l, *op)
                    }
                    (Expression::Literal { value: l }, Expression::Column { name: c }) => {
                        let flipped = op.flip_comparison().unwrap_or(*op);
                        (c.as_str(), l, flipped)
                    }
                    _ => return true,
                };
                if matches!(lit, LiteralValue::Null) {
                    return true;
                }
                let Some((dtype, pfields)) = find_pfields_for_col(col_name) else {
                    return true;
                };
                for pf in pfields {
                    let Some(actual) = partition_map.get(&pf.name) else {
                        continue;
                    };
                    let Some(expected) = compute_literal_partition_value(pf.transform, lit, &dtype)
                    else {
                        continue;
                    };
                    match eff_op {
                        BinaryOp::Eq => {
                            if actual != &expected {
                                return false;
                            }
                        }
                        BinaryOp::NotEq => {
                            // Only `Identity` guarantees every row in the partition equals `expected`!
                            if matches!(pf.transform, PartitionTransform::Identity)
                                && actual == &expected
                            {
                                return false;
                            }
                        }
                        BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => {
                            // `Bucket` is hash-based (non-monotonic); all other transforms preserve order!
                            if matches!(pf.transform, PartitionTransform::Bucket(_)) {
                                continue;
                            }
                            let cmp_opt = match (&dtype, pf.transform) {
                                (
                                    DataType::Int8
                                    | DataType::Int16
                                    | DataType::Int32
                                    | DataType::Int64
                                    | DataType::UInt8
                                    | DataType::UInt16
                                    | DataType::UInt32
                                    | DataType::UInt64,
                                    PartitionTransform::Identity | PartitionTransform::Truncate(_),
                                ) => actual
                                    .parse::<i64>()
                                    .ok()
                                    .zip(expected.parse::<i64>().ok())
                                    .map(|(a, b)| a.cmp(&b)),
                                _ => Some(actual.cmp(&expected)),
                            };
                            if let Some(ord) = cmp_opt {
                                let is_identity =
                                    matches!(pf.transform, PartitionTransform::Identity);
                                match eff_op {
                                    BinaryOp::Lt if ord.is_gt() || (is_identity && ord.is_eq()) => {
                                        return false;
                                    }
                                    BinaryOp::LtEq if ord.is_gt() => {
                                        return false;
                                    }
                                    BinaryOp::Gt if ord.is_lt() || (is_identity && ord.is_eq()) => {
                                        return false;
                                    }
                                    BinaryOp::GtEq if ord.is_lt() => {
                                        return false;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
                true
            }
            _ => true,
        },
        Expression::InList {
            expr: inner,
            list,
            negated,
        } => {
            if *negated {
                return true;
            }
            let Expression::Column { name: col_name } = inner.as_ref() else {
                return true;
            };
            let Some((dtype, pfields)) = find_pfields_for_col(col_name) else {
                return true;
            };
            for pf in pfields {
                let Some(actual) = partition_map.get(&pf.name) else {
                    continue;
                };
                let mut expected_set = Vec::with_capacity(list.len());
                let mut all_evaluated = true;
                for item in list {
                    if let Expression::Literal { value: lit } = item {
                        if let Some(ev) = compute_literal_partition_value(pf.transform, lit, &dtype)
                        {
                            expected_set.push(ev);
                            continue;
                        }
                    }
                    all_evaluated = false;
                    break;
                }
                if all_evaluated && !expected_set.is_empty() && !expected_set.contains(actual) {
                    return false;
                }
            }
            true
        }
        _ => true,
    }
}

/// Normalizes a branch or tag identifier safely for paths & Iceberg `refs`.
pub fn normalize_branch_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return MAIN_BRANCH.to_string();
    }
    let clean: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() {
        MAIN_BRANCH.to_string()
    } else {
        clean
    }
}

fn find_timestamp_field_id(schema: &Arc<Schema>, ts_col: &str) -> i32 {
    for (idx, f) in schema.fields().iter().enumerate() {
        if f.name() == ts_col
            || f.name() == "created_at_ns"
            || f.name() == "created_at_us"
            || f.name() == "timestamp_ms"
        {
            return (idx + 1) as i32;
        }
    }
    1
}

/// Extracts 64-bit UTC nanosecond timestamps per row from `batch` (supporting
/// `Timestamp(Nanosecond | Microsecond | Millisecond | Second, _)`, `Int64`, or
/// falling back to `monotonic_now_ns()`).
pub fn extract_row_timestamps_ns(batch: &RecordBatch, ts_col_name: &str) -> Vec<i64> {
    let n = batch.num_rows();
    for candidate in [ts_col_name, "created_at_ns", "created_at_us", "timestamp_ms"] {
        if let Ok(idx) = batch.schema().index_of(candidate) {
            let col = batch.column(idx);
            if let Some(ts_arr) = col.as_any().downcast_ref::<TimestampNanosecondArray>() {
                return (0..n).map(|i| ts_arr.value(i)).collect();
            }
            if let Some(ts_arr) = col.as_any().downcast_ref::<TimestampMicrosecondArray>() {
                return (0..n)
                    .map(|i| ts_arr.value(i).saturating_mul(1_000))
                    .collect();
            }
            if let Some(ts_arr) = col.as_any().downcast_ref::<TimestampMillisecondArray>() {
                return (0..n)
                    .map(|i| ts_arr.value(i).saturating_mul(NANOS_PER_MILLI))
                    .collect();
            }
            if let Some(ts_arr) = col.as_any().downcast_ref::<TimestampSecondArray>() {
                return (0..n)
                    .map(|i| ts_arr.value(i).saturating_mul(NANOS_PER_SEC))
                    .collect();
            }
            if let Some(i64_arr) = col.as_any().downcast_ref::<Int64Array>() {
                if candidate == "timestamp_ms" {
                    return (0..n)
                        .map(|i| i64_arr.value(i).saturating_mul(NANOS_PER_MILLI))
                        .collect();
                }
                return (0..n).map(|i| normalize_to_nanos(i64_arr.value(i))).collect();
            }
        }
    }
    let fallback = monotonic_now_ns();
    vec![fallback; n]
}

fn compute_column_min_max_json(
    col: &ArrayRef,
) -> Option<(serde_json::Value, serde_json::Value)> {
    let n = col.len();
    if n == 0 || col.null_count() == n {
        return None;
    }
    match col.data_type() {
        DataType::Boolean => {
            let arr = col.as_any().downcast_ref::<BooleanArray>()?;
            let mut min_v = true;
            let mut max_v = false;
            for i in 0..n {
                if !arr.is_null(i) {
                    let v = arr.value(i);
                    min_v &= v;
                    max_v |= v;
                }
            }
            Some((json!(min_v), json!(max_v)))
        }
        DataType::Int8 => {
            let arr = col.as_any().downcast_ref::<Int8Array>()?;
            let (mut lo, mut hi) = (i8::MAX, i8::MIN);
            for i in 0..n {
                if !arr.is_null(i) {
                    let v = arr.value(i);
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
            Some((json!(lo), json!(hi)))
        }
        DataType::Int16 => {
            let arr = col.as_any().downcast_ref::<Int16Array>()?;
            let (mut lo, mut hi) = (i16::MAX, i16::MIN);
            for i in 0..n {
                if !arr.is_null(i) {
                    let v = arr.value(i);
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
            Some((json!(lo), json!(hi)))
        }
        DataType::Int32 => {
            let arr = col.as_any().downcast_ref::<Int32Array>()?;
            let (mut lo, mut hi) = (i32::MAX, i32::MIN);
            for i in 0..n {
                if !arr.is_null(i) {
                    let v = arr.value(i);
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
            Some((json!(lo), json!(hi)))
        }
        DataType::Int64 => {
            let arr = col.as_any().downcast_ref::<Int64Array>()?;
            let (mut lo, mut hi) = (i64::MAX, i64::MIN);
            for i in 0..n {
                if !arr.is_null(i) {
                    let v = arr.value(i);
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
            Some((json!(lo), json!(hi)))
        }
        DataType::UInt8 => {
            let arr = col.as_any().downcast_ref::<UInt8Array>()?;
            let (mut lo, mut hi) = (u8::MAX, u8::MIN);
            for i in 0..n {
                if !arr.is_null(i) {
                    let v = arr.value(i);
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
            Some((json!(lo), json!(hi)))
        }
        DataType::UInt16 => {
            let arr = col.as_any().downcast_ref::<UInt16Array>()?;
            let (mut lo, mut hi) = (u16::MAX, u16::MIN);
            for i in 0..n {
                if !arr.is_null(i) {
                    let v = arr.value(i);
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
            Some((json!(lo), json!(hi)))
        }
        DataType::UInt32 => {
            let arr = col.as_any().downcast_ref::<UInt32Array>()?;
            let (mut lo, mut hi) = (u32::MAX, u32::MIN);
            for i in 0..n {
                if !arr.is_null(i) {
                    let v = arr.value(i);
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
            Some((json!(lo), json!(hi)))
        }
        DataType::UInt64 => {
            let arr = col.as_any().downcast_ref::<UInt64Array>()?;
            let (mut lo, mut hi) = (u64::MAX, u64::MIN);
            for i in 0..n {
                if !arr.is_null(i) {
                    let v = arr.value(i);
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
            Some((json!(lo), json!(hi)))
        }
        DataType::Float32 => {
            let arr = col.as_any().downcast_ref::<Float32Array>()?;
            let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
            let mut found = false;
            for i in 0..n {
                if !arr.is_null(i) {
                    let v = arr.value(i);
                    if !v.is_nan() {
                        lo = lo.min(v);
                        hi = hi.max(v);
                        found = true;
                    }
                }
            }
            found.then(|| (json!(lo), json!(hi)))
        }
        DataType::Float64 => {
            let arr = col.as_any().downcast_ref::<Float64Array>()?;
            let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
            let mut found = false;
            for i in 0..n {
                if !arr.is_null(i) {
                    let v = arr.value(i);
                    if !v.is_nan() {
                        lo = lo.min(v);
                        hi = hi.max(v);
                        found = true;
                    }
                }
            }
            found.then(|| (json!(lo), json!(hi)))
        }
        DataType::Timestamp(arrow_schema::TimeUnit::Nanosecond, _) => {
            let arr = col.as_any().downcast_ref::<TimestampNanosecondArray>()?;
            let (mut lo, mut hi) = (i64::MAX, i64::MIN);
            for i in 0..n {
                if !arr.is_null(i) {
                    let v = arr.value(i);
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
            Some((json!(lo), json!(hi)))
        }
        DataType::Timestamp(arrow_schema::TimeUnit::Microsecond, _) => {
            let arr = col.as_any().downcast_ref::<TimestampMicrosecondArray>()?;
            let (mut lo, mut hi) = (i64::MAX, i64::MIN);
            for i in 0..n {
                if !arr.is_null(i) {
                    let v = arr.value(i).saturating_mul(1_000);
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
            Some((json!(lo), json!(hi)))
        }
        DataType::Timestamp(arrow_schema::TimeUnit::Millisecond, _) => {
            let arr = col.as_any().downcast_ref::<TimestampMillisecondArray>()?;
            let (mut lo, mut hi) = (i64::MAX, i64::MIN);
            for i in 0..n {
                if !arr.is_null(i) {
                    let v = arr.value(i).saturating_mul(NANOS_PER_MILLI);
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
            Some((json!(lo), json!(hi)))
        }
        DataType::Timestamp(arrow_schema::TimeUnit::Second, _) => {
            let arr = col.as_any().downcast_ref::<TimestampSecondArray>()?;
            let (mut lo, mut hi) = (i64::MAX, i64::MIN);
            for i in 0..n {
                if !arr.is_null(i) {
                    let v = arr.value(i).saturating_mul(NANOS_PER_SEC);
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
            Some((json!(lo), json!(hi)))
        }
        DataType::Utf8 => {
            let arr = col.as_any().downcast_ref::<StringArray>()?;
            let mut lo: Option<&str> = None;
            let mut hi: Option<&str> = None;
            for i in 0..n {
                if !arr.is_null(i) {
                    let s = arr.value(i);
                    lo = Some(match lo {
                        Some(cur) if cur <= s => cur,
                        _ => s,
                    });
                    hi = Some(match hi {
                        Some(cur) if cur >= s => cur,
                        _ => s,
                    });
                }
            }
            let (lo_s, hi_s) = (lo?, hi?);
            let min_bound: String = lo_s.chars().take(64).collect();
            let max_bound: String = if hi_s.chars().count() <= 64 {
                hi_s.to_string()
            } else {
                let mut p: String = hi_s.chars().take(64).collect();
                p.push('\u{10FFFF}');
                p
            };
            Some((json!(min_bound), json!(max_bound)))
        }
        _ => None,
    }
}

/// Vectorized pass computing `ChunkZoneStats` (including 64-bit nanosecond bounds and
/// generic per-column min/max/null zone maps) across a chunked `RecordBatch`.
pub fn compute_chunk_zone_stats(batch: &RecordBatch, ts_col_name: &str) -> ChunkZoneStats {
    let n = batch.num_rows();
    if n == 0 {
        return ChunkZoneStats::default();
    }
    let timestamps = extract_row_timestamps_ns(batch, ts_col_name);
    let mut min_ts = i64::MAX;
    let mut max_ts = i64::MIN;
    for &t in &timestamps {
        min_ts = min_ts.min(t);
        max_ts = max_ts.max(t);
    }
    let part_hour = if let Ok(idx) = batch.schema().index_of("partition_hour") {
        batch
            .column(idx)
            .as_any()
            .downcast_ref::<Int32Array>()
            .map(|a| a.value(0))
            .unwrap_or_else(|| epoch_hour_from_nanos(min_ts))
    } else {
        epoch_hour_from_nanos(min_ts)
    };
    let hour_bucket = hour_bucket_from_epoch_hour(part_hour);

    let mut categories_mask = 0u32;
    if let Ok(idx) = batch.schema().index_of("category") {
        if let Some(u8_arr) = batch.column(idx).as_any().downcast_ref::<UInt8Array>() {
            for i in 0..n {
                if !u8_arr.is_null(i) {
                    categories_mask |= 1u32 << (u8_arr.value(i).min(30));
                }
            }
        }
    }

    let mut kinds_mask = 0u32;
    if let Ok(idx) = batch.schema().index_of("record_kind") {
        if let Some(u8_arr) = batch.column(idx).as_any().downcast_ref::<UInt8Array>() {
            for i in 0..n {
                if !u8_arr.is_null(i) {
                    kinds_mask |= 1u32 << (u8_arr.value(i).min(30));
                }
            }
        }
    }

    let mut training_ready_count = 0u64;
    if let Ok(idx) = batch.schema().index_of("is_training_ready") {
        if let Some(b_arr) = batch.column(idx).as_any().downcast_ref::<BooleanArray>() {
            for i in 0..n {
                if !b_arr.is_null(i) && b_arr.value(i) {
                    training_ready_count += 1;
                }
            }
        }
    }

    let mut min_imp = f32::MAX;
    let mut max_imp = f32::MIN;
    if let Ok(idx) = batch.schema().index_of("importance") {
        if let Some(f_arr) = batch.column(idx).as_any().downcast_ref::<Float32Array>() {
            for i in 0..n {
                if !f_arr.is_null(i) {
                    let v = f_arr.value(i);
                    min_imp = min_imp.min(v);
                    max_imp = max_imp.max(v);
                }
            }
        }
    } else {
        min_imp = 0.0;
        max_imp = 1.0;
    }

    let mut max_qual = 0.0f32;
    if let Ok(idx) = batch.schema().index_of("quality_score") {
        if let Some(f_arr) = batch.column(idx).as_any().downcast_ref::<Float32Array>() {
            for i in 0..n {
                if !f_arr.is_null(i) {
                    max_qual = max_qual.max(f_arr.value(i));
                }
            }
        }
    } else {
        max_qual = 1.0;
    }

    let mut column_mins = BTreeMap::new();
    let mut column_maxs = BTreeMap::new();
    let mut column_nulls = BTreeMap::new();
    let mut column_blooms = BTreeMap::new();
    for (col_idx, field) in batch.schema().fields().iter().enumerate() {
        let col = batch.column(col_idx);
        let nulls = col.null_count() as u64;
        if nulls > 0 {
            column_nulls.insert(field.name().clone(), nulls);
        }
        if let Some((lo, hi)) = compute_column_min_max_json(col) {
            column_mins.insert(field.name().clone(), lo);
            column_maxs.insert(field.name().clone(), hi);
        }
        // Populate 256-bit Bloom filter for fast equality (`=`, `IN`) pruning on IDs, strings & integers
        // (skipping bulky prose columns > 256B so metadata stays ultra-compact).
        let fname = field.name().as_str();
        if !matches!(fname, "content" | "instruction_text" | "response_text") {
            if let Some(bloom) = compute_column_bloom256(col) {
                column_blooms.insert(field.name().clone(), bloom);
            }
        }
    }

    ChunkZoneStats {
        record_count: n as u64,
        min_timestamp_ns: min_ts,
        max_timestamp_ns: max_ts,
        partition_hour: part_hour,
        hour_bucket,
        categories_mask,
        kinds_mask,
        training_ready_count,
        min_importance: if min_imp.is_finite() { min_imp } else { 0.0 },
        max_importance: if max_imp.is_finite() { max_imp } else { 1.0 },
        max_quality_score: max_qual,
        column_mins,
        column_maxs,
        column_nulls,
        column_blooms,
    }
}

fn compute_column_bloom256(col: &ArrayRef) -> Option<[u64; 4]> {
    use crate::iceberg::spec::bloom256_insert;

    let n = col.len();
    if n == 0 || col.null_count() == n {
        return None;
    }
    let mut bloom = [0u64; 4];
    match col.data_type() {
        DataType::Utf8 => {
            let a = col.as_any().downcast_ref::<StringArray>()?;
            for i in 0..n {
                if !a.is_null(i) {
                    bloom256_insert(&mut bloom, a.value(i).as_bytes());
                }
            }
            Some(bloom)
        }
        DataType::Int32 => {
            let a = col.as_any().downcast_ref::<Int32Array>()?;
            for i in 0..n {
                if !a.is_null(i) {
                    bloom256_insert(&mut bloom, &(a.value(i) as i64).to_le_bytes());
                }
            }
            Some(bloom)
        }
        DataType::Int64 => {
            let a = col.as_any().downcast_ref::<Int64Array>()?;
            for i in 0..n {
                if !a.is_null(i) {
                    bloom256_insert(&mut bloom, &a.value(i).to_le_bytes());
                }
            }
            Some(bloom)
        }
        DataType::UInt32 => {
            let a = col.as_any().downcast_ref::<UInt32Array>()?;
            for i in 0..n {
                if !a.is_null(i) {
                    bloom256_insert(&mut bloom, &(a.value(i) as i64).to_le_bytes());
                }
            }
            Some(bloom)
        }
        DataType::UInt64 => {
            let a = col.as_any().downcast_ref::<UInt64Array>()?;
            for i in 0..n {
                if !a.is_null(i) {
                    if let Ok(iv) = i64::try_from(a.value(i)) {
                        bloom256_insert(&mut bloom, &iv.to_le_bytes());
                    }
                }
            }
            Some(bloom)
        }
        DataType::FixedSizeBinary(16) => {
            let a = col
                .as_any()
                .downcast_ref::<arrow_array::FixedSizeBinaryArray>()?;
            for i in 0..n {
                if !a.is_null(i) {
                    let raw = a.value(i);
                    bloom256_insert(&mut bloom, raw);
                    if let Ok(u) = Uuid::from_slice(raw) {
                        bloom256_insert(&mut bloom, u.to_string().as_bytes());
                    }
                }
            }
            Some(bloom)
        }
        _ => None,
    }
}

/// Splits `batch` into per-hour sub-batches `(epoch_hour, RecordBatch)` for default hourly partitioning!
fn partition_batch_by_hour(
    batch: &RecordBatch,
    ts_col_name: &str,
) -> Result<Vec<(i32, RecordBatch)>> {
    let n = batch.num_rows();
    if n == 0 {
        return Ok(Vec::new());
    }
    let timestamps = extract_row_timestamps_ns(batch, ts_col_name);
    let first_hour = epoch_hour_from_nanos(timestamps[0]);
    if timestamps
        .iter()
        .all(|&ts| epoch_hour_from_nanos(ts) == first_hour)
    {
        return Ok(vec![(first_hour, batch.clone())]);
    }

    let mut groups: BTreeMap<i32, Vec<u32>> = BTreeMap::new();
    for (idx, &ts) in timestamps.iter().enumerate() {
        groups
            .entry(epoch_hour_from_nanos(ts))
            .or_default()
            .push(idx as u32);
    }

    let mut out = Vec::with_capacity(groups.len());
    for (hour, indices) in groups {
        out.push((hour, take_batch_rows(batch, &indices)?));
    }
    Ok(out)
}

/// Stamps Iceberg v3 `_row_id` (`row_id`) and `_last_updated_sequence_number` (`sequence_number`)
/// columns if those columns exist in `batch`'s schema.
fn stamp_iceberg_v3_lineage(
    batch: &RecordBatch,
    first_row_id: u64,
    sequence_number: u64,
) -> Result<RecordBatch> {
    let schema = batch.schema();
    let row_id_idx = schema.index_of("row_id").ok();
    let seq_idx = schema.index_of("sequence_number").ok();
    if row_id_idx.is_none() && seq_idx.is_none() {
        return Ok(batch.clone());
    }

    let n = batch.num_rows();
    let mut cols: Vec<ArrayRef> = batch.columns().to_vec();
    if let Some(ridx) = row_id_idx {
        if matches!(schema.field(ridx).data_type(), DataType::UInt64) {
            // Preserve existing non-zero row_ids during compaction; assign fresh IDs for 0s
            let existing = cols[ridx].as_any().downcast_ref::<UInt64Array>();
            let vals: Vec<u64> = (0..n)
                .map(|i| {
                    let cur = existing.map(|a| a.value(i)).unwrap_or(0);
                    if cur > 0 {
                        cur
                    } else {
                        first_row_id + (i as u64)
                    }
                })
                .collect();
            cols[ridx] = Arc::new(UInt64Array::from(vals));
        }
    }
    if let Some(sidx) = seq_idx {
        if matches!(schema.field(sidx).data_type(), DataType::UInt64) {
            let existing = cols[sidx].as_any().downcast_ref::<UInt64Array>();
            let vals: Vec<u64> = (0..n)
                .map(|i| {
                    let cur = existing.map(|a| a.value(i)).unwrap_or(0);
                    if cur > 0 { cur } else { sequence_number }
                })
                .collect();
            cols[sidx] = Arc::new(UInt64Array::from(vals));
        }
    }
    RecordBatch::try_new(schema, cols)
        .map_err(|e| Error::Cache(format!("Iceberg v3 lineage stamp error: {e}")))
}

/// Vectorized Arrow row selection helper (`take` by `u32` indices) supporting every Arrow `DataType`.
pub fn take_batch_rows(batch: &RecordBatch, indices: &[u32]) -> Result<RecordBatch> {
    if indices.is_empty() {
        return Ok(RecordBatch::new_empty(batch.schema()));
    }
    if indices.len() == batch.num_rows()
        && indices.iter().enumerate().all(|(i, &v)| v as usize == i)
    {
        return Ok(batch.clone());
    }
    let idx_arr = UInt32Array::from(indices.to_vec());
    arrow_select::take::take_record_batch(batch, &idx_arr)
        .map_err(|e| Error::Cache(format!("Arrow take_record_batch error: {e}")))
}

/// Concatenates homogeneous `RecordBatch`es sharing `schema` across arbitrary Arrow `DataType`s.
pub fn concat_record_batches(
    schema: &Arc<Schema>,
    batches: &[RecordBatch],
) -> Result<RecordBatch> {
    let non_empty: Vec<&RecordBatch> = batches.iter().filter(|b| b.num_rows() > 0).collect();
    if non_empty.is_empty() {
        return Ok(RecordBatch::new_empty(Arc::clone(schema)));
    }
    if non_empty.len() == 1 {
        return Ok(non_empty[0].clone());
    }
    arrow_select::concat::concat_batches(schema, non_empty)
        .map_err(|e| Error::Cache(format!("concat_record_batches error: {e}")))
}

/// Filters an uncommitted `BranchMemTable` batch against `IcebergScanRequest` predicates
/// (`min_timestamp_ns`, `max_timestamp_ns`, `category_code`, `kinds_mask`, `training_only`)
/// so live realtime rows match the exact same predicate semantics as committed hourly files.
fn filter_memtable_batch(
    batch: &RecordBatch,
    req: &IcebergScanRequest,
    ts_col_name: &str,
) -> Result<Option<RecordBatch>> {
    let has_predicates = req.min_timestamp_ns.is_some()
        || req.max_timestamp_ns.is_some()
        || req.category_code.is_some()
        || req.kinds_mask.is_some()
        || req.training_only;
    if !has_predicates {
        return Ok(Some(batch.clone()));
    }

    let ts_values = if req.min_timestamp_ns.is_some() || req.max_timestamp_ns.is_some() {
        Some(extract_row_timestamps_ns(batch, ts_col_name))
    } else {
        None
    };
    let min_ns = req.min_timestamp_ns.map(normalize_to_nanos);
    let max_ns = req.max_timestamp_ns.map(normalize_to_nanos);

    let cat_col = batch
        .column_by_name("category")
        .and_then(|c| c.as_any().downcast_ref::<UInt8Array>());
    let kind_col = batch
        .column_by_name("record_kind")
        .and_then(|c| c.as_any().downcast_ref::<UInt8Array>());
    let train_col = batch
        .column_by_name("is_training_ready")
        .and_then(|c| c.as_any().downcast_ref::<BooleanArray>());

    let mut keep = Vec::with_capacity(batch.num_rows());
    for r in 0..batch.num_rows() {
        if let Some(ref ts_vec) = ts_values {
            let ts = ts_vec[r];
            if min_ns.map(|lo| ts < lo).unwrap_or(false)
                || max_ns.map(|hi| ts > hi).unwrap_or(false)
            {
                continue;
            }
        }
        if let (Some(want_cat), Some(cc)) = (req.category_code, cat_col) {
            if cc.is_null(r) || cc.value(r) != want_cat {
                continue;
            }
        }
        if let (Some(kmask), Some(kc)) = (req.kinds_mask, kind_col) {
            if kc.is_null(r) {
                continue;
            }
            let code = kc.value(r);
            if code >= 32 || (kmask & (1u32 << code)) == 0 {
                continue;
            }
        }
        if req.training_only {
            if let Some(trc) = train_col {
                if trc.is_null(r) || !trc.value(r) {
                    continue;
                }
            }
        }
        keep.push(r as u32);
    }

    if keep.is_empty() {
        Ok(None)
    } else if keep.len() == batch.num_rows() {
        Ok(Some(batch.clone()))
    } else {
        Ok(Some(take_batch_rows(batch, &keep)?))
    }
}

impl From<IcebergTable> for URI {
    fn from(t: IcebergTable) -> Self {
        URI::Url(t.root_url)
    }
}

struct PreparedExpressionScan {
    target_snap: Option<i64>,
    files_total: usize,
    files_pruned: usize,
    pruned_rows: u64,
    files_always_true: usize,
    realtime_memtable_rows: usize,
    mem_batches: Vec<RecordBatch>,
    planned_files: Vec<(IcebergDataFile, Option<DeletionVector>, bool)>,
}

/// Monotonic Top-K timestamp watermark enabling exact zero-I/O early termination on
/// `ORDER BY created_at_ns DESC|ASC LIMIT K` once `K` matching rows beat remaining chunk bounds!
struct TopKTimestampWatermark {
    mode: Option<(bool, usize)>,
    /// Min-heap of the top `k` largest timestamps (`desc == true`).
    desc_min_heap: std::collections::BinaryHeap<std::cmp::Reverse<i64>>,
    /// Max-heap of the top `k` smallest timestamps (`desc == false`).
    asc_max_heap: std::collections::BinaryHeap<i64>,
}

impl TopKTimestampWatermark {
    fn new(mode: Option<(bool, usize)>) -> Self {
        let cap = mode.map(|(_, k)| k).unwrap_or(0);
        Self {
            mode: mode.filter(|(_, k)| *k > 0),
            desc_min_heap: std::collections::BinaryHeap::with_capacity(cap),
            asc_max_heap: std::collections::BinaryHeap::with_capacity(cap),
        }
    }

    fn observe_batch_timestamps(&mut self, col: &dyn Array) {
        let Some((desc, k)) = self.mode else {
            return;
        };
        for idx in 0..col.len() {
            if col.is_null(idx) {
                continue;
            }
            let ts_opt = if let Some(a) = col.as_any().downcast_ref::<TimestampNanosecondArray>() {
                Some(a.value(idx))
            } else if let Some(a) = col.as_any().downcast_ref::<TimestampMicrosecondArray>() {
                Some(a.value(idx).saturating_mul(1_000))
            } else if let Some(a) = col.as_any().downcast_ref::<TimestampMillisecondArray>() {
                Some(a.value(idx).saturating_mul(NANOS_PER_MILLI))
            } else if let Some(a) = col.as_any().downcast_ref::<TimestampSecondArray>() {
                Some(a.value(idx).saturating_mul(NANOS_PER_SEC))
            } else {
                col.as_any()
                    .downcast_ref::<Int64Array>()
                    .map(|a| normalize_to_nanos(a.value(idx)))
            };
            let Some(ts) = ts_opt else {
                continue;
            };
            if desc {
                if self.desc_min_heap.len() < k {
                    self.desc_min_heap.push(std::cmp::Reverse(ts));
                } else if let Some(&std::cmp::Reverse(kth_largest)) = self.desc_min_heap.peek() {
                    if ts > kth_largest {
                        self.desc_min_heap.pop();
                        self.desc_min_heap.push(std::cmp::Reverse(ts));
                    }
                }
            } else if self.asc_max_heap.len() < k {
                self.asc_max_heap.push(ts);
            } else if let Some(&kth_smallest) = self.asc_max_heap.peek() {
                if ts < kth_smallest {
                    self.asc_max_heap.pop();
                    self.asc_max_heap.push(ts);
                }
            }
        }
    }

    fn can_skip_remaining_monotonic(&self, stats: &ChunkZoneStats) -> bool {
        let Some((desc, k)) = self.mode else {
            return false;
        };
        if desc {
            if self.desc_min_heap.len() < k {
                return false;
            }
            if let Some(&std::cmp::Reverse(kth_largest)) = self.desc_min_heap.peek() {
                return stats.effective_max_ns() < kth_largest;
            }
        } else {
            if self.asc_max_heap.len() < k {
                return false;
            }
            if let Some(&kth_smallest) = self.asc_max_heap.peek() {
                return stats.effective_min_ns() > kth_smallest;
            }
        }
        false
    }
}

fn strip_pushed_top_filter(expr: &Expression) -> Expression {
    match expr {
        Expression::Select(s) => {
            let mut stripped = (**s).clone();
            stripped.filter = None;
            Expression::Select(Box::new(stripped))
        }
        Expression::View(v) => {
            let mut stripped = (**v).clone();
            stripped.query = Box::new(strip_pushed_top_filter(&v.query));
            Expression::View(Box::new(stripped))
        }
        Expression::Filter(f) => match &f.input {
            Some(inp) if !matches!(inp.as_ref(), Expression::TableRef { .. }) => (**inp).clone(),
            _ => Expression::Wildcard,
        },
        Expression::Group(g) => {
            let mut stripped = (**g).clone();
            if let Some(inp) = &stripped.input {
                if matches!(inp.as_ref(), Expression::Filter(_)) {
                    stripped.input = Some(Box::new(strip_pushed_top_filter(inp)));
                }
            }
            Expression::Group(Box::new(stripped))
        }
        Expression::Project(_) | Expression::Sort(_) | Expression::Limit(_) => expr.clone(),
        // Standalone predicate was already evaluated inside the chunk reader!
        _ => Expression::Wildcard,
    }
}

fn align_config_timestamp_column(schema: &Schema, config: &mut IcebergConfig) {
    if schema.index_of(&config.timestamp_column).is_ok() {
        return;
    }
    if let Some(found) = schema
        .fields()
        .iter()
        .find(|f| crate::expr::column_names_match_or_ts_alias(&config.timestamp_column, f.name()))
    {
        config.timestamp_column = found.name().clone();
    }
}


