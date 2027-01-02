//! Apache Iceberg Table Format Version 3 (`format-version: 3`) specification models:
//! - Schemas with v3 `variant`, `timestamptz_ns`, `initial-default` & `write-default`
//! - Partition specs defaulting to `hour` transform (`created_at_us -> hour=YYYY-MM-DD-HH`)
//! - Row-level lineage (`next-row-id`, `first-row-id`, `_row_id`, `_last_updated_sequence_number`)
//! - Iceberg v3 binary Deletion Vectors (`content = 3`, at most one active DV per data file)
//! - Named Branches & Tags (`refs`) with per-ref snapshot retention policies
//! - Standardized Apache Arrow IPC data files & Deletion Vector serialization.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use arrow_array::{Array, RecordBatch, StringArray, UInt32Array};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::memory::variant::{
    ARROW_VARIANT_EXT_NAME, ICEBERG_FIELD_ID_META_KEY, ICEBERG_TYPE_META_KEY,
    decode_mapped_arrow_batches, encode_batches_arrow_file, field_with_iceberg_id,
    variant_arrow_field,
};
use crate::uri::MappedBytes;

/// Apache Iceberg Table Format Version 3 constant.
pub const ICEBERG_FORMAT_VERSION_V3: i32 = 3;

/// Default primary branch name in Iceberg `refs`.
pub const MAIN_BRANCH: &str = "main";

/// Nanoseconds per microsecond (`1_000`).
pub const NANOS_PER_MICRO: i64 = 1_000;

/// Nanoseconds per millisecond (`1_000_000`).
pub const NANOS_PER_MILLI: i64 = 1_000_000;

/// Nanoseconds per second (`1_000_000_000`).
pub const NANOS_PER_SEC: i64 = 1_000_000_000;

/// Nanoseconds per hour (`3_600_000_000_000`).
pub const NANOS_PER_HOUR: i64 = 3_600_000_000_000;

/// Nanoseconds per day (`86_400_000_000_000`).
pub const NANOS_PER_DAY: i64 = 86_400_000_000_000;

static LAST_EMITTED_NANOS: AtomicI64 = AtomicI64::new(0);

/// Returns a strictly monotonic 64-bit UTC timestamp in nanoseconds (`i64`)
/// for full causal event traceability across tables, Iceberg v3, expressions, and caches.
pub fn monotonic_now_ns() -> i64 {
    let now = Utc::now();
    let wall = now.timestamp_nanos_opt().unwrap_or_else(|| {
        now.timestamp()
            .saturating_mul(NANOS_PER_SEC)
            .saturating_add(now.timestamp_subsec_nanos() as i64)
    });
    let mut prev = LAST_EMITTED_NANOS.load(Ordering::Relaxed);
    loop {
        let next = if wall > prev { wall } else { prev + 1 };
        match LAST_EMITTED_NANOS.compare_exchange_weak(
            prev,
            next,
            Ordering::SeqCst,
            Ordering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(actual) => prev = actual,
        }
    }
}

/// Normalizes legacy millisecond/microsecond timestamps (e.g. from older persisted metadata)
/// into 64-bit UTC nanoseconds without altering values already in nanoseconds.
pub fn normalize_to_nanos(ts: i64) -> i64 {
    let abs = ts.unsigned_abs();
    if abs == 0 {
        0
    } else if abs < 10_000_000_000 {
        // Seconds (< year 2286)
        ts.saturating_mul(NANOS_PER_SEC)
    } else if abs < 10_000_000_000_000 {
        // Milliseconds
        ts.saturating_mul(NANOS_PER_MILLI)
    } else if abs < 10_000_000_000_000_000 {
        // Microseconds (~1.7e15 in 2027) -> scale to nanoseconds (~1.7e18)
        ts.saturating_mul(NANOS_PER_MICRO)
    } else {
        ts
    }
}

/// Computes the canonical Iceberg `hour` partition transform (hours since `1970-01-01T00:00:00Z`)
/// from a 64-bit UTC nanosecond timestamp.
pub fn epoch_hour_from_nanos(timestamp_ns: i64) -> i32 {
    normalize_to_nanos(timestamp_ns).div_euclid(NANOS_PER_HOUR) as i32
}

/// Formats a 64-bit UTC nanosecond timestamp into a Hive-compatible hourly partition bucket (`YYYY-MM-DD-HH`).
pub fn hour_bucket_from_nanos(timestamp_ns: i64) -> String {
    let ns = normalize_to_nanos(timestamp_ns);
    let secs = ns.div_euclid(NANOS_PER_SEC);
    let dt: DateTime<Utc> = Utc
        .timestamp_opt(secs, 0)
        .single()
        .unwrap_or_else(|| DateTime::from_timestamp(0, 0).expect("epoch"));
    dt.format("%Y-%m-%d-%H").to_string()
}

/// Formats an Iceberg `epoch_hour` back into its canonical `YYYY-MM-DD-HH` directory label.
pub fn hour_bucket_from_epoch_hour(epoch_hour: i32) -> String {
    let secs = (epoch_hour as i64).saturating_mul(3_600);
    let dt: DateTime<Utc> = Utc
        .timestamp_opt(secs, 0)
        .single()
        .unwrap_or_else(|| DateTime::from_timestamp(0, 0).expect("epoch"));
    dt.format("%Y-%m-%d-%H").to_string()
}

/// Formats a 64-bit UTC nanosecond timestamp into a daily partition bucket (`YYYY-MM-DD`).
pub fn day_bucket_from_nanos(timestamp_ns: i64) -> String {
    let ns = normalize_to_nanos(timestamp_ns);
    let secs = ns.div_euclid(NANOS_PER_SEC);
    let dt: DateTime<Utc> = Utc
        .timestamp_opt(secs, 0)
        .single()
        .unwrap_or_else(|| DateTime::from_timestamp(0, 0).expect("epoch"));
    dt.format("%Y-%m-%d").to_string()
}

/// Formats a 64-bit UTC nanosecond timestamp into a monthly partition bucket (`YYYY-MM`).
pub fn month_bucket_from_nanos(timestamp_ns: i64) -> String {
    let ns = normalize_to_nanos(timestamp_ns);
    let secs = ns.div_euclid(NANOS_PER_SEC);
    let dt: DateTime<Utc> = Utc
        .timestamp_opt(secs, 0)
        .single()
        .unwrap_or_else(|| DateTime::from_timestamp(0, 0).expect("epoch"));
    dt.format("%Y-%m").to_string()
}

/// Formats a 64-bit UTC nanosecond timestamp into a yearly partition bucket (`YYYY`).
pub fn year_bucket_from_nanos(timestamp_ns: i64) -> String {
    let ns = normalize_to_nanos(timestamp_ns);
    let secs = ns.div_euclid(NANOS_PER_SEC);
    let dt: DateTime<Utc> = Utc
        .timestamp_opt(secs, 0)
        .single()
        .unwrap_or_else(|| DateTime::from_timestamp(0, 0).expect("epoch"));
    dt.format("%Y").to_string()
}

/// Apache Iceberg v3 data types (including v3 `variant` and `timestamptz_ns`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IcebergType {
    Boolean,
    Int,
    Long,
    Float,
    Double,
    String,
    Binary,
    Uuid,
    /// UTC microsecond timestamp (`Timestamp(Microsecond, Some("UTC"))`).
    Timestamptz,
    /// Iceberg v3 UTC nanosecond timestamp (`Timestamp(Nanosecond, Some("UTC"))`).
    TimestamptzNs,
    /// Iceberg v3 semi-structured binary Variant type.
    Variant,
    /// Fixed-size dense vector (e.g. `FixedSizeList<Float32>(dim)` for AI embeddings).
    FixedList {
        element_id: i32,
        element: Box<IcebergType>,
        length: i32,
    },
    /// Variable-length list.
    List {
        element_id: i32,
        element: Box<IcebergType>,
        element_required: bool,
    },
}

impl IcebergType {
    /// Converts an Arrow `Field` into its corresponding `IcebergType`.
    pub fn from_arrow_field(field: &Field, next_id: &mut i32) -> Self {
        if field
            .metadata()
            .get("ARROW:extension:name")
            .map(|s| s == ARROW_VARIANT_EXT_NAME)
            .unwrap_or(false)
            || field
                .metadata()
                .get(ICEBERG_TYPE_META_KEY)
                .map(|s| s == "variant")
                .unwrap_or(false)
        {
            return Self::Variant;
        }
        if crate::uuid_ext::is_arrow_uuid_field(Some(field), field.data_type()) {
            return Self::Uuid;
        }
        Self::from_arrow_dtype(field.data_type(), next_id)
    }

    /// Maps an Arrow `DataType` to an `IcebergType`.
    pub fn from_arrow_dtype(dt: &DataType, next_id: &mut i32) -> Self {
        match dt {
            DataType::Boolean => Self::Boolean,
            DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::UInt8 | DataType::UInt16 => {
                Self::Int
            }
            DataType::Int64 | DataType::UInt32 | DataType::UInt64 => Self::Long,
            DataType::Float32 => Self::Float,
            DataType::Float64 => Self::Double,
            DataType::Utf8 | DataType::LargeUtf8 => Self::String,
            DataType::FixedSizeBinary(16) => Self::Uuid,
            DataType::Binary | DataType::LargeBinary | DataType::FixedSizeBinary(_) => Self::Binary,
            DataType::Timestamp(TimeUnit::Nanosecond, _) => Self::TimestamptzNs,
            DataType::Timestamp(_, _) => Self::Timestamptz,
            DataType::FixedSizeList(item, len) => {
                let elem_id = *next_id;
                *next_id += 1;
                Self::FixedList {
                    element_id: elem_id,
                    element: Box::new(Self::from_arrow_field(item.as_ref(), next_id)),
                    length: *len,
                }
            }
            DataType::List(item) | DataType::LargeList(item) => {
                let elem_id = *next_id;
                *next_id += 1;
                Self::List {
                    element_id: elem_id,
                    element: Box::new(Self::from_arrow_field(item.as_ref(), next_id)),
                    element_required: !item.is_nullable(),
                }
            }
            _ => Self::Binary,
        }
    }

    /// Converts this `IcebergType` into a canonical Apache Arrow `Field`.
    pub fn to_arrow_field(&self, name: &str, id: i32, required: bool) -> Field {
        let nullable = !required;
        match self {
            Self::Variant => variant_arrow_field(name, id, nullable),
            Self::Boolean => field_with_iceberg_id(Field::new(name, DataType::Boolean, nullable), id),
            Self::Int => field_with_iceberg_id(Field::new(name, DataType::Int32, nullable), id),
            Self::Long => field_with_iceberg_id(Field::new(name, DataType::Int64, nullable), id),
            Self::Float => field_with_iceberg_id(Field::new(name, DataType::Float32, nullable), id),
            Self::Double => field_with_iceberg_id(Field::new(name, DataType::Float64, nullable), id),
            Self::String => field_with_iceberg_id(Field::new(name, DataType::Utf8, nullable), id),
            Self::Uuid => {
                let mut f = field_with_iceberg_id(crate::uuid_ext::arrow_uuid_field(name, nullable), id);
                let mut m = f.metadata().clone();
                m.insert(ICEBERG_TYPE_META_KEY.to_string(), "uuid".to_string());
                f = f.with_metadata(m);
                f
            }
            Self::Binary => field_with_iceberg_id(Field::new(name, DataType::Binary, nullable), id),
            Self::Timestamptz => field_with_iceberg_id(
                Field::new(
                    name,
                    DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                    nullable,
                ),
                id,
            ),
            Self::TimestamptzNs => {
                let mut f = field_with_iceberg_id(
                    Field::new(
                        name,
                        DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
                        nullable,
                    ),
                    id,
                );
                let mut m = f.metadata().clone();
                m.insert(ICEBERG_TYPE_META_KEY.to_string(), "timestamptz_ns".to_string());
                f = f.with_metadata(m);
                f
            }
            Self::FixedList {
                element_id,
                element,
                length,
            } => {
                let inner = element.to_arrow_field("item", *element_id, false);
                field_with_iceberg_id(
                    Field::new(name, DataType::FixedSizeList(Arc::new(inner), *length), nullable),
                    id,
                )
            }
            Self::List {
                element_id,
                element,
                element_required,
            } => {
                let inner = element.to_arrow_field("item", *element_id, *element_required);
                field_with_iceberg_id(
                    Field::new(name, DataType::List(Arc::new(inner)), nullable),
                    id,
                )
            }
        }
    }
}

/// Iceberg v3 schema field supporting `initial-default` and `write-default` evolution rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct IcebergField {
    pub id: i32,
    pub name: String,
    pub required: bool,
    #[serde(rename = "type")]
    pub field_type: IcebergType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    /// Iceberg v3 default value used when reading older data files missing this column.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_default: Option<JsonValue>,
    /// Iceberg v3 default value used when writers omit this column.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_default: Option<JsonValue>,
}

/// Versioned Apache Iceberg v3 table schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct IcebergSchema {
    pub schema_id: i32,
    #[serde(default)]
    pub identifier_field_ids: Vec<i32>,
    pub fields: Vec<IcebergField>,
    /// Exact serialized Arrow schema metadata preserved so exact Rust Arrow widths (`UInt8`/`UInt32`/`UInt64`)
    /// round-trip losslessly across local and remote storage!
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arrow_ipc_schema_hex: Option<String>,
}

impl IcebergSchema {
    /// Builds an `IcebergSchema` from an Apache Arrow `Schema`, assigning deterministic field IDs.
    pub fn from_arrow_schema(schema_id: i32, arrow_schema: &Arc<Schema>) -> Self {
        let mut max_assigned = arrow_schema.fields().len() as i32 + 100;
        let mut fields = Vec::with_capacity(arrow_schema.fields().len());

        for (idx, f) in arrow_schema.fields().iter().enumerate() {
            let explicit_id = f
                .metadata()
                .get(ICEBERG_FIELD_ID_META_KEY)
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or((idx + 1) as i32);
            let field_type = IcebergType::from_arrow_field(f, &mut max_assigned);
            fields.push(IcebergField {
                id: explicit_id,
                name: f.name().clone(),
                required: !f.is_nullable(),
                field_type,
                doc: None,
                initial_default: None,
                write_default: None,
            });
        }

        // Preserve exact Arrow IPC empty header hex so exact physical types (UInt8/UInt32/UInt64) reconstruct identically.
        let arrow_hex = encode_batches_arrow_file(arrow_schema, &[], 1)
            .ok()
            .map(hex::encode);

        Self {
            schema_id,
            identifier_field_ids: vec![1],
            fields,
            arrow_ipc_schema_hex: arrow_hex,
        }
    }

    /// Reconstructs the exact Apache Arrow `Schema` for this `IcebergSchema`.
    pub fn to_arrow_schema(&self) -> Arc<Schema> {
        if let Some(hex_str) = &self.arrow_ipc_schema_hex {
            if let Ok(raw) = hex::decode(hex_str) {
                if let Ok(reader) = arrow_ipc::reader::FileReader::try_new(std::io::Cursor::new(&raw), None) {
                    return reader.schema();
                }
            }
        }
        let arrow_fields: Vec<Field> = self
            .fields
            .iter()
            .map(|f| f.field_type.to_arrow_field(&f.name, f.id, f.required))
            .collect();
        Arc::new(Schema::new(arrow_fields))
    }

    /// Highest field ID present in this schema.
    pub fn max_field_id(&self) -> i32 {
        self.fields.iter().map(|f| f.id).max().unwrap_or(0)
    }
}

/// Concurrency isolation level for Apache Iceberg v3 reads and optimistic writes
/// (defaults to **`Snapshot`** isolation for maximum non-blocking MVCC concurrency!).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum IsolationLevel {
    /// MVCC Snapshot Isolation (default): readers pin a consistent snapshot ID at scan start,
    /// and concurrent writers automatically rebase non-conflicting commits onto the latest tip.
    #[default]
    Snapshot,
    /// Strict Serializable Isolation: concurrent read-dependent commits touching overlapping
    /// data files on the same branch detect write-write conflicts.
    Serializable,
}

impl IsolationLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::Serializable => "serializable",
        }
    }
}

impl fmt::Display for IsolationLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for IsolationLevel {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "snapshot" | "mvcc" | "si" => Ok(Self::Snapshot),
            "serializable" | "strict" | "ssi" => Ok(Self::Serializable),
            other => Err(Error::Config(format!(
                "unknown Iceberg isolation-level '{other}' (expected 'snapshot' or 'serializable')"
            ))),
        }
    }
}

// Canonical Apache Iceberg v3 Table Property Keys
pub const PROP_FORMAT_VERSION: &str = "format-version";
pub const PROP_ISOLATION_LEVEL: &str = "isolation-level";
pub const PROP_WRITE_DELETE_ISOLATION_LEVEL: &str = "write.delete.isolation-level";
pub const PROP_WRITE_UPDATE_ISOLATION_LEVEL: &str = "write.update.isolation-level";
pub const PROP_WRITE_MERGE_ISOLATION_LEVEL: &str = "write.merge.isolation-level";
pub const PROP_WRITE_FORMAT_DEFAULT: &str = "write.format.default";
pub const PROP_WRITE_DELETE_MODE: &str = "write.delete.mode";
pub const PROP_WRITE_UPDATE_MODE: &str = "write.update.mode";
pub const PROP_WRITE_MERGE_MODE: &str = "write.merge.mode";
pub const PROP_WRITE_TARGET_FILE_SIZE_BYTES: &str = "write.target-file-size-bytes";
pub const PROP_WRITE_PARQUET_COMPRESSION_CODEC: &str = "write.parquet.compression-codec";
pub const PROP_COMMIT_RETRY_NUM_RETRIES: &str = "commit.retry.num-retries";
pub const PROP_COMMIT_RETRY_MIN_WAIT_MS: &str = "commit.retry.min-wait-ms";
pub const PROP_COMMIT_RETRY_MAX_WAIT_MS: &str = "commit.retry.max-wait-ms";
pub const PROP_COMMIT_RETRY_TOTAL_TIMEOUT_MS: &str = "commit.retry.total-timeout-ms";
pub const PROP_READ_RETRY_NUM_RETRIES: &str = "read.retry.num-retries";
pub const PROP_READ_RETRY_MIN_WAIT_MS: &str = "read.retry.min-wait-ms";
pub const PROP_READ_RETRY_MAX_WAIT_MS: &str = "read.retry.max-wait-ms";
pub const PROP_READ_SPLIT_TARGET_SIZE: &str = "read.split.target-size";
pub const PROP_METADATA_PREVIOUS_VERSIONS_MAX: &str = "write.metadata.previous-versions-max";
pub const PROP_METADATA_DELETE_AFTER_COMMIT: &str = "write.metadata.delete-after-commit.enabled";
pub const PROP_HISTORY_EXPIRE_MIN_SNAPSHOTS_TO_KEEP: &str = "history.expire.min-snapshots-to-keep";
pub const PROP_HISTORY_EXPIRE_MAX_SNAPSHOT_AGE_MS: &str = "history.expire.max-snapshot-age-ms";
pub const PROP_HISTORY_EXPIRE_MAX_REF_AGE_MS: &str = "history.expire.max-ref-age-ms";
pub const PROP_TIMESTAMP_UNIT: &str = "timestamp.unit";

/// Typed view of standard Apache Iceberg v3 table properties resolved from
/// [`IcebergTableMetadata::properties`] with `IsolationLevel::Snapshot` and best-effort retry defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IcebergTableProperties {
    pub isolation_level: IsolationLevel,
    pub write_delete_isolation_level: IsolationLevel,
    pub write_update_isolation_level: IsolationLevel,
    pub write_merge_isolation_level: IsolationLevel,
    pub write_format_default: String,
    pub write_delete_mode: String,
    pub write_update_mode: String,
    pub write_merge_mode: String,
    pub write_target_file_size_bytes: u64,
    pub commit_num_retries: usize,
    pub commit_min_wait_ms: u64,
    pub commit_max_wait_ms: u64,
    pub commit_total_timeout_ms: u64,
    pub read_num_retries: usize,
    pub read_min_wait_ms: u64,
    pub read_max_wait_ms: u64,
    pub read_split_target_size: u64,
    pub metadata_previous_versions_max: usize,
    pub metadata_delete_after_commit: bool,
    pub history_min_snapshots_to_keep: usize,
    pub history_max_snapshot_age_ms: i64,
}

impl Default for IcebergTableProperties {
    fn default() -> Self {
        Self {
            isolation_level: IsolationLevel::Snapshot,
            write_delete_isolation_level: IsolationLevel::Snapshot,
            write_update_isolation_level: IsolationLevel::Snapshot,
            write_merge_isolation_level: IsolationLevel::Snapshot,
            write_format_default: "arrow-ipc".to_string(),
            write_delete_mode: "deletion-vector-v3".to_string(),
            write_update_mode: "merge-on-read".to_string(),
            write_merge_mode: "merge-on-read".to_string(),
            write_target_file_size_bytes: 64 * 1024 * 1024,
            commit_num_retries: 8,
            commit_min_wait_ms: 10,
            commit_max_wait_ms: 1_000,
            commit_total_timeout_ms: 30_000,
            read_num_retries: 4,
            read_min_wait_ms: 5,
            read_max_wait_ms: 250,
            read_split_target_size: 64 * 1024 * 1024,
            metadata_previous_versions_max: 32,
            metadata_delete_after_commit: false,
            history_min_snapshots_to_keep: 4,
            history_max_snapshot_age_ms: 5 * 24 * 3_600 * 1_000,
        }
    }
}

impl IcebergTableProperties {
    /// Parses effective typed Iceberg v3 properties from a raw `properties` map,
    /// defaulting missing or unparseable keys to [`Self::default`] (`IsolationLevel::Snapshot`).
    pub fn from_map(map: &BTreeMap<String, String>) -> Self {
        let mut out = Self::default();
        if let Some(v) = map.get(PROP_ISOLATION_LEVEL) {
            if let Ok(iso) = v.parse::<IsolationLevel>() {
                out.isolation_level = iso;
                out.write_delete_isolation_level = iso;
                out.write_update_isolation_level = iso;
                out.write_merge_isolation_level = iso;
            }
        }
        if let Some(v) = map.get(PROP_WRITE_DELETE_ISOLATION_LEVEL) {
            if let Ok(iso) = v.parse::<IsolationLevel>() {
                out.write_delete_isolation_level = iso;
            }
        }
        if let Some(v) = map.get(PROP_WRITE_UPDATE_ISOLATION_LEVEL) {
            if let Ok(iso) = v.parse::<IsolationLevel>() {
                out.write_update_isolation_level = iso;
            }
        }
        if let Some(v) = map.get(PROP_WRITE_MERGE_ISOLATION_LEVEL) {
            if let Ok(iso) = v.parse::<IsolationLevel>() {
                out.write_merge_isolation_level = iso;
            }
        }
        if let Some(v) = map.get(PROP_WRITE_FORMAT_DEFAULT) {
            out.write_format_default = v.clone();
        }
        if let Some(v) = map.get(PROP_WRITE_DELETE_MODE) {
            out.write_delete_mode = v.clone();
        }
        if let Some(v) = map.get(PROP_WRITE_UPDATE_MODE) {
            out.write_update_mode = v.clone();
        }
        if let Some(v) = map.get(PROP_WRITE_MERGE_MODE) {
            out.write_merge_mode = v.clone();
        }
        if let Some(v) = map
            .get(PROP_WRITE_TARGET_FILE_SIZE_BYTES)
            .and_then(|s| s.parse::<u64>().ok())
        {
            out.write_target_file_size_bytes = v.max(4096);
        }
        if let Some(v) = map
            .get(PROP_COMMIT_RETRY_NUM_RETRIES)
            .and_then(|s| s.parse::<usize>().ok())
        {
            out.commit_num_retries = v;
        }
        if let Some(v) = map
            .get(PROP_COMMIT_RETRY_MIN_WAIT_MS)
            .and_then(|s| s.parse::<u64>().ok())
        {
            out.commit_min_wait_ms = v;
        }
        if let Some(v) = map
            .get(PROP_COMMIT_RETRY_MAX_WAIT_MS)
            .and_then(|s| s.parse::<u64>().ok())
        {
            out.commit_max_wait_ms = v.max(out.commit_min_wait_ms);
        }
        if let Some(v) = map
            .get(PROP_COMMIT_RETRY_TOTAL_TIMEOUT_MS)
            .and_then(|s| s.parse::<u64>().ok())
        {
            out.commit_total_timeout_ms = v;
        }
        if let Some(v) = map
            .get(PROP_READ_RETRY_NUM_RETRIES)
            .and_then(|s| s.parse::<usize>().ok())
        {
            out.read_num_retries = v;
        }
        if let Some(v) = map
            .get(PROP_READ_RETRY_MIN_WAIT_MS)
            .and_then(|s| s.parse::<u64>().ok())
        {
            out.read_min_wait_ms = v;
        }
        if let Some(v) = map
            .get(PROP_READ_RETRY_MAX_WAIT_MS)
            .and_then(|s| s.parse::<u64>().ok())
        {
            out.read_max_wait_ms = v.max(out.read_min_wait_ms);
        }
        if let Some(v) = map
            .get(PROP_READ_SPLIT_TARGET_SIZE)
            .and_then(|s| s.parse::<u64>().ok())
        {
            out.read_split_target_size = v.max(4096);
        }
        if let Some(v) = map
            .get(PROP_METADATA_PREVIOUS_VERSIONS_MAX)
            .and_then(|s| s.parse::<usize>().ok())
        {
            out.metadata_previous_versions_max = v.max(1);
        }
        if let Some(v) = map.get(PROP_METADATA_DELETE_AFTER_COMMIT) {
            out.metadata_delete_after_commit = matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes"
            );
        }
        if let Some(v) = map
            .get(PROP_HISTORY_EXPIRE_MIN_SNAPSHOTS_TO_KEEP)
            .and_then(|s| s.parse::<usize>().ok())
        {
            out.history_min_snapshots_to_keep = v.max(1);
        }
        if let Some(v) = map
            .get(PROP_HISTORY_EXPIRE_MAX_SNAPSHOT_AGE_MS)
            .and_then(|s| s.parse::<i64>().ok())
        {
            out.history_max_snapshot_age_ms = v.max(0);
        }
        out
    }

    /// Exports canonical Iceberg v3 string properties map.
    pub fn to_default_map(&self) -> BTreeMap<String, String> {
        let mut props = BTreeMap::new();
        props.insert(PROP_FORMAT_VERSION.to_string(), "3".to_string());
        props.insert(
            PROP_ISOLATION_LEVEL.to_string(),
            self.isolation_level.to_string(),
        );
        props.insert(
            PROP_WRITE_DELETE_ISOLATION_LEVEL.to_string(),
            self.write_delete_isolation_level.to_string(),
        );
        props.insert(
            PROP_WRITE_UPDATE_ISOLATION_LEVEL.to_string(),
            self.write_update_isolation_level.to_string(),
        );
        props.insert(
            PROP_WRITE_MERGE_ISOLATION_LEVEL.to_string(),
            self.write_merge_isolation_level.to_string(),
        );
        props.insert(
            PROP_WRITE_FORMAT_DEFAULT.to_string(),
            self.write_format_default.clone(),
        );
        props.insert(
            PROP_WRITE_DELETE_MODE.to_string(),
            self.write_delete_mode.clone(),
        );
        props.insert(
            PROP_WRITE_UPDATE_MODE.to_string(),
            self.write_update_mode.clone(),
        );
        props.insert(
            PROP_WRITE_MERGE_MODE.to_string(),
            self.write_merge_mode.clone(),
        );
        props.insert(
            PROP_WRITE_TARGET_FILE_SIZE_BYTES.to_string(),
            self.write_target_file_size_bytes.to_string(),
        );
        props.insert(
            PROP_COMMIT_RETRY_NUM_RETRIES.to_string(),
            self.commit_num_retries.to_string(),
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
            self.read_num_retries.to_string(),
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
            PROP_READ_SPLIT_TARGET_SIZE.to_string(),
            self.read_split_target_size.to_string(),
        );
        props.insert(
            PROP_METADATA_PREVIOUS_VERSIONS_MAX.to_string(),
            self.metadata_previous_versions_max.to_string(),
        );
        props.insert(
            PROP_METADATA_DELETE_AFTER_COMMIT.to_string(),
            self.metadata_delete_after_commit.to_string(),
        );
        props.insert(
            PROP_HISTORY_EXPIRE_MIN_SNAPSHOTS_TO_KEEP.to_string(),
            self.history_min_snapshots_to_keep.to_string(),
        );
        props.insert(
            PROP_HISTORY_EXPIRE_MAX_SNAPSHOT_AGE_MS.to_string(),
            self.history_max_snapshot_age_ms.to_string(),
        );
        props.insert(PROP_TIMESTAMP_UNIT.to_string(), "nanosecond".to_string());
        props
    }

    /// Resolves the effective [`IsolationLevel`] for a commit `operation` (`"append"`, `"delete"`,
    /// `"update"`, `"replace"`, `"merge"`).
    pub fn isolation_for_operation(&self, operation: &str) -> IsolationLevel {
        match operation {
            "delete" => self.write_delete_isolation_level,
            "update" | "replace" => self.write_update_isolation_level,
            "merge" => self.write_merge_isolation_level,
            _ => self.isolation_level,
        }
    }

    /// Computes exponential-backoff delay in milliseconds with sub-millisecond monotonic jitter
    /// for `attempt` (`0`-based).
    pub fn compute_retry_backoff_ms(attempt: usize, min_wait_ms: u64, max_wait_ms: u64) -> u64 {
        if max_wait_ms == 0 {
            return 0;
        }
        let shift = (attempt as u32).min(20);
        let base = min_wait_ms.max(1).saturating_mul(1u64 << shift);
        let capped = base.min(max_wait_ms.max(min_wait_ms));
        // Deterministic ~25% jitter derived from monotonic nanosecond clock
        let jitter_range = (capped / 4).max(1);
        let jitter = (monotonic_now_ns().unsigned_abs()) % jitter_range;
        (capped.saturating_sub(jitter_range / 2) + jitter).min(max_wait_ms.max(min_wait_ms))
    }
}

/// Partition transform functions supported by Iceberg v3 (default: `Hour`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PartitionTransform {
    /// Default hourly partitioning (`created_at_ns -> hour=YYYY-MM-DD-HH`, epoch hour `i32`).
    #[default]
    Hour,
    /// Daily partitioning (`created_at_ns -> day=YYYY-MM-DD`).
    Day,
    /// Monthly partitioning (`created_at_ns -> month=YYYY-MM`).
    Month,
    /// Yearly partitioning (`created_at_ns -> year=YYYY`).
    Year,
    /// Exact identity partitioning (e.g. `category`, `region`, or `branch`).
    Identity,
    /// Deterministic Apache Iceberg Murmur3 `x86_32` hash bucket (`bucket[N]`).
    Bucket(u32),
    /// Prefix/width truncation (`truncate[W]`).
    Truncate(u32),
    /// Unpartitioned / evolved-away partition field.
    Void,
}

impl PartitionTransform {
    /// Default partition field name suffix for `source_col`.
    pub fn default_partition_field_name(&self, source_col: &str) -> String {
        match self {
            Self::Identity => source_col.to_string(),
            Self::Hour => format!("{source_col}_hour"),
            Self::Day => format!("{source_col}_day"),
            Self::Month => format!("{source_col}_month"),
            Self::Year => format!("{source_col}_year"),
            Self::Bucket(_) => format!("{source_col}_bucket"),
            Self::Truncate(_) => format!("{source_col}_trunc"),
            Self::Void => format!("{source_col}_void"),
        }
    }
}

impl fmt::Display for PartitionTransform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hour => write!(f, "hour"),
            Self::Day => write!(f, "day"),
            Self::Month => write!(f, "month"),
            Self::Year => write!(f, "year"),
            Self::Identity => write!(f, "identity"),
            Self::Bucket(n) => write!(f, "bucket[{n}]"),
            Self::Truncate(w) => write!(f, "truncate[{w}]"),
            Self::Void => write!(f, "void"),
        }
    }
}

impl std::str::FromStr for PartitionTransform {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let lower = s.trim().to_ascii_lowercase();
        match lower.as_str() {
            "hour" | "hours" => return Ok(Self::Hour),
            "day" | "days" => return Ok(Self::Day),
            "month" | "months" => return Ok(Self::Month),
            "year" | "years" => return Ok(Self::Year),
            "identity" => return Ok(Self::Identity),
            "void" | "none" => return Ok(Self::Void),
            _ => {}
        }
        if let Some(rest) = lower.strip_prefix("bucket") {
            let inner = rest
                .trim()
                .trim_start_matches(['[', '('])
                .trim_end_matches([']', ')']);
            let n = inner.trim().parse::<u32>().map_err(|e| {
                Error::Config(format!("invalid Iceberg bucket[N] transform '{s}': {e}"))
            })?;
            return Ok(Self::Bucket(n.max(1)));
        }
        if let Some(rest) = lower.strip_prefix("truncate") {
            let inner = rest
                .trim()
                .trim_start_matches(['[', '('])
                .trim_end_matches([']', ')']);
            let w = inner.trim().parse::<u32>().map_err(|e| {
                Error::Config(format!("invalid Iceberg truncate[W] transform '{s}': {e}"))
            })?;
            return Ok(Self::Truncate(w.max(1)));
        }
        Err(Error::Config(format!(
            "unknown Iceberg partition transform '{s}'"
        )))
    }
}

/// Apache Iceberg Appendix B 32-bit Murmur3 (`x86_32`, seed `0`) hash function used by `bucket[N]`.
pub fn iceberg_murmur3_32_hash(bytes: &[u8]) -> i32 {
    const C1: u32 = 0xcc9e_2d51;
    const C2: u32 = 0x1b87_3593;
    let mut h1: u32 = 0;
    let (chunks, rem) = bytes.as_chunks::<4>();

    for chunk in chunks {
        let mut k1 = u32::from_le_bytes(*chunk);
        k1 = k1.wrapping_mul(C1);
        k1 = k1.rotate_left(15);
        k1 = k1.wrapping_mul(C2);

        h1 ^= k1;
        h1 = h1.rotate_left(13);
        h1 = h1.wrapping_mul(5).wrapping_add(0xe654_6b64);
    }

    let mut k1: u32 = 0;
    if rem.len() >= 3 {
        k1 ^= (rem[2] as u32) << 16;
    }
    if rem.len() >= 2 {
        k1 ^= (rem[1] as u32) << 8;
    }
    if !rem.is_empty() {
        k1 ^= rem[0] as u32;
        k1 = k1.wrapping_mul(C1);
        k1 = k1.rotate_left(15);
        k1 = k1.wrapping_mul(C2);
        h1 ^= k1;
    }

    h1 ^= bytes.len() as u32;
    h1 ^= h1 >> 16;
    h1 = h1.wrapping_mul(0x85eb_ca6b);
    h1 ^= h1 >> 13;
    h1 = h1.wrapping_mul(0xc2b2_ae35);
    h1 ^= h1 >> 16;
    h1 as i32
}

/// Computes canonical Apache Iceberg `bucket[N](bytes) = (murmur3_32(bytes) & i32::MAX) % N`.
#[inline]
pub fn iceberg_bucket_index(bytes: &[u8], num_buckets: u32) -> u32 {
    let n = num_buckets.max(1);
    let h = (iceberg_murmur3_32_hash(bytes) & i32::MAX) as u32;
    h % n
}

/// Escapes a partition value safely for Hive directory segments (`key=value`).
pub fn hive_escape_partition_value(val: &str) -> String {
    if val.is_empty() {
        return "__HIVE_DEFAULT_PARTITION__".to_string();
    }
    let mut out = String::with_capacity(val.len());
    for ch in val.chars() {
        match ch {
            '/' | '\\' | ':' | '?' | '#' | '*' | '"' | '<' | '>' | '|' | '=' | '%' | ' ' => {
                for b in ch.to_string().as_bytes() {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    if out.is_empty() {
        "__HIVE_DEFAULT_PARTITION__".to_string()
    } else {
        out
    }
}

/// Evaluates `transform` on `col` at `row`, returning the canonical Iceberg partition value string
/// (`"__HIVE_DEFAULT_PARTITION__"` for `NULL` or `Void`).
pub fn compute_partition_transform_value(
    transform: PartitionTransform,
    col: &dyn Array,
    row: usize,
) -> String {
    use arrow_array::{
        BinaryArray, BooleanArray, FixedSizeBinaryArray, Float32Array, Float64Array, Int8Array,
        Int16Array, Int32Array, Int64Array, LargeBinaryArray, LargeStringArray,
        TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
        TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
    };

    if matches!(transform, PartitionTransform::Void) || row >= col.len() || col.is_null(row) {
        return "__HIVE_DEFAULT_PARTITION__".to_string();
    }

    // Extract timestamp in nanoseconds if column is temporal or integer-like for temporal transforms
    let extract_ts_ns = || -> Option<i64> {
        if let Some(a) = col.as_any().downcast_ref::<TimestampNanosecondArray>() {
            return Some(a.value(row));
        }
        if let Some(a) = col.as_any().downcast_ref::<TimestampMicrosecondArray>() {
            return Some(a.value(row).saturating_mul(NANOS_PER_MICRO));
        }
        if let Some(a) = col.as_any().downcast_ref::<TimestampMillisecondArray>() {
            return Some(a.value(row).saturating_mul(NANOS_PER_MILLI));
        }
        if let Some(a) = col.as_any().downcast_ref::<TimestampSecondArray>() {
            return Some(a.value(row).saturating_mul(NANOS_PER_SEC));
        }
        if let Some(a) = col.as_any().downcast_ref::<Int64Array>() {
            return Some(normalize_to_nanos(a.value(row)));
        }
        if let Some(a) = col.as_any().downcast_ref::<StringArray>() {
            return crate::expr::parse_str_timestamp_ns(a.value(row));
        }
        if let Some(u) = crate::uuid_ext::extract_uuid_at(col, row) {
            return crate::uuid_ext::extract_uuid_v7_timestamp_ns(&u);
        }
        None
    };

    match transform {
        PartitionTransform::Void => "__HIVE_DEFAULT_PARTITION__".to_string(),
        PartitionTransform::Hour => extract_ts_ns()
            .map(hour_bucket_from_nanos)
            .unwrap_or_else(|| "__HIVE_DEFAULT_PARTITION__".to_string()),
        PartitionTransform::Day => extract_ts_ns()
            .map(day_bucket_from_nanos)
            .unwrap_or_else(|| "__HIVE_DEFAULT_PARTITION__".to_string()),
        PartitionTransform::Month => extract_ts_ns()
            .map(month_bucket_from_nanos)
            .unwrap_or_else(|| "__HIVE_DEFAULT_PARTITION__".to_string()),
        PartitionTransform::Year => extract_ts_ns()
            .map(year_bucket_from_nanos)
            .unwrap_or_else(|| "__HIVE_DEFAULT_PARTITION__".to_string()),
        PartitionTransform::Identity => match col.data_type() {
            DataType::Utf8 => col
                .as_any()
                .downcast_ref::<StringArray>()
                .map(|a| a.value(row).to_string())
                .unwrap_or_default(),
            DataType::LargeUtf8 => col
                .as_any()
                .downcast_ref::<LargeStringArray>()
                .map(|a| a.value(row).to_string())
                .unwrap_or_default(),
            DataType::Boolean => col
                .as_any()
                .downcast_ref::<BooleanArray>()
                .map(|a| a.value(row).to_string())
                .unwrap_or_default(),
            DataType::Int8 => col
                .as_any()
                .downcast_ref::<Int8Array>()
                .map(|a| a.value(row).to_string())
                .unwrap_or_default(),
            DataType::Int16 => col
                .as_any()
                .downcast_ref::<Int16Array>()
                .map(|a| a.value(row).to_string())
                .unwrap_or_default(),
            DataType::Int32 => col
                .as_any()
                .downcast_ref::<Int32Array>()
                .map(|a| a.value(row).to_string())
                .unwrap_or_default(),
            DataType::Int64 => col
                .as_any()
                .downcast_ref::<Int64Array>()
                .map(|a| a.value(row).to_string())
                .unwrap_or_default(),
            DataType::UInt8 => col
                .as_any()
                .downcast_ref::<UInt8Array>()
                .map(|a| a.value(row).to_string())
                .unwrap_or_default(),
            DataType::UInt16 => col
                .as_any()
                .downcast_ref::<UInt16Array>()
                .map(|a| a.value(row).to_string())
                .unwrap_or_default(),
            DataType::UInt32 => col
                .as_any()
                .downcast_ref::<UInt32Array>()
                .map(|a| a.value(row).to_string())
                .unwrap_or_default(),
            DataType::UInt64 => col
                .as_any()
                .downcast_ref::<UInt64Array>()
                .map(|a| a.value(row).to_string())
                .unwrap_or_default(),
            DataType::FixedSizeBinary(16) => col
                .as_any()
                .downcast_ref::<FixedSizeBinaryArray>()
                .and_then(|a| Uuid::from_slice(a.value(row)).ok().map(|u| u.to_string()))
                .unwrap_or_default(),
            _ => crate::table::display::format_arrow_cell(col, row),
        },
        PartitionTransform::Bucket(num_buckets) => {
            // Per Apache Iceberg Appendix B: Int/Long hash as 8-byte LE `i64`; strings/UUIDs/binaries hash raw bytes!
            if let Some(a) = col.as_any().downcast_ref::<Int64Array>() {
                return iceberg_bucket_index(&a.value(row).to_le_bytes(), num_buckets).to_string();
            }
            if let Some(a) = col.as_any().downcast_ref::<Int32Array>() {
                return iceberg_bucket_index(&(a.value(row) as i64).to_le_bytes(), num_buckets)
                    .to_string();
            }
            if let Some(a) = col.as_any().downcast_ref::<Int16Array>() {
                return iceberg_bucket_index(&(a.value(row) as i64).to_le_bytes(), num_buckets)
                    .to_string();
            }
            if let Some(a) = col.as_any().downcast_ref::<Int8Array>() {
                return iceberg_bucket_index(&(a.value(row) as i64).to_le_bytes(), num_buckets)
                    .to_string();
            }
            if let Some(a) = col.as_any().downcast_ref::<UInt64Array>() {
                return iceberg_bucket_index(&(a.value(row) as i64).to_le_bytes(), num_buckets)
                    .to_string();
            }
            if let Some(a) = col.as_any().downcast_ref::<UInt32Array>() {
                return iceberg_bucket_index(&(a.value(row) as i64).to_le_bytes(), num_buckets)
                    .to_string();
            }
            if let Some(a) = col.as_any().downcast_ref::<UInt16Array>() {
                return iceberg_bucket_index(&(a.value(row) as i64).to_le_bytes(), num_buckets)
                    .to_string();
            }
            if let Some(a) = col.as_any().downcast_ref::<UInt8Array>() {
                return iceberg_bucket_index(&(a.value(row) as i64).to_le_bytes(), num_buckets)
                    .to_string();
            }
            if let Some(a) = col.as_any().downcast_ref::<StringArray>() {
                return iceberg_bucket_index(a.value(row).as_bytes(), num_buckets).to_string();
            }
            if let Some(a) = col.as_any().downcast_ref::<LargeStringArray>() {
                return iceberg_bucket_index(a.value(row).as_bytes(), num_buckets).to_string();
            }
            if let Some(a) = col.as_any().downcast_ref::<FixedSizeBinaryArray>() {
                return iceberg_bucket_index(a.value(row), num_buckets).to_string();
            }
            if let Some(a) = col.as_any().downcast_ref::<BinaryArray>() {
                return iceberg_bucket_index(a.value(row), num_buckets).to_string();
            }
            if let Some(a) = col.as_any().downcast_ref::<LargeBinaryArray>() {
                return iceberg_bucket_index(a.value(row), num_buckets).to_string();
            }
            if let Some(ts) = extract_ts_ns() {
                return iceberg_bucket_index(&ts.to_le_bytes(), num_buckets).to_string();
            }
            if let Some(a) = col.as_any().downcast_ref::<Float64Array>() {
                return iceberg_bucket_index(&a.value(row).to_bits().to_le_bytes(), num_buckets)
                    .to_string();
            }
            if let Some(a) = col.as_any().downcast_ref::<Float32Array>() {
                return iceberg_bucket_index(
                    &(a.value(row) as f64).to_bits().to_le_bytes(),
                    num_buckets,
                )
                .to_string();
            }
            let s = crate::table::display::format_arrow_cell(col, row);
            iceberg_bucket_index(s.as_bytes(), num_buckets).to_string()
        }
        PartitionTransform::Truncate(width) => {
            let w = width.max(1);
            // Per Apache Iceberg spec: integer truncate[W](v) = v - v.rem_euclid(W); string truncate[W](s) = s[..W chars]!
            let trunc_int = |v: i64| -> String {
                let w64 = w as i64;
                (v - v.rem_euclid(w64)).to_string()
            };
            if let Some(a) = col.as_any().downcast_ref::<Int64Array>() {
                return trunc_int(a.value(row));
            }
            if let Some(a) = col.as_any().downcast_ref::<Int32Array>() {
                return trunc_int(a.value(row) as i64);
            }
            if let Some(a) = col.as_any().downcast_ref::<Int16Array>() {
                return trunc_int(a.value(row) as i64);
            }
            if let Some(a) = col.as_any().downcast_ref::<Int8Array>() {
                return trunc_int(a.value(row) as i64);
            }
            if let Some(a) = col.as_any().downcast_ref::<UInt64Array>() {
                return trunc_int(a.value(row) as i64);
            }
            if let Some(a) = col.as_any().downcast_ref::<UInt32Array>() {
                return trunc_int(a.value(row) as i64);
            }
            if let Some(a) = col.as_any().downcast_ref::<StringArray>() {
                return a.value(row).chars().take(w as usize).collect();
            }
            if let Some(a) = col.as_any().downcast_ref::<LargeStringArray>() {
                return a.value(row).chars().take(w as usize).collect();
            }
            if let Some(u) = crate::uuid_ext::extract_uuid_at(col, row) {
                return u.to_string().chars().take(w as usize).collect();
            }
            let s = crate::table::display::format_arrow_cell(col, row);
            s.chars().take(w as usize).collect()
        }
    }
}

/// Evaluates `transform` directly on an [`crate::expr::LiteralValue`] (given the target Arrow
/// `DataType` of the partitioned source column) so equality (`=`, `IN`) predicates prune
/// `Identity`, `Bucket(N)`, `Truncate(W)`, `Hour`, `Day`, `Month`, and `Year` partitions in O(1)!
pub fn compute_literal_partition_value(
    transform: PartitionTransform,
    lit: &crate::expr::LiteralValue,
    source_dtype: &DataType,
) -> Option<String> {
    use crate::expr::LiteralValue;

    if matches!(transform, PartitionTransform::Void) {
        return None;
    }
    if matches!(lit, LiteralValue::Null) {
        return Some("__HIVE_DEFAULT_PARTITION__".to_string());
    }

    let lit_ts_ns = || -> Option<i64> {
        match lit {
            LiteralValue::TimestampNs(ns) => Some(*ns),
            LiteralValue::Int64(n) => Some(normalize_to_nanos(*n)),
            LiteralValue::UInt64(u) => Some(normalize_to_nanos(*u as i64)),
            LiteralValue::Utf8(s) => crate::expr::parse_str_timestamp_ns(s).or_else(|| {
                crate::uuid_ext::parse_uuid_flexible(s)
                    .and_then(|u| crate::uuid_ext::extract_uuid_v7_timestamp_ns(&u))
            }),
            _ => None,
        }
    };

    match transform {
        PartitionTransform::Void => None,
        PartitionTransform::Hour => lit_ts_ns().map(hour_bucket_from_nanos),
        PartitionTransform::Day => lit_ts_ns().map(day_bucket_from_nanos),
        PartitionTransform::Month => lit_ts_ns().map(month_bucket_from_nanos),
        PartitionTransform::Year => lit_ts_ns().map(year_bucket_from_nanos),
        PartitionTransform::Identity => match lit {
            LiteralValue::Utf8(s) => {
                if matches!(source_dtype, DataType::FixedSizeBinary(16)) {
                    crate::uuid_ext::parse_uuid_flexible(s).map(|u| u.to_string())
                } else {
                    Some(s.clone())
                }
            }
            LiteralValue::Int64(n) => Some(n.to_string()),
            LiteralValue::UInt64(u) => Some(u.to_string()),
            LiteralValue::TimestampNs(ns) => Some(ns.to_string()),
            LiteralValue::Bool(b) => Some(b.to_string()),
            LiteralValue::Float64(f) => Some(f.to_string()),
            LiteralValue::Null => Some("__HIVE_DEFAULT_PARTITION__".to_string()),
        },
        PartitionTransform::Bucket(num_buckets) => match (lit, source_dtype) {
            (
                LiteralValue::Int64(n),
                DataType::Int8
                | DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::UInt8
                | DataType::UInt16
                | DataType::UInt32
                | DataType::UInt64,
            ) => Some(iceberg_bucket_index(&n.to_le_bytes(), num_buckets).to_string()),
            (
                LiteralValue::UInt64(u),
                DataType::Int8
                | DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::UInt8
                | DataType::UInt16
                | DataType::UInt32
                | DataType::UInt64,
            ) => Some(iceberg_bucket_index(&(*u as i64).to_le_bytes(), num_buckets).to_string()),
            (LiteralValue::Utf8(s), DataType::FixedSizeBinary(16)) => {
                let u = crate::uuid_ext::parse_uuid_flexible(s)?;
                Some(iceberg_bucket_index(u.as_bytes(), num_buckets).to_string())
            }
            (LiteralValue::Utf8(s), DataType::Utf8 | DataType::LargeUtf8) => {
                Some(iceberg_bucket_index(s.as_bytes(), num_buckets).to_string())
            }
            (LiteralValue::Utf8(s), DataType::Timestamp(_, _)) => {
                let ns = crate::expr::parse_str_timestamp_ns(s)?;
                Some(iceberg_bucket_index(&ns.to_le_bytes(), num_buckets).to_string())
            }
            (LiteralValue::Int64(n), DataType::Timestamp(_, _)) => {
                let ns = normalize_to_nanos(*n);
                Some(iceberg_bucket_index(&ns.to_le_bytes(), num_buckets).to_string())
            }
            (LiteralValue::TimestampNs(ns), DataType::Timestamp(_, _)) => {
                Some(iceberg_bucket_index(&ns.to_le_bytes(), num_buckets).to_string())
            }
            _ => None,
        },
        PartitionTransform::Truncate(width) => {
            let w = width.max(1);
            match (lit, source_dtype) {
                (
                    LiteralValue::Int64(n),
                    DataType::Int8
                    | DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
                    | DataType::UInt8
                    | DataType::UInt16
                    | DataType::UInt32
                    | DataType::UInt64,
                ) => {
                    let w64 = w as i64;
                    Some((*n - n.rem_euclid(w64)).to_string())
                }
                (
                    LiteralValue::UInt64(u),
                    DataType::Int8
                    | DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
                    | DataType::UInt8
                    | DataType::UInt16
                    | DataType::UInt32
                    | DataType::UInt64,
                ) => {
                    let n = *u as i64;
                    let w64 = w as i64;
                    Some((n - n.rem_euclid(w64)).to_string())
                }
                (LiteralValue::Utf8(s), DataType::FixedSizeBinary(16)) => {
                    let u = crate::uuid_ext::parse_uuid_flexible(s)?;
                    Some(u.to_string().chars().take(w as usize).collect())
                }
                (LiteralValue::Utf8(s), _) => Some(s.chars().take(w as usize).collect()),
                _ => None,
            }
        }
    }
}

/// Single partition field entry in an `IcebergPartitionSpec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct IcebergPartitionField {
    pub source_id: i32,
    pub field_id: i32,
    pub name: String,
    pub transform: PartitionTransform,
}

/// Iceberg partition specification (defaulting to hourly partitioning).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct IcebergPartitionSpec {
    pub spec_id: i32,
    pub fields: Vec<IcebergPartitionField>,
}

impl IcebergPartitionSpec {
    /// Default hourly partition spec on `source_field_id` (named `"created_at_hour"`).
    pub fn hourly(source_field_id: i32) -> Self {
        Self {
            spec_id: 0,
            fields: vec![IcebergPartitionField {
                source_id: source_field_id,
                field_id: 1000,
                name: "created_at_hour".to_string(),
                transform: PartitionTransform::Hour,
            }],
        }
    }

    /// Unpartitioned spec.
    pub fn unpartitioned() -> Self {
        Self {
            spec_id: 0,
            fields: Vec::new(),
        }
    }

    /// Builds a custom multi-transform `IcebergPartitionSpec` resolving column names against
    /// `iceberg_schema` (via 3-pass exact -> case-insensitive -> `snake_case` matching!).
    pub fn from_columns(
        spec_id: i32,
        start_partition_field_id: i32,
        iceberg_schema: &IcebergSchema,
        columns: &[(String, PartitionTransform)],
    ) -> Result<Self> {
        let mut pfields = Vec::with_capacity(columns.len());
        for (next_pid, (col_query, transform)) in
            (start_partition_field_id.max(1000)..).zip(columns.iter())
        {
            let found = iceberg_schema
                .fields
                .iter()
                .find(|f| f.name == *col_query)
                .or_else(|| {
                    iceberg_schema
                        .fields
                        .iter()
                        .find(|f| f.name.eq_ignore_ascii_case(col_query))
                })
                .or_else(|| {
                    let q_snake = crate::table::schema_ops::to_snake_case(col_query);
                    iceberg_schema
                        .fields
                        .iter()
                        .find(|f| crate::table::schema_ops::to_snake_case(&f.name) == q_snake)
                })
                .ok_or_else(|| {
                    Error::Config(format!(
                        "partition column '{col_query}' not found in Iceberg schema"
                    ))
                })?;
            let pname = transform.default_partition_field_name(&found.name);
            pfields.push(IcebergPartitionField {
                source_id: found.id,
                field_id: next_pid,
                name: pname,
                transform: *transform,
            });
        }
        Ok(Self {
            spec_id,
            fields: pfields,
        })
    }

    /// Returns `true` if this spec has at least one non-`Void` partition field.
    pub fn is_partitioned(&self) -> bool {
        self.fields
            .iter()
            .any(|f| !matches!(f.transform, PartitionTransform::Void))
    }
}

/// Iceberg sort order descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub struct IcebergSortOrder {
    pub order_id: i32,
    pub fields: Vec<String>,
}

/// Iceberg v3 data file content discriminator (`0 = Data`, `3 = DeletionVector`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DataFileContent {
    /// Primary Arrow IPC columnar data file (`content = 0`).
    #[default]
    Data,
    /// Legacy v2 position deletes (`content = 1`).
    PositionDeletes,
    /// Legacy v2 equality deletes (`content = 2`).
    EqualityDeletes,
    /// Iceberg v3 unified binary Deletion Vector (`content = 3`).
    DeletionVector,
}

/// Per-chunk zone-map statistics enabling zero-IO partition & chunk pruning before disk/network reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub struct ChunkZoneStats {
    pub record_count: u64,
    #[serde(default, alias = "min-timestamp-us", alias = "min_timestamp_us")]
    pub min_timestamp_ns: i64,
    #[serde(default, alias = "max-timestamp-us", alias = "max_timestamp_us")]
    pub max_timestamp_ns: i64,
    pub partition_hour: i32,
    pub hour_bucket: String,
    /// Bitmask of `ContextCategory` values present in this chunk (`1 << cat_code`).
    pub categories_mask: u32,
    /// Bitmask of `MemoryRecordKind` values present in this chunk (`1 << kind_code`).
    pub kinds_mask: u32,
    /// Count of rows with `is_training_ready == true` in this chunk.
    pub training_ready_count: u64,
    pub min_importance: f32,
    pub max_importance: f32,
    pub max_quality_score: f32,
    /// Generic per-column stringified min bounds (`column_name -> min_val`) for SQL/Expression zone-map pushdown!
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub column_mins: BTreeMap<String, JsonValue>,
    /// Generic per-column stringified max bounds (`column_name -> max_val`) for SQL/Expression zone-map pushdown!
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub column_maxs: BTreeMap<String, JsonValue>,
    /// Generic per-column null counts (`column_name -> null_count`) for `IS NULL` / `IS NOT NULL` pruning!
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub column_nulls: BTreeMap<String, u64>,
    /// Compact 256-bit (`[u64; 4]`, 3-hash) per-column Bloom filter for zero-I/O point-lookup (`=`, `IN`) pruning
    /// on random UUIDs (`id`, `turn_id`) and non-clustered strings/integers!
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub column_blooms: BTreeMap<String, [u64; 4]>,
}

/// Inserts `bytes` into a 256-bit (`[u64; 4]`), 3-hash SplitMix64/FNV-1a Bloom filter.
#[inline]
pub fn bloom256_insert(bloom: &mut [u64; 4], bytes: &[u8]) {
    let h = bloom256_mix64(bytes);
    let b1 = (h & 0xFF) as usize;
    let b2 = ((h >> 8) & 0xFF) as usize;
    let b3 = ((h >> 16) & 0xFF) as usize;
    bloom[b1 >> 6] |= 1u64 << (b1 & 63);
    bloom[b2 >> 6] |= 1u64 << (b2 & 63);
    bloom[b3 >> 6] |= 1u64 << (b3 & 63);
}

/// Tests whether `bytes` may be present in `bloom` (`false` = 100% guaranteed absent, zero false negatives!).
#[inline]
pub fn bloom256_may_contain(bloom: &[u64; 4], bytes: &[u8]) -> bool {
    let h = bloom256_mix64(bytes);
    let b1 = (h & 0xFF) as usize;
    let b2 = ((h >> 8) & 0xFF) as usize;
    let b3 = ((h >> 16) & 0xFF) as usize;
    (bloom[b1 >> 6] & (1u64 << (b1 & 63))) != 0
        && (bloom[b2 >> 6] & (1u64 << (b2 & 63))) != 0
        && (bloom[b3 >> 6] & (1u64 << (b3 & 63))) != 0
}

#[inline]
fn bloom256_mix64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    // Final SplitMix64 avalanche so low 24 bits are uniformly independent!
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

impl ChunkZoneStats {
    /// Effective minimum timestamp normalized to 64-bit nanoseconds.
    pub fn effective_min_ns(&self) -> i64 {
        normalize_to_nanos(self.min_timestamp_ns)
    }

    /// Effective maximum timestamp normalized to 64-bit nanoseconds.
    pub fn effective_max_ns(&self) -> i64 {
        normalize_to_nanos(self.max_timestamp_ns)
    }

    /// Returns `true` if this chunk's timestamp bounds overlap `[min_ns, max_ns]`.
    pub fn matches_time_range(&self, min_ns: Option<i64>, max_ns: Option<i64>) -> bool {
        if self.record_count == 0 {
            return false;
        }
        let chunk_min = self.effective_min_ns();
        let chunk_max = self.effective_max_ns();
        if let Some(lo_raw) = min_ns {
            let lo = normalize_to_nanos(lo_raw);
            let lo_hour = epoch_hour_from_nanos(lo);
            if self.partition_hour < lo_hour && chunk_max < lo {
                return false;
            }
            if chunk_max < lo {
                return false;
            }
        }
        if let Some(hi_raw) = max_ns {
            let hi = normalize_to_nanos(hi_raw);
            let hi_hour = epoch_hour_from_nanos(hi);
            if self.partition_hour > hi_hour && chunk_min > hi {
                return false;
            }
            if chunk_min > hi {
                return false;
            }
        }
        true
    }

    /// Returns `true` if this chunk contains at least one row with `cat_code` (`0..31`).
    pub fn has_category_code(&self, cat_code: u8) -> bool {
        self.categories_mask == 0 || (self.categories_mask & (1u32 << (cat_code.min(30)))) != 0
    }

    /// Returns `true` if this chunk contains at least one row matching `kinds_mask`.
    pub fn has_any_kind_mask(&self, mask: u32) -> bool {
        self.kinds_mask == 0 || (self.kinds_mask & mask) != 0
    }
}

/// Iceberg v3 binary Deletion Vector tracking deleted 0-based row positions for a single `data_file`.
///
/// Per Iceberg v3 spec, at most ONE active Deletion Vector exists per data file in any snapshot;
/// new deletes targeting the same data file merge into a single replacement DV!
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DeletionVector {
    /// Relative path (under table root) of the target `IcebergDataFile`.
    pub referenced_data_file: String,
    /// Sorted, deduplicated 0-based deleted row positions inside `referenced_data_file`.
    pub deleted_positions: BTreeSet<u32>,
}

impl DeletionVector {
    /// Creates a new `DeletionVector` referencing `data_file_path`.
    pub fn new(data_file_path: impl Into<String>) -> Self {
        Self {
            referenced_data_file: data_file_path.into(),
            deleted_positions: BTreeSet::new(),
        }
    }

    /// Marks 0-based `row_pos` as deleted, returning `true` if newly marked.
    pub fn insert(&mut self, row_pos: u32) -> bool {
        self.deleted_positions.insert(row_pos)
    }

    /// Merges another `DeletionVector` for the same data file into `self` (Iceberg v3 DV invariant).
    pub fn merge(&mut self, other: &DeletionVector) {
        for &pos in &other.deleted_positions {
            self.deleted_positions.insert(pos);
        }
    }

    /// O(log N) check whether `row_pos` is deleted.
    pub fn is_deleted(&self, row_pos: u32) -> bool {
        self.deleted_positions.contains(&row_pos)
    }

    /// Cardinality (total deleted rows).
    pub fn len(&self) -> usize {
        self.deleted_positions.len()
    }

    /// Returns `true` when zero positions are marked deleted.
    pub fn is_empty(&self) -> bool {
        self.deleted_positions.is_empty()
    }

    /// Serializes this v3 `DeletionVector` into a compact standardized Apache Arrow IPC File!
    pub fn encode_arrow_bytes(&self) -> Result<Vec<u8>> {
        let schema = Arc::new(Schema::new(vec![
            Field::new("referenced_data_file", DataType::Utf8, false),
            Field::new("deleted_position", DataType::UInt32, false),
        ]));
        let positions: Vec<u32> = self.deleted_positions.iter().copied().collect();
        let refs: Vec<&str> = vec![self.referenced_data_file.as_str(); positions.len()];
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(refs)),
                Arc::new(UInt32Array::from(positions)),
            ],
        )
        .map_err(|e| Error::Cache(format!("DV Arrow batch build error: {e}")))?;
        encode_batches_arrow_file(&schema, &[batch], 4096)
    }

    /// Deserializes a v3 `DeletionVector` from Apache Arrow IPC bytes (`MappedBytes`).
    pub fn decode_arrow_bytes(mapped: &MappedBytes) -> Result<Self> {
        let batches = decode_mapped_arrow_batches(mapped, None)?;
        let mut ref_file = String::new();
        let mut positions = BTreeSet::new();
        for batch in batches {
            let files = batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| Error::Cache("invalid DV 'referenced_data_file' col".to_string()))?;
            let pos_col = batch
                .column(1)
                .as_any()
                .downcast_ref::<UInt32Array>()
                .ok_or_else(|| Error::Cache("invalid DV 'deleted_position' col".to_string()))?;
            for row in 0..batch.num_rows() {
                if ref_file.is_empty() {
                    ref_file = files.value(row).to_string();
                }
                positions.insert(pos_col.value(row));
            }
        }
        Ok(Self {
            referenced_data_file: ref_file,
            deleted_positions: positions,
        })
    }
}

/// Iceberg v3 Data File / Deletion Vector entry inside a manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct IcebergDataFile {
    pub content: DataFileContent,
    /// Relative path under the Iceberg table root (e.g. `data/branch=main/hour=2027-01-01-09/part-0001.arrow`).
    pub file_path: String,
    /// Standardized project-wide columnar file format (`"ARROW_IPC"`).
    pub file_format: String,
    /// Partition key-value pairs (e.g. `{"created_at_hour": "2027-01-01-09"}`).
    pub partition: BTreeMap<String, String>,
    pub record_count: u64,
    pub file_size_in_bytes: u64,
    /// Iceberg v3 Row Lineage: starting `_row_id` assigned to rows in this data file.
    #[serde(default)]
    pub first_row_id: Option<u64>,
    /// Iceberg v3 Deletion Vector target data file relative path (when `content == DeletionVector`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub referenced_data_file: Option<String>,
    /// Rich zone-map & bitmap statistics for instant pruning.
    #[serde(default)]
    pub stats: ChunkZoneStats,
}

/// Status of a `ManifestEntry` within an `IcebergManifest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestEntryStatus {
    Existing = 0,
    Added = 1,
    Deleted = 2,
}

/// Single entry inside an `IcebergManifest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ManifestEntry {
    pub status: ManifestEntryStatus,
    pub snapshot_id: i64,
    pub sequence_number: u64,
    pub file_sequence_number: u64,
    pub data_file: IcebergDataFile,
}

/// Iceberg Manifest tracking data files or v3 Deletion Vectors added/existing/deleted in a snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct IcebergManifest {
    pub format_version: i32,
    pub manifest_path: String,
    pub schema_id: i32,
    pub partition_spec_id: i32,
    pub content: DataFileContent,
    pub entries: Vec<ManifestEntry>,
}

/// Entry inside a snapshot's `IcebergManifestList` pointing to one `IcebergManifest` with partition bounds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ManifestListEntry {
    pub manifest_path: String,
    pub manifest_length: u64,
    pub partition_spec_id: i32,
    pub content: DataFileContent,
    pub sequence_number: u64,
    pub min_sequence_number: u64,
    pub added_snapshot_id: i64,
    pub added_files_count: u32,
    pub existing_files_count: u32,
    pub deleted_files_count: u32,
    pub added_rows_count: u64,
    pub min_partition_hour: i32,
    pub max_partition_hour: i32,
    #[serde(default, alias = "min-timestamp-us", alias = "min_timestamp_us")]
    pub min_timestamp_ns: i64,
    #[serde(default, alias = "max-timestamp-us", alias = "max_timestamp_us")]
    pub max_timestamp_ns: i64,
}

/// Snapshot manifest list persisted at `metadata/snap-<id>-<uuid>.manifest-list.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub struct IcebergManifestList {
    pub snapshot_id: i64,
    pub sequence_number: u64,
    pub manifests: Vec<ManifestListEntry>,
}

/// Iceberg named reference type (`branch` or `tag`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SnapshotRefType {
    Branch,
    Tag,
}

impl fmt::Display for SnapshotRefType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Branch => write!(f, "branch"),
            Self::Tag => write!(f, "tag"),
        }
    }
}

/// Named Branch or Tag pointer in `IcebergTableMetadata::refs` with lifecycle retention policies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct IcebergSnapshotRef {
    pub snapshot_id: i64,
    #[serde(rename = "type")]
    pub ref_type: SnapshotRefType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_snapshots_to_keep: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_snapshot_age_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_ref_age_ms: Option<i64>,
}

impl IcebergSnapshotRef {
    /// Creates a mutable `branch` ref pointing at `snapshot_id`.
    pub fn branch(snapshot_id: i64, min_keep: Option<usize>) -> Self {
        Self {
            snapshot_id,
            ref_type: SnapshotRefType::Branch,
            min_snapshots_to_keep: min_keep,
            max_snapshot_age_ms: None,
            max_ref_age_ms: None,
        }
    }

    /// Creates an immutable `tag` ref pointing at `snapshot_id`.
    pub fn tag(snapshot_id: i64) -> Self {
        Self {
            snapshot_id,
            ref_type: SnapshotRefType::Tag,
            min_snapshots_to_keep: None,
            max_snapshot_age_ms: None,
            max_ref_age_ms: None,
        }
    }
}

/// Immutable point-in-time Iceberg v3 snapshot record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct IcebergSnapshot {
    pub snapshot_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_snapshot_id: Option<i64>,
    /// Optional second merge parent when created by `merge_branch`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_parent_snapshot_id: Option<i64>,
    pub sequence_number: u64,
    pub timestamp_ms: i64,
    #[serde(default, alias = "timestamp-us", alias = "timestamp_us")]
    pub timestamp_ns: i64,
    /// Relative path to `metadata/snap-<id>.manifest-list.json`.
    pub manifest_list: String,
    pub summary: BTreeMap<String, String>,
    pub schema_id: i32,
    /// Iceberg v3 Row Lineage: starting `_row_id` for newly added rows in this snapshot.
    pub first_row_id: u64,
    /// Iceberg v3 Row Lineage: count of newly added rows in this snapshot.
    pub added_rows: u64,
}

/// Snapshot history log entry (`snapshot-log`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct SnapshotLogEntry {
    pub timestamp_ms: i64,
    #[serde(default, alias = "timestamp-us", alias = "timestamp_us")]
    pub timestamp_ns: i64,
    pub snapshot_id: i64,
    pub branch: String,
}

/// Metadata file history log entry (`metadata-log`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct MetadataLogEntry {
    pub timestamp_ms: i64,
    pub metadata_file: String,
}

/// Root Apache Iceberg Table Metadata (`format-version: 3`, persisted as `metadata/v<N>.metadata.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct IcebergTableMetadata {
    pub format_version: i32,
    pub table_uuid: String,
    pub location: String,
    pub version_number: u64,
    pub last_sequence_number: u64,
    pub last_updated_ms: i64,
    #[serde(default, alias = "last-updated-us", alias = "last_updated_us")]
    pub last_updated_ns: i64,
    pub last_column_id: i32,
    /// Iceberg v3 Row Lineage counter: monotonically increments by `added_rows` on every snapshot.
    pub next_row_id: u64,
    pub schemas: Vec<IcebergSchema>,
    pub current_schema_id: i32,
    pub partition_specs: Vec<IcebergPartitionSpec>,
    pub default_spec_id: i32,
    pub last_partition_id: i32,
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_snapshot_id: Option<i64>,
    #[serde(default)]
    pub snapshots: Vec<IcebergSnapshot>,
    #[serde(default)]
    pub snapshot_log: Vec<SnapshotLogEntry>,
    #[serde(default)]
    pub metadata_log: Vec<MetadataLogEntry>,
    #[serde(default)]
    pub sort_orders: Vec<IcebergSortOrder>,
    pub default_sort_order_id: i32,
    /// Named Branches & Tags (`"main"` always initialized on table creation or first commit).
    #[serde(default)]
    pub refs: BTreeMap<String, IcebergSnapshotRef>,
}

impl IcebergTableMetadata {
    /// Initializes a fresh Iceberg v3 (`format-version: 3`) table metadata structure
    /// with default **Hourly** partitioning on `timestamp_field_id` and **`Snapshot`** isolation!
    pub fn new_v3(
        location: impl Into<String>,
        arrow_schema: &Arc<Schema>,
        timestamp_field_id: i32,
        hourly_partitioned: bool,
    ) -> Self {
        let pspec = if hourly_partitioned {
            IcebergPartitionSpec::hourly(timestamp_field_id)
        } else {
            IcebergPartitionSpec::unpartitioned()
        };
        Self::new_v3_with_spec_and_props(location, arrow_schema, pspec, BTreeMap::new())
    }

    /// Initializes a fresh Iceberg v3 (`format-version: 3`) table metadata structure with an
    /// explicit [`IcebergPartitionSpec`] and custom table property overrides merged on top of
    /// [`IcebergTableProperties::default`] (`isolation-level = snapshot`).
    pub fn new_v3_with_spec_and_props(
        location: impl Into<String>,
        arrow_schema: &Arc<Schema>,
        partition_spec: IcebergPartitionSpec,
        property_overrides: BTreeMap<String, String>,
    ) -> Self {
        let now_ns = monotonic_now_ns();
        let now_ms = now_ns / NANOS_PER_MILLI;
        let schema = IcebergSchema::from_arrow_schema(0, arrow_schema);
        let last_col = schema.max_field_id();
        let last_pid = partition_spec
            .fields
            .iter()
            .map(|f| f.field_id)
            .max()
            .unwrap_or(1000);
        let default_spec_id = partition_spec.spec_id;

        let mut props = IcebergTableProperties::default().to_default_map();
        for (k, v) in property_overrides {
            props.insert(k, v);
        }

        Self {
            format_version: ICEBERG_FORMAT_VERSION_V3,
            table_uuid: crate::uuid_ext::uuid_v7_now().to_string(),
            location: location.into(),
            version_number: 1,
            last_sequence_number: 0,
            last_updated_ms: now_ms,
            last_updated_ns: now_ns,
            last_column_id: last_col,
            next_row_id: 1,
            schemas: vec![schema],
            current_schema_id: 0,
            partition_specs: vec![partition_spec],
            default_spec_id,
            last_partition_id: last_pid,
            properties: props,
            current_snapshot_id: None,
            snapshots: Vec::new(),
            snapshot_log: Vec::new(),
            metadata_log: Vec::new(),
            sort_orders: vec![IcebergSortOrder {
                order_id: 0,
                fields: vec!["created_at_ns DESC".to_string(), "importance DESC".to_string()],
            }],
            default_sort_order_id: 0,
            refs: BTreeMap::new(),
        }
    }

    /// Parses effective typed [`IcebergTableProperties`] from `self.properties`.
    pub fn effective_properties(&self) -> IcebergTableProperties {
        IcebergTableProperties::from_map(&self.properties)
    }

    /// Returns the active [`IcebergPartitionSpec`] corresponding to `self.default_spec_id`.
    pub fn active_partition_spec(&self) -> IcebergPartitionSpec {
        self.partition_specs
            .iter()
            .find(|s| s.spec_id == self.default_spec_id)
            .or_else(|| self.partition_specs.last())
            .cloned()
            .unwrap_or_else(IcebergPartitionSpec::unpartitioned)
    }

    /// Returns the active [`IcebergSchema`] corresponding to `self.current_schema_id`.
    pub fn active_iceberg_schema(&self) -> Option<&IcebergSchema> {
        self.schemas
            .iter()
            .find(|s| s.schema_id == self.current_schema_id)
            .or_else(|| self.schemas.last())
    }

    /// Looks up a snapshot by ID.
    pub fn snapshot(&self, snapshot_id: i64) -> Option<&IcebergSnapshot> {
        self.snapshots.iter().find(|s| s.snapshot_id == snapshot_id)
    }

    /// Resolves the tip `snapshot_id` of `branch_or_tag` (returning `None` if the branch exists or is `"main"` on an empty table).
    pub fn ref_snapshot_id(&self, branch_or_tag: &str) -> Option<i64> {
        if let Some(r) = self.refs.get(branch_or_tag) {
            if r.snapshot_id > 0 {
                return Some(r.snapshot_id);
            }
            return None;
        }
        if branch_or_tag == MAIN_BRANCH {
            return self.current_snapshot_id;
        }
        None
    }

    /// Walks parent links from `tip_snapshot_id` backward, returning the ordered lineage `[tip, parent, ...]`.
    pub fn snapshot_ancestry(&self, tip_snapshot_id: i64) -> Vec<i64> {
        let mut chain = Vec::new();
        let mut visited = BTreeSet::new();
        let mut curr = Some(tip_snapshot_id);
        while let Some(id) = curr {
            if !visited.insert(id) {
                break;
            }
            chain.push(id);
            curr = self.snapshot(id).and_then(|s| s.parent_snapshot_id);
        }
        chain
    }

    /// Finds the snapshot on `branch` active at or before `as_of_timestamp_ns` (time-travel!).
    pub fn snapshot_as_of(&self, branch: &str, as_of_timestamp_ns: i64) -> Option<i64> {
        let target_ns = normalize_to_nanos(as_of_timestamp_ns);
        let tip = self.ref_snapshot_id(branch)?;
        for id in self.snapshot_ancestry(tip) {
            if let Some(snap) = self.snapshot(id) {
                if normalize_to_nanos(snap.timestamp_ns) <= target_ns {
                    return Some(id);
                }
            }
        }
        None
    }

    /// Returns the active Arrow `Schema` for `current_schema_id`.
    pub fn active_arrow_schema(&self) -> Option<Arc<Schema>> {
        self.active_iceberg_schema().map(IcebergSchema::to_arrow_schema)
    }
}
