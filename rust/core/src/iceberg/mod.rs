//! Dedicated Apache Iceberg Format Version 3 (`format-version: 3`) realtime storage module:
//! - `IcebergUri` (`iceberg://...`) implementing `BaseURI` and `BaseURL` across Local, RAM, S3 & REST
//! - Full Iceberg v3 specification (`spec.rs`): v3 `Variant`, `TimestamptzNs` (64-bit nanosecond UTC),
//!   row lineage (`next-row-id`, `first-row-id`, `_row_id`), unified binary `DeletionVector`s,
//!   hourly partitioning, branches & tags
//! - `IcebergTable` (`table.rs`): realtime `BranchMemTable` + WAL, chunked Apache Arrow IPC files,
//!   zero-IO partition & zone-map pruning, SQL/`Expression` pushdown, projection pushdown, OCC commits,
//!   merge/time-travel, compaction, and multi-branch snapshot expiration
//! - `BaseIcebergCatalog` (`catalog.rs`): `StorageIcebergCatalog` and remote `RestIcebergCatalog`.

pub mod catalog;
pub mod spec;
pub mod table;
pub mod uri;

#[cfg(not(target_arch = "wasm32"))]
pub use catalog::RestIcebergCatalog;
pub use catalog::{BaseIcebergCatalog, RestCatalogConfig, StorageIcebergCatalog};
pub use spec::{
    ChunkZoneStats, DataFileContent, DeletionVector, ICEBERG_FORMAT_VERSION_V3, IcebergDataFile,
    IcebergField, IcebergManifest, IcebergManifestList, IcebergPartitionField,
    IcebergPartitionSpec, IcebergSchema, IcebergSnapshot, IcebergSnapshotRef, IcebergSortOrder,
    IcebergTableMetadata, IcebergTableProperties, IcebergType, IsolationLevel, MAIN_BRANCH,
    ManifestEntry, ManifestEntryStatus, ManifestListEntry, MetadataLogEntry, NANOS_PER_DAY,
    NANOS_PER_HOUR, NANOS_PER_MICRO, NANOS_PER_MILLI, NANOS_PER_SEC,
    PROP_COMMIT_RETRY_MAX_WAIT_MS, PROP_COMMIT_RETRY_MIN_WAIT_MS, PROP_COMMIT_RETRY_NUM_RETRIES,
    PROP_COMMIT_RETRY_TOTAL_TIMEOUT_MS, PROP_FORMAT_VERSION,
    PROP_HISTORY_EXPIRE_MAX_REF_AGE_MS, PROP_HISTORY_EXPIRE_MAX_SNAPSHOT_AGE_MS,
    PROP_HISTORY_EXPIRE_MIN_SNAPSHOTS_TO_KEEP, PROP_ISOLATION_LEVEL,
    PROP_METADATA_DELETE_AFTER_COMMIT, PROP_METADATA_PREVIOUS_VERSIONS_MAX,
    PROP_READ_RETRY_MAX_WAIT_MS, PROP_READ_RETRY_MIN_WAIT_MS, PROP_READ_RETRY_NUM_RETRIES,
    PROP_READ_SPLIT_TARGET_SIZE, PROP_TIMESTAMP_UNIT, PROP_WRITE_DELETE_ISOLATION_LEVEL,
    PROP_WRITE_DELETE_MODE, PROP_WRITE_FORMAT_DEFAULT, PROP_WRITE_MERGE_ISOLATION_LEVEL,
    PROP_WRITE_MERGE_MODE, PROP_WRITE_PARQUET_COMPRESSION_CODEC,
    PROP_WRITE_TARGET_FILE_SIZE_BYTES, PROP_WRITE_UPDATE_ISOLATION_LEVEL, PROP_WRITE_UPDATE_MODE,
    PartitionTransform, SnapshotLogEntry, SnapshotRefType, bloom256_insert, bloom256_may_contain,
    compute_literal_partition_value, compute_partition_transform_value, day_bucket_from_nanos,
    epoch_hour_from_nanos, hive_escape_partition_value, hour_bucket_from_epoch_hour,
    hour_bucket_from_nanos, iceberg_bucket_index, iceberg_murmur3_32_hash, month_bucket_from_nanos,
    monotonic_now_ns, normalize_to_nanos, year_bucket_from_nanos,
};
pub use table::{
    IcebergCompactionReport, IcebergConfig, IcebergQueryPlanStats, IcebergScanRequest,
    IcebergTable, IcebergTableStats, SnapshotCleanupReport, compute_chunk_zone_stats,
    concat_record_batches, normalize_branch_name, take_batch_rows,
};
pub use uri::{IcebergUri, yggdryl_iceberg_dir};
