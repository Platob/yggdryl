//! Custom `yggdryl` DuckDB 2.0 Extension (`BaseDuckDbExtension`, `YggdrylDuckDbExtension`,
//! `YggdrylDuckDb` Hardware-Tuned SQL Engine, Zero-Copy `VTab` Table Functions with Projection
//! Pushdown, and Vectorized `VArrowScalar` Arrow UDFs).
//!
//! Shares the **exact same `arrow@60` crate types** as `yggdryl` core — zero duplicate Arrow
//! crates and zero FFI copies when registering or streaming Arrow `RecordBatch`es!

pub mod engine;
pub mod vscalar;
pub mod vtab;

use std::future::Future;
use std::sync::{Arc, LazyLock};

use arrow_array::{Array, ArrayRef, RecordBatch, RecordBatchOptions, TimestampNanosecondArray, new_null_array};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use duckdb::Connection;
use duckdb::vtab::arrow::ArrowVTab;

use crate::error::{Error, Result};

pub use engine::{DuckDbEngineConfig, YggdrylDuckDb, rewrite_yggdryl_sql_uris};
pub use vscalar::{
    YggdrylMediaTypeScalar, YggdrylNowNsScalar, YggdrylUriCanonicalScalar, YggdrylUriExtScalar,
    YggdrylUriSchemeScalar, YggdrylUuidEventScalar, YggdrylUuidTsNsScalar, YggdrylUuidV7Scalar,
    YggdrylVariantGetScalar, YggdrylXxh3_64Scalar, YggdrylXxh3_128Scalar, YggdrylXxh64Scalar,
};
pub use vtab::{YggdrylGlobVTab, YggdrylIcebergVTab, YggdrylLsVTab, YggdrylScanVTab};

/// Domain-owned `Base*` contract for modular DuckDB extensions in Yggdryl.
pub trait BaseDuckDbExtension: Send + Sync {
    /// Canonical extension identifier (`"yggdryl"`).
    fn name(&self) -> &'static str;

    /// Installs all table functions (`VTab`) and vectorized Arrow scalar functions (`VArrowScalar`)
    /// onto an open [`duckdb::Connection`].
    fn register(&self, conn: &Connection) -> Result<()>;
}

/// Official built-in `yggdryl` DuckDB 2.0 extension registering:
/// - Table functions (`VTab` with projection pushdown & bounded-memory streaming):
///   - `yggdryl_arrow(token)` (zero-copy in-memory `ArrowBatchRegistration`)
///   - `yggdryl_scan(uri [, branch := '...'])` & `read_table(uri)` (any Yggdryl `URI`, `.xlsx`/`.xlsm`, `#Sheet2`, `.gz`/`.zst`/`.lz4`, `.zip#entry`, `mem://`, `iceberg://`, `s3://`, folder, or `.avro`)
///   - `yggdryl_iceberg(uri [, branch := 'main', snapshot_id := ..., as_of_ns := ...])` (Apache Iceberg v3 with branch & time-travel)
///   - `yggdryl_ls(uri [, recursive := false])` (virtual & physical directory listing across disk, S3, RAM & `.zip#`)
///   - `yggdryl_glob(uri, pattern)` (globbed file discovery across disk, S3, RAM & `.zip#`)
/// - Vectorized Arrow scalar functions (`VArrowScalar` / `VScalar`):
///   - `yggdryl_uri_canonical(uri)`, `yggdryl_uri_scheme(uri)`, `yggdryl_uri_ext(uri)`, `yggdryl_media_type(uri)`
///   - `yggdryl_variant_get(payload, path)`
///   - `yggdryl_now_ns()`
///   - `yggdryl_uuid_v7()` / `uuid_v7()`
///   - `yggdryl_uuid_event(ts_ns, [domain,] payload)` / `uuid_event(...)`
///   - `yggdryl_uuid_ts_ns(uuid)` / `uuid_ts_ns(uuid)`
///   - `yggdryl_xxh3_64(payload)` / `xxh3_64(payload)`
///   - `yggdryl_xxh3_128(payload)` / `xxh3_128(payload)`
///   - `yggdryl_xxh64(payload [, seed])` / `xxh64(payload [, seed])`
#[derive(Debug, Clone, Copy, Default)]
pub struct YggdrylDuckDbExtension;

impl BaseDuckDbExtension for YggdrylDuckDbExtension {
    fn name(&self) -> &'static str {
        "yggdryl"
    }

    fn register(&self, conn: &Connection) -> Result<()> {
        conn.register_table_function::<ArrowVTab>("yggdryl_arrow")?;
        conn.register_table_function::<YggdrylScanVTab>("yggdryl_scan")?;
        let _ = conn.register_table_function::<YggdrylScanVTab>("read_table");
        conn.register_table_function::<YggdrylIcebergVTab>("yggdryl_iceberg")?;
        conn.register_table_function::<YggdrylLsVTab>("yggdryl_ls")?;
        conn.register_table_function::<YggdrylGlobVTab>("yggdryl_glob")?;

        conn.register_scalar_function::<YggdrylUriCanonicalScalar>("yggdryl_uri_canonical")?;
        conn.register_scalar_function::<YggdrylUriSchemeScalar>("yggdryl_uri_scheme")?;
        conn.register_scalar_function::<YggdrylUriExtScalar>("yggdryl_uri_ext")?;
        conn.register_scalar_function::<YggdrylMediaTypeScalar>("yggdryl_media_type")?;
        conn.register_scalar_function::<YggdrylVariantGetScalar>("yggdryl_variant_get")?;
        conn.register_scalar_function::<YggdrylNowNsScalar>("yggdryl_now_ns")?;
        conn.register_scalar_function::<YggdrylUuidV7Scalar>("yggdryl_uuid_v7")?;
        conn.register_scalar_function::<YggdrylUuidEventScalar>("yggdryl_uuid_event")?;
        conn.register_scalar_function::<YggdrylUuidTsNsScalar>("yggdryl_uuid_ts_ns")?;
        conn.register_scalar_function::<YggdrylXxh3_64Scalar>("yggdryl_xxh3_64")?;
        conn.register_scalar_function::<YggdrylXxh3_128Scalar>("yggdryl_xxh3_128")?;
        conn.register_scalar_function::<YggdrylXxh64Scalar>("yggdryl_xxh64")?;

        // Best-effort short convenience aliases (skipped silently if already registered)
        let _ = conn.register_scalar_function::<YggdrylXxh3_64Scalar>("xxh3_64");
        let _ = conn.register_scalar_function::<YggdrylXxh3_128Scalar>("xxh3_128");
        let _ = conn.register_scalar_function::<YggdrylXxh64Scalar>("xxh64");
        let _ = conn.register_scalar_function::<YggdrylUuidV7Scalar>("uuid_v7");
        let _ = conn.register_scalar_function::<YggdrylUuidEventScalar>("uuid_event");
        let _ = conn.register_scalar_function::<YggdrylUuidTsNsScalar>("uuid_ts_ns");
        Ok(())
    }
}

/// Convenience helper registering the complete [`YggdrylDuckDbExtension`] onto `conn`.
pub fn register_yggdryl_extension(conn: &Connection) -> Result<()> {
    YggdrylDuckDbExtension.register(conn)
}

/// Dedicated background Tokio runtime for executing async Yggdryl `URI` / `Table` I/O inside
/// DuckDB's synchronous C++ `VTab` callbacks safely — works identically whether the caller is on a
/// plain OS thread, a current-thread `#[tokio::test]` runtime, or a multi-threaded Tokio worker!
pub(crate) static DUCKDB_ASYNC_RT: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("yggdryl-duckdb-io")
        .build()
        .expect("failed to initialize yggdryl-duckdb-io Tokio runtime")
});

pub(crate) fn run_async_for_duckdb<F, T>(fut: F) -> Result<T>
where
    F: Future<Output = Result<T>> + Send,
    T: Send,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|s| {
            s.spawn(|| DUCKDB_ASYNC_RT.block_on(fut))
                .join()
                .map_err(|_| Error::Engine("DuckDB async I/O bridge thread panicked".to_string()))?
        })
    } else {
        DUCKDB_ASYNC_RT.block_on(fut)
    }
}

/// Prepares an Arrow `Schema` for DuckDB `VTab` binding:
/// - Maps `Timestamp(TimeUnit::Nanosecond, Some(_))` -> `Timestamp(TimeUnit::Nanosecond, None)` so
///   DuckDB binds **`TIMESTAMP_NS` (full 64-bit nanosecond precision, zero-copy `i64` buffer)** rather
///   than truncating to microsecond `TIMESTAMPTZ`!
/// - Maps untyped `DataType::Null` columns to nullable `DataType::Utf8` so DuckDB never rejects empty schemas.
/// - Automatically falls back any Arrow `DataType` not natively mapped by `duckdb-rs` (such as
///   `DataType::FixedSizeBinary(16)` `arrow.uuid`) to `DataType::Utf8` (formatted 36-char UUID strings).
pub(crate) fn prepare_schema_for_duckdb(schema: &Schema) -> Arc<Schema> {
    let fields: Vec<Field> = schema
        .fields()
        .iter()
        .map(|f| prepare_field_for_duckdb(f.as_ref()))
        .collect();
    Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()))
}

pub(crate) fn prepare_field_for_duckdb(field: &Field) -> Field {
    let new_dt = match field.data_type() {
        DataType::Null => DataType::Utf8,
        DataType::Timestamp(TimeUnit::Nanosecond, Some(_)) => {
            DataType::Timestamp(TimeUnit::Nanosecond, None)
        }
        DataType::List(inner) => {
            DataType::List(Arc::new(prepare_field_for_duckdb(inner.as_ref())))
        }
        DataType::FixedSizeList(inner, size) => {
            DataType::FixedSizeList(Arc::new(prepare_field_for_duckdb(inner.as_ref())), *size)
        }
        DataType::Struct(sub_fields) => {
            let mapped: Vec<Field> = sub_fields
                .iter()
                .map(|sf| prepare_field_for_duckdb(sf.as_ref()))
                .collect();
            DataType::Struct(mapped.into())
        }
        other => other.clone(),
    };
    let candidate =
        Field::new(field.name(), new_dt, field.is_nullable()).with_metadata(field.metadata().clone());
    if duckdb::vtab::arrow::to_duckdb_logical_type_for_field(&candidate).is_err() {
        let mut clean_meta = field.metadata().clone();
        clean_meta.remove("ARROW:extension:name");
        clean_meta.remove("ARROW:extension:metadata");
        Field::new(field.name(), DataType::Utf8, field.is_nullable()).with_metadata(clean_meta)
    } else {
        candidate
    }
}

/// Zero-copy reinterpretation of a `RecordBatch` to match [`prepare_schema_for_duckdb`]:
/// strips the timezone tag from `TimestampNanosecondArray` in O(1) without copying the `i64` buffer!
pub(crate) fn prepare_batch_for_duckdb(batch: &RecordBatch) -> Result<RecordBatch> {
    let target_schema = prepare_schema_for_duckdb(batch.schema().as_ref());
    if batch.schema().as_ref() == target_schema.as_ref() {
        return Ok(batch.clone());
    }
    let nrows = batch.num_rows();
    let mut cols: Vec<ArrayRef> = Vec::with_capacity(batch.num_columns());
    for (idx, tf) in target_schema.fields().iter().enumerate() {
        let src = batch.column(idx);
        if src.data_type() == tf.data_type() {
            cols.push(Arc::clone(src));
        } else if matches!(src.data_type(), DataType::Null) {
            cols.push(new_null_array(&DataType::Utf8, nrows));
        } else if let Some(ts) = src.as_any().downcast_ref::<TimestampNanosecondArray>() {
            // Zero-copy timezone tag strip preserving exact 64-bit nanosecond `Buffer`!
            cols.push(Arc::new(ts.clone().with_timezone_opt(None::<Arc<str>>)));
        } else {
            cols.push(crate::expr::cast_array_flexible_with_field(
                src,
                tf.data_type(),
                Some(tf.as_ref()),
                Some(batch.schema().field(idx)),
            )?);
        }
    }
    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(nrows));
    RecordBatch::try_new_with_options(target_schema, cols, &opts)
        .map_err(|e| Error::Engine(format!("prepare_batch_for_duckdb failed: {e}")))
}
