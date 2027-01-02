//! DuckDB `VTab` Table Functions with Projection Pushdown (`supports_pushdown() -> true`)
//! and Bounded-Memory Pull-Based Streaming (`O(chunk)` Peak RAM):
//! - [`YggdrylScanVTab`] (`yggdryl_scan(uri [, branch := '...'])`)
//! - [`YggdrylIcebergVTab`] (`yggdryl_iceberg(uri [, branch := 'main', snapshot_id := ..., as_of_ns := ...])`)
//! - [`YggdrylLsVTab`] (`yggdryl_ls(uri [, recursive := false])`)
//! - [`YggdrylGlobVTab`] (`yggdryl_glob(uri, pattern)`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

use arrow_array::{BooleanArray, RecordBatch, RecordBatchOptions, StringArray};
use arrow_schema::{DataType, Field, Schema};
use duckdb::core::{DataChunkHandle, LogicalTypeHandle, LogicalTypeId};
use duckdb::vtab::arrow::{record_batch_to_duckdb_data_chunk, to_duckdb_logical_type_for_field};
use duckdb::vtab::{BindInfo, InitInfo, TableFunctionInfo, VTab};
use futures_util::StreamExt;

use crate::duckdb_ext::{
    DUCKDB_ASYNC_RT, prepare_batch_for_duckdb, prepare_schema_for_duckdb, run_async_for_duckdb,
};
use crate::table::{
    BaseTable, FormatReadOptions, GenericArrowReader, Table, TableFormat, TableReadOptions,
    formats::is_not_found_error, resolve_column_index,
};
use crate::uri::{BaseURI, URI};

/// Shared cursor streaming `RecordBatch` slices of size `<= duckdb_vector_size()` into DuckDB `DataChunkHandle`s
/// for small bounded metadata listings (`yggdryl_ls`, `yggdryl_glob`).
pub struct BatchVecInitData {
    batches: Vec<RecordBatch>,
    total_rows: usize,
    cumulative_ends: Vec<usize>,
    row_cursor: AtomicUsize,
    vector_size: usize,
    zero_col_projection: bool,
}

impl BatchVecInitData {
    fn from_batches(batches: Vec<RecordBatch>, zero_col_projection: bool) -> Self {
        let vector_size = unsafe { duckdb::ffi::duckdb_vector_size() as usize }.max(1);
        let mut total = 0usize;
        let mut ends = Vec::with_capacity(batches.len());
        for b in &batches {
            total += b.num_rows();
            ends.push(total);
        }
        Self {
            batches,
            total_rows: total,
            cumulative_ends: ends,
            row_cursor: AtomicUsize::new(0),
            vector_size,
            zero_col_projection,
        }
    }

    fn emit_next_chunk(
        &self,
        output: &mut DataChunkHandle,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        if self.total_rows == 0 || self.batches.is_empty() {
            output.set_len(0);
            return Ok(());
        }

        // Claim the next row range within a single `RecordBatch` so slicing is 100% zero-copy!
        let (batch_idx, local_offset, len) = loop {
            let cur = self.row_cursor.load(Ordering::Relaxed);
            if cur >= self.total_rows {
                output.set_len(0);
                return Ok(());
            }
            let b_idx = self.cumulative_ends.partition_point(|&end| end <= cur);
            if b_idx >= self.batches.len() {
                output.set_len(0);
                return Ok(());
            }
            let batch_start = if b_idx == 0 {
                0
            } else {
                self.cumulative_ends[b_idx - 1]
            };
            let batch_end = self.cumulative_ends[b_idx];
            let take = (batch_end - cur).min(self.vector_size);
            if self
                .row_cursor
                .compare_exchange(cur, cur + take, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                break (b_idx, cur - batch_start, take);
            }
        };

        if self.zero_col_projection || output.num_columns() == 0 {
            output.set_len(len);
            return Ok(());
        }

        let sliced = self.batches[batch_idx].slice(local_offset, len);
        record_batch_to_duckdb_data_chunk(&sliced, output)?;
        Ok(())
    }
}

type BoundedBatchMsg = (
    crate::error::Result<RecordBatch>,
    Option<tokio::sync::OwnedSemaphorePermit>,
);

struct BoundedBatchSender {
    tx: std::sync::mpsc::Sender<BoundedBatchMsg>,
    sem: Arc<tokio::sync::Semaphore>,
}

impl BoundedBatchSender {
    async fn send_async(&self, item: crate::error::Result<RecordBatch>) -> bool {
        let Ok(permit) = Arc::clone(&self.sem).acquire_owned().await else {
            return false;
        };
        self.tx.send((item, Some(permit))).is_ok()
    }
}

fn bounded_batch_channel(capacity: usize) -> (BoundedBatchSender, Receiver<BoundedBatchMsg>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let sem = Arc::new(tokio::sync::Semaphore::new(capacity.max(1)));
    (BoundedBatchSender { tx, sem }, rx)
}

struct StreamingCursorState {
    rx: Option<Receiver<BoundedBatchMsg>>,
    current_batch: Option<RecordBatch>,
    local_offset: usize,
    exhausted: bool,
}

/// Bounded-memory pull-based `VTab` cursor backed by an async-safe 8-slot semaphore channel fed
/// incrementally from `DUCKDB_ASYNC_RT`. Holds at most `O(8 * batch_size)` rows in RAM regardless
/// of dataset size, never blocks Tokio worker threads on multi-way joins, and cancels upstream
/// file/row-group reads immediately on early `LIMIT` termination!
pub struct StreamingVTabInitData {
    state: Mutex<StreamingCursorState>,
    vector_size: usize,
    zero_col_projection: bool,
}

impl StreamingVTabInitData {
    fn empty() -> Self {
        let vector_size = unsafe { duckdb::ffi::duckdb_vector_size() as usize }.max(1);
        Self {
            state: Mutex::new(StreamingCursorState {
                rx: None,
                current_batch: None,
                local_offset: 0,
                exhausted: true,
            }),
            vector_size,
            zero_col_projection: false,
        }
    }

    fn from_receiver(rx: Receiver<BoundedBatchMsg>, zero_col_projection: bool) -> Self {
        let vector_size = unsafe { duckdb::ffi::duckdb_vector_size() as usize }.max(1);
        Self {
            state: Mutex::new(StreamingCursorState {
                rx: Some(rx),
                current_batch: None,
                local_offset: 0,
                exhausted: false,
            }),
            vector_size,
            zero_col_projection,
        }
    }

    fn emit_next_chunk(
        &self,
        output: &mut DataChunkHandle,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        // Lock ONLY long enough to slice an `Arc`-backed `RecordBatch` (~50ns), then copy into
        // `DataChunkHandle` completely outside the lock!
        let next_slice_opt: Option<(Option<RecordBatch>, usize)> = {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| "DuckDB StreamingVTabInitData mutex poisoned")?;

            loop {
                if guard.exhausted {
                    break None;
                }
                if let Some(ref cur_batch) = guard.current_batch {
                    let nrows = cur_batch.num_rows();
                    if guard.local_offset < nrows {
                        let take = (nrows - guard.local_offset).min(self.vector_size);
                        let sliced = if self.zero_col_projection {
                            None
                        } else {
                            Some(cur_batch.slice(guard.local_offset, take))
                        };
                        guard.local_offset += take;
                        if guard.local_offset >= nrows {
                            guard.current_batch = None;
                            guard.local_offset = 0;
                        }
                        break Some((sliced, take));
                    }
                    guard.current_batch = None;
                    guard.local_offset = 0;
                }

                let recv_item = guard.rx.as_ref().and_then(|rx| rx.recv().ok());
                match recv_item {
                    Some((Ok(batch), _permit)) => {
                        // `_permit` drops immediately here, releasing 1 slot back to the async producer!
                        if batch.num_rows() == 0 {
                            continue;
                        }
                        guard.current_batch = Some(batch);
                        guard.local_offset = 0;
                    }
                    Some((Err(err), _permit)) => {
                        guard.exhausted = true;
                        guard.rx = None;
                        return Err(Box::new(err));
                    }
                    None => {
                        guard.exhausted = true;
                        guard.rx = None;
                        break None;
                    }
                }
            }
        };

        let Some((sliced_opt, len)) = next_slice_opt else {
            output.set_len(0);
            return Ok(());
        };

        if self.zero_col_projection || output.num_columns() == 0 {
            output.set_len(len);
            return Ok(());
        }

        if let Some(sliced) = sliced_opt {
            record_batch_to_duckdb_data_chunk(&sliced, output)?;
        } else {
            output.set_len(0);
        }
        Ok(())
    }
}

fn unquote_duckdb_string(val: &duckdb::vtab::Value) -> String {
    let raw = val.to_string();
    raw.trim()
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .map(|s| s.replace("''", "'"))
        .unwrap_or(raw)
}

fn empty_placeholder_duck_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![Field::new("_empty", DataType::Utf8, true)]))
}

/// Builds `(projected_out_schema, zero_col_projection)` for DuckDB's `InitInfo::get_column_indices()`.
fn plan_duckdb_projected_schema(
    full_duck_schema: &Arc<Schema>,
    raw_indices: &[u64],
) -> (Arc<Schema>, bool) {
    let num_fields = full_duck_schema.fields().len();
    let has_any_real_col = raw_indices.iter().any(|&idx| (idx as usize) < num_fields);
    if !has_any_real_col {
        return (Arc::clone(full_duck_schema), true);
    }

    let mut target_fields = Vec::with_capacity(raw_indices.len());
    for (pos, &idx) in raw_indices.iter().enumerate() {
        let u = idx as usize;
        if u < num_fields {
            target_fields.push(full_duck_schema.field(u).clone());
        } else {
            target_fields.push(Field::new(
                format!("__rowid_{pos}"),
                DataType::Int64,
                false,
            ));
        }
    }
    (Arc::new(Schema::new(target_fields)), false)
}

/// Aligns a single `prepared` batch (with unique storage-projected columns) to `out_schema` and
/// `raw_indices` (using the 3-pass column name resolver + `COLUMN_IDENTIFIER_ROW_ID` synthesis).
fn align_single_duckdb_projected_batch(
    rb: RecordBatch,
    full_duck_schema: &Arc<Schema>,
    raw_indices: &[u64],
    out_schema: &Arc<Schema>,
    zero_col_projection: bool,
    row_base: &mut i64,
) -> crate::error::Result<RecordBatch> {
    if zero_col_projection {
        *row_base += rb.num_rows() as i64;
        return Ok(rb);
    }
    let nrows = rb.num_rows();
    let num_fields = full_duck_schema.fields().len();
    let rb_schema = rb.schema();
    let mut cols = Vec::with_capacity(raw_indices.len());
    for &idx in raw_indices {
        let u = idx as usize;
        if u < num_fields {
            let want_name = full_duck_schema.field(u).name();
            let found_pos = resolve_column_index(rb_schema.as_ref(), want_name).ok_or_else(|| {
                crate::error::Error::Engine(format!(
                    "DuckDB projected column '{want_name}' missing from scanned batch"
                ))
            })?;
            cols.push(Arc::clone(rb.column(found_pos)));
        } else {
            let base = *row_base;
            let ids: Vec<i64> = (0..nrows).map(|r| base + r as i64).collect();
            cols.push(Arc::new(arrow_array::Int64Array::from(ids)));
        }
    }
    *row_base += nrows as i64;
    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(nrows));
    RecordBatch::try_new_with_options(Arc::clone(out_schema), cols, &opts)
        .map_err(|e| crate::error::Error::Engine(format!("DuckDB projection align failed: {e}")))
}

fn unique_storage_projection(
    duck_schema: &Schema,
    raw_indices: &[u64],
) -> Option<Vec<String>> {
    let num_fields = duck_schema.fields().len();
    let mut unique_names: Vec<String> = Vec::new();
    for &idx in raw_indices {
        let u = idx as usize;
        if u < num_fields {
            let name = duck_schema.field(u).name();
            if !unique_names.iter().any(|n| n == name) {
                unique_names.push(name.clone());
            }
        }
    }
    if unique_names.is_empty() {
        (num_fields > 0).then(|| vec![duck_schema.field(0).name().clone()])
    } else if unique_names.len() == num_fields {
        None
    } else {
        Some(unique_names)
    }
}

// =============================================================================
// 1. `yggdryl_scan(uri [, branch := '...'])` — Universal Streaming URI Table Scan
// =============================================================================

pub struct YggdrylScanBindData {
    uri_str: String,
    branch: Option<String>,
    duck_schema: Arc<Schema>,
    is_missing_or_empty: bool,
}

pub struct YggdrylScanVTab;

impl VTab for YggdrylScanVTab {
    type BindData = YggdrylScanBindData;
    type InitData = StreamingVTabInitData;

    fn supports_pushdown() -> bool {
        true
    }

    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![LogicalTypeHandle::from(LogicalTypeId::Varchar)])
    }

    fn named_parameters() -> Option<Vec<(String, LogicalTypeHandle)>> {
        Some(vec![(
            "branch".to_string(),
            LogicalTypeHandle::from(LogicalTypeId::Varchar),
        )])
    }

    fn bind(bind: &BindInfo) -> std::result::Result<Self::BindData, Box<dyn std::error::Error>> {
        let uri_str = unquote_duckdb_string(&bind.get_parameter(0));
        let branch = bind
            .get_named_parameter("branch")
            .filter(|v| !v.is_null())
            .map(|v| unquote_duckdb_string(&v));

        let uri_clone = uri_str.clone();
        let raw_schema_opt = run_async_for_duckdb(async move {
            GenericArrowReader::try_infer_uri_schema(uri_clone.as_str()).await
        })?;

        let (duck_schema, is_missing_or_empty) = match raw_schema_opt {
            Some(raw_schema) if !raw_schema.fields().is_empty() => {
                (prepare_schema_for_duckdb(&raw_schema), false)
            }
            _ => (empty_placeholder_duck_schema(), true),
        };

        for f in duck_schema.fields() {
            let logical = to_duckdb_logical_type_for_field(f)?;
            bind.add_result_column(f.name(), logical);
        }

        Ok(YggdrylScanBindData {
            uri_str,
            branch,
            duck_schema,
            is_missing_or_empty,
        })
    }

    fn init(init: &InitInfo) -> std::result::Result<Self::InitData, Box<dyn std::error::Error>> {
        let bind_ptr = init.get_bind_data::<YggdrylScanBindData>();
        let bind_data = unsafe {
            bind_ptr
                .as_ref()
                .ok_or("yggdryl_scan missing bind data in init")?
        };

        if bind_data.is_missing_or_empty {
            return Ok(StreamingVTabInitData::empty());
        }

        let raw_indices = init.get_column_indices();
        let storage_projection = unique_storage_projection(&bind_data.duck_schema, &raw_indices);
        let (out_schema, zero_col) =
            plan_duckdb_projected_schema(&bind_data.duck_schema, &raw_indices);

        let uri_str = bind_data.uri_str.clone();
        let branch = bind_data.branch.clone();
        let full_duck_schema = Arc::clone(&bind_data.duck_schema);

        let (tx, rx) = bounded_batch_channel(8);
        DUCKDB_ASYNC_RT.spawn(async move {
            let mut opts = TableReadOptions {
                projection: storage_projection,
                batch_size: 4096,
                collect_stats: false,
                ..Default::default()
            };
            opts.format.iceberg_branch = branch;

            let mut stream = match GenericArrowReader::read_uri_stream(uri_str.as_str(), &opts).await
            {
                Ok(st) => st,
                Err(e) if is_not_found_error(&e) => return,
                Err(e) => {
                    let _ = tx.send_async(Err(e)).await;
                    return;
                }
            };

            let mut row_base: i64 = 0;
            while let Some(item) = stream.next().await {
                let batch_res = match item {
                    Err(e) if is_not_found_error(&e) => continue,
                    Err(e) => Err(e),
                    Ok(rb) if rb.num_rows() == 0 => continue,
                    Ok(rb) => prepare_batch_for_duckdb(&rb).and_then(|prep| {
                        align_single_duckdb_projected_batch(
                            prep,
                            &full_duck_schema,
                            &raw_indices,
                            &out_schema,
                            zero_col,
                            &mut row_base,
                        )
                    }),
                };
                let is_err = batch_res.is_err();
                if !tx.send_async(batch_res).await || is_err {
                    break;
                }
            }
        });

        Ok(StreamingVTabInitData::from_receiver(rx, zero_col))
    }

    fn func(
        func: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        func.get_init_data().emit_next_chunk(output)
    }
}

// =============================================================================
// 2. `yggdryl_iceberg(uri [, branch := 'main', snapshot_id := ..., as_of_ns := ...])`
// =============================================================================

pub struct YggdrylIcebergBindData {
    uri_str: String,
    branch: Option<String>,
    snapshot_id: Option<i64>,
    as_of_ns: Option<i64>,
    duck_schema: Arc<Schema>,
    is_missing_or_empty: bool,
}

pub struct YggdrylIcebergVTab;

impl VTab for YggdrylIcebergVTab {
    type BindData = YggdrylIcebergBindData;
    type InitData = StreamingVTabInitData;

    fn supports_pushdown() -> bool {
        true
    }

    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![LogicalTypeHandle::from(LogicalTypeId::Varchar)])
    }

    fn named_parameters() -> Option<Vec<(String, LogicalTypeHandle)>> {
        Some(vec![
            (
                "branch".to_string(),
                LogicalTypeHandle::from(LogicalTypeId::Varchar),
            ),
            (
                "snapshot_id".to_string(),
                LogicalTypeHandle::from(LogicalTypeId::Bigint),
            ),
            (
                "as_of_ns".to_string(),
                LogicalTypeHandle::from(LogicalTypeId::Bigint),
            ),
        ])
    }

    fn bind(bind: &BindInfo) -> std::result::Result<Self::BindData, Box<dyn std::error::Error>> {
        let uri_str = unquote_duckdb_string(&bind.get_parameter(0));
        let branch = bind
            .get_named_parameter("branch")
            .filter(|v| !v.is_null())
            .map(|v| unquote_duckdb_string(&v));
        let snapshot_id = bind
            .get_named_parameter("snapshot_id")
            .filter(|v| !v.is_null())
            .map(|v| v.to_int64());
        let as_of_ns = bind
            .get_named_parameter("as_of_ns")
            .filter(|v| !v.is_null())
            .map(|v| v.to_int64());

        let u_clone = uri_str.clone();
        let raw_schema_opt = run_async_for_duckdb(async move {
            let u = URI::parse(&u_clone)?;
            let tbl = Table::open_with_format(u, TableFormat::Iceberg)?;
            match tbl.schema().await {
                Ok(s) => Ok(Some(s)),
                Err(e) if is_not_found_error(&e) => Ok(None),
                Err(e) => Err(e),
            }
        })?;

        let (duck_schema, is_missing_or_empty) = match raw_schema_opt {
            Some(raw_schema) if !raw_schema.fields().is_empty() => {
                (prepare_schema_for_duckdb(&raw_schema), false)
            }
            _ => (empty_placeholder_duck_schema(), true),
        };

        for f in duck_schema.fields() {
            bind.add_result_column(f.name(), to_duckdb_logical_type_for_field(f)?);
        }

        Ok(YggdrylIcebergBindData {
            uri_str,
            branch,
            snapshot_id,
            as_of_ns,
            duck_schema,
            is_missing_or_empty,
        })
    }

    fn init(init: &InitInfo) -> std::result::Result<Self::InitData, Box<dyn std::error::Error>> {
        let bind_ptr = init.get_bind_data::<YggdrylIcebergBindData>();
        let bind_data = unsafe {
            bind_ptr
                .as_ref()
                .ok_or("yggdryl_iceberg missing bind data in init")?
        };

        if bind_data.is_missing_or_empty {
            return Ok(StreamingVTabInitData::empty());
        }

        let raw_indices = init.get_column_indices();
        let projection = unique_storage_projection(&bind_data.duck_schema, &raw_indices);
        let (out_schema, zero_col) =
            plan_duckdb_projected_schema(&bind_data.duck_schema, &raw_indices);

        let uri_str = bind_data.uri_str.clone();
        let fmt_opts = FormatReadOptions {
            iceberg_branch: bind_data.branch.clone(),
            iceberg_snapshot_id: bind_data.snapshot_id,
            iceberg_as_of_ns: bind_data.as_of_ns,
            ..Default::default()
        };
        let full_duck_schema = Arc::clone(&bind_data.duck_schema);

        let (tx, rx) = bounded_batch_channel(8);
        DUCKDB_ASYNC_RT.spawn(async move {
            let tbl = match URI::parse(&uri_str)
                .and_then(|u| Table::open_with_format(u, TableFormat::Iceberg))
            {
                Ok(t) => t,
                Err(e) => {
                    let _ = tx.send_async(Err(e)).await;
                    return;
                }
            };
            let opts = TableReadOptions {
                projection,
                batch_size: 4096,
                collect_stats: false,
                format: fmt_opts,
                ..Default::default()
            };
            let mut stream = match tbl.read_arrow_stream(&opts).await {
                Ok(st) => st,
                Err(e) if is_not_found_error(&e) => return,
                Err(e) => {
                    let _ = tx.send_async(Err(e)).await;
                    return;
                }
            };

            let mut row_base: i64 = 0;
            while let Some(item) = stream.next().await {
                let batch_res = match item {
                    Err(e) if is_not_found_error(&e) => continue,
                    Err(e) => Err(e),
                    Ok(rb) if rb.num_rows() == 0 => continue,
                    Ok(rb) => prepare_batch_for_duckdb(&rb).and_then(|prep| {
                        align_single_duckdb_projected_batch(
                            prep,
                            &full_duck_schema,
                            &raw_indices,
                            &out_schema,
                            zero_col,
                            &mut row_base,
                        )
                    }),
                };
                let is_err = batch_res.is_err();
                if !tx.send_async(batch_res).await || is_err {
                    break;
                }
            }
        });

        Ok(StreamingVTabInitData::from_receiver(rx, zero_col))
    }

    fn func(
        func: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        func.get_init_data().emit_next_chunk(output)
    }
}

// =============================================================================
// 3. `yggdryl_ls(uri [, recursive := false])` & `yggdryl_glob(uri, pattern)`
// =============================================================================

fn uri_listing_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("uri", DataType::Utf8, false),
        Field::new("scheme", DataType::Utf8, false),
        Field::new("effective_path", DataType::Utf8, false),
        Field::new("name", DataType::Utf8, false),
        Field::new("extension", DataType::Utf8, true),
        Field::new("is_dir", DataType::Boolean, false),
    ]))
}

fn uris_to_record_batch(uris: &[URI]) -> crate::error::Result<RecordBatch> {
    let sch = uri_listing_schema();
    let mut uri_col = Vec::with_capacity(uris.len());
    let mut scheme_col = Vec::with_capacity(uris.len());
    let mut eff_col = Vec::with_capacity(uris.len());
    let mut name_col = Vec::with_capacity(uris.len());
    let mut ext_col: Vec<Option<String>> = Vec::with_capacity(uris.len());
    let mut dir_col = Vec::with_capacity(uris.len());

    for u in uris {
        let eff = u.effective_target_path();
        let is_dir = eff.ends_with('/');
        let trimmed = eff.trim_end_matches('/');
        let name = trimmed.rsplit('/').next().unwrap_or(trimmed).to_string();
        let ext = if is_dir {
            None
        } else {
            name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())
        };
        uri_col.push(u.to_string());
        scheme_col.push(u.scheme().to_string());
        eff_col.push(eff);
        name_col.push(name);
        ext_col.push(ext);
        dir_col.push(is_dir);
    }

    RecordBatch::try_new(
        sch,
        vec![
            Arc::new(StringArray::from(uri_col)),
            Arc::new(StringArray::from(scheme_col)),
            Arc::new(StringArray::from(eff_col)),
            Arc::new(StringArray::from(name_col)),
            Arc::new(StringArray::from(ext_col)),
            Arc::new(BooleanArray::from(dir_col)),
        ],
    )
    .map_err(|e| crate::error::Error::Engine(format!("uri listing batch build failed: {e}")))
}

pub struct YggdrylLsBindData {
    uri_str: String,
    recursive: bool,
}

pub struct YggdrylLsVTab;

impl VTab for YggdrylLsVTab {
    type BindData = YggdrylLsBindData;
    type InitData = BatchVecInitData;

    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![LogicalTypeHandle::from(LogicalTypeId::Varchar)])
    }

    fn named_parameters() -> Option<Vec<(String, LogicalTypeHandle)>> {
        Some(vec![(
            "recursive".to_string(),
            LogicalTypeHandle::from(LogicalTypeId::Boolean),
        )])
    }

    fn bind(bind: &BindInfo) -> std::result::Result<Self::BindData, Box<dyn std::error::Error>> {
        let uri_str = unquote_duckdb_string(&bind.get_parameter(0));
        let recursive = bind
            .get_named_parameter("recursive")
            .filter(|v| !v.is_null())
            .map(|v| v.to_string().eq_ignore_ascii_case("true"))
            .unwrap_or(false);

        for f in uri_listing_schema().fields() {
            bind.add_result_column(f.name(), to_duckdb_logical_type_for_field(f)?);
        }
        Ok(YggdrylLsBindData { uri_str, recursive })
    }

    fn init(init: &InitInfo) -> std::result::Result<Self::InitData, Box<dyn std::error::Error>> {
        let bind_data = unsafe {
            init.get_bind_data::<YggdrylLsBindData>()
                .as_ref()
                .ok_or("yggdryl_ls missing bind data")?
        };
        let uri_str = bind_data.uri_str.clone();
        let rec = bind_data.recursive;
        let batch = run_async_for_duckdb(async move {
            let u = URI::parse(&uri_str)?;
            let mut items = Vec::new();
            match u.ls(rec).await {
                Ok(mut st) => {
                    while let Some(it) = st.next().await {
                        match it {
                            Ok(child) => items.push(child),
                            Err(e) if is_not_found_error(&e) => continue,
                            Err(e) => return Err(e),
                        }
                    }
                }
                Err(e) if is_not_found_error(&e) => {}
                Err(e) => return Err(e),
            }
            uris_to_record_batch(&items)
        })?;
        Ok(BatchVecInitData::from_batches(
            if batch.num_rows() == 0 {
                Vec::new()
            } else {
                vec![batch]
            },
            false,
        ))
    }

    fn func(
        func: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        func.get_init_data().emit_next_chunk(output)
    }
}

pub struct YggdrylGlobBindData {
    uri_str: String,
    pattern: String,
}

pub struct YggdrylGlobVTab;

impl VTab for YggdrylGlobVTab {
    type BindData = YggdrylGlobBindData;
    type InitData = BatchVecInitData;

    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![
            LogicalTypeHandle::from(LogicalTypeId::Varchar),
            LogicalTypeHandle::from(LogicalTypeId::Varchar),
        ])
    }

    fn bind(bind: &BindInfo) -> std::result::Result<Self::BindData, Box<dyn std::error::Error>> {
        let uri_str = unquote_duckdb_string(&bind.get_parameter(0));
        let pattern = unquote_duckdb_string(&bind.get_parameter(1));
        for f in uri_listing_schema().fields() {
            bind.add_result_column(f.name(), to_duckdb_logical_type_for_field(f)?);
        }
        Ok(YggdrylGlobBindData { uri_str, pattern })
    }

    fn init(init: &InitInfo) -> std::result::Result<Self::InitData, Box<dyn std::error::Error>> {
        let bind_data = unsafe {
            init.get_bind_data::<YggdrylGlobBindData>()
                .as_ref()
                .ok_or("yggdryl_glob missing bind data")?
        };
        let uri_str = bind_data.uri_str.clone();
        let pat = bind_data.pattern.clone();
        let batch = run_async_for_duckdb(async move {
            let u = URI::parse(&uri_str)?;
            let mut items = Vec::new();
            match u.glob(&pat).await {
                Ok(mut st) => {
                    while let Some(it) = st.next().await {
                        match it {
                            Ok(child) => items.push(child),
                            Err(e) if is_not_found_error(&e) => continue,
                            Err(e) => return Err(e),
                        }
                    }
                }
                Err(e) if is_not_found_error(&e) => {}
                Err(e) => return Err(e),
            }
            uris_to_record_batch(&items)
        })?;
        Ok(BatchVecInitData::from_batches(
            if batch.num_rows() == 0 {
                Vec::new()
            } else {
                vec![batch]
            },
            false,
        ))
    }

    fn func(
        func: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        func.get_init_data().emit_next_chunk(output)
    }
}
