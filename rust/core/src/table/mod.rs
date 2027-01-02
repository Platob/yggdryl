//! Generic Structured Data Table Abstraction (`BaseTable` trait & `Table` enum).
//!
//! Unifies 9 structured storage backends across both **single-file** and **multi-part folder** layouts:
//! 1. **Apache Arrow IPC** ([`ArrowIpcTable`] — `.arrow` / `.ipc` file & folder)
//! 2. **Apache Iceberg v3** ([`IcebergFormatTable`] — hourly-partitioned `IcebergTable` v3)
//! 3. **Auto-Spill Mmap DRAM** ([`DramTable`] — `DramPool` RAM + OS `mmap` disk spilling & promotion)
//! 4. **Apache Parquet** ([`ParquetTable`] — `.parquet` file & folder with `ProjectionMask` pushdown)
//! 5. **JSON Array** ([`JsonTable`] — `.json` file & folder)
//! 6. **JSON Lines** ([`JsonLinesTable`] — `.jsonl` / `.ndjson` streaming file & folder)
//! 7. **CSV** ([`CsvTable`] — `.csv` file & folder)
//! 8. **TSV** ([`TsvTable`] — `.tsv` file & folder)
//! 9. **Apache Avro** ([`AvroTable`] — `Obj\x01` `.avro` file & folder).
//!
//! Every `BaseTable` / `Table` natively supports:
//! - Full Apache Arrow `Schema` & `Field` metadata preservation
//! - Streamed Arrow reads & writes (`read_arrow_stream`, `write_arrow_stream`)
//! - **Optimistic error-driven auto-create** (zero preflight `exists()` calls; auto-creates parent folders)
//! - **Auto-cast on write** (`auto_cast: true`) & **auto-add columns schema evolution** (`auto_add_columns: true`)
//! - Transparent compatibility with [`Expression`] & SQL queries (`query_stream`, `query_sql`, `update_where`, `delete_where`).

pub mod arrow_io;
pub mod avro;
pub mod display;
pub mod dram_table;
pub mod excel;
pub mod formats;
pub mod io_modes;
pub mod ipc_wire;
pub mod options;
pub mod parallel;
pub mod schema_ops;
pub mod typed_iter;

use std::sync::Arc;

pub use arrow_array::RecordBatch;
use arrow_schema::Schema;
use async_trait::async_trait;
use futures_util::{StreamExt, stream};

use crate::error::{Error, Result};
use crate::expr::Expression;
use crate::hardware::SystemProbe;
use crate::iceberg::{IcebergConfig, IcebergTable};
use crate::memory::{DramConfig, DramPool, RecordBatchStream};
use crate::uri::{BaseURI, URI};

pub use arrow_io::{GenericArrowReader, sniff_table_format_from_bytes};
pub use avro::{decode_avro_bytes_to_batches, encode_batches_to_avro_bytes, read_avro_schema};
pub use display::{
    ArrowDisplay, DisplayOptions, DisplayStyle, concise_arrow_type_label, format_arrow_cell,
};
pub use dram_table::DramTable;
pub use excel::{
    EXCEL_EMBEDDED_ARROW_SCHEMA_PATH, clean_excel_storage_uri, decode_excel_batches,
    decode_excel_bytes_to_batches, encode_batches_to_excel_bytes, encode_excel_batches,
    excel_serial_to_timestamp_ns, list_excel_sheets, read_excel_schema,
    resolve_excel_sheet_from_uri, timestamp_ns_to_excel_serial,
};
pub use formats::{
    ArrowIpcTable, AvroTable, CsvTable, ExcelTable, IcebergFormatTable, JsonLinesTable, JsonTable,
    ParquetTable, TsvTable, UriFormatEngine, is_not_found_error,
};
pub use io_modes::{
    CompositeRowKey, ExistingPartMergeOutcome, MergeByPlanner, build_overwrite_range_predicate,
    deduplicate_batches_by, extract_batch_composite_keys, filter_incoming_for_append_by,
    prepare_read_options_for_by, require_by_selector_for_mode, resolve_by_columns,
    wrap_stream_with_read_by_dedup,
};
pub use ipc_wire::{
    AdaptiveArrowIpc, ArrowIpcWireOptions, ArrowWireEnvelope, IpcWireCodec, SharedArrowBatches,
    encode_inline_arrow_ipc_auto, is_arrow_a2a_payload,
};
pub use options::{
    ByKeepStrategy, BySelector, FormatReadOptions, FormatWriteOptions, TableCompression,
    TableFormat, TableReadOptions, TableStats, TableWriteOptions, TableWriteReport, WriteMode,
};
pub use parallel::{
    AdaptiveComputeBudget, ExternalArrowSorter, SpilledRunHandle,
    compute_embedding_cosine_similarity_adaptive, estimate_batch_memory_bytes,
    global_spill_dram_pool, sort_batches_parallel_in_memory,
};
pub use schema_ops::{
    SchemaAlignmentResult, align_existing_batch_to_schema, cast_column_smart,
    cast_column_smart_with_field, coalesce_nulls_for_field, compact_batch_schema_metadata_65kb,
    compact_schema_metadata_65kb, compact_schema_metadata_with_budget, create_missing_column_fill,
    delete_record_batch_where, deserialize_arrow_schema_json, evolve_and_align_batch,
    resolve_column_index, resolve_fields_slice_index, resolve_projection_indices,
    resolve_struct_field_index, schema_total_metadata_bytes, serialize_arrow_schema_json,
    to_snake_case, update_record_batch_where, upgrade_batch_timestamps_to_ns,
    upgrade_schema_timestamps_to_ns,
};
pub use typed_iter::{
    ArrowBatchExt, ArrowBatchesExt, BaseArrowRecord, BatchTypedIter, TableIterator, TableStream,
    deserialize_batch_as, deserialize_row_as, infer_arrow_schema_for_type,
    optimize_read_options_for_type,
};

/// Generic abstract behavior contract for structured columnar & row-oriented data tables.
#[async_trait]
pub trait BaseTable: Send + Sync {
    /// Storage backend / wire format of this table.
    fn format(&self) -> TableFormat;

    /// Canonical `URI` addressing this table (file, folder, `iceberg://`, `mem://`, `s3://`, ...).
    fn uri(&self) -> &URI;

    /// Resolves the table's current Apache Arrow `Schema` (including all `Schema` and `Field` metadata).
    async fn schema(&self) -> Result<Arc<Schema>>;

    /// Computes live storage & row/file statistics for this table.
    async fn stats(&self) -> Result<TableStats>;

    /// Streams Arrow `RecordBatch`es with format-specialized options, column projection, predicate
    /// pushdown, and centralized Arrow `Schema` / `Field` statistics metadata collection.
    async fn read_arrow_stream(&self, options: &TableReadOptions) -> Result<RecordBatchStream>;

    /// Streams Arrow `RecordBatch`es into the table with optimistic auto-create, auto-cast, and
    /// auto-add-columns schema evolution.
    async fn write_arrow_stream(
        &self,
        input: RecordBatchStream,
        options: &TableWriteOptions,
    ) -> Result<TableWriteReport>;

    /// Vectorized row-level `UPDATE ... SET col = expr WHERE filter`, returning number of updated rows.
    async fn update_where(
        &self,
        filter: &Expression,
        assignments: &[(String, Expression)],
    ) -> Result<u64>;

    /// Vectorized row-level `DELETE FROM ... WHERE filter`, returning number of deleted rows.
    async fn delete_where(&self, filter: &Expression) -> Result<u64>;

    /// Executes any relational SQL or filter [`Expression`] (`Select`, `Filter`, `Group`, `View`,
    /// `Project`, `Sort`, `Limit`) directly against this table as a streamed [`RecordBatchStream`]!
    async fn query_stream(&self, expr: &Expression) -> Result<RecordBatchStream>;

    /// Compacts multi-part folder / DRAM / Iceberg chunks into optimal `target_chunk_rows` files.
    async fn compact(&self, target_chunk_rows: usize) -> Result<usize>;

    /// Convenience helper collecting all non-empty `RecordBatch`es from [`Self::read_arrow_stream`].
    /// Yields an empty `Vec` when the table or its parent holder does not exist (`NotFound`).
    async fn read_batches(&self, options: &TableReadOptions) -> Result<Vec<RecordBatch>> {
        let mut st = match self.read_arrow_stream(options).await {
            Ok(s) => s,
            Err(e) if is_not_found_error(&e) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        while let Some(item) = st.next().await {
            match item {
                Ok(b) => {
                    if b.num_rows() > 0 {
                        out.push(b);
                    }
                }
                Err(e) if is_not_found_error(&e) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// Streams typed `T` instances asynchronously with automatic Arrow `Schema` inference,
    /// projection pushdown, 3-pass column resolution, nested auto-casting, and empty output on `NotFound`.
    async fn stream_as<T>(&self, options: &TableReadOptions) -> Result<TableStream<T>>
    where
        Self: Sized,
        T: BaseArrowRecord,
    {
        TableStream::<T>::from_table(self, options).await
    }

    /// Collects all typed `T` instances from this table into `Vec<T>` (yielding empty `Vec` on `NotFound`).
    async fn read_vec_as<T>(&self, options: &TableReadOptions) -> Result<Vec<T>>
    where
        Self: Sized,
        T: BaseArrowRecord,
    {
        TableStream::<T>::from_table(self, options)
            .await?
            .collect_vec()
            .await
    }

    /// Convenience helper writing a slice of in-memory `RecordBatch`es via [`Self::write_arrow_stream`].
    async fn write_batches(
        &self,
        batches: Vec<RecordBatch>,
        options: &TableWriteOptions,
    ) -> Result<TableWriteReport> {
        let st: RecordBatchStream = Box::pin(stream::iter(batches.into_iter().map(Ok)));
        self.write_arrow_stream(st, options).await
    }

    /// Idempotent insert-new-only by `by` key selector ([`WriteMode::AppendBy`]).
    async fn append_by(
        &self,
        batches: Vec<RecordBatch>,
        by: impl Into<BySelector> + Send,
    ) -> Result<TableWriteReport>
    where
        Self: Sized,
    {
        let opts = TableWriteOptions::append_by(by);
        self.write_batches(batches, &opts).await
    }

    /// Keyed upsert / merge by `by` key selector ([`WriteMode::MergeBy`]), preserving unmentioned columns.
    async fn merge_by(
        &self,
        batches: Vec<RecordBatch>,
        by: impl Into<BySelector> + Send,
    ) -> Result<TableWriteReport>
    where
        Self: Sized,
    {
        let opts = TableWriteOptions::merge_by(by);
        self.write_batches(batches, &opts).await
    }

    /// Dynamic or explicit range overwrite by `by` selector ([`WriteMode::OverwriteRange`]).
    async fn overwrite_range(
        &self,
        batches: Vec<RecordBatch>,
        by: impl Into<BySelector> + Send,
    ) -> Result<TableWriteReport>
    where
        Self: Sized,
    {
        let opts = TableWriteOptions::overwrite_range(by);
        self.write_batches(batches, &opts).await
    }

    /// Executes `expr` via [`Self::query_stream`] and collects all non-empty output `RecordBatch`es.
    async fn query_batches(&self, expr: &Expression) -> Result<Vec<RecordBatch>> {
        let mut st = match self.query_stream(expr).await {
            Ok(s) => s,
            Err(e) if is_not_found_error(&e) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        while let Some(item) = st.next().await {
            let b = item?;
            if b.num_rows() > 0 {
                out.push(b);
            }
        }
        Ok(out)
    }

    /// Parses a SQL / eval string into an [`Expression`] when pushed-down storage pruning applies,
    /// and automatically accelerates full analytical SQL (`WITH`, `JOIN`, `OVER (...)`, `WINDOW`,
    /// `PIVOT`, `QUALIFY`, `UNION`, DuckDB functions, etc.) through [`crate::duckdb_ext::YggdrylDuckDb`]!
    #[cfg(not(target_arch = "wasm32"))]
    async fn query_sql(&self, sql: &str) -> Result<RecordBatchStream> {
        if !crate::duckdb_ext::engine::sql_prefers_duckdb_engine(sql) {
            if let Ok(expr) = Expression::parse(sql) {
                return self.query_stream(&expr).await;
            }
        }
        let batches = self.query_duckdb(sql, "tbl").await?;
        Ok(Box::pin(stream::iter(batches.into_iter().map(Ok))))
    }

    /// Parses a SQL / eval string into an [`Expression`] and executes it directly over Arrow streams on WebAssembly.
    #[cfg(target_arch = "wasm32")]
    async fn query_sql(&self, sql: &str) -> Result<RecordBatchStream> {
        let expr = Expression::parse_sql(sql).or_else(|_| Expression::parse(sql))?;
        self.query_stream(&expr).await
    }

    /// Executes full DuckDB 2.0 SQL over this table (binding `self` zero-copy under `table_alias`
    /// AS WELL AS `"tbl"` and `"self"` so `SELECT ... FROM tbl` or `FROM <table_alias>` works seamlessly!).
    #[cfg(not(target_arch = "wasm32"))]
    async fn query_duckdb(&self, sql: &str, table_alias: &str) -> Result<Vec<RecordBatch>> {
        let mut batches = self
            .read_batches(&TableReadOptions {
                collect_stats: false,
                batch_size: 4096,
                ..Default::default()
            })
            .await?;
        if batches.is_empty() {
            if let Ok(sch) = self.schema().await {
                if !sch.fields().is_empty() {
                    batches.push(RecordBatch::new_empty(sch));
                }
            }
        }
        let engine = crate::duckdb_ext::YggdrylDuckDb::global()?;
        let mut bindings: Vec<(&str, &[RecordBatch])> = vec![("tbl", &batches)];
        if !table_alias.is_empty() && !table_alias.eq_ignore_ascii_case("tbl") {
            bindings.push((table_alias, &batches));
        }
        // Also bind the URI stem (e.g. `sales.csv.gz` -> `"sales"`) so `SELECT * FROM sales` works with 0 config!
        let eff = self.uri().effective_target_path();
        let (stripped, _) = crate::compression::strip_compression_extension(&eff);
        let base = stripped
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("");
        let stem = base.split('.').next().unwrap_or("").trim();
        if !stem.is_empty()
            && !stem.eq_ignore_ascii_case("tbl")
            && !stem.eq_ignore_ascii_case(table_alias)
            && stem.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            bindings.push((stem, &batches));
        }
        engine.query_with_registered_batches(sql, &bindings)
    }

    /// Parses a SQL / eval string and collects all output `RecordBatch`es (preserving a 0-row schema batch if 0 rows matched).
    async fn query_sql_batches(&self, sql: &str) -> Result<Vec<RecordBatch>> {
        let mut st = self.query_sql(sql).await?;
        let mut out = Vec::new();
        let mut empty_batch_opt: Option<RecordBatch> = None;
        while let Some(item) = st.next().await {
            let b = item?;
            if b.num_rows() > 0 {
                out.push(b);
            } else if empty_batch_opt.is_none() && b.num_columns() > 0 {
                empty_batch_opt = Some(b);
            }
        }
        if out.is_empty() {
            if let Some(eb) = empty_batch_opt {
                out.push(eb);
            }
        }
        Ok(out)
    }

    /// Returns exact live row count of this table (using fast stats metadata when available).
    async fn count_rows(&self) -> Result<u64> {
        if let Ok(st) = self.stats().await {
            if let Some(rc) = st.row_count {
                return Ok(rc);
            }
        }
        let batches = self.read_batches(&TableReadOptions::default()).await?;
        Ok(batches.iter().map(|b| b.num_rows() as u64).sum())
    }
}

macro_rules! impl_base_table_for_uri_wrapper {
    ($ty:ty, $fmt:expr) => {
        #[async_trait]
        impl BaseTable for $ty {
            fn format(&self) -> TableFormat {
                $fmt
            }

            fn uri(&self) -> &URI {
                self.engine.uri()
            }

            async fn schema(&self) -> Result<Arc<Schema>> {
                self.engine.schema().await
            }

            async fn stats(&self) -> Result<TableStats> {
                self.engine.stats().await
            }

            async fn read_arrow_stream(
                &self,
                options: &TableReadOptions,
            ) -> Result<RecordBatchStream> {
                self.engine.read_arrow_stream(options).await
            }

            async fn write_arrow_stream(
                &self,
                input: RecordBatchStream,
                options: &TableWriteOptions,
            ) -> Result<TableWriteReport> {
                self.engine.write_arrow_stream(input, options).await
            }

            async fn update_where(
                &self,
                filter: &Expression,
                assignments: &[(String, Expression)],
            ) -> Result<u64> {
                self.engine.update_where(filter, assignments).await
            }

            async fn delete_where(&self, filter: &Expression) -> Result<u64> {
                self.engine.delete_where(filter).await
            }

            async fn query_stream(&self, expr: &Expression) -> Result<RecordBatchStream> {
                self.engine.query_stream(expr).await
            }

            async fn compact(&self, target_chunk_rows: usize) -> Result<usize> {
                self.engine.compact(target_chunk_rows).await
            }
        }
    };
}

impl_base_table_for_uri_wrapper!(ArrowIpcTable, TableFormat::ArrowIpc);
impl_base_table_for_uri_wrapper!(ParquetTable, TableFormat::Parquet);
impl_base_table_for_uri_wrapper!(JsonTable, TableFormat::Json);
impl_base_table_for_uri_wrapper!(JsonLinesTable, TableFormat::JsonLines);
impl_base_table_for_uri_wrapper!(CsvTable, TableFormat::Csv);
impl_base_table_for_uri_wrapper!(TsvTable, TableFormat::Tsv);
impl_base_table_for_uri_wrapper!(AvroTable, TableFormat::Avro);
impl_base_table_for_uri_wrapper!(ExcelTable, TableFormat::Excel);

#[async_trait]
impl BaseTable for DramTable {
    fn format(&self) -> TableFormat {
        TableFormat::Dram
    }

    fn uri(&self) -> &URI {
        DramTable::uri(self)
    }

    async fn schema(&self) -> Result<Arc<Schema>> {
        DramTable::schema(self).await
    }

    async fn stats(&self) -> Result<TableStats> {
        DramTable::stats(self).await
    }

    async fn read_arrow_stream(&self, options: &TableReadOptions) -> Result<RecordBatchStream> {
        DramTable::read_arrow_stream(self, options).await
    }

    async fn write_arrow_stream(
        &self,
        input: RecordBatchStream,
        options: &TableWriteOptions,
    ) -> Result<TableWriteReport> {
        DramTable::write_arrow_stream(self, input, options).await
    }

    async fn update_where(
        &self,
        filter: &Expression,
        assignments: &[(String, Expression)],
    ) -> Result<u64> {
        DramTable::update_where(self, filter, assignments).await
    }

    async fn delete_where(&self, filter: &Expression) -> Result<u64> {
        DramTable::delete_where(self, filter).await
    }

    async fn query_stream(&self, expr: &Expression) -> Result<RecordBatchStream> {
        DramTable::query_stream(self, expr).await
    }

    async fn compact(&self, target_chunk_rows: usize) -> Result<usize> {
        DramTable::compact(self, target_chunk_rows).await
    }
}

#[async_trait]
impl BaseTable for IcebergFormatTable {
    fn format(&self) -> TableFormat {
        TableFormat::Iceberg
    }

    fn uri(&self) -> &URI {
        IcebergFormatTable::uri(self)
    }

    async fn schema(&self) -> Result<Arc<Schema>> {
        IcebergFormatTable::schema(self).await
    }

    async fn stats(&self) -> Result<TableStats> {
        IcebergFormatTable::stats(self).await
    }

    async fn read_arrow_stream(&self, options: &TableReadOptions) -> Result<RecordBatchStream> {
        IcebergFormatTable::read_arrow_stream(self, options).await
    }

    async fn write_arrow_stream(
        &self,
        input: RecordBatchStream,
        options: &TableWriteOptions,
    ) -> Result<TableWriteReport> {
        IcebergFormatTable::write_arrow_stream(self, input, options).await
    }

    async fn update_where(
        &self,
        filter: &Expression,
        assignments: &[(String, Expression)],
    ) -> Result<u64> {
        IcebergFormatTable::update_where(self, filter, assignments).await
    }

    async fn delete_where(&self, filter: &Expression) -> Result<u64> {
        IcebergFormatTable::delete_where(self, filter).await
    }

    async fn query_stream(&self, expr: &Expression) -> Result<RecordBatchStream> {
        IcebergFormatTable::query_stream(self, expr).await
    }

    async fn compact(&self, _target_chunk_rows: usize) -> Result<usize> {
        IcebergFormatTable::compact(self).await
    }
}

/// Unified polymorphic `Table` enum dispatching across all 10 structured table backends without
/// dynamic vtable allocation overhead while implementing [`BaseTable`].
#[derive(Debug, Clone)]
pub enum Table {
    ArrowIpc(ArrowIpcTable),
    Iceberg(Box<IcebergFormatTable>),
    Dram(DramTable),
    Parquet(ParquetTable),
    Json(JsonTable),
    JsonLines(JsonLinesTable),
    Csv(CsvTable),
    Tsv(TsvTable),
    Avro(AvroTable),
    Excel(ExcelTable),
}

impl Table {
    /// Opens a `Table` by inferring [`TableFormat`] from `uri` (or inspecting an existing folder's
    /// contents / `metadata/version-hint.text` only when the URI has no extension!).
    pub async fn open<U>(uri: U) -> Result<Self>
    where
        U: TryInto<URI>,
        Error: From<U::Error>,
    {
        let u: URI = uri.try_into().map_err(Error::from)?;
        Self::open_uri(u).await
    }

    /// Non-generic [`Table::open`] taking an already-parsed [`URI`].
    pub async fn open_uri(mut u: URI) -> Result<Self> {
        if let Some(fmt) = TableFormat::detect_from_uri(&u) {
            return Self::open_with_format(u, fmt);
        }

        // Bare `.zip` archive without `#fragment` or `?entry=`: inspect archive root entries
        // (and disambiguate OOXML Excel `.xlsx`/`.xlsm` workbooks renamed to `.zip`!).
        if crate::compression::ZipUriSpec::parse_from_uri(&u)?.is_none() {
            if let Some(root_spec) = crate::compression::ZipUriSpec::from_archive_root(&u)? {
                if let Ok(raw) = root_spec.archive_uri.read_bytes().await {
                    if crate::media::is_ooxml_excel_zip_bytes(&raw) {
                        return Self::open_file(u, TableFormat::Excel);
                    }
                }
                let mut found_files = Vec::new();
                if let Ok(mut st) = crate::compression::zip_list_entries(&root_spec, true).await {
                    while let Some(Ok(child)) = st.next().await {
                        let ep = child.effective_target_path();
                        let base = ep.rsplit('/').next().unwrap_or(&ep);
                        if !base.starts_with('_') && !base.starts_with('.') {
                            if let Some(fmt) = TableFormat::detect_from_path(&ep) {
                                found_files.push((child, fmt));
                            }
                        }
                    }
                }
                if found_files.len() == 1 {
                    let (single_uri, fmt) = found_files.into_iter().next().unwrap();
                    return Self::open_file(single_uri, fmt);
                } else if let Some((_, first_fmt)) = found_files.first().cloned() {
                    let root_uri = root_spec.child_uri("")?;
                    return Self::open_folder(root_uri, first_fmt);
                } else {
                    // Empty/new `.zip` opened as a folder table -> address `#` root inside the `.zip`!
                    u = root_spec.child_uri("")?;
                }
            }
        }

        // Folder without extension (including `bundle.zip#` or `bundle.zip#warehouse/`):
        // optimistically check Iceberg `version-hint.text`, else inspect first child via `ls(false)`!
        if let Ok(hint) = u.join_virtual_child("metadata/version-hint.text") {
            if hint.read_bytes().await.is_ok() {
                return Self::open_with_format(u, TableFormat::Iceberg);
            }
        }
        if let Ok(mut st) = u.ls(false).await {
            while let Some(Ok(child)) = st.next().await {
                let ep = child.effective_target_path();
                if ep.ends_with('/') {
                    continue;
                }
                let base = ep.rsplit('/').next().unwrap_or(&ep);
                if !base.starts_with('_') && !base.starts_with('.') {
                    if let Some(fmt) = TableFormat::detect_from_path(&ep) {
                        return Self::open_folder(u, fmt);
                    }
                }
            }
        }
        // Default extensionless local/S3/zip folder tables to standardized Apache Arrow IPC folder!
        Self::open_folder(u, TableFormat::ArrowIpc)
    }

    /// Synchronous zero-I/O constructor opening `uri` with an explicit [`TableFormat`]
    /// (automatically selecting file vs folder mode from the URI path).
    pub fn open_with_format(uri: URI, format: TableFormat) -> Result<Self> {
        match format {
            TableFormat::ArrowIpc => Ok(Self::ArrowIpc(ArrowIpcTable::open(uri))),
            TableFormat::Iceberg => Ok(Self::Iceberg(Box::new(IcebergFormatTable::open_lazy(
                uri,
                IcebergConfig::default(),
            )?))),
            TableFormat::Dram => {
                let probe = Arc::new(SystemProbe::new());
                let pool = Arc::new(DramPool::open(DramConfig::default(), probe)?);
                Ok(Self::Dram(DramTable::new(uri, pool)))
            }
            TableFormat::Parquet => Ok(Self::Parquet(ParquetTable::open(uri))),
            TableFormat::Json => Ok(Self::Json(JsonTable::open(uri))),
            TableFormat::JsonLines => Ok(Self::JsonLines(JsonLinesTable::open(uri))),
            TableFormat::Csv => Ok(Self::Csv(CsvTable::open(uri))),
            TableFormat::Tsv => Ok(Self::Tsv(TsvTable::open(uri))),
            TableFormat::Avro => Ok(Self::Avro(AvroTable::open(uri))),
            TableFormat::Excel => Ok(Self::Excel(ExcelTable::open(uri))),
        }
    }

    /// Explicitly opens a multi-part **folder-backed** table at `uri` for `format`.
    pub fn open_folder(uri: URI, format: TableFormat) -> Result<Self> {
        match format {
            TableFormat::ArrowIpc => Ok(Self::ArrowIpc(ArrowIpcTable::open_folder(uri))),
            TableFormat::Iceberg => Ok(Self::Iceberg(Box::new(IcebergFormatTable::open_lazy(
                uri,
                IcebergConfig::default(),
            )?))),
            TableFormat::Dram => Self::open_with_format(uri, TableFormat::Dram),
            TableFormat::Parquet => Ok(Self::Parquet(ParquetTable::open_folder(uri))),
            TableFormat::Json => Ok(Self::Json(JsonTable::open_folder(uri))),
            TableFormat::JsonLines => Ok(Self::JsonLines(JsonLinesTable::open_folder(uri))),
            TableFormat::Csv => Ok(Self::Csv(CsvTable::open_folder(uri))),
            TableFormat::Tsv => Ok(Self::Tsv(TsvTable::open_folder(uri))),
            TableFormat::Avro => Ok(Self::Avro(AvroTable::open_folder(uri))),
            TableFormat::Excel => Ok(Self::Excel(ExcelTable::open_folder(uri))),
        }
    }

    /// Explicitly opens a **single-file** table at `uri` for `format`.
    pub fn open_file(uri: URI, format: TableFormat) -> Result<Self> {
        match format {
            TableFormat::ArrowIpc => Ok(Self::ArrowIpc(ArrowIpcTable::open_file(uri))),
            TableFormat::Parquet => Ok(Self::Parquet(ParquetTable::open_file(uri))),
            TableFormat::Json => Ok(Self::Json(JsonTable::open_file(uri))),
            TableFormat::JsonLines => Ok(Self::JsonLines(JsonLinesTable::open_file(uri))),
            TableFormat::Csv => Ok(Self::Csv(CsvTable::open_file(uri))),
            TableFormat::Tsv => Ok(Self::Tsv(TsvTable::open_file(uri))),
            TableFormat::Avro => Ok(Self::Avro(AvroTable::open_file(uri))),
            TableFormat::Excel => Ok(Self::Excel(ExcelTable::open_file(uri))),
            TableFormat::Iceberg | TableFormat::Dram => Self::open_with_format(uri, format),
        }
    }

    /// Wraps an already-opened [`IcebergTable`] v3 instance into `Table::Iceberg`.
    pub fn from_iceberg(table: Arc<IcebergTable>) -> Self {
        Self::Iceberg(Box::new(IcebergFormatTable::wrap(table)))
    }

    /// Creates an auto-spill RAM + OS `mmap` [`DramTable`] wrapped in `Table::Dram`.
    pub fn dram(name: &str, config: DramConfig) -> Result<Self> {
        Ok(Self::Dram(DramTable::with_dram_config(name, config)?))
    }

    /// Creates a `Table::Dram` sharing an existing runtime [`DramPool`].
    pub fn dram_with_pool(uri: URI, pool: Arc<DramPool>) -> Self {
        Self::Dram(DramTable::new(uri, pool))
    }

    /// Returns a synchronous streaming [`TableIterator<T>`] over this `Table` with automatic
    /// Arrow `Schema` inference from `T`, narrowed column projection, 3-pass column resolution,
    /// vectorized nested auto-casting, and `0` items when the table or holder does not exist.
    pub fn iter_as<T: BaseArrowRecord>(&self, options: &TableReadOptions) -> Result<TableIterator<T>> {
        TableIterator::<T>::from_table(self.clone(), options)
    }

    fn as_base(&self) -> &dyn BaseTable {
        match self {
            Self::ArrowIpc(t) => t,
            Self::Iceberg(t) => t.as_ref(),
            Self::Dram(t) => t,
            Self::Parquet(t) => t,
            Self::Json(t) => t,
            Self::JsonLines(t) => t,
            Self::Csv(t) => t,
            Self::Tsv(t) => t,
            Self::Avro(t) => t,
            Self::Excel(t) => t,
        }
    }
}

#[async_trait]
impl BaseTable for Table {
    fn format(&self) -> TableFormat {
        self.as_base().format()
    }

    fn uri(&self) -> &URI {
        self.as_base().uri()
    }

    async fn schema(&self) -> Result<Arc<Schema>> {
        self.as_base().schema().await
    }

    async fn stats(&self) -> Result<TableStats> {
        self.as_base().stats().await
    }

    async fn read_arrow_stream(&self, options: &TableReadOptions) -> Result<RecordBatchStream> {
        self.as_base().read_arrow_stream(options).await
    }

    async fn write_arrow_stream(
        &self,
        input: RecordBatchStream,
        options: &TableWriteOptions,
    ) -> Result<TableWriteReport> {
        self.as_base().write_arrow_stream(input, options).await
    }

    async fn update_where(
        &self,
        filter: &Expression,
        assignments: &[(String, Expression)],
    ) -> Result<u64> {
        self.as_base().update_where(filter, assignments).await
    }

    async fn delete_where(&self, filter: &Expression) -> Result<u64> {
        self.as_base().delete_where(filter).await
    }

    async fn query_stream(&self, expr: &Expression) -> Result<RecordBatchStream> {
        self.as_base().query_stream(expr).await
    }

    async fn compact(&self, target_chunk_rows: usize) -> Result<usize> {
        self.as_base().compact(target_chunk_rows).await
    }
}
