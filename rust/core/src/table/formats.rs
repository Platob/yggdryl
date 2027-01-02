//! Format-Specialized Single-File & Multi-Part Folder Table Implementations:
//! - [`ArrowIpcTable`] (`.arrow` / `.ipc` file & folder)
//! - [`ParquetTable`] (`.parquet` file & folder with RowGroup/Column `ProjectionMask` pushdown)
//! - [`JsonTable`] (`.json` array file & folder)
//! - [`JsonLinesTable`] (`.jsonl` / `.ndjson` streaming line-delimited file & folder)
//! - [`CsvTable`] (`.csv` file & folder with vectorized `arrow_csv` projection pushdown)
//! - [`TsvTable`] (`.tsv` file & folder with vectorized `arrow_csv` projection pushdown)
//! - [`AvroTable`] (`.avro` Apache Avro `Obj\x01` file & folder)
//! - [`IcebergFormatTable`] (wrapping [`IcebergTable`] v3 with optimistic auto-create & SQL pushdown).
//!
//! Design Invariants:
//! 1. **Optimistic Error-Driven I/O**: Writes and reads attempt direct I/O first and handle `NotFound`
//!    errors to auto-create tables & parent folders — zero preflight `exists()` round-trips!
//! 2. **Dual File & Folder Mastery**: Every format transparently operates on either a single file URI
//!    (`file:///data/events.parquet`) or a multi-part folder URI (`file:///data/events_dir/`), routing
//!    folder part discovery through `BaseURI::ls(false)` and appending immutable part files in O(1)!
//! 3. **64-bit Nanosecond Timestamps & Full Arrow Metadata**: Preserves `Schema` & `Field` metadata
//!    natively in binary headers (Arrow IPC, Parquet, Iceberg, Avro) and via `_arrow_schema.json`
//!    in folder/sidecar text tables (JSON, JSONL, CSV, TSV).

use std::collections::{BTreeMap, HashMap};
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arrow_array::builder::{
    BooleanBuilder, Float64Builder, Int64Builder, ListBuilder, StringBuilder,
    TimestampNanosecondBuilder,
};
use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, FixedSizeListArray, Float32Array, Float64Array,
    Int8Array, Int16Array, Int32Array, Int64Array, LargeBinaryArray, LargeStringArray, ListArray,
    RecordBatch, RecordBatchOptions, StringArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
    UInt16Array, UInt32Array, UInt64Array,
};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use bytes::Bytes;
use chrono::{DateTime, SecondsFormat, TimeZone, Utc};
use futures_util::{StreamExt, stream};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::{ArrowWriter, ProjectionMask};
use parquet::basic::{Compression as ParquetCompression, GzipLevel};
use parquet::file::properties::WriterProperties;
use serde_json::{Value as JsonValue, json};
use tokio::sync::RwLock;

use crate::error::{Error, Result};
use crate::expr::{
    BaseExpression, Expression, execute_expression_stream_with_meta, filter_record_batch,
    parse_str_timestamp_ns, plan_iceberg_pushdown, slice_stream_limit_offset,
    wrap_stream_with_stats,
};
use crate::iceberg::{
    IcebergConfig, IcebergScanRequest, IcebergTable, MAIN_BRANCH, monotonic_now_ns,
    normalize_branch_name,
};
use crate::memory::{
    RecordBatchStream, VariantValue, chunk_record_batch, decode_mapped_arrow_batches,
    encode_batches_arrow_file,
};
use crate::table::avro::{
    decode_avro_bytes_to_batches, encode_batches_to_avro_bytes, read_avro_schema,
};
use crate::table::excel::{
    clean_excel_storage_uri, decode_excel_bytes_to_batches, encode_batches_to_excel_bytes,
    list_excel_sheets, read_excel_schema, resolve_excel_sheet_from_uri,
};
use crate::table::options::{
    FormatReadOptions, FormatWriteOptions, TableCompression, TableFormat, TableReadOptions,
    TableStats, TableWriteOptions, TableWriteReport, WriteMode,
};
use crate::table::schema_ops::{
    align_existing_batch_to_schema, compact_batch_schema_metadata_65kb,
    compact_schema_metadata_65kb, delete_record_batch_where, deserialize_arrow_schema_json,
    evolve_and_align_batch, resolve_projection_indices, serialize_arrow_schema_json,
    update_record_batch_where, upgrade_batch_timestamps_to_ns, upgrade_schema_timestamps_to_ns,
};
use crate::uri::{BaseURI, MappedBytes, URI, URL};

const SIDECAR_SCHEMA_FILENAME: &str = "_arrow_schema.json";

/// Returns `true` if `err` represents a missing file, parent holder directory, `.zip` archive/entry,
/// uninitialized table, or remote `404` / `NoSuchKey` resource.
pub fn is_not_found_error(err: &Error) -> bool {
    match err {
        Error::Io(io_err) => {
            io_err.kind() == std::io::ErrorKind::NotFound
                || matches!(io_err.raw_os_error(), Some(2 | 3))
        }
        Error::Network(msg) | Error::Config(msg) | Error::Cache(msg) => {
            let lower = msg.to_ascii_lowercase();
            msg.contains("404")
                || lower.contains("not found")
                || lower.contains("nosuchkey")
                || lower.contains("nosuchbucket")
                || lower.contains("has no data files")
                || lower.contains("has not been created yet")
                || lower.contains("cannot find the path")
                || lower.contains("cannot find the file")
        }
        _ => false,
    }
}

/// Shared concurrent storage engine powering both single-file and multi-part folder tables
/// across `ArrowIpc`, `Parquet`, `Json`, `JsonLines`, `Csv`, `Tsv`, `Avro`, and `Excel`.
#[derive(Clone)]
pub struct UriFormatEngine {
    format: TableFormat,
    uri: URI,
    is_folder: bool,
    cached_schema: Arc<RwLock<Option<Arc<Schema>>>>,
    write_lock: Arc<tokio::sync::Mutex<()>>,
    part_seq: Arc<AtomicU64>,
}

impl std::fmt::Debug for UriFormatEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UriFormatEngine")
            .field("format", &self.format)
            .field("uri", &self.uri.to_string())
            .field("is_folder", &self.is_folder)
            .finish()
    }
}

impl UriFormatEngine {
    pub fn new(format: TableFormat, uri: URI) -> Self {
        let is_folder = detect_is_folder_layout(format, &uri);
        Self {
            format,
            uri,
            is_folder,
            cached_schema: Arc::new(RwLock::new(None)),
            write_lock: Arc::new(tokio::sync::Mutex::new(())),
            part_seq: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn new_with_layout(format: TableFormat, uri: URI, is_folder: bool) -> Self {
        Self {
            format,
            uri,
            is_folder,
            cached_schema: Arc::new(RwLock::new(None)),
            write_lock: Arc::new(tokio::sync::Mutex::new(())),
            part_seq: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn format(&self) -> TableFormat {
        self.format
    }

    pub fn uri(&self) -> &URI {
        &self.uri
    }

    pub fn is_folder(&self) -> bool {
        self.is_folder
    }

    fn storage_uri(&self) -> URI {
        if !self.is_folder && self.format == TableFormat::Excel {
            clean_excel_storage_uri(&self.uri)
        } else {
            self.uri.clone()
        }
    }

    fn effective_read_opts(&self, base: &FormatReadOptions) -> FormatReadOptions {
        let mut out = base.clone();
        if self.format == TableFormat::Excel && out.excel_sheet.is_none() {
            out.excel_sheet = resolve_excel_sheet_from_uri(&self.uri, None);
        }
        out
    }

    fn effective_write_opts(&self, base: &FormatWriteOptions) -> FormatWriteOptions {
        let mut out = base.clone();
        if self.format == TableFormat::Excel && out.excel_sheet.is_none() {
            out.excel_sheet = resolve_excel_sheet_from_uri(&self.uri, None);
        }
        out
    }

    fn schema_sidecar_uri(&self) -> Result<URI> {
        if self.is_folder {
            self.uri.join_virtual_child(SIDECAR_SCHEMA_FILENAME)
        } else {
            self.storage_uri()
                .with_virtual_file_suffix(&format!(".{SIDECAR_SCHEMA_FILENAME}"))
        }
    }

    fn next_part_uri(&self, opts: &FormatWriteOptions) -> Result<URI> {
        let seq = self.part_seq.fetch_add(1, Ordering::Relaxed);
        let ts_ns = monotonic_now_ns();
        let comp_suffix = if matches!(
            self.format,
            TableFormat::Json | TableFormat::JsonLines | TableFormat::Csv | TableFormat::Tsv
        ) {
            match opts.compression {
                TableCompression::Gzip => ".gz",
                TableCompression::Zstd => ".zst",
                TableCompression::Lz4 => ".lz4",
                TableCompression::Deflate => ".deflate",
                _ => "",
            }
        } else {
            ""
        };
        let filename = format!(
            "part-{ts_ns:019}-{seq:06}.{}{comp_suffix}",
            self.format.file_extension()
        );
        self.uri.join_virtual_child(&filename)
    }

    /// Lists active part files for this table via `BaseURI::ls(false)` (sorted deterministically).
    async fn list_part_uris(&self) -> Result<Vec<URI>> {
        if !self.is_folder {
            return Ok(vec![self.storage_uri()]);
        }
        let mut stream = self.uri.ls(false).await?;
        let mut parts = Vec::new();
        while let Some(item) = stream.next().await {
            let u = item?;
            let eff_path = u.effective_target_path();
            if eff_path.ends_with('/') {
                continue;
            }
            let base = eff_path.rsplit('/').next().unwrap_or(&eff_path);
            if self.format.matches_filename(base) {
                parts.push(u);
            }
        }
        parts.sort_by_cached_key(|u| u.effective_target_path());
        Ok(parts)
    }

    /// Resolves the table's Apache Arrow `Schema` optimistically (checking in-memory cache first,
    /// then sidecar `_arrow_schema.json` for non-Excel formats, then header/sample of the first data file).
    pub async fn schema(&self) -> Result<Arc<Schema>> {
        if let Some(ref cached) = *self.cached_schema.read().await {
            return Ok(Arc::clone(cached));
        }

        // 1. Optimistic sidecar read (skipped for single-file Excel which embeds per-sheet schemas in `docProps/`)
        if self.is_folder || self.format != TableFormat::Excel {
            if let Ok(sidecar) = self.schema_sidecar_uri() {
                if let Ok(raw) = sidecar.read_bytes().await {
                    if let Ok(sch) = deserialize_arrow_schema_json(&raw) {
                        let arc = Arc::new(sch);
                        *self.cached_schema.write().await = Some(Arc::clone(&arc));
                        return Ok(arc);
                    }
                }
            }
        }

        // 2. Inspect first data file directly
        let target_uri = if self.is_folder {
            let parts = self.list_part_uris().await?;
            parts.into_iter().next().ok_or_else(|| {
                Error::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("folder table '{}' has no data files yet", self.uri),
                ))
            })?
        } else {
            self.storage_uri()
        };

        let mapped = target_uri.read_mmap().await?;
        let eff_read_opts = self.effective_read_opts(&FormatReadOptions::default());
        let inferred = infer_format_schema_from_mapped(self.format, &mapped, &eff_read_opts)?;
        drop(mapped);

        *self.cached_schema.write().await = Some(Arc::clone(&inferred));
        Ok(inferred)
    }

    pub async fn stats(&self) -> Result<TableStats> {
        let parts = if self.is_folder {
            match self.list_part_uris().await {
                Ok(p) => p,
                Err(e) if is_not_found_error(&e) => Vec::new(),
                Err(e) => return Err(e),
            }
        } else {
            // Single-file `ls(false)` yields `[self]` iff it exists!
            match self.storage_uri().ls(false).await {
                Ok(mut st) => {
                    let mut v = Vec::new();
                    while let Some(it) = st.next().await {
                        match it {
                            Ok(u) => v.push(u),
                            Err(e) if is_not_found_error(&e) => {}
                            Err(e) => return Err(e),
                        }
                    }
                    v
                }
                Err(e) if is_not_found_error(&e) => Vec::new(),
                Err(e) => return Err(e),
            }
        };

        let known_sch = self.schema().await.ok();
        let eff_read_opts = self.effective_read_opts(&FormatReadOptions::default());
        let mut total_bytes = 0u64;
        let mut total_rows = 0u64;
        let mut col_count = known_sch.as_ref().map_or(0, |s| s.fields().len());

        for p in &parts {
            if let Ok(mapped) = p.read_mmap().await {
                total_bytes += mapped.len() as u64;
                let decoded = decode_format_batches(
                    self.format,
                    &mapped,
                    known_sch.as_ref(),
                    None,
                    4096,
                    &eff_read_opts,
                )
                .or_else(|_| {
                    decode_format_batches(
                        self.format,
                        &mapped,
                        None,
                        None,
                        4096,
                        &eff_read_opts,
                    )
                });
                drop(mapped);
                if let Ok(batches) = decoded {
                    for b in &batches {
                        total_rows += b.num_rows() as u64;
                        if col_count == 0 {
                            col_count = b.num_columns();
                        }
                    }
                }
            }
        }

        Ok(TableStats {
            format: self.format,
            uri: self.uri.to_string(),
            is_folder: self.is_folder,
            row_count: Some(total_rows),
            file_count: parts.len(),
            total_bytes,
            column_count: col_count,
            extra: BTreeMap::new(),
        })
    }

    /// Streams Arrow `RecordBatch`es into single-file or folder-backed storage with bounded-memory
    /// chunked parallel encoding, `DramPool` spilling on high-volume single-file streams, and
    /// optimistic error-driven auto-create, auto-cast, and auto-add-columns schema evolution!
    pub async fn write_arrow_stream(
        &self,
        input: RecordBatchStream,
        options: &TableWriteOptions,
    ) -> Result<TableWriteReport> {
        let _guard = self.write_lock.lock().await;
        if self.is_folder {
            self.write_folder_stream_locked(input, options).await
        } else {
            self.write_single_file_stream_locked(input, options).await
        }
    }

    async fn flush_folder_slices_parallel(
        &self,
        current_schema: &Arc<Schema>,
        slices: Vec<RecordBatch>,
        chunk_rows: usize,
        options: &TableWriteOptions,
        io_parallelism: usize,
        report: &mut TableWriteReport,
    ) -> Result<()> {
        #[cfg(not(target_arch = "wasm32"))]
        use rayon::prelude::*;

        let mut tasks_in: Vec<(URI, RecordBatch)> = Vec::with_capacity(slices.len());
        for slice in slices {
            if slice.num_rows() == 0 {
                continue;
            }
            let part_uri = self.next_part_uri(&options.format)?;
            tasks_in.push((part_uri, slice));
        }
        if tasks_in.is_empty() {
            return Ok(());
        }

        let fmt = self.format;
        let sch = Arc::clone(current_schema);
        let preserve_meta = options.preserve_arrow_metadata;
        let fmt_opts = options.format.clone();

        let encoded_parts: Vec<(URI, usize, Vec<u8>)> = if tasks_in.len() == 1 {
            let (part_uri, slice) = tasks_in.into_iter().next().unwrap();
            let nrows = slice.num_rows();
            let encoded = encode_format_batches_for_uri(
                fmt,
                Some(&part_uri),
                &sch,
                std::slice::from_ref(&slice),
                chunk_rows,
                preserve_meta,
                &fmt_opts,
            )?;
            vec![(part_uri, nrows, encoded)]
        } else {
            crate::error::run_blocking(move || -> Result<Vec<(URI, usize, Vec<u8>)>> {
                #[cfg(not(target_arch = "wasm32"))]
                let iter = tasks_in.into_par_iter();
                #[cfg(target_arch = "wasm32")]
                let iter = tasks_in.into_iter();
                iter.map(|(part_uri, slice)| {
                    let nrows = slice.num_rows();
                    let bytes = encode_format_batches_for_uri(
                        fmt,
                        Some(&part_uri),
                        &sch,
                        std::slice::from_ref(&slice),
                        chunk_rows,
                        preserve_meta,
                        &fmt_opts,
                    )?;
                    Ok((part_uri, nrows, bytes))
                })
                .collect()
            })
            .await?
        };

        let write_results: Vec<Result<usize>> = stream::iter(encoded_parts)
            .map(|(part_uri, nrows, encoded)| async move {
                part_uri.write_bytes(&encoded).await?;
                Ok(nrows)
            })
            .buffered(io_parallelism.max(1))
            .collect()
            .await;

        for wr in write_results {
            let nrows = wr?;
            report.rows_written += nrows as u64;
            report.files_written += 1;
        }
        Ok(())
    }

    async fn write_folder_stream_locked(
        &self,
        mut input: RecordBatchStream,
        options: &TableWriteOptions,
    ) -> Result<TableWriteReport> {
        if options.mode.requires_by_selector() {
            crate::table::io_modes::require_by_selector_for_mode(options.mode, options.by.as_ref())?;
        }

        let mut report = TableWriteReport::default();

        // Optimistically probe current schema without preflight `exists()` calls
        let existing_schema_opt = match self.schema().await {
            Ok(sch) => Some(sch),
            Err(e) if is_not_found_error(&e) => None,
            Err(e) => return Err(e),
        };

        if options.mode == WriteMode::ErrorIfExists && existing_schema_opt.is_some() {
            let existing_parts = self.list_part_uris().await.unwrap_or_default();
            if !existing_parts.is_empty() {
                return Err(Error::Config(format!(
                    "folder table '{}' already exists with {} part file(s) (WriteMode::ErrorIfExists)",
                    self.uri,
                    existing_parts.len()
                )));
            }
        }

        // Key/range modes (`OverwriteRange`, `AppendBy`, `MergeBy`) or explicit `options.by` key deduplication
        let uses_keyed_mode = options.mode.requires_by_selector()
            || options
                .by
                .as_ref()
                .is_some_and(|b| !b.columns.is_empty());

        if uses_keyed_mode {
            return self
                .write_folder_keyed_mode_locked(input, options, existing_schema_opt)
                .await;
        }

        if options.mode == WriteMode::Overwrite {
            if let Ok(existing_parts) = self.list_part_uris().await {
                for p in existing_parts {
                    let _ = p.delete().await;
                }
            }
            if let Ok(sc) = self.schema_sidecar_uri() {
                let _ = sc.delete().await;
            }
            *self.cached_schema.write().await = None;
        }

        let budget = crate::table::parallel::AdaptiveComputeBudget::probe_live();
        let io_parallelism = budget.io_parallelism.clamp(1, 8);
        let chunk_rows = options.target_chunk_rows.max(1);
        let window_row_limit = chunk_rows.saturating_mul(io_parallelism).max(chunk_rows);
        let window_byte_limit = budget.in_memory_sort_budget_bytes;

        let mut current_schema_opt: Option<Arc<Schema>> = if options.mode == WriteMode::Overwrite {
            None
        } else {
            existing_schema_opt
        };
        let mut schema_changed = false;
        let mut window_batches: Vec<RecordBatch> = Vec::new();
        let mut window_rows: usize = 0;
        let mut window_bytes: usize = 0;

        while let Some(item) = input.next().await {
            let raw_b = item?;
            if raw_b.num_rows() == 0 {
                continue;
            }
            let batch = upgrade_batch_timestamps_to_ns(&raw_b)?;

            let cur_sch = match current_schema_opt.take() {
                Some(sch) => sch,
                None => {
                    if !options.auto_create {
                        return Err(Error::Io(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            format!(
                                "folder table '{}' does not exist (auto_create=false)",
                                self.uri
                            ),
                        )));
                    }
                    report.created_table = true;
                    schema_changed = true;
                    batch.schema()
                }
            };

            let aligned = evolve_and_align_batch(
                cur_sch.as_ref(),
                &batch,
                options.auto_cast,
                options.auto_add_columns,
            )?;
            if aligned.schema_changed {
                schema_changed = true;
            }
            for c in aligned.added_columns {
                if !report.added_columns.contains(&c) {
                    report.added_columns.push(c);
                }
            }
            for c in aligned.casted_columns {
                if !report.casted_columns.contains(&c) {
                    report.casted_columns.push(c);
                }
            }
            let evolved = aligned.evolved_schema;
            if aligned.schema_changed && !window_batches.is_empty() {
                for wb in &mut window_batches {
                    if wb.schema().as_ref() != evolved.as_ref() {
                        *wb = align_existing_batch_to_schema(wb, &evolved)?;
                    }
                }
            }
            window_rows += aligned.aligned_batch.num_rows();
            window_bytes +=
                crate::table::parallel::estimate_batch_memory_bytes(&aligned.aligned_batch);
            window_batches.push(aligned.aligned_batch);
            current_schema_opt = Some(evolved);
            report.batches_written += 1;

            // Flush full `chunk_rows` parts in parallel whenever the bounded window fills!
            if window_rows >= window_row_limit || window_bytes >= window_byte_limit {
                let cur = current_schema_opt.as_ref().unwrap();
                let merged = arrow_select::concat::concat_batches(cur, &window_batches)
                    .map_err(|e| Error::Cache(format!("folder streaming concat failed: {e}")))?;
                window_batches.clear();
                window_rows = 0;
                window_bytes = 0;

                let mut slices = chunk_record_batch(&merged, chunk_rows);
                // Retain a partial trailing slice (`< chunk_rows`) for the next window unless it alone hit the byte limit
                if slices.len() > 1 {
                    if let Some(rem) = slices.pop_if(|last| last.num_rows() < chunk_rows) {
                        window_rows = rem.num_rows();
                        window_bytes =
                            crate::table::parallel::estimate_batch_memory_bytes(&rem);
                        window_batches.push(rem);
                    }
                }
                self.flush_folder_slices_parallel(
                    cur,
                    slices,
                    chunk_rows,
                    options,
                    io_parallelism,
                    &mut report,
                )
                .await?;
            }
        }

        let Some(final_schema) = current_schema_opt else {
            return Ok(report);
        };

        if !window_batches.is_empty() {
            for wb in &mut window_batches {
                if wb.schema().as_ref() != final_schema.as_ref() {
                    *wb = align_existing_batch_to_schema(wb, &final_schema)?;
                }
            }
            let merged = arrow_select::concat::concat_batches(&final_schema, &window_batches)
                .map_err(|e| Error::Cache(format!("folder tail concat failed: {e}")))?;
            let slices = chunk_record_batch(&merged, chunk_rows);
            self.flush_folder_slices_parallel(
                &final_schema,
                slices,
                chunk_rows,
                options,
                io_parallelism,
                &mut report,
            )
            .await?;
        }

        report.rows_inserted = report.rows_written;

        // Persist `_arrow_schema.json` in folder mode whenever schema is created or evolved!
        if options.preserve_arrow_metadata && schema_changed && report.files_written > 0 {
            if let Ok(sc_uri) = self.schema_sidecar_uri() {
                let sc_bytes = serialize_arrow_schema_json(&final_schema)?;
                let _ = sc_uri.write_bytes(&sc_bytes).await;
            }
        }

        if report.files_written > 0 {
            *self.cached_schema.write().await =
                Some(Arc::new(compact_schema_metadata_65kb(&final_schema)));
        }
        Ok(report)
    }

    async fn write_folder_keyed_mode_locked(
        &self,
        mut input: RecordBatchStream,
        options: &TableWriteOptions,
        existing_schema_opt: Option<Arc<Schema>>,
    ) -> Result<TableWriteReport> {
        let mut report = TableWriteReport::default();
        let budget = crate::table::parallel::AdaptiveComputeBudget::probe_live();
        let io_parallelism = budget.io_parallelism.clamp(1, 8);
        let chunk_rows = options.target_chunk_rows.max(1);

        let mut mentioned_raw_columns: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut incoming_batches: Vec<RecordBatch> = Vec::new();
        let mut current_schema_opt: Option<Arc<Schema>> = if options.mode == WriteMode::Overwrite {
            None
        } else {
            existing_schema_opt.clone()
        };
        let mut schema_changed = false;

        while let Some(item) = input.next().await {
            let raw_b = item?;
            if raw_b.num_rows() == 0 {
                continue;
            }
            for f in raw_b.schema().fields() {
                mentioned_raw_columns.insert(f.name().clone());
            }
            let batch = upgrade_batch_timestamps_to_ns(&raw_b)?;
            let cur_sch = match current_schema_opt.take() {
                Some(sch) => sch,
                None => {
                    if !options.auto_create {
                        return Err(Error::Io(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            format!(
                                "folder table '{}' does not exist (auto_create=false)",
                                self.uri
                            ),
                        )));
                    }
                    report.created_table = true;
                    schema_changed = true;
                    batch.schema()
                }
            };
            let aligned = evolve_and_align_batch(
                cur_sch.as_ref(),
                &batch,
                options.auto_cast,
                options.auto_add_columns,
            )?;
            if aligned.schema_changed {
                schema_changed = true;
            }
            for c in aligned.added_columns {
                if !report.added_columns.contains(&c) {
                    report.added_columns.push(c);
                }
            }
            for c in aligned.casted_columns {
                if !report.casted_columns.contains(&c) {
                    report.casted_columns.push(c);
                }
            }
            current_schema_opt = Some(aligned.evolved_schema);
            incoming_batches.push(aligned.aligned_batch);
            report.batches_written += 1;
        }

        if incoming_batches.is_empty() {
            if options.mode == WriteMode::OverwriteRange {
                if let (Some(ex_sch), Some(by)) = (&existing_schema_opt, options.by.as_ref()) {
                    if let Some(pred) =
                        crate::table::io_modes::build_overwrite_range_predicate(ex_sch, &[], by)?
                    {
                        report.rows_deleted =
                            self.delete_folder_parts_where_locked(ex_sch, &pred, options).await?;
                    }
                }
            }
            return Ok(report);
        }

        let final_schema = current_schema_opt.unwrap();
        for ib in &mut incoming_batches {
            if ib.schema().as_ref() != final_schema.as_ref() {
                *ib = align_existing_batch_to_schema(ib, &final_schema)?;
            }
        }

        if options.mode == WriteMode::Overwrite {
            if let Ok(existing_parts) = self.list_part_uris().await {
                for p in existing_parts {
                    let _ = p.delete().await;
                }
            }
            if let Ok(sc) = self.schema_sidecar_uri() {
                let _ = sc.delete().await;
            }
            *self.cached_schema.write().await = None;
        }

        let batches_to_write: Vec<RecordBatch> = match options.mode {
            WriteMode::OverwriteRange => {
                let by = crate::table::io_modes::require_by_selector_for_mode(
                    options.mode,
                    options.by.as_ref(),
                )?;
                if existing_schema_opt.is_some() {
                    if let Some(pred) = crate::table::io_modes::build_overwrite_range_predicate(
                        &final_schema,
                        &incoming_batches,
                        by,
                    )? {
                        report.rows_deleted = self
                            .delete_folder_parts_where_locked(&final_schema, &pred, options)
                            .await?;
                    }
                }
                report.rows_inserted =
                    incoming_batches.iter().map(|b| b.num_rows() as u64).sum();
                incoming_batches
            }
            WriteMode::AppendBy => {
                let by = crate::table::io_modes::require_by_selector_for_mode(
                    options.mode,
                    options.by.as_ref(),
                )?;
                let (deduped_opt, dup_skipped) = crate::table::io_modes::deduplicate_batches_by(
                    &final_schema,
                    &incoming_batches,
                    by,
                )?;
                report.rows_skipped += dup_skipped;
                let Some(deduped) = deduped_opt else {
                    return Ok(report);
                };
                let (_, key_indices) =
                    crate::table::io_modes::resolve_by_columns(&final_schema, &by.columns)?;
                let mut existing_keys = std::collections::HashSet::new();
                if existing_schema_opt.is_some() {
                    let key_proj_sch = Arc::new(
                        final_schema
                            .project(&key_indices)
                            .map_err(|e| Error::Cache(format!("folder key project failed: {e}")))?,
                    );
                    let dense_idx: Vec<usize> = (0..key_indices.len()).collect();
                    let existing_parts = self.list_part_uris().await.unwrap_or_default();
                    for part_uri in existing_parts {
                        let mapped = match part_uri.read_mmap().await {
                            Ok(m) => m,
                            Err(e) if is_not_found_error(&e) => continue,
                            Err(e) => return Err(e),
                        };
                        if mapped.is_empty() {
                            continue;
                        }
                        let kbs = decode_part_aligned(
                            self.format,
                            &mapped,
                            &final_schema,
                            &key_proj_sch,
                            Some(&key_indices),
                            chunk_rows.max(1024),
                            &FormatReadOptions::default(),
                        )?;
                        drop(mapped);
                        for kb in &kbs {
                            for k in
                                crate::table::io_modes::extract_batch_composite_keys(kb, &dense_idx)
                            {
                                existing_keys.insert(k);
                            }
                        }
                    }
                }
                let (new_opt, inserted, ex_skipped) =
                    crate::table::io_modes::filter_incoming_for_append_by(
                        &deduped,
                        &key_indices,
                        &existing_keys,
                    )?;
                report.rows_inserted = inserted;
                report.rows_skipped += ex_skipped;
                new_opt.into_iter().collect()
            }
            WriteMode::MergeBy => {
                let by = crate::table::io_modes::require_by_selector_for_mode(
                    options.mode,
                    options.by.as_ref(),
                )?;
                let (deduped_opt, dup_skipped) = crate::table::io_modes::deduplicate_batches_by(
                    &final_schema,
                    &incoming_batches,
                    by,
                )?;
                report.rows_skipped += dup_skipped;
                let Some(deduped) = deduped_opt else {
                    return Ok(report);
                };
                let mut planner = crate::table::io_modes::MergeByPlanner::new(
                    Arc::clone(&final_schema),
                    deduped,
                    by,
                    &mentioned_raw_columns,
                    options.merge_preserve_unmentioned_columns,
                )?;
                if existing_schema_opt.is_some() {
                    let existing_parts = self.list_part_uris().await.unwrap_or_default();
                    for part_uri in existing_parts {
                        let mapped = match part_uri.read_mmap().await {
                            Ok(m) => m,
                            Err(e) if is_not_found_error(&e) => continue,
                            Err(e) => return Err(e),
                        };
                        if mapped.is_empty() {
                            continue;
                        }
                        let part_batches = decode_part_aligned(
                            self.format,
                            &mapped,
                            &final_schema,
                            &final_schema,
                            None,
                            chunk_rows.max(1024),
                            &FormatReadOptions::default(),
                        )?;
                        drop(mapped); // Drop mmap BEFORE rewriting/deleting `part_uri` on Windows!
                        if part_batches.is_empty() {
                            continue;
                        }
                        let part_merged = if part_batches.len() == 1 {
                            part_batches.into_iter().next().unwrap()
                        } else {
                            arrow_select::concat::concat_batches(&final_schema, &part_batches)
                                .map_err(|e| Error::Cache(format!("folder merge part concat failed: {e}")))?
                        };
                        match planner.inspect_existing_batch(&part_merged)? {
                            crate::table::io_modes::ExistingPartMergeOutcome::Untouched => {
                                // Leave untouched part file completely unrewritten on disk!
                            }
                            crate::table::io_modes::ExistingPartMergeOutcome::Matched {
                                surviving_existing: None,
                                ..
                            } => {
                                let _ = part_uri.delete().await;
                            }
                            crate::table::io_modes::ExistingPartMergeOutcome::Matched {
                                surviving_existing: Some(surv),
                                ..
                            } => {
                                let encoded = encode_format_batches_for_uri(
                                    self.format,
                                    Some(&part_uri),
                                    &final_schema,
                                    std::slice::from_ref(&surv),
                                    chunk_rows,
                                    options.preserve_arrow_metadata,
                                    &options.format,
                                )?;
                                part_uri.write_bytes(&encoded).await?;
                            }
                        }
                    }
                }
                let (merged_inc, updated, inserted) = planner.finalize()?;
                report.rows_updated = updated;
                report.rows_inserted = inserted;
                vec![merged_inc]
            }
            WriteMode::Append | WriteMode::Overwrite | WriteMode::ErrorIfExists => {
                if let Some(ref by) = options.by {
                    let (deduped_opt, skipped) = crate::table::io_modes::deduplicate_batches_by(
                        &final_schema,
                        &incoming_batches,
                        by,
                    )?;
                    report.rows_skipped += skipped;
                    let v: Vec<RecordBatch> = deduped_opt.into_iter().collect();
                    report.rows_inserted = v.iter().map(|b| b.num_rows() as u64).sum();
                    v
                } else {
                    report.rows_inserted =
                        incoming_batches.iter().map(|b| b.num_rows() as u64).sum();
                    incoming_batches
                }
            }
        };

        if !batches_to_write.is_empty() {
            let merged = if batches_to_write.len() == 1 {
                batches_to_write.into_iter().next().unwrap()
            } else {
                arrow_select::concat::concat_batches(&final_schema, &batches_to_write)
                    .map_err(|e| Error::Cache(format!("folder keyed concat failed: {e}")))?
            };
            if merged.num_rows() > 0 {
                let slices = chunk_record_batch(&merged, chunk_rows);
                self.flush_folder_slices_parallel(
                    &final_schema,
                    slices,
                    chunk_rows,
                    options,
                    io_parallelism,
                    &mut report,
                )
                .await?;
            }
        }

        if options.preserve_arrow_metadata && schema_changed && (report.files_written > 0 || existing_schema_opt.is_some()) {
            if let Ok(sc_uri) = self.schema_sidecar_uri() {
                let sc_bytes = serialize_arrow_schema_json(&final_schema)?;
                let _ = sc_uri.write_bytes(&sc_bytes).await;
            }
        }
        if report.files_written > 0 || schema_changed {
            *self.cached_schema.write().await =
                Some(Arc::new(compact_schema_metadata_65kb(&final_schema)));
        }
        Ok(report)
    }

    async fn delete_folder_parts_where_locked(
        &self,
        table_schema: &Arc<Schema>,
        filter: &Expression,
        options: &TableWriteOptions,
    ) -> Result<u64> {
        let parts = match self.list_part_uris().await {
            Ok(p) => p,
            Err(e) if is_not_found_error(&e) => return Ok(0),
            Err(e) => return Err(e),
        };
        let mut total_deleted = 0u64;
        for part_uri in parts {
            let mapped = match part_uri.read_mmap().await {
                Ok(m) => m,
                Err(e) if is_not_found_error(&e) => continue,
                Err(e) => return Err(e),
            };
            if mapped.is_empty() {
                continue;
            }
            let batches = decode_part_aligned(
                self.format,
                &mapped,
                table_schema,
                table_schema,
                None,
                options.target_chunk_rows.max(1024),
                &FormatReadOptions::default(),
            )?;
            drop(mapped); // Release mmap immediately before overwriting/deleting on Windows!

            let mut part_deleted = 0u64;
            let mut kept_batches = Vec::with_capacity(batches.len());
            for b in batches {
                let (kb, del) = delete_record_batch_where(&b, filter)?;
                part_deleted += del;
                if kb.num_rows() > 0 {
                    kept_batches.push(kb);
                }
            }
            if part_deleted > 0 {
                total_deleted += part_deleted;
                if kept_batches.is_empty() {
                    let _ = part_uri.delete().await;
                } else {
                    let encoded = encode_format_batches_for_uri(
                        self.format,
                        Some(&part_uri),
                        table_schema,
                        &kept_batches,
                        options.target_chunk_rows.max(1),
                        options.preserve_arrow_metadata,
                        &options.format,
                    )?;
                    part_uri.write_bytes(&encoded).await?;
                }
            }
        }
        Ok(total_deleted)
    }

    async fn write_single_file_stream_locked(
        &self,
        mut input: RecordBatchStream,
        options: &TableWriteOptions,
    ) -> Result<TableWriteReport> {
        if options.mode.requires_by_selector() {
            crate::table::io_modes::require_by_selector_for_mode(options.mode, options.by.as_ref())?;
        }

        let mut report = TableWriteReport::default();
        let budget = crate::table::parallel::AdaptiveComputeBudget::probe_live();
        let file_uri = self.storage_uri();
        let eff_write_fmt = self.effective_write_opts(&options.format);
        let eff_read_fmt = FormatReadOptions {
            excel_sheet: eff_write_fmt.excel_sheet.clone(),
            ..FormatReadOptions::default()
        };

        // For Excel workbooks, inspect existing container bytes once so untouched sibling worksheets
        // are preserved across `#Sheet2` / `?sheet=Sheet2` updates (including `Overwrite` on a sheet!).
        let mut existing_excel_workbook_bytes: Option<Vec<u8>> = None;

        let existing_batches_opt: Option<(Arc<Schema>, Vec<RecordBatch>)> =
            if self.format == TableFormat::Excel {
                match file_uri.read_mmap().await {
                    Ok(mapped) => {
                        if mapped.is_empty() {
                            drop(mapped);
                            None
                        } else {
                            let raw_wb = mapped.as_slice().to_vec();
                            if options.mode == WriteMode::Overwrite {
                                drop(mapped);
                                let has_multiple_or_other_sheets =
                                    eff_write_fmt.excel_sheet.is_some()
                                        || list_excel_sheets(&raw_wb)
                                            .map(|s| s.len() > 1)
                                            .unwrap_or(false);
                                if has_multiple_or_other_sheets {
                                    existing_excel_workbook_bytes = Some(raw_wb);
                                }
                                None
                            } else {
                                let decoded_sheet = decode_format_batches(
                                    self.format,
                                    &mapped,
                                    None,
                                    None,
                                    options.target_chunk_rows.max(1024),
                                    &eff_read_fmt,
                                );
                                drop(mapped); // Release mmap immediately before writing on Windows!
                                existing_excel_workbook_bytes = Some(raw_wb.clone());
                                match decoded_sheet {
                                    Ok(batches) => {
                                        let sch = read_excel_schema(
                                            &raw_wb,
                                            eff_read_fmt.excel_sheet.as_deref(),
                                        )
                                        .ok()
                                        .or_else(|| batches.first().map(|b| b.schema()));
                                        sch.map(|s| (s, batches))
                                    }
                                    Err(e) if is_not_found_error(&e) => None,
                                    Err(e) => return Err(e),
                                }
                            }
                        }
                    }
                    Err(e) if is_not_found_error(&e) => None,
                    Err(e) => return Err(e),
                }
            } else if options.mode == WriteMode::Overwrite {
                None
            } else {
                match file_uri.read_mmap().await {
                    Ok(mapped) => {
                        if mapped.is_empty() {
                            drop(mapped);
                            None
                        } else {
                            let known_sidecar = if let Ok(sc) = self.schema_sidecar_uri() {
                                sc.read_bytes()
                                    .await
                                    .ok()
                                    .and_then(|b| deserialize_arrow_schema_json(&b).ok())
                                    .map(Arc::new)
                            } else {
                                None
                            };
                            let batches = decode_format_batches(
                                self.format,
                                &mapped,
                                known_sidecar.as_ref(),
                                None,
                                options.target_chunk_rows.max(1024),
                                &eff_read_fmt,
                            )?;
                            // CRITICAL on Windows: drop `mapped` IMMEDIATELY before writing back to `file_uri`!
                            drop(mapped);
                            let sch =
                                known_sidecar.or_else(|| batches.first().map(|b| b.schema()));
                            sch.map(|s| (s, batches))
                        }
                    }
                    Err(e) if is_not_found_error(&e) => None,
                    Err(e) => return Err(e),
                }
            };

        if options.mode == WriteMode::ErrorIfExists && existing_batches_opt.is_some() {
            return Err(Error::Config(format!(
                "table '{}' already exists (WriteMode::ErrorIfExists)",
                self.uri
            )));
        }

        let mut current_schema_opt: Option<Arc<Schema>> = None;
        let mut empty_schema_opt: Option<Arc<Schema>> = None;
        let mut existing_batches: Vec<RecordBatch> = Vec::new();
        let mut incoming_mem_batches: Vec<RecordBatch> = Vec::new();
        let mut mem_bytes: usize = 0;
        let mut spilled_runs: Vec<crate::table::parallel::SpilledRunHandle> = Vec::new();
        let mut mentioned_raw_columns: std::collections::HashSet<String> =
            std::collections::HashSet::new();

        if let Some((existing_sch, ex_b)) = existing_batches_opt {
            current_schema_opt = Some(existing_sch);
            existing_batches = ex_b;
        }

        let mut saw_incoming_rows = false;
        while let Some(item) = input.next().await {
            let raw_b = item?;
            if raw_b.num_rows() == 0 {
                if empty_schema_opt.is_none() && raw_b.num_columns() > 0 {
                    empty_schema_opt = Some(Arc::new(upgrade_schema_timestamps_to_ns(
                        raw_b.schema().as_ref(),
                    )));
                }
                continue;
            }
            for f in raw_b.schema().fields() {
                mentioned_raw_columns.insert(f.name().clone());
            }
            let b = upgrade_batch_timestamps_to_ns(&raw_b)?;
            saw_incoming_rows = true;

            let cur_sch = match current_schema_opt.take() {
                Some(s) => s,
                None => {
                    if options.mode != WriteMode::Overwrite && !options.auto_create {
                        for sp in spilled_runs {
                            sp.cleanup().await;
                        }
                        return Err(Error::Io(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            format!("table '{}' does not exist (auto_create=false)", self.uri),
                        )));
                    }
                    if options.mode != WriteMode::Overwrite {
                        report.created_table = true;
                    }
                    b.schema()
                }
            };

            let res = evolve_and_align_batch(
                cur_sch.as_ref(),
                &b,
                options.auto_cast,
                options.auto_add_columns,
            )?;
            for c in res.added_columns {
                if !report.added_columns.contains(&c) {
                    report.added_columns.push(c);
                }
            }
            for c in res.casted_columns {
                if !report.casted_columns.contains(&c) {
                    report.casted_columns.push(c);
                }
            }
            let evolved = res.evolved_schema;
            report.batches_written += 1;
            mem_bytes += crate::table::parallel::estimate_batch_memory_bytes(&res.aligned_batch);
            incoming_mem_batches.push(res.aligned_batch);

            // Spill intermediate incoming batches to `DramPool` (LZ4 + OS mmap) if a single-file stream exceeds RAM budget!
            if mem_bytes >= budget.in_memory_sort_budget_bytes {
                for mb in &mut incoming_mem_batches {
                    if mb.schema().as_ref() != evolved.as_ref() {
                        *mb = align_existing_batch_to_schema(mb, &evolved)?;
                    }
                }
                let to_spill = std::mem::take(&mut incoming_mem_batches);
                mem_bytes = 0;
                let handle =
                    crate::table::parallel::SpilledRunHandle::spill_batches(&evolved, to_spill)
                        .await?;
                spilled_runs.push(handle);
            }
            current_schema_opt = Some(evolved);
        }

        if !saw_incoming_rows {
            if options.mode == WriteMode::Overwrite {
                if let Some(empty_sch) = empty_schema_opt {
                    let empty_batch = RecordBatch::new_empty(Arc::clone(&empty_sch));
                    let encoded = if self.format == TableFormat::Excel {
                        encode_batches_to_excel_bytes(
                            &empty_sch,
                            std::slice::from_ref(&empty_batch),
                            eff_write_fmt.excel_sheet.as_deref(),
                            existing_excel_workbook_bytes.as_deref(),
                            options.preserve_arrow_metadata,
                        )?
                    } else {
                        encode_format_batches_for_uri(
                            self.format,
                            Some(&file_uri),
                            &empty_sch,
                            std::slice::from_ref(&empty_batch),
                            options.target_chunk_rows.max(1),
                            options.preserve_arrow_metadata,
                            &eff_write_fmt,
                        )?
                    };
                    file_uri.write_bytes(&encoded).await?;
                    report.files_written = 1;
                    report.created_table = true;
                    *self.cached_schema.write().await =
                        Some(Arc::new(compact_schema_metadata_65kb(&empty_sch)));
                    return Ok(report);
                }
                let _ = file_uri.delete().await;
                if let Ok(sc) = self.schema_sidecar_uri() {
                    let _ = sc.delete().await;
                }
                *self.cached_schema.write().await = None;
            } else if options.mode == WriteMode::OverwriteRange {
                if let (Some(cur_sch), Some(by)) = (&current_schema_opt, options.by.as_ref()) {
                    if !existing_batches.is_empty() {
                        if let Some(pred) =
                            crate::table::io_modes::build_overwrite_range_predicate(cur_sch, &[], by)?
                        {
                            let mut kept = Vec::new();
                            for eb in existing_batches {
                                let (kb, del_n) = delete_record_batch_where(&eb, &pred)?;
                                report.rows_deleted += del_n;
                                if kb.num_rows() > 0 {
                                    kept.push(kb);
                                }
                            }
                            if report.rows_deleted > 0 {
                                if kept.is_empty() {
                                    kept.push(RecordBatch::new_empty(Arc::clone(cur_sch)));
                                }
                                let encoded = if self.format == TableFormat::Excel {
                                    encode_batches_to_excel_bytes(
                                        cur_sch,
                                        &kept,
                                        eff_write_fmt.excel_sheet.as_deref(),
                                        existing_excel_workbook_bytes.as_deref(),
                                        options.preserve_arrow_metadata,
                                    )?
                                } else {
                                    encode_format_batches_for_uri(
                                        self.format,
                                        Some(&file_uri),
                                        cur_sch,
                                        &kept,
                                        options.target_chunk_rows.max(1),
                                        options.preserve_arrow_metadata,
                                        &eff_write_fmt,
                                    )?
                                };
                                file_uri.write_bytes(&encoded).await?;
                                report.files_written = 1;
                            }
                        }
                    }
                }
            }
            return Ok(report);
        }

        let current_schema = current_schema_opt.unwrap();
        for eb in &mut existing_batches {
            if eb.schema().as_ref() != current_schema.as_ref() {
                *eb = align_existing_batch_to_schema(eb, &current_schema)?;
            }
        }

        let mut incoming_all: Vec<RecordBatch> = Vec::new();
        for sp in spilled_runs {
            let loaded = sp.load_batches().await?;
            sp.cleanup().await;
            for mut lb in loaded {
                if lb.schema().as_ref() != current_schema.as_ref() {
                    lb = align_existing_batch_to_schema(&lb, &current_schema)?;
                }
                incoming_all.push(lb);
            }
        }
        for mut mb in incoming_mem_batches {
            if mb.schema().as_ref() != current_schema.as_ref() {
                mb = align_existing_batch_to_schema(&mb, &current_schema)?;
            }
            incoming_all.push(mb);
        }

        let all_batches: Vec<RecordBatch> = match options.mode {
            WriteMode::OverwriteRange => {
                let by = crate::table::io_modes::require_by_selector_for_mode(
                    options.mode,
                    options.by.as_ref(),
                )?;
                let mut combined = Vec::new();
                if !existing_batches.is_empty() {
                    if let Some(pred) = crate::table::io_modes::build_overwrite_range_predicate(
                        &current_schema,
                        &incoming_all,
                        by,
                    )? {
                        for eb in existing_batches {
                            let (kb, del_n) = delete_record_batch_where(&eb, &pred)?;
                            report.rows_deleted += del_n;
                            if kb.num_rows() > 0 {
                                combined.push(kb);
                            }
                        }
                    } else {
                        combined.extend(existing_batches);
                    }
                }
                let inc_rows: u64 = incoming_all.iter().map(|b| b.num_rows() as u64).sum();
                report.rows_written = inc_rows;
                report.rows_inserted = inc_rows;
                combined.extend(incoming_all);
                combined
            }
            WriteMode::AppendBy => {
                let by = crate::table::io_modes::require_by_selector_for_mode(
                    options.mode,
                    options.by.as_ref(),
                )?;
                let (deduped_opt, dup_skipped) = crate::table::io_modes::deduplicate_batches_by(
                    &current_schema,
                    &incoming_all,
                    by,
                )?;
                report.rows_skipped += dup_skipped;
                let Some(deduped) = deduped_opt else {
                    return Ok(report);
                };
                let (_, key_indices) =
                    crate::table::io_modes::resolve_by_columns(&current_schema, &by.columns)?;
                let mut existing_keys = std::collections::HashSet::new();
                for eb in &existing_batches {
                    for k in
                        crate::table::io_modes::extract_batch_composite_keys(eb, &key_indices)
                    {
                        existing_keys.insert(k);
                    }
                }
                let (new_opt, inserted, ex_skipped) =
                    crate::table::io_modes::filter_incoming_for_append_by(
                        &deduped,
                        &key_indices,
                        &existing_keys,
                    )?;
                report.rows_written = inserted;
                report.rows_inserted = inserted;
                report.rows_skipped += ex_skipped;
                if inserted == 0 && report.added_columns.is_empty() && !existing_batches.is_empty()
                {
                    return Ok(report);
                }
                let mut combined = existing_batches;
                if let Some(nb) = new_opt {
                    combined.push(nb);
                }
                combined
            }
            WriteMode::MergeBy => {
                let by = crate::table::io_modes::require_by_selector_for_mode(
                    options.mode,
                    options.by.as_ref(),
                )?;
                let (deduped_opt, dup_skipped) = crate::table::io_modes::deduplicate_batches_by(
                    &current_schema,
                    &incoming_all,
                    by,
                )?;
                report.rows_skipped += dup_skipped;
                let Some(deduped) = deduped_opt else {
                    return Ok(report);
                };
                let mut planner = crate::table::io_modes::MergeByPlanner::new(
                    Arc::clone(&current_schema),
                    deduped,
                    by,
                    &mentioned_raw_columns,
                    options.merge_preserve_unmentioned_columns,
                )?;
                let mut combined = Vec::new();
                for eb in &existing_batches {
                    match planner.inspect_existing_batch(eb)? {
                        crate::table::io_modes::ExistingPartMergeOutcome::Untouched => {
                            combined.push(eb.clone());
                        }
                        crate::table::io_modes::ExistingPartMergeOutcome::Matched {
                            surviving_existing: Some(surv),
                            ..
                        } => {
                            combined.push(surv);
                        }
                        crate::table::io_modes::ExistingPartMergeOutcome::Matched {
                            surviving_existing: None,
                            ..
                        } => {}
                    }
                }
                let (merged_inc, updated, inserted) = planner.finalize()?;
                report.rows_updated = updated;
                report.rows_inserted = inserted;
                report.rows_written = merged_inc.num_rows() as u64;
                combined.push(merged_inc);
                combined
            }
            WriteMode::Append | WriteMode::Overwrite | WriteMode::ErrorIfExists => {
                let eff_inc = if let Some(ref by) = options.by {
                    if !by.columns.is_empty() {
                        let (deduped_opt, skipped) = crate::table::io_modes::deduplicate_batches_by(
                            &current_schema,
                            &incoming_all,
                            by,
                        )?;
                        report.rows_skipped += skipped;
                        deduped_opt.into_iter().collect::<Vec<_>>()
                    } else {
                        incoming_all
                    }
                } else {
                    incoming_all
                };
                let inc_rows: u64 = eff_inc.iter().map(|b| b.num_rows() as u64).sum();
                report.rows_written = inc_rows;
                report.rows_inserted = inc_rows;
                let mut combined = existing_batches;
                combined.extend(eff_inc);
                combined
            }
        };

        let compacted_schema = Arc::new(compact_schema_metadata_65kb(&current_schema));
        let batches_for_encode = if all_batches.is_empty() {
            vec![RecordBatch::new_empty(Arc::clone(&compacted_schema))]
        } else {
            all_batches
                .into_iter()
                .map(|b| compact_batch_schema_metadata_65kb(&b, &compacted_schema))
                .collect::<Result<Vec<_>>>()?
        };

        let encoded = if self.format == TableFormat::Excel {
            encode_batches_to_excel_bytes(
                &compacted_schema,
                &batches_for_encode,
                eff_write_fmt.excel_sheet.as_deref(),
                existing_excel_workbook_bytes.as_deref(),
                options.preserve_arrow_metadata,
            )?
        } else {
            encode_format_batches_for_uri(
                self.format,
                Some(&file_uri),
                &compacted_schema,
                &batches_for_encode,
                options.target_chunk_rows.max(1),
                options.preserve_arrow_metadata,
                &eff_write_fmt,
            )?
        };
        file_uri.write_bytes(&encoded).await?;
        report.files_written = 1;

        if options.preserve_arrow_metadata && self.needs_sidecar_for_metadata(&compacted_schema) {
            if let Ok(sc) = self.schema_sidecar_uri() {
                let _ = sc
                    .write_bytes(&serialize_arrow_schema_json(&compacted_schema)?)
                    .await;
            }
        }

        *self.cached_schema.write().await = Some(compacted_schema);
        Ok(report)
    }

    fn needs_sidecar_for_metadata(&self, schema: &Schema) -> bool {
        if !matches!(
            self.format,
            TableFormat::Json | TableFormat::JsonLines | TableFormat::Csv | TableFormat::Tsv
        ) {
            return false;
        }
        if !schema.metadata().is_empty() {
            return true;
        }
        schema.fields().iter().any(|f| {
            !f.metadata().is_empty()
                || matches!(
                    f.data_type(),
                    DataType::Timestamp(_, _)
                        | DataType::Binary
                        | DataType::LargeBinary
                        | DataType::FixedSizeBinary(_)
                        | DataType::FixedSizeList(_, _)
                        | DataType::Int8
                        | DataType::Int16
                        | DataType::Int32
                        | DataType::UInt8
                        | DataType::UInt16
                        | DataType::UInt32
                        | DataType::UInt64
                        | DataType::Float32
                )
        })
    }

    /// Streamed Arrow reader across single-file and multi-part folder tables, pushing down column
    /// projections, row predicates, early-stop `LIMIT`, and Arrow `Schema`/`Field` statistics metadata!
    pub async fn read_arrow_stream(
        &self,
        raw_options: &TableReadOptions,
    ) -> Result<RecordBatchStream> {
        // Delegate full relational SQL (`SELECT`, `GROUP BY`, `VIEW`, `SORT`, ...) to `query_stream`
        if let Some(ref expr) = raw_options.filter {
            if matches!(
                expr,
                Expression::Select(_)
                    | Expression::Group(_)
                    | Expression::View(_)
                    | Expression::Project(_)
                    | Expression::Sort(_)
                    | Expression::Limit(_)
            ) {
                return Box::pin(self.query_stream(expr)).await;
            }
        }

        let table_schema = if self.format == TableFormat::Excel
            && raw_options.format.excel_sheet.is_some()
        {
            let target_uri = if self.is_folder {
                let parts = self.list_part_uris().await?;
                match parts.into_iter().next() {
                    Some(u) => u,
                    None => return Ok(Box::pin(stream::empty())),
                }
            } else {
                self.storage_uri()
            };
            match target_uri.read_mmap().await {
                Ok(mapped) => {
                    let s = infer_format_schema_from_mapped(
                        self.format,
                        &mapped,
                        &raw_options.format,
                    );
                    drop(mapped);
                    match s {
                        Ok(sch) => sch,
                        Err(e) if is_not_found_error(&e) => return Ok(Box::pin(stream::empty())),
                        Err(e) => return Err(e),
                    }
                }
                Err(e) if is_not_found_error(&e) => return Ok(Box::pin(stream::empty())),
                Err(e) => return Err(e),
            }
        } else {
            match self.schema().await {
                Ok(s) => s,
                Err(e) if is_not_found_error(&e) => return Ok(Box::pin(stream::empty())),
                Err(e) => return Err(e),
            }
        };

        let parts = match self.list_part_uris().await {
            Ok(p) => p,
            Err(e) if is_not_found_error(&e) => return Ok(Box::pin(stream::empty())),
            Err(e) => return Err(e),
        };
        if parts.is_empty() {
            return Ok(Box::pin(stream::empty()));
        }

        let (eff_options, needs_by_dedup) =
            crate::table::io_modes::prepare_read_options_for_by(Some(&table_schema), raw_options)?;
        let options = &eff_options;

        let (target_schema, proj_indices_opt) = match &options.projection {
            Some(cols) => {
                let (ps, idx) = resolve_projection_indices(&table_schema, cols)?;
                (ps, Some(idx))
            }
            None => (Arc::clone(&table_schema), None),
        };

        // Include filter-referenced columns during decode, then trim to `target_schema`
        let read_indices_opt = match (&proj_indices_opt, &options.filter) {
            (Some(p_idx), Some(pred)) => {
                let mut ext = p_idx.clone();
                for col_name in pred.referenced_columns() {
                    if let Some(c_idx) =
                        crate::table::schema_ops::resolve_column_index(&table_schema, &col_name)
                    {
                        if !ext.contains(&c_idx) {
                            ext.push(c_idx);
                        }
                    }
                }
                ext.sort_unstable();
                Some(ext)
            }
            (p, _) => p.clone(),
        };

        let read_schema = match &read_indices_opt {
            Some(idx) => Arc::new(
                table_schema
                    .project(idx)
                    .map_err(|e| Error::Cache(format!("read_schema projection failed: {e}")))?,
            ),
            None => Arc::clone(&table_schema),
        };

        let fmt = self.format;
        let full_schema_clone = Arc::clone(&table_schema);
        let batch_size = options.batch_size.max(1);
        let fmt_read_opts = self.effective_read_opts(&options.format);
        let pred_opt = options.filter.clone();
        let trim_needed = proj_indices_opt != read_indices_opt;
        let out_schema_clone = Arc::clone(&target_schema);

        let parallelism = if parts.len() <= 1 {
            1
        } else {
            crate::table::parallel::AdaptiveComputeBudget::probe_live()
                .io_parallelism
                .min(parts.len())
                .max(1)
        };
        let spawn_cpu = parts.len() > 1;
        let read_idx_arc: Option<Arc<Vec<usize>>> = read_indices_opt.map(Arc::new);
        let f_opts_arc = Arc::new(fmt_read_opts);
        let pred_arc = pred_opt.map(Arc::new);

        let raw_stream: RecordBatchStream = Box::pin(
            stream::iter(parts)
                .map(move |part_uri| {
                    let full_sch = Arc::clone(&full_schema_clone);
                    let r_idx = read_idx_arc.clone();
                    let r_sch = Arc::clone(&read_schema);
                    let out_sch = Arc::clone(&out_schema_clone);
                    let filter_opt = pred_arc.clone();
                    let f_opts = Arc::clone(&f_opts_arc);
                    async move {
                        let mapped = match part_uri.read_mmap().await {
                            Ok(m) => m,
                            Err(e) if is_not_found_error(&e) => return Vec::new(),
                            Err(e) => return vec![Err(e)],
                        };
                        if mapped.is_empty() {
                            return Vec::new();
                        }

                        let decode_and_filter = move || -> Vec<Result<RecordBatch>> {
                            let decoded_res = decode_part_aligned(
                                fmt,
                                &mapped,
                                &full_sch,
                                &r_sch,
                                r_idx.as_deref().map(Vec::as_slice),
                                batch_size,
                                &f_opts,
                            );
                            drop(mapped); // Immediately release OS mmap!
                            match decoded_res {
                                Err(e) => vec![Err(e)],
                                Ok(batches) => {
                                    let mut ready = Vec::with_capacity(batches.len());
                                    for b in batches {
                                        if b.num_rows() == 0 {
                                            continue;
                                        }
                                        let fb = if let Some(ref pred) = filter_opt {
                                            match filter_record_batch(pred, &b) {
                                                Ok(x) if x.num_rows() == 0 => continue,
                                                Ok(x) => x,
                                                Err(e) => {
                                                    ready.push(Err(e));
                                                    return ready;
                                                }
                                            }
                                        } else {
                                            b
                                        };
                                        let final_b = if trim_needed {
                                            match align_existing_batch_to_schema(&fb, &out_sch) {
                                                Ok(tb) => tb,
                                                Err(e) => {
                                                    ready.push(Err(e));
                                                    return ready;
                                                }
                                            }
                                        } else {
                                            fb
                                        };
                                        ready.push(Ok(final_b));
                                    }
                                    ready
                                }
                            }
                        };

                        #[cfg(not(target_arch = "wasm32"))]
                        {
                            if spawn_cpu {
                                match tokio::task::spawn_blocking(decode_and_filter).await {
                                    Ok(v) => v,
                                    Err(e) => vec![Err(Error::Cache(format!(
                                        "parallel part decode join error: {e}"
                                    )))],
                                }
                            } else {
                                decode_and_filter()
                            }
                        }
                        #[cfg(target_arch = "wasm32")]
                        {
                            let _ = spawn_cpu;
                            decode_and_filter()
                        }
                    }
                })
                .buffered(parallelism)
                .flat_map(stream::iter),
        );

        let limited = if needs_by_dedup {
            crate::table::io_modes::wrap_stream_with_read_by_dedup(raw_stream, raw_options)
        } else {
            match options.limit {
                Some(lim) => slice_stream_limit_offset(raw_stream, 0, Some(lim)),
                None => raw_stream,
            }
        };

        if raw_options.collect_stats {
            let stats_schema = match &raw_options.projection {
                Some(cols) => resolve_projection_indices(&table_schema, cols)?.0,
                None => Arc::clone(&target_schema),
            };
            let ncols = stats_schema.fields().len();
            let fsources = stats_schema
                .fields()
                .iter()
                .map(|f| Some(f.name().clone()))
                .collect();
            let expr_tag = options.filter.clone().unwrap_or(Expression::Wildcard);
            Ok(wrap_stream_with_stats(
                limited,
                expr_tag,
                ncols,
                fsources,
                HashMap::new(),
            ))
        } else {
            Ok(limited)
        }
    }

    /// Executes any SQL / relational / filter `Expression` over this file or folder table
    /// with column projection pushdown, streaming `WHERE` filter, and early-stop `LIMIT`!
    pub async fn query_stream(&self, expr: &Expression) -> Result<RecordBatchStream> {
        let table_schema = match self.schema().await {
            Ok(s) => s,
            Err(e) if is_not_found_error(&e) => return Ok(Box::pin(stream::empty())),
            Err(e) => return Err(e),
        };
        let plan = plan_iceberg_pushdown(expr, &table_schema, "main", "created_at_ns");
        let read_opts = TableReadOptions {
            projection: plan
                .projected_indices
                .as_ref()
                .map(|_| plan.projected_columns.clone()),
            filter: plan.filter.clone(),
            batch_size: 4096,
            limit: plan.unordered_early_limit,
            collect_stats: false,
            ..Default::default()
        };
        let projected_schema = match &plan.projected_indices {
            Some(idx) => Arc::new(
                table_schema
                    .project(idx)
                    .map_err(|e| Error::Cache(format!("query_stream projection failed: {e}")))?,
            ),
            None => Arc::clone(&table_schema),
        };
        let base_stream = self.read_arrow_stream(&read_opts).await?;
        execute_expression_stream_with_meta(expr, base_stream, projected_schema, HashMap::new())
    }

    pub async fn update_where(
        &self,
        filter: &Expression,
        assignments: &[(String, Expression)],
    ) -> Result<u64> {
        if assignments.is_empty() {
            return Ok(0);
        }
        let _guard = self.write_lock.lock().await;
        let table_schema = match self.schema().await {
            Ok(s) => s,
            Err(e) if is_not_found_error(&e) => return Ok(0),
            Err(e) => return Err(e),
        };
        let parts = match self.list_part_uris().await {
            Ok(p) => p,
            Err(e) if is_not_found_error(&e) => return Ok(0),
            Err(e) => return Err(e),
        };

        let eff_read = self.effective_read_opts(&FormatReadOptions::default());
        let eff_write = self.effective_write_opts(&FormatWriteOptions::default());
        let compacted_schema = Arc::new(compact_schema_metadata_65kb(&table_schema));

        let mut total_updated = 0u64;
        for part_uri in parts {
            let mapped = match part_uri.read_mmap().await {
                Ok(m) => m,
                Err(e) if is_not_found_error(&e) => continue,
                Err(e) => return Err(e),
            };
            if mapped.is_empty() {
                continue;
            }
            let existing_excel_wb = if self.format == TableFormat::Excel && !self.is_folder {
                Some(mapped.as_slice().to_vec())
            } else {
                None
            };
            let batches = decode_part_aligned(
                self.format,
                &mapped,
                &table_schema,
                &table_schema,
                None,
                4096,
                &eff_read,
            )?;
            drop(mapped); // Drop mmap BEFORE overwriting `part_uri` on Windows!

            let mut part_changed = false;
            let mut updated_batches = Vec::with_capacity(batches.len());
            for b in batches {
                let (ub, matched) = update_record_batch_where(&b, filter, assignments)?;
                if matched > 0 {
                    part_changed = true;
                    total_updated += matched;
                }
                updated_batches.push(compact_batch_schema_metadata_65kb(&ub, &compacted_schema)?);
            }

            if part_changed {
                let encoded = if self.format == TableFormat::Excel && !self.is_folder {
                    encode_batches_to_excel_bytes(
                        &compacted_schema,
                        &updated_batches,
                        eff_write.excel_sheet.as_deref(),
                        existing_excel_wb.as_deref(),
                        true,
                    )?
                } else {
                    encode_format_batches_for_uri(
                        self.format,
                        Some(&part_uri),
                        &compacted_schema,
                        &updated_batches,
                        4096,
                        true,
                        &eff_write,
                    )?
                };
                part_uri.write_bytes(&encoded).await?;
            }
        }
        Ok(total_updated)
    }

    pub async fn delete_where(&self, filter: &Expression) -> Result<u64> {
        let _guard = self.write_lock.lock().await;
        let table_schema = match self.schema().await {
            Ok(s) => s,
            Err(e) if is_not_found_error(&e) => return Ok(0),
            Err(e) => return Err(e),
        };
        let parts = match self.list_part_uris().await {
            Ok(p) => p,
            Err(e) if is_not_found_error(&e) => return Ok(0),
            Err(e) => return Err(e),
        };

        let eff_read = self.effective_read_opts(&FormatReadOptions::default());
        let eff_write = self.effective_write_opts(&FormatWriteOptions::default());
        let compacted_schema = Arc::new(compact_schema_metadata_65kb(&table_schema));

        let mut total_deleted = 0u64;
        for part_uri in parts {
            let mapped = match part_uri.read_mmap().await {
                Ok(m) => m,
                Err(e) if is_not_found_error(&e) => continue,
                Err(e) => return Err(e),
            };
            if mapped.is_empty() {
                continue;
            }
            let existing_excel_wb = if self.format == TableFormat::Excel && !self.is_folder {
                Some(mapped.as_slice().to_vec())
            } else {
                None
            };
            let batches = decode_part_aligned(
                self.format,
                &mapped,
                &table_schema,
                &table_schema,
                None,
                4096,
                &eff_read,
            )?;
            drop(mapped); // Drop mmap BEFORE deleting/overwriting `part_uri` on Windows!

            let mut part_deleted = 0u64;
            let mut kept_batches = Vec::with_capacity(batches.len());
            for b in batches {
                let (kb, del) = delete_record_batch_where(&b, filter)?;
                part_deleted += del;
                if kb.num_rows() > 0 {
                    kept_batches.push(compact_batch_schema_metadata_65kb(&kb, &compacted_schema)?);
                }
            }

            if part_deleted > 0 {
                total_deleted += part_deleted;
                if kept_batches.is_empty() && self.is_folder {
                    let _ = part_uri.delete().await;
                } else {
                    let encoded = if self.format == TableFormat::Excel && !self.is_folder {
                        let non_empty_or_header = if kept_batches.is_empty() {
                            vec![RecordBatch::new_empty(Arc::clone(&compacted_schema))]
                        } else {
                            kept_batches
                        };
                        encode_batches_to_excel_bytes(
                            &compacted_schema,
                            &non_empty_or_header,
                            eff_write.excel_sheet.as_deref(),
                            existing_excel_wb.as_deref(),
                            true,
                        )?
                    } else {
                        encode_format_batches_for_uri(
                            self.format,
                            Some(&part_uri),
                            &compacted_schema,
                            &kept_batches,
                            4096,
                            true,
                            &eff_write,
                        )?
                    };
                    part_uri.write_bytes(&encoded).await?;
                }
            }
        }
        Ok(total_deleted)
    }

    pub async fn compact(&self, target_chunk_rows: usize) -> Result<usize> {
        if !self.is_folder {
            return Ok(1);
        }
        let _guard = self.write_lock.lock().await;
        let table_schema = match self.schema().await {
            Ok(s) => s,
            Err(e) if is_not_found_error(&e) => return Ok(0),
            Err(e) => return Err(e),
        };
        let parts = self.list_part_uris().await?;
        if parts.len() <= 1 {
            return Ok(parts.len());
        }

        // Preserve existing folder part compression (e.g. `.jsonl.gz`) during compaction!
        let mut compact_opts = self.effective_write_opts(&FormatWriteOptions::default());
        if let Some(first_part) = parts.first() {
            match crate::compression::detect_codec_from_path(&first_part.effective_target_path()) {
                Some(crate::compression::CompressionCodec::Gzip) => {
                    compact_opts.compression = TableCompression::Gzip;
                }
                Some(crate::compression::CompressionCodec::Zstd) => {
                    compact_opts.compression = TableCompression::Zstd;
                }
                Some(crate::compression::CompressionCodec::Lz4) => {
                    compact_opts.compression = TableCompression::Lz4;
                }
                Some(crate::compression::CompressionCodec::Deflate) => {
                    compact_opts.compression = TableCompression::Deflate;
                }
                _ => {}
            }
        }

        let eff_read = self.effective_read_opts(&FormatReadOptions::default());
        let mut all_batches = Vec::new();
        for p in &parts {
            let mapped = p.read_mmap().await?;
            if !mapped.is_empty() {
                let batches = decode_part_aligned(
                    self.format,
                    &mapped,
                    &table_schema,
                    &table_schema,
                    None,
                    4096,
                    &eff_read,
                )?;
                all_batches.extend(batches);
            }
            drop(mapped);
        }

        for p in parts {
            let _ = p.delete().await;
        }
        if all_batches.is_empty() {
            return Ok(0);
        }

        let chunk_rows = target_chunk_rows.max(1);
        let merged = arrow_select::concat::concat_batches(&table_schema, &all_batches)
            .map_err(|e| Error::Cache(format!("compact concat failed: {e}")))?;
        let mut files_after = 0usize;
        for slice in chunk_record_batch(&merged, chunk_rows) {
            if slice.num_rows() == 0 {
                continue;
            }
            let part_uri = self.next_part_uri(&compact_opts)?;
            let encoded = encode_format_batches_for_uri(
                self.format,
                Some(&part_uri),
                &table_schema,
                std::slice::from_ref(&slice),
                chunk_rows,
                true,
                &compact_opts,
            )?;
            part_uri.write_bytes(&encoded).await?;
            files_after += 1;
        }
        Ok(files_after)
    }
}

fn detect_is_folder_layout(format: TableFormat, uri: &URI) -> bool {
    let check_uri = if format == TableFormat::Excel {
        clean_excel_storage_uri(uri)
    } else {
        uri.clone()
    };
    // Check if URI explicitly addresses a `.zip` archive root (`bundle.zip#`) or inner directory (`bundle.zip#dir/`)
    if let Ok(Some(zspec)) = crate::compression::ZipUriSpec::parse_from_uri(&check_uri) {
        if zspec.entry_path.is_empty() || zspec.entry_path.ends_with('/') {
            return true;
        }
        let base = zspec
            .entry_path
            .rsplit('/')
            .next()
            .unwrap_or(&zspec.entry_path);
        return !format.matches_filename(base);
    }
    let path = check_uri.effective_target_path();
    if path.ends_with('/') {
        return true;
    }
    let base = path.rsplit('/').next().unwrap_or(&path);
    !format.matches_filename(base)
}

// =============================================================================
// First-Class Concrete Format Table Wrappers
// =============================================================================

macro_rules! define_uri_format_table {
    ($struct_name:ident, $fmt:expr, $doc:expr) => {
        #[doc = $doc]
        #[derive(Debug, Clone)]
        pub struct $struct_name {
            pub(crate) engine: UriFormatEngine,
        }

        impl $struct_name {
            pub fn open(uri: URI) -> Self {
                Self {
                    engine: UriFormatEngine::new($fmt, uri),
                }
            }

            pub fn open_folder(uri: URI) -> Self {
                Self {
                    engine: UriFormatEngine::new_with_layout($fmt, uri, true),
                }
            }

            pub fn open_file(uri: URI) -> Self {
                Self {
                    engine: UriFormatEngine::new_with_layout($fmt, uri, false),
                }
            }

            pub fn is_folder(&self) -> bool {
                self.engine.is_folder()
            }
        }
    };
}

define_uri_format_table!(
    ArrowIpcTable,
    TableFormat::ArrowIpc,
    "Standardized Apache Arrow IPC File (`.arrow` / `.ipc`) & Multi-Part Folder Table."
);
define_uri_format_table!(
    ParquetTable,
    TableFormat::Parquet,
    "Apache Parquet Columnar File (`.parquet`) & Multi-Part Folder Table with Projection Pushdown."
);
define_uri_format_table!(
    JsonTable,
    TableFormat::Json,
    "JSON Array File (`.json`) & Multi-Part Folder Table."
);
define_uri_format_table!(
    JsonLinesTable,
    TableFormat::JsonLines,
    "Newline-Delimited JSON Lines File (`.jsonl` / `.ndjson`) & Multi-Part Folder Table."
);
define_uri_format_table!(
    CsvTable,
    TableFormat::Csv,
    "Comma-Separated Values File (`.csv`) & Multi-Part Folder Table."
);
define_uri_format_table!(
    TsvTable,
    TableFormat::Tsv,
    "Tab-Separated Values File (`.tsv`) & Multi-Part Folder Table."
);
define_uri_format_table!(
    AvroTable,
    TableFormat::Avro,
    "Apache Avro Object Container File (`Obj\\x01`, `.avro`) & Multi-Part Folder Table."
);
define_uri_format_table!(
    ExcelTable,
    TableFormat::Excel,
    "Pure-Rust Microsoft Excel OpenXML Workbook (`.xlsx` / `.xlsm`) & Multi-Part Folder Table."
);

// =============================================================================
// Iceberg v3 Format Table Adapter (`IcebergFormatTable`)
// =============================================================================

/// Adapts [`IcebergTable`] (Apache Iceberg v3) to the unified [`crate::table::BaseTable`] interface,
/// supporting lazy optimistic auto-create on first write, auto-cast, auto-add-columns schema evolution,
/// `DeletionVector` deletes, `UPDATE ... WHERE`, and full SQL / `Expression` zone-map pushdown!
#[derive(Clone)]
pub struct IcebergFormatTable {
    uri: URI,
    root_url: URL,
    config: IcebergConfig,
    inner: Arc<RwLock<Option<Arc<IcebergTable>>>>,
    write_lock: Arc<tokio::sync::Mutex<()>>,
}

impl std::fmt::Debug for IcebergFormatTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IcebergFormatTable")
            .field("uri", &self.uri.to_string())
            .finish()
    }
}

impl IcebergFormatTable {
    pub fn wrap(table: Arc<IcebergTable>) -> Self {
        let root_url = table.root_url().clone();
        let uri = URI::Url(root_url.clone());
        let config = table.config().clone();
        Self {
            uri,
            root_url,
            config,
            inner: Arc::new(RwLock::new(Some(table))),
            write_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub fn open_lazy(uri: URI, config: IcebergConfig) -> Result<Self> {
        let root_url = match &uri {
            URI::Url(URL::Iceberg(ice)) => ice.resolve_storage_url()?,
            URI::Url(u) => u.clone(),
            other => other.to_url()?,
        };
        Ok(Self {
            uri,
            root_url,
            config,
            inner: Arc::new(RwLock::new(None)),
            write_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// Optimistically loads existing `IcebergTable` metadata if present (zero `exists()` call —
    /// reads `metadata/version-hint.text` directly via `open_existing` and returns `None` on `NotFound`!).
    pub async fn try_get_table(&self) -> Result<Option<Arc<IcebergTable>>> {
        if let Some(ref t) = *self.inner.read().await {
            return Ok(Some(Arc::clone(t)));
        }
        match IcebergTable::open_existing(self.root_url.clone(), self.config.clone()).await {
            Ok(tbl) => {
                let opened = Arc::new(tbl);
                *self.inner.write().await = Some(Arc::clone(&opened));
                Ok(Some(opened))
            }
            Err(e) if is_not_found_error(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn uri(&self) -> &URI {
        &self.uri
    }

    pub async fn schema(&self) -> Result<Arc<Schema>> {
        let tbl = self.try_get_table().await?.ok_or_else(|| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("Iceberg table '{}' has not been created yet", self.uri),
            ))
        })?;
        Ok(Arc::clone(tbl.arrow_schema()))
    }

    pub async fn stats(&self) -> Result<TableStats> {
        let Some(tbl) = self.try_get_table().await? else {
            return Ok(TableStats {
                format: TableFormat::Iceberg,
                uri: self.uri.to_string(),
                is_folder: true,
                row_count: Some(0),
                file_count: 0,
                total_bytes: 0,
                column_count: 0,
                extra: BTreeMap::new(),
            });
        };
        let istats = tbl.stats();
        let plan_stats = tbl
            .explain_query(&Expression::Wildcard)
            .await
            .unwrap_or_default();
        let live_batches = tbl
            .scan_batches(IcebergScanRequest::on_branch(MAIN_BRANCH))
            .await
            .unwrap_or_default();
        let live_rows: u64 = live_batches.iter().map(|b| b.num_rows() as u64).sum();
        let mut extra = BTreeMap::new();
        extra.insert("format_version".to_string(), json!(istats.format_version));
        extra.insert("snapshots".to_string(), json!(istats.snapshot_count));
        extra.insert("branches".to_string(), json!(istats.branches));
        extra.insert("next_row_id".to_string(), json!(istats.next_row_id));

        Ok(TableStats {
            format: TableFormat::Iceberg,
            uri: self.uri.to_string(),
            is_folder: true,
            row_count: Some(live_rows),
            file_count: plan_stats.files_total,
            total_bytes: 0,
            column_count: tbl.arrow_schema().fields().len(),
            extra,
        })
    }

    pub async fn write_arrow_stream(
        &self,
        mut input: RecordBatchStream,
        options: &TableWriteOptions,
    ) -> Result<TableWriteReport> {
        if options.mode.requires_by_selector() {
            crate::table::io_modes::require_by_selector_for_mode(options.mode, options.by.as_ref())?;
        }

        let _guard = self.write_lock.lock().await;
        let mut report = TableWriteReport::default();
        let branch = options
            .format
            .iceberg_branch
            .as_deref()
            .map(normalize_branch_name)
            .unwrap_or_else(|| MAIN_BRANCH.to_string());

        let existing_opt = self.try_get_table().await?;
        if options.mode == WriteMode::ErrorIfExists && existing_opt.is_some() {
            return Err(Error::Config(format!(
                "Iceberg table '{}' already exists (WriteMode::ErrorIfExists)",
                self.uri
            )));
        }

        let uses_keyed_mode = options.mode.requires_by_selector()
            || options
                .by
                .as_ref()
                .is_some_and(|b| !b.columns.is_empty());

        if uses_keyed_mode {
            return self
                .write_iceberg_keyed_mode_locked(input, options, &branch, existing_opt)
                .await;
        }

        let mut active_table: Option<Arc<IcebergTable>> = match existing_opt {
            Some(tbl) if options.mode != WriteMode::Overwrite => Some(tbl),
            Some(old_tbl) => {
                self.wipe_iceberg_root(&old_tbl).await;
                *self.inner.write().await = None;
                None
            }
            None => None,
        };

        let mut current_schema_opt: Option<Arc<Schema>> =
            active_table.as_ref().map(|t| Arc::clone(t.arrow_schema()));
        let mut branch_checked = false;

        // Stream incoming batches chunk-by-chunk directly into `IcebergTable::append_batch` (`O(chunk)` RAM!)
        while let Some(item) = input.next().await {
            let raw_b = item?;
            if raw_b.num_rows() == 0 {
                continue;
            }
            let b = upgrade_batch_timestamps_to_ns(&raw_b)?;

            let cur_sch = match current_schema_opt.take() {
                Some(s) => s,
                None => {
                    if !options.auto_create {
                        return Err(Error::Io(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            format!("Iceberg table '{}' not found (auto_create=false)", self.uri),
                        )));
                    }
                    report.created_table = true;
                    b.schema()
                }
            };

            let res = evolve_and_align_batch(
                cur_sch.as_ref(),
                &b,
                options.auto_cast,
                options.auto_add_columns,
            )?;
            let schema_added_cols = res.schema_changed || !res.added_columns.is_empty();
            for c in res.added_columns {
                if !report.added_columns.contains(&c) {
                    report.added_columns.push(c);
                }
            }
            for c in res.casted_columns {
                if !report.casted_columns.contains(&c) {
                    report.casted_columns.push(c);
                }
            }
            let evolved_schema = res.evolved_schema;

            // If a mid-stream or append batch added new columns or promoted nullability on an existing Iceberg table,
            // flush & migrate existing rows onto the widened `evolved_schema`!
            let mut migrated_batches: Vec<RecordBatch> = Vec::new();
            if schema_added_cols {
                if let Some(ref old_tbl) = active_table {
                    let _ = old_tbl.flush_branch(&branch).await;
                    let old_batches = old_tbl
                        .scan_batches(IcebergScanRequest::on_branch(&branch))
                        .await?;
                    for ob in old_batches {
                        migrated_batches.push(align_existing_batch_to_schema(&ob, &evolved_schema)?);
                    }
                    self.wipe_iceberg_root(old_tbl).await;
                    *self.inner.write().await = None;
                    active_table = None;
                    branch_checked = false;
                }
            }

            let tbl = match &active_table {
                Some(t) => Arc::clone(t),
                None => {
                    let mut cfg = self.config.clone();
                    if options.target_chunk_rows > 0 {
                        cfg.chunk_size_rows = options.target_chunk_rows;
                        cfg.auto_commit_rows = options.target_chunk_rows;
                    }
                    let created = Arc::new(
                        IcebergTable::open_or_create(
                            self.root_url.clone(),
                            Arc::clone(&evolved_schema),
                            cfg,
                        )
                        .await?,
                    );
                    *self.inner.write().await = Some(Arc::clone(&created));
                    active_table = Some(Arc::clone(&created));
                    created
                }
            };

            if !branch_checked {
                if branch != MAIN_BRANCH && !tbl.metadata().refs.contains_key(&branch) {
                    let _ = tbl.create_branch(&branch, Some(MAIN_BRANCH)).await;
                }
                branch_checked = true;
            }

            for hist in migrated_batches {
                tbl.append_batch(&branch, hist).await?;
            }

            report.rows_written += res.aligned_batch.num_rows() as u64;
            report.batches_written += 1;
            tbl.append_batch(&branch, res.aligned_batch).await?;
            current_schema_opt = Some(evolved_schema);
        }

        report.rows_inserted = report.rows_written;

        if let Some(ref tbl) = active_table {
            if report.rows_written > 0 {
                let _ = tbl.flush_branch(&branch).await?;
                report.files_written = tbl
                    .explain_query(&Expression::Wildcard)
                    .await
                    .map_or(1, |p| p.files_total.max(1));
            }
        }
        Ok(report)
    }

    async fn write_iceberg_keyed_mode_locked(
        &self,
        mut input: RecordBatchStream,
        options: &TableWriteOptions,
        branch: &str,
        existing_opt: Option<Arc<IcebergTable>>,
    ) -> Result<TableWriteReport> {
        let mut report = TableWriteReport::default();
        let mut mentioned_raw_columns: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut incoming_batches: Vec<RecordBatch> = Vec::new();
        let mut active_table = match existing_opt {
            Some(tbl) if options.mode != WriteMode::Overwrite => Some(tbl),
            Some(old_tbl) => {
                self.wipe_iceberg_root(&old_tbl).await;
                *self.inner.write().await = None;
                None
            }
            None => None,
        };
        let mut current_schema_opt: Option<Arc<Schema>> =
            active_table.as_ref().map(|t| Arc::clone(t.arrow_schema()));
        let mut schema_added_cols = false;

        while let Some(item) = input.next().await {
            let raw_b = item?;
            if raw_b.num_rows() == 0 {
                continue;
            }
            for f in raw_b.schema().fields() {
                mentioned_raw_columns.insert(f.name().clone());
            }
            let b = upgrade_batch_timestamps_to_ns(&raw_b)?;
            let cur_sch = match current_schema_opt.take() {
                Some(s) => s,
                None => {
                    if !options.auto_create {
                        return Err(Error::Io(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            format!("Iceberg table '{}' not found (auto_create=false)", self.uri),
                        )));
                    }
                    report.created_table = true;
                    b.schema()
                }
            };
            let res = evolve_and_align_batch(
                cur_sch.as_ref(),
                &b,
                options.auto_cast,
                options.auto_add_columns,
            )?;
            if res.schema_changed || !res.added_columns.is_empty() {
                schema_added_cols = true;
            }
            for c in res.added_columns {
                if !report.added_columns.contains(&c) {
                    report.added_columns.push(c);
                }
            }
            for c in res.casted_columns {
                if !report.casted_columns.contains(&c) {
                    report.casted_columns.push(c);
                }
            }
            current_schema_opt = Some(res.evolved_schema);
            incoming_batches.push(res.aligned_batch);
            report.batches_written += 1;
        }

        if incoming_batches.is_empty() {
            if options.mode == WriteMode::OverwriteRange {
                if let (Some(tbl), Some(by)) = (&active_table, options.by.as_ref()) {
                    if let Some(pred) = crate::table::io_modes::build_overwrite_range_predicate(
                        tbl.arrow_schema(),
                        &[],
                        by,
                    )? {
                        let _ = tbl.flush_branch(branch).await;
                        report.rows_deleted = tbl.delete_where(branch, &pred).await?;
                    }
                }
            }
            return Ok(report);
        }

        let evolved_schema = current_schema_opt.unwrap();
        for ib in &mut incoming_batches {
            if ib.schema().as_ref() != evolved_schema.as_ref() {
                *ib = align_existing_batch_to_schema(ib, &evolved_schema)?;
            }
        }

        // If new columns were added onto an existing Iceberg table, migrate existing rows cleanly first
        if schema_added_cols {
            if let Some(ref old_tbl) = active_table {
                let _ = old_tbl.flush_branch(branch).await;
                let old_batches = old_tbl
                    .scan_batches(IcebergScanRequest::on_branch(branch))
                    .await?;
                let mut migrated = Vec::with_capacity(old_batches.len());
                for ob in old_batches {
                    migrated.push(align_existing_batch_to_schema(&ob, &evolved_schema)?);
                }
                self.wipe_iceberg_root(old_tbl).await;
                *self.inner.write().await = None;
                let mut cfg = self.config.clone();
                if options.target_chunk_rows > 0 {
                    cfg.chunk_size_rows = options.target_chunk_rows;
                    cfg.auto_commit_rows = options.target_chunk_rows;
                }
                let recreated = Arc::new(
                    IcebergTable::open_or_create(
                        self.root_url.clone(),
                        Arc::clone(&evolved_schema),
                        cfg,
                    )
                    .await?,
                );
                if branch != MAIN_BRANCH && !recreated.metadata().refs.contains_key(branch) {
                    let _ = recreated.create_branch(branch, Some(MAIN_BRANCH)).await;
                }
                for mb in migrated {
                    recreated.append_batch(branch, mb).await?;
                }
                let _ = recreated.flush_branch(branch).await?;
                *self.inner.write().await = Some(Arc::clone(&recreated));
                active_table = Some(recreated);
            }
        }

        let tbl = match &active_table {
            Some(t) => Arc::clone(t),
            None => {
                let mut cfg = self.config.clone();
                if options.target_chunk_rows > 0 {
                    cfg.chunk_size_rows = options.target_chunk_rows;
                    cfg.auto_commit_rows = options.target_chunk_rows;
                }
                let created = Arc::new(
                    IcebergTable::open_or_create(
                        self.root_url.clone(),
                        Arc::clone(&evolved_schema),
                        cfg,
                    )
                    .await?,
                );
                *self.inner.write().await = Some(Arc::clone(&created));
                created
            }
        };

        if branch != MAIN_BRANCH && !tbl.metadata().refs.contains_key(branch) {
            let _ = tbl.create_branch(branch, Some(MAIN_BRANCH)).await;
        }
        let _ = tbl.flush_branch(branch).await;

        let batches_to_append: Vec<RecordBatch> = match options.mode {
            WriteMode::OverwriteRange => {
                let by = crate::table::io_modes::require_by_selector_for_mode(
                    options.mode,
                    options.by.as_ref(),
                )?;
                if !report.created_table {
                    if let Some(pred) = crate::table::io_modes::build_overwrite_range_predicate(
                        &evolved_schema,
                        &incoming_batches,
                        by,
                    )? {
                        report.rows_deleted = tbl.delete_where(branch, &pred).await?;
                    }
                }
                report.rows_inserted =
                    incoming_batches.iter().map(|b| b.num_rows() as u64).sum();
                incoming_batches
            }
            WriteMode::AppendBy => {
                let by = crate::table::io_modes::require_by_selector_for_mode(
                    options.mode,
                    options.by.as_ref(),
                )?;
                let (deduped_opt, dup_skipped) = crate::table::io_modes::deduplicate_batches_by(
                    &evolved_schema,
                    &incoming_batches,
                    by,
                )?;
                report.rows_skipped += dup_skipped;
                let Some(deduped) = deduped_opt else {
                    return Ok(report);
                };
                let (_, key_indices) =
                    crate::table::io_modes::resolve_by_columns(&evolved_schema, &by.columns)?;
                let mut existing_keys = std::collections::HashSet::new();
                if !report.created_table {
                    let mut scan = IcebergScanRequest::on_branch(branch);
                    scan.projection = Some(key_indices.clone());
                    let existing_key_batches = tbl.scan_batches(scan).await?;
                    let dense_idx: Vec<usize> = (0..key_indices.len()).collect();
                    for kb in &existing_key_batches {
                        for k in
                            crate::table::io_modes::extract_batch_composite_keys(kb, &dense_idx)
                        {
                            existing_keys.insert(k);
                        }
                    }
                }
                let (new_opt, inserted, ex_skipped) =
                    crate::table::io_modes::filter_incoming_for_append_by(
                        &deduped,
                        &key_indices,
                        &existing_keys,
                    )?;
                report.rows_inserted = inserted;
                report.rows_skipped += ex_skipped;
                new_opt.into_iter().collect()
            }
            WriteMode::MergeBy => {
                let by = crate::table::io_modes::require_by_selector_for_mode(
                    options.mode,
                    options.by.as_ref(),
                )?;
                let (deduped_opt, dup_skipped) = crate::table::io_modes::deduplicate_batches_by(
                    &evolved_schema,
                    &incoming_batches,
                    by,
                )?;
                report.rows_skipped += dup_skipped;
                let Some(deduped) = deduped_opt else {
                    return Ok(report);
                };
                let mut planner = crate::table::io_modes::MergeByPlanner::new(
                    Arc::clone(&evolved_schema),
                    deduped,
                    by,
                    &mentioned_raw_columns,
                    options.merge_preserve_unmentioned_columns,
                )?;
                if !report.created_table {
                    let ex_batches = tbl
                        .scan_batches(IcebergScanRequest::on_branch(branch))
                        .await?;
                    for eb in &ex_batches {
                        let _ = planner.inspect_existing_batch(eb)?;
                    }
                    // Emit surgical Iceberg v3 DeletionVectors for matched keys only!
                    if let Some(del_pred) = planner.build_matched_keys_predicate() {
                        report.rows_deleted = tbl.delete_where(branch, &del_pred).await?;
                    }
                }
                let (merged_inc, updated, inserted) = planner.finalize()?;
                report.rows_updated = updated;
                report.rows_inserted = inserted;
                vec![merged_inc]
            }
            WriteMode::Append | WriteMode::Overwrite | WriteMode::ErrorIfExists => {
                if let Some(ref by) = options.by {
                    let (deduped_opt, skipped) = crate::table::io_modes::deduplicate_batches_by(
                        &evolved_schema,
                        &incoming_batches,
                        by,
                    )?;
                    report.rows_skipped += skipped;
                    let v: Vec<RecordBatch> = deduped_opt.into_iter().collect();
                    report.rows_inserted = v.iter().map(|b| b.num_rows() as u64).sum();
                    v
                } else {
                    report.rows_inserted =
                        incoming_batches.iter().map(|b| b.num_rows() as u64).sum();
                    incoming_batches
                }
            }
        };

        for batch in batches_to_append {
            if batch.num_rows() == 0 {
                continue;
            }
            report.rows_written += batch.num_rows() as u64;
            tbl.append_batch(branch, batch).await?;
        }
        if report.rows_written > 0 {
            let _ = tbl.flush_branch(branch).await?;
            report.files_written = tbl
                .explain_query(&Expression::Wildcard)
                .await
                .map_or(1, |p| p.files_total.max(1));
        }
        Ok(report)
    }

    async fn wipe_iceberg_root(&self, _old: &IcebergTable) {
        let root_uri = URI::Url(self.root_url.clone());
        if let Ok(mut st) = root_uri.ls(true).await {
            let mut files = Vec::new();
            while let Some(Ok(u)) = st.next().await {
                files.push(u);
            }
            for f in files {
                let _ = f.delete().await;
            }
        }
    }

    pub async fn read_arrow_stream(
        &self,
        raw_options: &TableReadOptions,
    ) -> Result<RecordBatchStream> {
        let Some(tbl) = self.try_get_table().await? else {
            return Ok(Box::pin(stream::empty()));
        };
        let (eff_options, needs_by_dedup) = crate::table::io_modes::prepare_read_options_for_by(
            Some(tbl.arrow_schema()),
            raw_options,
        )?;
        let options = &eff_options;

        let branch = options
            .format
            .iceberg_branch
            .as_deref()
            .unwrap_or(MAIN_BRANCH);

        if let Some(ref expr) = options.filter {
            let st = tbl.query_stream_on_branch(expr, branch).await?;
            let out = if needs_by_dedup {
                crate::table::io_modes::wrap_stream_with_read_by_dedup(st, raw_options)
            } else {
                match options.limit {
                    Some(lim) => slice_stream_limit_offset(st, 0, Some(lim)),
                    None => st,
                }
            };
            return Ok(out);
        }

        let mut scan = IcebergScanRequest::on_branch(branch);
        scan.snapshot_id = options.format.iceberg_snapshot_id;
        scan.as_of_timestamp_ns = options.format.iceberg_as_of_ns;
        if scan.snapshot_id.is_some() || scan.as_of_timestamp_ns.is_some() {
            scan.include_realtime_buffer = false;
        }

        let target_schema = if let Some(ref cols) = options.projection {
            let (ps, idx) = resolve_projection_indices(tbl.arrow_schema(), cols)?;
            scan.projection = Some(idx);
            ps
        } else {
            Arc::clone(tbl.arrow_schema())
        };

        let raw = tbl.scan_stream(scan).await?;
        let limited = if needs_by_dedup {
            crate::table::io_modes::wrap_stream_with_read_by_dedup(raw, raw_options)
        } else {
            match options.limit {
                Some(lim) => slice_stream_limit_offset(raw, 0, Some(lim)),
                None => raw,
            }
        };
        if raw_options.collect_stats {
            let stats_schema = match &raw_options.projection {
                Some(cols) => resolve_projection_indices(tbl.arrow_schema(), cols)?.0,
                None => Arc::clone(&target_schema),
            };
            let ncols = stats_schema.fields().len();
            let fsources = stats_schema
                .fields()
                .iter()
                .map(|f| Some(f.name().clone()))
                .collect();
            Ok(wrap_stream_with_stats(
                limited,
                Expression::Wildcard,
                ncols,
                fsources,
                HashMap::new(),
            ))
        } else {
            Ok(limited)
        }
    }

    pub async fn query_stream(&self, expr: &Expression) -> Result<RecordBatchStream> {
        let Some(tbl) = self.try_get_table().await? else {
            return Ok(Box::pin(stream::empty()));
        };
        tbl.query_stream(expr).await
    }

    pub async fn update_where(
        &self,
        filter: &Expression,
        assignments: &[(String, Expression)],
    ) -> Result<u64> {
        if assignments.is_empty() {
            return Ok(0);
        }
        let _guard = self.write_lock.lock().await;
        let Some(tbl) = self.try_get_table().await? else {
            return Ok(0);
        };
        let _ = tbl.flush_branch(MAIN_BRANCH).await?;
        let matching_batches = tbl.query_batches(filter).await?;
        if matching_batches.is_empty() {
            return Ok(0);
        }

        let mut updated_batches = Vec::with_capacity(matching_batches.len());
        let mut total_updated = 0u64;
        for b in &matching_batches {
            let (ub, cnt) = update_record_batch_where(b, filter, assignments)?;
            if cnt > 0 {
                total_updated += cnt;
                updated_batches.push(ub);
            }
        }
        if total_updated == 0 {
            return Ok(0);
        }

        // Mark old rows via Iceberg v3 DeletionVector + append updated rows!
        let _ = tbl.delete_where(MAIN_BRANCH, filter).await?;
        for ub in updated_batches {
            tbl.append_batch(MAIN_BRANCH, ub).await?;
        }
        let _ = tbl.flush_branch(MAIN_BRANCH).await?;
        Ok(total_updated)
    }

    pub async fn delete_where(&self, filter: &Expression) -> Result<u64> {
        let _guard = self.write_lock.lock().await;
        let Some(tbl) = self.try_get_table().await? else {
            return Ok(0);
        };
        tbl.delete_where(MAIN_BRANCH, filter).await
    }

    pub async fn compact(&self) -> Result<usize> {
        let _guard = self.write_lock.lock().await;
        let Some(tbl) = self.try_get_table().await? else {
            return Ok(0);
        };
        let rep = tbl.compact_branch(MAIN_BRANCH).await?;
        Ok(rep.files_after)
    }
}

// =============================================================================
// Low-Level Format Encoders & Decoders (Arrow IPC, Parquet, JSON, JSONL, CSV, TSV, Avro, Excel)
// =============================================================================

fn ensure_utf8_text_bytes(bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if std::str::from_utf8(bytes).is_ok() {
        std::borrow::Cow::Borrowed(bytes)
    } else {
        let decoded = crate::media::decode_bytes_to_utf8_string(bytes.to_vec(), None);
        std::borrow::Cow::Owned(decoded.into_bytes())
    }
}

pub(crate) fn infer_format_schema_from_mapped(
    format: TableFormat,
    mapped: &MappedBytes,
    opts: &FormatReadOptions,
) -> Result<Arc<Schema>> {
    let decompressed = crate::compression::maybe_decompress_bytes(mapped.as_slice())?;
    let bytes: &[u8] = &decompressed;
    match format {
        TableFormat::ArrowIpc | TableFormat::Iceberg | TableFormat::Dram => {
            let reader = arrow_ipc::reader::FileReader::try_new(Cursor::new(bytes), None)
                .map_err(|e| Error::Cache(format!("Arrow IPC schema read failed: {e}")))?;
            Ok(Arc::new(upgrade_schema_timestamps_to_ns(reader.schema().as_ref())))
        }
        TableFormat::Parquet => {
            let b = Bytes::copy_from_slice(bytes);
            let builder = ParquetRecordBatchReaderBuilder::try_new(b)
                .map_err(|e| Error::Cache(format!("Parquet schema read failed: {e}")))?;
            Ok(Arc::new(upgrade_schema_timestamps_to_ns(builder.schema().as_ref())))
        }
        TableFormat::Avro => read_avro_schema(bytes),
        TableFormat::Excel => read_excel_schema(bytes, opts.excel_sheet.as_deref()),
        TableFormat::Csv | TableFormat::Tsv => {
            let raw_clean = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
            let utf8_clean = ensure_utf8_text_bytes(raw_clean);
            let clean: &[u8] = &utf8_clean;
            let delim = opts.csv_delimiter.unwrap_or(if format == TableFormat::Tsv {
                b'\t'
            } else {
                b','
            });
            let csv_fmt = arrow_csv::reader::Format::default()
                .with_header(opts.csv_has_header)
                .with_delimiter(delim);
            let (sch, _) = csv_fmt
                .infer_schema(Cursor::new(clean), Some(opts.schema_infer_max_rows.max(16)))
                .map_err(|e| Error::Cache(format!("CSV/TSV schema inference failed: {e}")))?;
            Ok(Arc::new(upgrade_schema_timestamps_to_ns(&sch)))
        }
        TableFormat::Json | TableFormat::JsonLines => {
            let clean = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
            let rows = parse_json_or_jsonl_objects(format, clean, Some(opts.schema_infer_max_rows.max(32)))?;
            Ok(Arc::new(infer_arrow_schema_from_json_objects(&rows)))
        }
    }
}

pub(crate) fn decode_part_aligned(
    format: TableFormat,
    mapped: &MappedBytes,
    full_table_schema: &Arc<Schema>,
    target_read_schema: &Arc<Schema>,
    requested_indices: Option<&[usize]>,
    batch_size: usize,
    opts: &FormatReadOptions,
) -> Result<Vec<RecordBatch>> {
    // Fast projected decode when part file matches `full_table_schema`, falling back to full decode + align
    // when reading an older part file written BEFORE `auto_add_columns` schema evolution!
    if let Ok(batches) = decode_format_batches(
        format,
        mapped,
        Some(full_table_schema),
        requested_indices,
        batch_size,
        opts,
    ) {
        let mut out = Vec::with_capacity(batches.len());
        for b in batches {
            out.push(align_existing_batch_to_schema(&b, target_read_schema)?);
        }
        return Ok(out);
    }

    let unprojected = decode_format_batches(format, mapped, None, None, batch_size, opts)?;
    let mut out = Vec::with_capacity(unprojected.len());
    for b in unprojected {
        out.push(align_existing_batch_to_schema(&b, target_read_schema)?);
    }
    Ok(out)
}

pub(crate) fn decode_format_batches(
    format: TableFormat,
    mapped: &MappedBytes,
    known_schema: Option<&Arc<Schema>>,
    projection: Option<&[usize]>,
    batch_size: usize,
    opts: &FormatReadOptions,
) -> Result<Vec<RecordBatch>> {
    let raw_slice = mapped.as_slice();
    if raw_slice.is_empty() {
        return Ok(Vec::new());
    }
    let decompressed = crate::compression::maybe_decompress_bytes(raw_slice)?;
    let slice: &[u8] = &decompressed;
    if slice.is_empty() {
        return Ok(Vec::new());
    }

    match format {
        TableFormat::ArrowIpc | TableFormat::Iceberg | TableFormat::Dram => {
            let batches = match decompressed {
                std::borrow::Cow::Borrowed(_) => {
                    decode_mapped_arrow_batches(mapped, projection.map(|p| p.to_vec()))?
                }
                std::borrow::Cow::Owned(vec) => {
                    let owned_mapped = MappedBytes::Owned(Bytes::from(vec));
                    decode_mapped_arrow_batches(&owned_mapped, projection.map(|p| p.to_vec()))?
                }
            };
            let mut out = Vec::new();
            for b in batches {
                let upgraded = upgrade_batch_timestamps_to_ns(&b)?;
                out.extend(chunk_record_batch(&upgraded, batch_size.max(1)));
            }
            Ok(out)
        }

        TableFormat::Parquet => {
            let b = Bytes::copy_from_slice(slice);
            let builder = ParquetRecordBatchReaderBuilder::try_new(b)
                .map_err(|e| Error::Cache(format!("Parquet reader init failed: {e}")))?;
            let builder = if let Some(proj) = projection {
                // Ensure indices fit within this Parquet file's schema (in case columns were added later)
                if proj.iter().any(|&i| i >= builder.schema().fields().len()) {
                    return Err(Error::Config("Parquet part predates schema evolution".to_string()));
                }
                let mask = ProjectionMask::roots(builder.parquet_schema(), proj.iter().copied());
                builder.with_projection(mask)
            } else {
                builder
            };
            let reader = builder
                .with_batch_size(batch_size.max(1))
                .build()
                .map_err(|e| Error::Cache(format!("Parquet reader build failed: {e}")))?;
            let mut out = Vec::new();
            for item in reader {
                let rb = item.map_err(|e| Error::Cache(format!("Parquet batch decode failed: {e}")))?;
                if rb.num_rows() > 0 {
                    out.push(upgrade_batch_timestamps_to_ns(&rb)?);
                }
            }
            Ok(out)
        }

        TableFormat::Avro => decode_avro_bytes_to_batches(slice, batch_size.max(1), projection),

        TableFormat::Excel => {
            decode_excel_bytes_to_batches(slice, opts.excel_sheet.as_deref(), batch_size.max(1), projection)
        }

        TableFormat::Csv | TableFormat::Tsv => {
            let raw_clean = slice.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(slice);
            let utf8_clean = ensure_utf8_text_bytes(raw_clean);
            let clean: &[u8] = &utf8_clean;
            let delim = opts.csv_delimiter.unwrap_or(if format == TableFormat::Tsv {
                b'\t'
            } else {
                b','
            });
            // Infer actual column count/names from file header so older evolved part files decode cleanly
            let csv_fmt = arrow_csv::reader::Format::default()
                .with_header(opts.csv_has_header)
                .with_delimiter(delim);
            let (inferred_raw, _) = csv_fmt
                .infer_schema(Cursor::new(clean), Some(opts.schema_infer_max_rows.max(16)))
                .map_err(|e| Error::Cache(format!("CSV/TSV infer failed: {e}")))?;

            let base_target_schema = if let Some(known) = known_schema {
                if inferred_raw.fields().len() == known.fields().len() {
                    Arc::clone(known)
                } else {
                    return Err(Error::Config(
                        "CSV/TSV part column count predates schema evolution".to_string(),
                    ));
                }
            } else {
                Arc::new(upgrade_schema_timestamps_to_ns(&inferred_raw))
            };

            let csv_safe_fields: Vec<Field> = base_target_schema
                .fields()
                .iter()
                .map(|f| {
                    if is_csv_native_dtype(f.data_type()) {
                        f.as_ref().clone()
                    } else {
                        Field::new(f.name(), DataType::Utf8, true)
                    }
                })
                .collect();
            let effective_file_schema = Arc::new(Schema::new_with_metadata(
                csv_safe_fields,
                base_target_schema.metadata().clone(),
            ));

            let mut rb_builder = arrow_csv::ReaderBuilder::new(Arc::clone(&effective_file_schema))
                .with_format(csv_fmt)
                .with_batch_size(batch_size.max(1));
            if let Some(proj) = projection {
                if proj.iter().any(|&i| i >= effective_file_schema.fields().len()) {
                    return Err(Error::Config("CSV/TSV projection out of bounds".to_string()));
                }
                rb_builder = rb_builder.with_projection(proj.to_vec());
            }
            let reader = rb_builder
                .build(Cursor::new(clean))
                .map_err(|e| Error::Cache(format!("CSV/TSV reader build failed: {e}")))?;

            let target_post_schema = match projection {
                Some(proj) => Arc::new(
                    base_target_schema
                        .project(proj)
                        .map_err(|e| Error::Cache(format!("CSV post project failed: {e}")))?,
                ),
                None => base_target_schema,
            };

            let mut out = Vec::new();
            for item in reader {
                let rb = item.map_err(|e| Error::Cache(format!("CSV/TSV batch read failed: {e}")))?;
                if rb.num_rows() > 0 {
                    out.push(decode_complex_json_strings_and_align(&rb, &target_post_schema)?);
                }
            }
            Ok(out)
        }

        TableFormat::Json | TableFormat::JsonLines => {
            let clean = slice.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(slice);
            let objects = parse_json_or_jsonl_objects(format, clean, None)?;
            if objects.is_empty() {
                return Ok(Vec::new());
            }
            let base_schema = match known_schema {
                Some(s) => Arc::clone(s),
                None => Arc::new(infer_arrow_schema_from_json_objects(&objects)),
            };
            let decode_schema = match projection {
                Some(proj) => Arc::new(
                    base_schema
                        .project(proj)
                        .map_err(|e| Error::Cache(format!("JSON projection failed: {e}")))?,
                ),
                None => base_schema,
            };

            let mut batches = Vec::new();
            for chunk in objects.chunks(batch_size.max(1)) {
                batches.push(json_objects_to_record_batch(chunk, &decode_schema)?);
            }
            Ok(batches)
        }
    }
}

fn resolve_outer_stream_codec(
    format: TableFormat,
    target_uri: Option<&URI>,
    opts: &FormatWriteOptions,
) -> Option<crate::compression::CompressionCodec> {
    use crate::compression::{CompressionCodec, ZipUriSpec, detect_codec_from_path, detect_codec_from_uri};

    if opts.compression == TableCompression::None {
        return None;
    }

    // 1. Explicit `.gz` / `.zst` / `.lz4` / `.deflate` suffix on the effective file path always wins!
    if let Some(u) = target_uri {
        if let Some(c) = detect_codec_from_path(&u.effective_target_path()) {
            return Some(c);
        }
    }

    // 2. Text-based formats (`Json`, `JsonLines`, `Csv`, `Tsv`) honor `opts.compression` and non-zip `?compression=...`!
    if matches!(
        format,
        TableFormat::Json | TableFormat::JsonLines | TableFormat::Csv | TableFormat::Tsv
    ) {
        match opts.compression {
            TableCompression::Gzip => return Some(CompressionCodec::Gzip),
            TableCompression::Deflate => return Some(CompressionCodec::Deflate),
            TableCompression::Zstd => return Some(CompressionCodec::Zstd),
            TableCompression::Lz4 => return Some(CompressionCodec::Lz4),
            TableCompression::Auto | TableCompression::Snappy => {
                if let Some(u) = target_uri {
                    // For `.zip` URIs, `?compression=...` controls the ZIP entry method rather than double-wrapping!
                    if ZipUriSpec::parse_from_uri(u).ok().flatten().is_none() {
                        if let Some(c) = detect_codec_from_uri(u) {
                            if !matches!(c, CompressionCodec::Auto | CompressionCodec::None) {
                                return Some(c);
                            }
                        }
                    }
                }
            }
            TableCompression::None => return None,
        }
    }
    None
}

fn encode_format_batches_for_uri(
    format: TableFormat,
    target_uri: Option<&URI>,
    schema: &Arc<Schema>,
    batches: &[RecordBatch],
    chunk_rows: usize,
    preserve_arrow_metadata: bool,
    opts: &FormatWriteOptions,
) -> Result<Vec<u8>> {
    use crate::compression::{BaseCompressor, CompressionLevel, CompressionOptions};

    let raw_bytes = encode_format_batches(
        format,
        schema,
        batches,
        chunk_rows,
        preserve_arrow_metadata,
        opts,
    )?;

    if let Some(outer_codec) = resolve_outer_stream_codec(format, target_uri, opts) {
        let lvl = opts
            .compression_level
            .map(CompressionLevel::Custom)
            .unwrap_or(CompressionLevel::Default);
        let comp_opts = CompressionOptions {
            codec: outer_codec,
            level: lvl,
            ..Default::default()
        };
        return outer_codec.compress(&raw_bytes, &comp_opts);
    }
    Ok(raw_bytes)
}

pub(crate) fn encode_format_batches(
    format: TableFormat,
    schema: &Arc<Schema>,
    batches: &[RecordBatch],
    chunk_rows: usize,
    preserve_arrow_metadata: bool,
    opts: &FormatWriteOptions,
) -> Result<Vec<u8>> {
    let effective_schema: Arc<Schema> = if preserve_arrow_metadata {
        Arc::new(compact_schema_metadata_65kb(schema))
    } else {
        let stripped_fields: Vec<Field> = schema
            .fields()
            .iter()
            .map(|f| f.as_ref().clone().with_metadata(HashMap::new()))
            .collect();
        Arc::new(Schema::new(stripped_fields))
    };
    let compacted_batches: Vec<RecordBatch> = batches
        .iter()
        .map(|b| {
            if b.num_columns() == effective_schema.fields().len() {
                compact_batch_schema_metadata_65kb(b, &effective_schema)
            } else {
                let b_comp = Arc::new(compact_schema_metadata_65kb(b.schema().as_ref()));
                compact_batch_schema_metadata_65kb(b, &b_comp)
            }
        })
        .collect::<Result<Vec<_>>>()?;

    match format {
        TableFormat::ArrowIpc | TableFormat::Iceberg | TableFormat::Dram => {
            encode_batches_arrow_file(&effective_schema, &compacted_batches, chunk_rows.max(1))
        }

        TableFormat::Parquet => {
            let compression = match opts.compression {
                TableCompression::None => ParquetCompression::UNCOMPRESSED,
                TableCompression::Auto | TableCompression::Snappy => ParquetCompression::SNAPPY,
                TableCompression::Deflate | TableCompression::Gzip => {
                    let lvl = opts
                        .compression_level
                        .and_then(|n| GzipLevel::try_new(n.clamp(1, 9)).ok())
                        .unwrap_or_default();
                    ParquetCompression::GZIP(lvl)
                }
                TableCompression::Zstd => {
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        let lvl = opts
                            .compression_level
                            .and_then(|n| {
                                parquet::basic::ZstdLevel::try_new((n as i32).clamp(1, 21)).ok()
                            })
                            .unwrap_or_default();
                        ParquetCompression::ZSTD(lvl)
                    }
                    #[cfg(target_arch = "wasm32")]
                    {
                        ParquetCompression::SNAPPY
                    }
                }
                TableCompression::Lz4 => ParquetCompression::LZ4_RAW,
            };
            let props = WriterProperties::builder()
                .set_compression(compression)
                .set_max_row_group_row_count(Some(opts.parquet_row_group_rows.max(64)))
                .build();
            let mut buf = Vec::with_capacity(4096);
            {
                let mut writer = ArrowWriter::try_new(&mut buf, Arc::clone(&effective_schema), Some(props))
                    .map_err(|e| Error::Cache(format!("Parquet writer init failed: {e}")))?;
                for b in &compacted_batches {
                    if b.num_rows() > 0 {
                        writer
                            .write(b)
                            .map_err(|e| Error::Cache(format!("Parquet batch write failed: {e}")))?;
                    }
                }
                writer
                    .close()
                    .map_err(|e| Error::Cache(format!("Parquet close failed: {e}")))?;
            }
            Ok(buf)
        }

        TableFormat::Avro => encode_batches_to_avro_bytes(
            &effective_schema,
            &compacted_batches,
            opts.avro_block_rows.max(64),
            opts.compression,
            preserve_arrow_metadata,
        ),

        TableFormat::Excel => encode_batches_to_excel_bytes(
            &effective_schema,
            &compacted_batches,
            opts.excel_sheet.as_deref(),
            None,
            preserve_arrow_metadata,
        ),

        TableFormat::Csv | TableFormat::Tsv => {
            let delim = opts.csv_delimiter.unwrap_or(if format == TableFormat::Tsv {
                b'\t'
            } else {
                b','
            });
            let mut buf = Vec::with_capacity(4096);
            {
                let mut writer = arrow_csv::WriterBuilder::new()
                    .with_header(opts.csv_has_header)
                    .with_delimiter(delim)
                    .build(&mut buf);
                if compacted_batches.is_empty() || compacted_batches.iter().all(|b| b.num_rows() == 0) {
                    // Write header-only empty batch if `csv_has_header`
                    let empty = prepare_batch_for_csv(&RecordBatch::new_empty(Arc::clone(&effective_schema)))?;
                    writer
                        .write(&empty)
                        .map_err(|e| Error::Cache(format!("CSV empty header write failed: {e}")))?;
                } else {
                    for b in &compacted_batches {
                        if b.num_rows() > 0 {
                            let safe = prepare_batch_for_csv(b)?;
                            writer
                                .write(&safe)
                                .map_err(|e| Error::Cache(format!("CSV/TSV write failed: {e}")))?;
                        }
                    }
                }
            }
            Ok(buf)
        }

        TableFormat::Json => {
            let mut rows = Vec::new();
            for b in &compacted_batches {
                record_batch_to_json_objects(b, &mut rows);
            }
            let val = JsonValue::Array(rows);
            if opts.json_pretty {
                Ok(serde_json::to_vec_pretty(&val)?)
            } else {
                Ok(serde_json::to_vec(&val)?)
            }
        }

        TableFormat::JsonLines => {
            let mut out = Vec::with_capacity(4096);
            let mut rows = Vec::new();
            for b in &compacted_batches {
                rows.clear();
                record_batch_to_json_objects(b, &mut rows);
                for obj in &rows {
                    serde_json::to_writer(&mut out, obj)?;
                    out.push(b'\n');
                }
            }
            Ok(out)
        }
    }
}

fn is_csv_native_dtype(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Boolean
            | DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float32
            | DataType::Float64
            | DataType::Utf8
            | DataType::LargeUtf8
    )
}

fn prepare_batch_for_csv(batch: &RecordBatch) -> Result<RecordBatch> {
    let schema = batch.schema();
    if schema.fields().iter().all(|f| is_csv_native_dtype(f.data_type())) {
        return Ok(batch.clone());
    }
    let nrows = batch.num_rows();
    let mut fields = Vec::with_capacity(batch.num_columns());
    let mut cols: Vec<ArrayRef> = Vec::with_capacity(batch.num_columns());

    for (idx, f) in schema.fields().iter().enumerate() {
        let c = batch.column(idx);
        if is_csv_native_dtype(f.data_type()) {
            fields.push(Arc::clone(f));
            cols.push(Arc::clone(c));
        } else {
            let vals: Vec<Option<String>> = (0..nrows)
                .map(|r| {
                    if c.is_null(r) {
                        None
                    } else {
                        Some(cell_to_json_value(c.as_ref(), r).to_string())
                    }
                })
                .collect();
            let clean_str: Vec<Option<String>> = vals
                .into_iter()
                .map(|o| o.map(|s| s.trim_matches('"').to_string()))
                .collect();
            fields.push(Arc::new(Field::new(f.name(), DataType::Utf8, true)));
            cols.push(Arc::new(StringArray::from(clean_str)));
        }
    }

    let out_sch = Arc::new(Schema::new(fields));
    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(nrows));
    RecordBatch::try_new_with_options(out_sch, cols, &opts)
        .map_err(|e| Error::Cache(format!("prepare_batch_for_csv failed: {e}")))
}

fn decode_complex_json_strings_and_align(
    rb: &RecordBatch,
    target_schema: &Arc<Schema>,
) -> Result<RecordBatch> {
    let has_complex = target_schema.fields().iter().any(|f| {
        matches!(
            f.data_type(),
            DataType::List(_)
                | DataType::FixedSizeList(_, _)
                | DataType::Binary
                | DataType::LargeBinary
        )
    });
    if !has_complex {
        return align_existing_batch_to_schema(rb, target_schema);
    }
    let mut objs = Vec::with_capacity(rb.num_rows());
    record_batch_to_json_objects(rb, &mut objs);
    for obj in &mut objs {
        if let JsonValue::Object(map) = obj {
            for f in target_schema.fields() {
                if matches!(f.data_type(), DataType::List(_) | DataType::FixedSizeList(_, _)) {
                    if let Some(JsonValue::String(s)) = map.get(f.name()).cloned() {
                        if let Ok(parsed) = serde_json::from_str::<JsonValue>(&s) {
                            map.insert(f.name().clone(), parsed);
                        }
                    }
                }
            }
        }
    }
    json_objects_to_record_batch(&objs, target_schema)
}

// =============================================================================
// Lossless Arrow <-> JSON (`.json`) & JSON Lines (`.jsonl`) Codec
// =============================================================================

fn parse_json_or_jsonl_objects(
    format: TableFormat,
    bytes: &[u8],
    max_rows: Option<usize>,
) -> Result<Vec<JsonValue>> {
    let text_cow: std::borrow::Cow<'_, str> = match std::str::from_utf8(bytes) {
        Ok(s) => std::borrow::Cow::Borrowed(s),
        Err(_) => std::borrow::Cow::Owned(crate::media::decode_bytes_to_utf8_string(
            bytes.to_vec(),
            None,
        )),
    };
    let trimmed = text_cow.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    if format == TableFormat::Json && trimmed.starts_with('[') {
        let arr: Vec<JsonValue> = serde_json::from_str(trimmed)?;
        return Ok(match max_rows {
            Some(m) => arr.into_iter().take(m).collect(),
            None => arr,
        });
    }

    let mut out = Vec::new();
    for line in trimmed.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        let val: JsonValue = serde_json::from_str(l)?;
        if let JsonValue::Array(items) = val {
            for it in items {
                out.push(it);
                if matches!(max_rows, Some(m) if out.len() >= m) {
                    return Ok(out);
                }
            }
        } else {
            out.push(val);
            if matches!(max_rows, Some(m) if out.len() >= m) {
                return Ok(out);
            }
        }
    }
    Ok(out)
}

fn infer_arrow_schema_from_json_objects(rows: &[JsonValue]) -> Schema {
    let mut col_order: Vec<String> = Vec::new();
    let mut col_types: HashMap<String, DataType> = HashMap::new();

    for row in rows {
        let Some(map) = row.as_object() else {
            continue;
        };
        for (k, v) in map {
            if !col_types.contains_key(k) && !v.is_null() {
                if !col_order.contains(k) {
                    col_order.push(k.clone());
                }
                col_types.insert(k.clone(), infer_json_value_dtype(k, v));
            } else if !col_order.contains(k) {
                col_order.push(k.clone());
            } else if let Some(prev_dt) = col_types.get(k).cloned() {
                if !v.is_null() {
                    let cur_dt = infer_json_value_dtype(k, v);
                    if prev_dt != cur_dt {
                        let widened = widen_inferred_dtype(&prev_dt, &cur_dt);
                        col_types.insert(k.clone(), widened);
                    }
                }
            }
        }
    }

    let fields: Vec<Field> = col_order
        .into_iter()
        .map(|name| {
            let dt = col_types.remove(&name).unwrap_or(DataType::Utf8);
            Field::new(name, dt, true)
        })
        .collect();
    Schema::new(fields)
}

fn infer_json_value_dtype(col_name: &str, v: &JsonValue) -> DataType {
    match v {
        JsonValue::Bool(_) => DataType::Boolean,
        JsonValue::Number(n) => {
            if n.is_i64() || n.is_u64() {
                if col_name.ends_with("_ns") {
                    DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into()))
                } else {
                    DataType::Int64
                }
            } else {
                DataType::Float64
            }
        }
        JsonValue::String(s) => {
            if (col_name.ends_with("_at")
                || col_name.ends_with("_ns")
                || col_name.contains("timestamp"))
                && parse_str_timestamp_ns(s).is_some()
            {
                DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into()))
            } else {
                DataType::Utf8
            }
        }
        JsonValue::Array(items) => {
            let item_dt = items
                .iter()
                .find(|x| !x.is_null())
                .map(|x| infer_json_value_dtype("item", x))
                .unwrap_or(DataType::Utf8);
            DataType::List(Arc::new(Field::new("item", item_dt, true)))
        }
        _ => DataType::Utf8,
    }
}

fn widen_inferred_dtype(a: &DataType, b: &DataType) -> DataType {
    if a == b {
        return a.clone();
    }
    match (a, b) {
        (DataType::Int64, DataType::Float64) | (DataType::Float64, DataType::Int64) => {
            DataType::Float64
        }
        _ => DataType::Utf8,
    }
}

fn record_batch_to_json_objects(batch: &RecordBatch, out: &mut Vec<JsonValue>) {
    let schema = batch.schema();
    let nrows = batch.num_rows();
    let ncols = batch.num_columns();

    for r in 0..nrows {
        let mut map = serde_json::Map::with_capacity(ncols);
        for c in 0..ncols {
            let col = batch.column(c);
            let field_name = schema.field(c).name().clone();
            if col.is_null(r) {
                map.insert(field_name, JsonValue::Null);
            } else {
                map.insert(field_name, cell_to_json_value(col.as_ref(), r));
            }
        }
        out.push(JsonValue::Object(map));
    }
}

fn cell_to_json_value(col: &dyn Array, r: usize) -> JsonValue {
    match col.data_type() {
        DataType::Boolean => col
            .as_any()
            .downcast_ref::<BooleanArray>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::Int8 => col
            .as_any()
            .downcast_ref::<Int8Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::Int16 => col
            .as_any()
            .downcast_ref::<Int16Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::Int32 => col
            .as_any()
            .downcast_ref::<Int32Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::Int64 => col
            .as_any()
            .downcast_ref::<Int64Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::UInt8 => col
            .as_any()
            .downcast_ref::<UInt8Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::UInt16 => col
            .as_any()
            .downcast_ref::<UInt16Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::UInt32 => col
            .as_any()
            .downcast_ref::<UInt32Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::UInt64 => col
            .as_any()
            .downcast_ref::<UInt64Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::Float32 => col
            .as_any()
            .downcast_ref::<Float32Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::Float64 => col
            .as_any()
            .downcast_ref::<Float64Array>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::Timestamp(TimeUnit::Nanosecond, _) => col
            .as_any()
            .downcast_ref::<TimestampNanosecondArray>()
            .map_or(JsonValue::Null, |a| format_nanos_iso_or_int(a.value(r))),
        DataType::Timestamp(TimeUnit::Microsecond, _) => col
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .map_or(JsonValue::Null, |a| {
                format_nanos_iso_or_int(a.value(r).saturating_mul(1_000))
            }),
        DataType::Timestamp(TimeUnit::Millisecond, _) => col
            .as_any()
            .downcast_ref::<TimestampMillisecondArray>()
            .map_or(JsonValue::Null, |a| {
                format_nanos_iso_or_int(a.value(r).saturating_mul(1_000_000))
            }),
        DataType::Timestamp(TimeUnit::Second, _) => col
            .as_any()
            .downcast_ref::<TimestampSecondArray>()
            .map_or(JsonValue::Null, |a| {
                format_nanos_iso_or_int(a.value(r).saturating_mul(1_000_000_000))
            }),
        DataType::Utf8 => col
            .as_any()
            .downcast_ref::<StringArray>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::LargeUtf8 => col
            .as_any()
            .downcast_ref::<LargeStringArray>()
            .map_or(JsonValue::Null, |a| json!(a.value(r))),
        DataType::Binary => col.as_any().downcast_ref::<BinaryArray>().map_or(
            JsonValue::Null,
            |a| {
                let raw = a.value(r);
                if raw.starts_with(b"YVAR\x01") {
                    VariantValue::decode_binary(raw).to_json()
                } else {
                    json!(format!("hex:{}", hex::encode(raw)))
                }
            },
        ),
        DataType::LargeBinary => col
            .as_any()
            .downcast_ref::<LargeBinaryArray>()
            .map_or(JsonValue::Null, |a| json!(format!("hex:{}", hex::encode(a.value(r))))),
        DataType::FixedSizeBinary(16) => col
            .as_any()
            .downcast_ref::<arrow_array::FixedSizeBinaryArray>()
            .map_or(JsonValue::Null, |a| {
                uuid::Uuid::from_slice(a.value(r))
                    .map(|u| json!(u.to_string()))
                    .unwrap_or_else(|_| json!(format!("hex:{}", hex::encode(a.value(r)))))
            }),
        DataType::FixedSizeBinary(_) => col
            .as_any()
            .downcast_ref::<arrow_array::FixedSizeBinaryArray>()
            .map_or(JsonValue::Null, |a| json!(format!("hex:{}", hex::encode(a.value(r))))),
        DataType::Struct(sub_fields) => col
            .as_any()
            .downcast_ref::<arrow_array::StructArray>()
            .map_or(JsonValue::Null, |sa| {
                let mut map = serde_json::Map::with_capacity(sub_fields.len());
                for (i, sf) in sub_fields.iter().enumerate() {
                    map.insert(sf.name().clone(), cell_to_json_value(sa.column(i).as_ref(), r));
                }
                JsonValue::Object(map)
            }),
        DataType::List(_) => col.as_any().downcast_ref::<ListArray>().map_or(
            JsonValue::Null,
            |a| {
                let sub = a.value(r);
                JsonValue::Array((0..sub.len()).map(|i| cell_to_json_value(sub.as_ref(), i)).collect())
            },
        ),
        DataType::FixedSizeList(_, _) => col
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .map_or(JsonValue::Null, |a| {
                let sub = a.value(r);
                JsonValue::Array((0..sub.len()).map(|i| cell_to_json_value(sub.as_ref(), i)).collect())
            }),
        _ => JsonValue::Null,
    }
}

fn format_nanos_iso_or_int(ns: i64) -> JsonValue {
    let secs = ns.div_euclid(1_000_000_000);
    let sub_ns = ns.rem_euclid(1_000_000_000) as u32;
    if let Some(dt) = Utc.timestamp_opt(secs, sub_ns).single() {
        let iso: DateTime<Utc> = dt;
        JsonValue::String(iso.to_rfc3339_opts(SecondsFormat::Nanos, true))
    } else {
        json!(ns)
    }
}

fn json_objects_to_record_batch(
    rows: &[JsonValue],
    target_schema: &Arc<Schema>,
) -> Result<RecordBatch> {
    let nrows = rows.len();
    let mut cols: Vec<ArrayRef> = Vec::with_capacity(target_schema.fields().len());

    for field in target_schema.fields() {
        let fname = field.name();
        let arr: ArrayRef = match field.data_type() {
            DataType::Boolean => {
                let mut b = BooleanBuilder::with_capacity(nrows);
                for r in rows {
                    match r.get(fname) {
                        None | Some(JsonValue::Null) => b.append_null(),
                        Some(JsonValue::Bool(v)) => b.append_value(*v),
                        Some(JsonValue::Number(n)) => b.append_value(n.as_i64().unwrap_or(0) != 0),
                        Some(JsonValue::String(s)) => {
                            b.append_value(matches!(
                                s.trim().to_ascii_lowercase().as_str(),
                                "true" | "1" | "yes"
                            ));
                        }
                        _ => b.append_null(),
                    }
                }
                Arc::new(b.finish())
            }
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64 => {
                let mut b = Int64Builder::with_capacity(nrows);
                for r in rows {
                    match r.get(fname) {
                        None | Some(JsonValue::Null) => b.append_null(),
                        Some(JsonValue::Number(n)) => {
                            if let Some(i) = n.as_i64() {
                                b.append_value(i);
                            } else if let Some(u) = n.as_u64() {
                                b.append_value(u as i64);
                            } else if let Some(f) = n.as_f64() {
                                b.append_value(f as i64);
                            } else {
                                b.append_null();
                            }
                        }
                        Some(JsonValue::String(s)) => match s.trim().parse::<i64>() {
                            Ok(i) => b.append_value(i),
                            Err(_) => b.append_null(),
                        },
                        Some(JsonValue::Bool(v)) => b.append_value(i64::from(*v)),
                        _ => b.append_null(),
                    }
                }
                let i64_arr: ArrayRef = Arc::new(b.finish());
                crate::table::schema_ops::cast_column_smart(&i64_arr, field.data_type())?
            }
            DataType::Float32 | DataType::Float64 => {
                let mut b = Float64Builder::with_capacity(nrows);
                for r in rows {
                    match r.get(fname) {
                        None | Some(JsonValue::Null) => b.append_null(),
                        Some(JsonValue::Number(n)) => match n.as_f64() {
                            Some(f) => b.append_value(f),
                            None => b.append_null(),
                        },
                        Some(JsonValue::String(s)) => match s.trim().parse::<f64>() {
                            Ok(f) => b.append_value(f),
                            Err(_) => b.append_null(),
                        },
                        _ => b.append_null(),
                    }
                }
                let f64_arr: ArrayRef = Arc::new(b.finish());
                crate::table::schema_ops::cast_column_smart(&f64_arr, field.data_type())?
            }
            DataType::Timestamp(_, tz) => {
                let mut b = TimestampNanosecondBuilder::with_capacity(nrows)
                    .with_timezone(tz.clone().unwrap_or_else(|| "UTC".into()));
                for r in rows {
                    match r.get(fname) {
                        None | Some(JsonValue::Null) => b.append_null(),
                        Some(JsonValue::Number(n)) => {
                            if let Some(i) = n.as_i64() {
                                b.append_value(crate::iceberg::normalize_to_nanos(i));
                            } else {
                                b.append_null();
                            }
                        }
                        Some(JsonValue::String(s)) => match parse_str_timestamp_ns(s) {
                            Some(ns) => b.append_value(ns),
                            None => b.append_null(),
                        },
                        _ => b.append_null(),
                    }
                }
                Arc::new(b.finish())
            }
            DataType::Binary => {
                let mut b = arrow_array::builder::BinaryBuilder::with_capacity(nrows, nrows * 16);
                for r in rows {
                    match r.get(fname) {
                        None | Some(JsonValue::Null) => b.append_null(),
                        Some(JsonValue::String(s)) if s.starts_with("hex:") => {
                            match hex::decode(&s[4..]) {
                                Ok(raw) => b.append_value(&raw),
                                Err(_) => b.append_value(s.as_bytes()),
                            }
                        }
                        Some(other) => {
                            let var = VariantValue::from_json(other);
                            b.append_value(var.encode_binary());
                        }
                    }
                }
                Arc::new(b.finish())
            }
            DataType::List(item_field) => {
                if matches!(item_field.data_type(), DataType::Float32 | DataType::Float64) {
                    let mut lb = ListBuilder::new(Float64Builder::new());
                    for r in rows {
                        match r.get(fname).and_then(|v| v.as_array()) {
                            None => lb.append_null(),
                            Some(items) => {
                                for it in items {
                                    match it.as_f64() {
                                        Some(f) => lb.values().append_value(f),
                                        None => lb.values().append_null(),
                                    }
                                }
                                lb.append(true);
                            }
                        }
                    }
                    let arr: ArrayRef = Arc::new(lb.finish());
                    crate::table::schema_ops::cast_column_smart(&arr, field.data_type())?
                } else if matches!(item_field.data_type(), DataType::Int32 | DataType::Int64) {
                    let mut lb = ListBuilder::new(Int64Builder::new());
                    for r in rows {
                        match r.get(fname).and_then(|v| v.as_array()) {
                            None => lb.append_null(),
                            Some(items) => {
                                for it in items {
                                    match it.as_i64() {
                                        Some(i) => lb.values().append_value(i),
                                        None => lb.values().append_null(),
                                    }
                                }
                                lb.append(true);
                            }
                        }
                    }
                    let arr: ArrayRef = Arc::new(lb.finish());
                    crate::table::schema_ops::cast_column_smart(&arr, field.data_type())?
                } else {
                    let mut lb = ListBuilder::new(StringBuilder::new());
                    for r in rows {
                        match r.get(fname).and_then(|v| v.as_array()) {
                            None => lb.append_null(),
                            Some(items) => {
                                for it in items {
                                    if it.is_null() {
                                        lb.values().append_null();
                                    } else if let Some(s) = it.as_str() {
                                        lb.values().append_value(s);
                                    } else {
                                        lb.values().append_value(it.to_string());
                                    }
                                }
                                lb.append(true);
                            }
                        }
                    }
                    let arr: ArrayRef = Arc::new(lb.finish());
                    crate::table::schema_ops::cast_column_smart_with_field(
                        &arr,
                        field.data_type(),
                        Some(field.as_ref()),
                        None,
                    )?
                }
            }
            _ => {
                let mut b = StringBuilder::with_capacity(nrows, nrows * 16);
                for r in rows {
                    match r.get(fname) {
                        None | Some(JsonValue::Null) => b.append_null(),
                        Some(JsonValue::String(s)) => b.append_value(s),
                        Some(other) => b.append_value(other.to_string()),
                    }
                }
                let s_arr: ArrayRef = Arc::new(b.finish());
                crate::table::schema_ops::cast_column_smart_with_field(
                    &s_arr,
                    field.data_type(),
                    Some(field.as_ref()),
                    None,
                )?
            }
        };
        cols.push(arr);
    }

    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(nrows));
    RecordBatch::try_new_with_options(Arc::clone(target_schema), cols, &opts)
        .map_err(|e| Error::Cache(format!("json_objects_to_record_batch failed: {e}")))
}
