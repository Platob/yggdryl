//! Auto-Spill Flexible Memory-Optimized Mmap Backend (`DramTable`).
//!
//! Backed by [`DramPool`]:
//! - Hot chunks live in zero-copy RAM (`Mrl` -> `MappedBytes::Shared`).
//! - Under RAM cap pressure, cold chunks automatically spill to `.dram` Arrow IPC disk files
//!   (`Lrl` -> OS `MappedBytes::Mmap`) and automatically promote back to RAM when frequently accessed.
//! - Every chunk maintains [`ChunkZoneStats`] so `query_stream` / `read_arrow_stream` prunes
//!   non-matching chunks with ZERO decode/I/O and decodes only projected Arrow columns,
//!   immediately dropping `MappedBytes` so Windows never holds mmap file locks!
//! - Thread-safe & async-concurrency hardened via `tokio::sync::RwLock`: readers snapshot
//!   immutable chunk handles and release the lock before streaming decodes.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arrow_array::RecordBatch;
use arrow_schema::Schema;
use futures_util::{StreamExt, stream};
use serde_json::json;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::expr::{
    ARROW_STATS_PRUNED_FILES_META_KEY, ARROW_STATS_PRUNED_ROWS_META_KEY,
    ARROW_STATS_SCANNED_FILES_META_KEY, BaseExpression, Expression, PruningVerdict,
    execute_expression_stream_with_meta, filter_record_batch, prune_chunk_stats,
    slice_stream_limit_offset, wrap_stream_with_stats,
};
use crate::hardware::SystemProbe;
use crate::iceberg::{ChunkZoneStats, compute_chunk_zone_stats};
use crate::memory::{
    DramConfig, DramPool, RecordBatchStream, chunk_record_batch, decode_mapped_arrow_batches,
    encode_batches_arrow_file,
};
use crate::table::options::{
    TableFormat, TableReadOptions, TableStats, TableWriteOptions, TableWriteReport, WriteMode,
};
use crate::table::schema_ops::{
    align_existing_batch_to_schema, delete_record_batch_where, evolve_and_align_batch,
    resolve_projection_indices, update_record_batch_where, upgrade_batch_timestamps_to_ns,
};
use crate::uri::{Mrl, URI};

#[derive(Debug, Clone)]
struct DramChunkHandle {
    dram_key: String,
    row_count: u64,
    byte_size: u64,
    stats: ChunkZoneStats,
}

#[derive(Debug, Default)]
struct DramTableState {
    schema: Option<Arc<Schema>>,
    chunks: Vec<DramChunkHandle>,
    total_rows: u64,
    total_bytes: u64,
}

/// Auto-spilling RAM + OS `mmap` disk Arrow table backed by [`DramPool`].
#[derive(Clone)]
pub struct DramTable {
    uri: URI,
    table_key_prefix: String,
    pool: Arc<DramPool>,
    state: Arc<RwLock<DramTableState>>,
    seq: Arc<AtomicU64>,
}

impl std::fmt::Debug for DramTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DramTable")
            .field("uri", &self.uri.to_string())
            .field("table_key_prefix", &self.table_key_prefix)
            .finish()
    }
}

impl DramTable {
    /// Creates a new auto-managed `DramTable` backed by `pool` at `uri`.
    pub fn new(uri: URI, pool: Arc<DramPool>) -> Self {
        let prefix = format!("tbl_{}", &Uuid::new_v4().simple().to_string()[..12]);
        Self {
            uri,
            table_key_prefix: prefix,
            pool,
            state: Arc::new(RwLock::new(DramTableState::default())),
            seq: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Creates a standalone `DramTable` with its own `DramConfig` (ideal for bounded-RAM auto-spill workloads & stress tests).
    pub fn with_dram_config(name: &str, config: DramConfig) -> Result<Self> {
        let probe = Arc::new(SystemProbe::new());
        let pool = Arc::new(DramPool::open(config, probe)?);
        let clean = name.trim_matches('/');
        let mrl = Mrl::new("dram_tables", if clean.is_empty() { "default" } else { clean })?;
        Ok(Self::new(URI::from(mrl), pool))
    }

    /// Creates a `DramTable` initialized with an explicit Arrow `Schema`.
    pub fn with_schema(uri: URI, pool: Arc<DramPool>, schema: Arc<Schema>) -> Self {
        let tbl = Self::new(uri, pool);
        let st = DramTableState {
            schema: Some(schema),
            ..Default::default()
        };
        Self {
            state: Arc::new(RwLock::new(st)),
            ..tbl
        }
    }

    /// Underlying `DramPool` managing RAM <-> Disk `.dram` mmap spilling & promotion.
    pub fn pool(&self) -> &Arc<DramPool> {
        &self.pool
    }

    pub fn uri(&self) -> &URI {
        &self.uri
    }

    pub async fn schema(&self) -> Result<Arc<Schema>> {
        let guard = self.state.read().await;
        guard
            .schema
            .clone()
            .ok_or_else(|| Error::Config(format!("DramTable '{}' is empty / uninitialized", self.uri)))
    }

    pub async fn stats(&self) -> Result<TableStats> {
        let guard = self.state.read().await;
        let dram_stats = self.pool.stats();
        let mut extra = BTreeMap::new();
        extra.insert("ram_used_bytes".to_string(), json!(dram_stats.ram_used_bytes));
        extra.insert("disk_used_bytes".to_string(), json!(dram_stats.disk_used_bytes));
        extra.insert("ram_entries".to_string(), json!(dram_stats.ram_entries));
        extra.insert("disk_entries".to_string(), json!(dram_stats.disk_entries));
        extra.insert("total_spills".to_string(), json!(dram_stats.total_spills));
        extra.insert("total_promotions".to_string(), json!(dram_stats.total_promotions));

        Ok(TableStats {
            format: TableFormat::Dram,
            uri: self.uri.to_string(),
            is_folder: true,
            row_count: Some(guard.total_rows),
            file_count: guard.chunks.len(),
            total_bytes: guard.total_bytes,
            column_count: guard.schema.as_ref().map_or(0, |s| s.fields().len()),
            extra,
        })
    }

    /// Streams aligned, auto-casted, schema-evolved Arrow `RecordBatch`es into `DramPool`
    /// (automatically spilling cold chunks to mmap disk files when RAM budget is exceeded!).
    pub async fn write_arrow_stream(
        &self,
        mut input: RecordBatchStream,
        options: &TableWriteOptions,
    ) -> Result<TableWriteReport> {
        let mut incoming_batches = Vec::new();
        let mut mentioned_raw_columns: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        while let Some(item) = input.next().await {
            let b = item?;
            if b.num_rows() > 0 {
                for f in b.schema().fields() {
                    mentioned_raw_columns.insert(f.name().clone());
                }
                incoming_batches.push(upgrade_batch_timestamps_to_ns(&b)?);
            }
        }

        if options.mode.requires_by_selector() {
            crate::table::io_modes::require_by_selector_for_mode(options.mode, options.by.as_ref())?;
        }

        let mut guard = self.state.write().await;
        let mut report = TableWriteReport::default();

        if options.mode == WriteMode::ErrorIfExists && guard.schema.is_some() && guard.total_rows > 0
        {
            return Err(Error::Config(format!(
                "DramTable '{}' already exists with {} rows (WriteMode::ErrorIfExists)",
                self.uri, guard.total_rows
            )));
        }

        if options.mode == WriteMode::Overwrite {
            report.rows_deleted = guard.total_rows;
            for old in guard.chunks.drain(..) {
                let _ = self.pool.remove(&old.dram_key).await;
            }
            guard.total_rows = 0;
            guard.total_bytes = 0;
            if !incoming_batches.is_empty() {
                guard.schema = None;
            }
        }

        // Allow explicit-predicate / explicit-bounds `OverwriteRange` to delete matching rows even with 0 incoming rows
        if incoming_batches.is_empty() {
            if options.mode == WriteMode::OverwriteRange {
                if let (Some(cur_sch), Some(by)) = (guard.schema.clone(), options.by.as_ref()) {
                    if let Some(pred) =
                        crate::table::io_modes::build_overwrite_range_predicate(&cur_sch, &[], by)?
                    {
                        report.rows_deleted =
                            self.delete_chunks_matching_locked(&mut guard, &cur_sch, &pred).await?;
                    }
                }
            }
            return Ok(report);
        }

        if guard.schema.is_none() {
            if !options.auto_create {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("DramTable '{}' not created (auto_create=false)", self.uri),
                )));
            }
            guard.schema = Some(incoming_batches[0].schema());
            report.created_table = true;
        }

        let chunk_rows = options.target_chunk_rows.max(1);
        let mut current_schema = Arc::clone(guard.schema.as_ref().unwrap());
        let mut aligned_all = Vec::with_capacity(incoming_batches.len());

        for batch in &incoming_batches {
            let aligned = evolve_and_align_batch(
                current_schema.as_ref(),
                batch,
                options.auto_cast,
                options.auto_add_columns,
            )?;
            for col in aligned.added_columns {
                if !report.added_columns.contains(&col) {
                    report.added_columns.push(col);
                }
            }
            for col in aligned.casted_columns {
                if !report.casted_columns.contains(&col) {
                    report.casted_columns.push(col);
                }
            }
            current_schema = aligned.evolved_schema;
            aligned_all.push(aligned.aligned_batch);
            report.batches_written += 1;
        }

        // Re-align any earlier incoming batches in this same write call if a later batch added columns
        for ab in &mut aligned_all {
            if ab.schema().as_ref() != current_schema.as_ref() {
                *ab = align_existing_batch_to_schema(ab, &current_schema)?;
            }
        }

        // Apply `OverwriteRange`, `AppendBy`, `MergeBy`, or optional `by` deduplication!
        let batches_to_append: Vec<RecordBatch> = match options.mode {
            WriteMode::OverwriteRange => {
                let by = crate::table::io_modes::require_by_selector_for_mode(
                    options.mode,
                    options.by.as_ref(),
                )?;
                if !guard.chunks.is_empty() {
                    if let Some(pred) = crate::table::io_modes::build_overwrite_range_predicate(
                        &current_schema,
                        &aligned_all,
                        by,
                    )? {
                        report.rows_deleted = self
                            .delete_chunks_matching_locked(&mut guard, &current_schema, &pred)
                            .await?;
                    }
                }
                let total_inc: u64 = aligned_all.iter().map(|b| b.num_rows() as u64).sum();
                report.rows_inserted = total_inc;
                aligned_all
            }
            WriteMode::AppendBy => {
                let by = crate::table::io_modes::require_by_selector_for_mode(
                    options.mode,
                    options.by.as_ref(),
                )?;
                let (deduped_opt, dup_skipped) =
                    crate::table::io_modes::deduplicate_batches_by(&current_schema, &aligned_all, by)?;
                report.rows_skipped += dup_skipped;
                let Some(deduped) = deduped_opt else {
                    guard.schema = Some(current_schema);
                    return Ok(report);
                };
                let (_, key_indices) =
                    crate::table::io_modes::resolve_by_columns(&current_schema, &by.columns)?;
                let mut existing_keys = std::collections::HashSet::new();
                if !guard.chunks.is_empty() {
                    let key_proj_schema = Arc::new(
                        current_schema
                            .project(&key_indices)
                            .map_err(|e| Error::Cache(format!("DramTable key project failed: {e}")))?,
                    );
                    let dense_key_idx: Vec<usize> = (0..key_indices.len()).collect();
                    for ch in &guard.chunks {
                        if let Some(mapped) = self.pool.get_mmap(&ch.dram_key).await? {
                            let kbs = decode_dram_chunk_aligned(
                                &mapped,
                                &key_proj_schema,
                                Some(&key_indices),
                            )?;
                            drop(mapped);
                            for kb in &kbs {
                                for k in crate::table::io_modes::extract_batch_composite_keys(
                                    kb,
                                    &dense_key_idx,
                                ) {
                                    existing_keys.insert(k);
                                }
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
                let (deduped_opt, dup_skipped) =
                    crate::table::io_modes::deduplicate_batches_by(&current_schema, &aligned_all, by)?;
                report.rows_skipped += dup_skipped;
                let Some(deduped) = deduped_opt else {
                    guard.schema = Some(current_schema);
                    return Ok(report);
                };
                let mut planner = crate::table::io_modes::MergeByPlanner::new(
                    Arc::clone(&current_schema),
                    deduped,
                    by,
                    &mentioned_raw_columns,
                    options.merge_preserve_unmentioned_columns,
                )?;
                let old_chunks = std::mem::take(&mut guard.chunks);
                let mut retained = Vec::with_capacity(old_chunks.len());
                for ch in old_chunks {
                    let Some(mapped) = self.pool.get_mmap(&ch.dram_key).await? else {
                        continue;
                    };
                    let ch_batches = decode_dram_chunk_aligned(&mapped, &current_schema, None)?;
                    drop(mapped);
                    let ch_merged = if ch_batches.len() == 1 {
                        ch_batches.into_iter().next().unwrap()
                    } else if ch_batches.is_empty() {
                        continue;
                    } else {
                        arrow_select::concat::concat_batches(&current_schema, &ch_batches)
                            .map_err(|e| Error::Cache(format!("DramTable merge concat failed: {e}")))?
                    };
                    match planner.inspect_existing_batch(&ch_merged)? {
                        crate::table::io_modes::ExistingPartMergeOutcome::Untouched => {
                            retained.push(ch);
                        }
                        crate::table::io_modes::ExistingPartMergeOutcome::Matched {
                            surviving_existing,
                            ..
                        } => {
                            let _ = self.pool.remove(&ch.dram_key).await;
                            if let Some(surv) = surviving_existing {
                                let nrows = surv.num_rows() as u64;
                                let stats = compute_chunk_zone_stats(&surv, "created_at_ns");
                                let encoded = encode_batches_arrow_file(
                                    &current_schema,
                                    std::slice::from_ref(&surv),
                                    nrows.max(1) as usize,
                                )?;
                                let bsize = encoded.len() as u64;
                                let seq = self.seq.fetch_add(1, Ordering::Relaxed);
                                let key = format!("{}_part_{seq:08}", self.table_key_prefix);
                                self.pool.put(&key, &encoded, Some(0)).await?;
                                retained.push(DramChunkHandle {
                                    dram_key: key,
                                    row_count: nrows,
                                    byte_size: bsize,
                                    stats,
                                });
                            }
                        }
                    }
                }
                guard.total_rows = retained.iter().map(|c| c.row_count).sum();
                guard.total_bytes = retained.iter().map(|c| c.byte_size).sum();
                guard.chunks = retained;

                let (merged_inc, updated, inserted) = planner.finalize()?;
                report.rows_updated = updated;
                report.rows_inserted = inserted;
                vec![merged_inc]
            }
            WriteMode::Append | WriteMode::Overwrite | WriteMode::ErrorIfExists => {
                if let Some(ref by) = options.by {
                    if !by.columns.is_empty() {
                        let (deduped_opt, skipped) = crate::table::io_modes::deduplicate_batches_by(
                            &current_schema,
                            &aligned_all,
                            by,
                        )?;
                        report.rows_skipped += skipped;
                        let v: Vec<RecordBatch> = deduped_opt.into_iter().collect();
                        report.rows_inserted = v.iter().map(|b| b.num_rows() as u64).sum();
                        v
                    } else {
                        report.rows_inserted =
                            aligned_all.iter().map(|b| b.num_rows() as u64).sum();
                        aligned_all
                    }
                } else {
                    report.rows_inserted = aligned_all.iter().map(|b| b.num_rows() as u64).sum();
                    aligned_all
                }
            }
        };

        guard.schema = Some(Arc::clone(&current_schema));

        // Chunk and store into `DramPool` (`ttl_secs = Some(0)` = persistent until table drop/overwrite)
        for batch in batches_to_append {
            for slice in chunk_record_batch(&batch, chunk_rows) {
                let nrows = slice.num_rows() as u64;
                if nrows == 0 {
                    continue;
                }
                let stats = compute_chunk_zone_stats(&slice, "created_at_ns");
                let encoded = encode_batches_arrow_file(
                    &current_schema,
                    std::slice::from_ref(&slice),
                    chunk_rows,
                )?;
                let bsize = encoded.len() as u64;
                let seq = self.seq.fetch_add(1, Ordering::Relaxed);
                let key = format!("{}_part_{seq:08}", self.table_key_prefix);
                self.pool.put(&key, &encoded, Some(0)).await?;

                guard.chunks.push(DramChunkHandle {
                    dram_key: key,
                    row_count: nrows,
                    byte_size: bsize,
                    stats,
                });
                guard.total_rows += nrows;
                guard.total_bytes += bsize;
                report.rows_written += nrows;
                report.files_written += 1;
            }
        }

        Ok(report)
    }

    async fn delete_chunks_matching_locked(
        &self,
        guard: &mut DramTableState,
        table_schema: &Arc<Schema>,
        filter: &Expression,
    ) -> Result<u64> {
        let mut total_deleted = 0u64;
        let old_chunks = std::mem::take(&mut guard.chunks);
        let mut retained = Vec::with_capacity(old_chunks.len());

        for mut ch in old_chunks {
            match prune_chunk_stats(filter, &ch.stats, table_schema) {
                PruningVerdict::AlwaysFalse => {
                    retained.push(ch);
                    continue;
                }
                PruningVerdict::AlwaysTrue => {
                    let _ = self.pool.remove(&ch.dram_key).await;
                    total_deleted += ch.row_count;
                    continue;
                }
                PruningVerdict::Maybe => {}
            }
            let Some(mapped) = self.pool.get_mmap(&ch.dram_key).await? else {
                continue;
            };
            let batches = decode_dram_chunk_aligned(&mapped, table_schema, None)?;
            drop(mapped);

            let mut surviving = Vec::new();
            let mut chunk_deleted = 0u64;
            for b in batches {
                let (rem, del_n) = delete_record_batch_where(&b, filter)?;
                chunk_deleted += del_n;
                if rem.num_rows() > 0 {
                    surviving.push(rem);
                }
            }
            total_deleted += chunk_deleted;
            if surviving.is_empty() {
                let _ = self.pool.remove(&ch.dram_key).await;
            } else if chunk_deleted == 0 {
                retained.push(ch);
            } else {
                let merged = arrow_select::concat::concat_batches(table_schema, &surviving)
                    .map_err(|e| Error::Cache(format!("DramTable range delete concat failed: {e}")))?;
                let nrows = merged.num_rows() as u64;
                let stats = compute_chunk_zone_stats(&merged, "created_at_ns");
                let encoded = encode_batches_arrow_file(
                    table_schema,
                    std::slice::from_ref(&merged),
                    nrows.max(1) as usize,
                )?;
                let bsize = encoded.len() as u64;
                let _ = self.pool.remove(&ch.dram_key).await;
                let seq = self.seq.fetch_add(1, Ordering::Relaxed);
                let new_key = format!("{}_part_{seq:08}", self.table_key_prefix);
                self.pool.put(&new_key, &encoded, Some(0)).await?;
                ch.dram_key = new_key;
                ch.row_count = nrows;
                ch.byte_size = bsize;
                ch.stats = stats;
                retained.push(ch);
            }
        }
        guard.total_rows = retained.iter().map(|c| c.row_count).sum();
        guard.total_bytes = retained.iter().map(|c| c.byte_size).sum();
        guard.chunks = retained;
        Ok(total_deleted)
    }

    /// Streams Arrow `RecordBatch`es out of `DramPool` with zero-I/O zone-map pruning,
    /// column projection pushdown, `BySelector` pushdown/dedup, immediate `MappedBytes` release, and optional stats collection!
    pub async fn read_arrow_stream(
        &self,
        raw_options: &TableReadOptions,
    ) -> Result<RecordBatchStream> {
        let (table_schema, chunks) = {
            let guard = self.state.read().await;
            let Some(ref sch) = guard.schema else {
                return Ok(Box::pin(stream::empty()));
            };
            (Arc::clone(sch), guard.chunks.clone())
        };

        if chunks.is_empty() {
            return Ok(Box::pin(stream::empty()));
        }

        let (eff_options, needs_by_dedup) =
            crate::table::io_modes::prepare_read_options_for_by(Some(&table_schema), raw_options)?;
        let options = &eff_options;

        // If `options.filter` is a full relational query (`SELECT`, `GROUP BY`, `VIEW`, ...), delegate to `query_stream`!
        if let Some(ref expr) = options.filter {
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

        let (target_schema, proj_indices_opt) = match &options.projection {
            Some(cols) => {
                let (ps, idx) = resolve_projection_indices(&table_schema, cols)?;
                (ps, Some(idx))
            }
            None => (Arc::clone(&table_schema), None),
        };

        // Ensure any columns referenced by `options.filter` are decoded before trimming to `options.projection`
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
                    .map_err(|e| Error::Cache(format!("DramTable read schema project failed: {e}")))?,
            ),
            None => Arc::clone(&table_schema),
        };

        let mut planned = Vec::with_capacity(chunks.len());
        let mut pruned_files = 0usize;
        let mut pruned_rows = 0u64;

        for ch in chunks {
            let verdict = match &options.filter {
                Some(pred) => prune_chunk_stats(pred, &ch.stats, &table_schema),
                None => PruningVerdict::AlwaysTrue,
            };
            match verdict {
                PruningVerdict::AlwaysFalse => {
                    pruned_files += 1;
                    pruned_rows += ch.row_count;
                }
                PruningVerdict::AlwaysTrue => planned.push((ch, false)),
                PruningVerdict::Maybe => planned.push((ch, true)),
            }
        }

        let scanned_files = planned.len();
        let pool = Arc::clone(&self.pool);
        let filter_clone = options.filter.clone();
        let final_target_schema = Arc::clone(&target_schema);
        let trim_needed = proj_indices_opt != read_indices_opt;

        let raw_stream: RecordBatchStream = Box::pin(stream::unfold(
            (
                planned.into_iter(),
                std::collections::VecDeque::<RecordBatch>::new(),
                pool,
                read_indices_opt,
                read_schema,
                final_target_schema,
                trim_needed,
                filter_clone,
            ),
            |(
                mut iter,
                mut pending,
                pool,
                r_idx,
                r_schema,
                out_schema,
                do_trim,
                pred_opt,
            )| async move {
                loop {
                    if let Some(b) = pending.pop_front() {
                        return Some((
                            Ok(b),
                            (iter, pending, pool, r_idx, r_schema, out_schema, do_trim, pred_opt),
                        ));
                    }
                    let (ch, needs_filter) = iter.next()?;
                    let mapped_opt = match pool.get_mmap(&ch.dram_key).await {
                        Ok(m) => m,
                        Err(e) => {
                            return Some((
                                Err(e),
                                (iter, pending, pool, r_idx, r_schema, out_schema, do_trim, pred_opt),
                            ));
                        }
                    };
                    let Some(mapped) = mapped_opt else {
                        continue;
                    };
                    // Map indices against the chunk's own schema (in case columns were added in a later write!)
                    let decoded_res = decode_dram_chunk_aligned(&mapped, &r_schema, r_idx.as_deref());
                    drop(mapped); // Immediately release OS mmap!

                    match decoded_res {
                        Ok(batches) => {
                            for batch in batches {
                                let filtered = if needs_filter {
                                    if let Some(ref pred) = pred_opt {
                                        match filter_record_batch(pred, &batch) {
                                            Ok(fb) if fb.num_rows() == 0 => continue,
                                            Ok(fb) => fb,
                                            Err(e) => {
                                                return Some((
                                                    Err(e),
                                                    (
                                                        iter, pending, pool, r_idx, r_schema,
                                                        out_schema, do_trim, pred_opt,
                                                    ),
                                                ));
                                            }
                                        }
                                    } else {
                                        batch
                                    }
                                } else {
                                    batch
                                };

                                let out_batch = if do_trim {
                                    match align_existing_batch_to_schema(&filtered, &out_schema) {
                                        Ok(tb) => tb,
                                        Err(e) => {
                                            return Some((
                                                Err(e),
                                                (
                                                    iter, pending, pool, r_idx, r_schema,
                                                    out_schema, do_trim, pred_opt,
                                                ),
                                            ));
                                        }
                                    }
                                } else {
                                    filtered
                                };
                                pending.push_back(out_batch);
                            }
                        }
                        Err(e) => {
                            return Some((
                                Err(e),
                                (iter, pending, pool, r_idx, r_schema, out_schema, do_trim, pred_opt),
                            ));
                        }
                    }
                }
            },
        ));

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
            let mut extra = HashMap::new();
            extra.insert(
                ARROW_STATS_SCANNED_FILES_META_KEY.to_string(),
                scanned_files.to_string(),
            );
            extra.insert(
                ARROW_STATS_PRUNED_FILES_META_KEY.to_string(),
                pruned_files.to_string(),
            );
            extra.insert(
                ARROW_STATS_PRUNED_ROWS_META_KEY.to_string(),
                pruned_rows.to_string(),
            );
            let ncols = stats_schema.fields().len();
            let fsources = stats_schema
                .fields()
                .iter()
                .map(|f| Some(f.name().clone()))
                .collect();
            let expr_tag = options
                .filter
                .clone()
                .unwrap_or(Expression::Wildcard);
            Ok(wrap_stream_with_stats(
                limited, expr_tag, ncols, fsources, extra,
            ))
        } else {
            Ok(limited)
        }
    }

    /// Executes any SQL / relational / filter `Expression` over `DramTable` with full chunk zone-map
    /// pruning and minimal Arrow column projection!
    pub async fn query_stream(&self, expr: &Expression) -> Result<RecordBatchStream> {
        let guard_schema = {
            let guard = self.state.read().await;
            guard.schema.clone()
        };
        let Some(table_schema) = guard_schema else {
            return Ok(Box::pin(stream::empty()));
        };

        let plan = crate::expr::plan_iceberg_pushdown(expr, &table_schema, "main", "created_at_ns");
        let read_opts = TableReadOptions {
            projection: plan.projected_indices.as_ref().map(|_| plan.projected_columns.clone()),
            filter: plan.filter.clone(),
            batch_size: 4096,
            limit: plan.unordered_early_limit,
            collect_stats: false, // `execute_expression_stream_with_meta` collects output stats!
            ..Default::default()
        };
        let projected_schema = match &plan.projected_indices {
            Some(idx) => Arc::new(
                table_schema
                    .project(idx)
                    .map_err(|e| Error::Cache(format!("DramTable query projection failed: {e}")))?,
            ),
            None => Arc::clone(&table_schema),
        };
        let base_stream = self.read_arrow_stream(&read_opts).await?;
        execute_expression_stream_with_meta(expr, base_stream, projected_schema, HashMap::new())
    }

    /// Vectorized `UPDATE ... SET col = expr WHERE filter` across matching DRAM chunks (skipping
    /// non-matching chunks via `ChunkZoneStats` with ZERO decode/I/O!).
    pub async fn update_where(
        &self,
        filter: &Expression,
        assignments: &[(String, Expression)],
    ) -> Result<u64> {
        if assignments.is_empty() {
            return Ok(0);
        }
        let mut guard = self.state.write().await;
        let Some(table_schema) = guard.schema.clone() else {
            return Ok(0);
        };

        let mut total_updated = 0u64;
        for ch in &mut guard.chunks {
            if prune_chunk_stats(filter, &ch.stats, &table_schema) == PruningVerdict::AlwaysFalse {
                continue;
            }
            let Some(mapped) = self.pool.get_mmap(&ch.dram_key).await? else {
                continue;
            };
            let batches = decode_dram_chunk_aligned(&mapped, &table_schema, None)?;
            drop(mapped);

            let mut chunk_modified = false;
            let mut updated_batches = Vec::with_capacity(batches.len());
            for b in batches {
                let (ub, matched) = update_record_batch_where(&b, filter, assignments)?;
                if matched > 0 {
                    chunk_modified = true;
                    total_updated += matched;
                }
                updated_batches.push(ub);
            }

            if chunk_modified {
                let merged = arrow_select::concat::concat_batches(&table_schema, &updated_batches)
                    .map_err(|e| Error::Cache(format!("DramTable UPDATE concat failed: {e}")))?;
                let new_stats = compute_chunk_zone_stats(&merged, "created_at_ns");
                let encoded = encode_batches_arrow_file(
                    &table_schema,
                    std::slice::from_ref(&merged),
                    merged.num_rows().max(1),
                )?;
                let new_bsize = encoded.len() as u64;
                let _ = self.pool.remove(&ch.dram_key).await;
                let seq = self.seq.fetch_add(1, Ordering::Relaxed);
                let new_key = format!("{}_part_{seq:08}", self.table_key_prefix);
                self.pool.put(&new_key, &encoded, Some(0)).await?;

                ch.dram_key = new_key;
                ch.byte_size = new_bsize;
                ch.stats = new_stats;
            }
        }
        guard.total_bytes = guard.chunks.iter().map(|c| c.byte_size).sum();

        Ok(total_updated)
    }

    /// Vectorized `DELETE FROM ... WHERE filter` across matching DRAM chunks (skipping non-matching
    /// chunks via `ChunkZoneStats`, and evicting completely emptied chunks in O(1) without decoding!).
    pub async fn delete_where(&self, filter: &Expression) -> Result<u64> {
        let mut guard = self.state.write().await;
        let Some(table_schema) = guard.schema.clone() else {
            return Ok(0);
        };

        let mut total_deleted = 0u64;
        let old_chunks = std::mem::take(&mut guard.chunks);
        let mut retained_chunks = Vec::with_capacity(old_chunks.len());

        for mut ch in old_chunks {
            match prune_chunk_stats(filter, &ch.stats, &table_schema) {
                PruningVerdict::AlwaysFalse => {
                    retained_chunks.push(ch);
                    continue;
                }
                PruningVerdict::AlwaysTrue => {
                    let _ = self.pool.remove(&ch.dram_key).await;
                    total_deleted += ch.row_count;
                    continue;
                }
                PruningVerdict::Maybe => {}
            }

            let Some(mapped) = self.pool.get_mmap(&ch.dram_key).await? else {
                continue;
            };
            let batches = decode_dram_chunk_aligned(&mapped, &table_schema, None)?;
            drop(mapped);

            let mut chunk_deleted = 0u64;
            let mut kept_batches = Vec::with_capacity(batches.len());
            for b in batches {
                let (kb, deleted) = delete_record_batch_where(&b, filter)?;
                chunk_deleted += deleted;
                if kb.num_rows() > 0 {
                    kept_batches.push(kb);
                }
            }

            if chunk_deleted == 0 {
                retained_chunks.push(ch);
                continue;
            }

            total_deleted += chunk_deleted;
            let _ = self.pool.remove(&ch.dram_key).await;

            if !kept_batches.is_empty() {
                let merged = arrow_select::concat::concat_batches(&table_schema, &kept_batches)
                    .map_err(|e| Error::Cache(format!("DramTable DELETE concat failed: {e}")))?;
                let new_rows = merged.num_rows() as u64;
                let new_stats = compute_chunk_zone_stats(&merged, "created_at_ns");
                let encoded = encode_batches_arrow_file(
                    &table_schema,
                    std::slice::from_ref(&merged),
                    merged.num_rows().max(1),
                )?;
                let new_bsize = encoded.len() as u64;
                let seq = self.seq.fetch_add(1, Ordering::Relaxed);
                let new_key = format!("{}_part_{seq:08}", self.table_key_prefix);
                self.pool.put(&new_key, &encoded, Some(0)).await?;

                ch.dram_key = new_key;
                ch.row_count = new_rows;
                ch.byte_size = new_bsize;
                ch.stats = new_stats;
                retained_chunks.push(ch);
            }
        }

        guard.total_rows = retained_chunks.iter().map(|c| c.row_count).sum();
        guard.total_bytes = retained_chunks.iter().map(|c| c.byte_size).sum();
        guard.chunks = retained_chunks;
        Ok(total_deleted)
    }

    /// Bin-packs fragmented DRAM chunks into uniform `target_chunk_rows` chunks and runs `DramPool::gc()`.
    pub async fn compact(&self, target_chunk_rows: usize) -> Result<usize> {
        let target = target_chunk_rows.max(1);
        let mut guard = self.state.write().await;
        let Some(table_schema) = guard.schema.clone() else {
            return Ok(0);
        };
        if guard.chunks.len() <= 1 {
            return Ok(guard.chunks.len());
        }

        let mut all_batches = Vec::new();
        for ch in guard.chunks.drain(..) {
            if let Some(mapped) = self.pool.get_mmap(&ch.dram_key).await? {
                let batches = decode_dram_chunk_aligned(&mapped, &table_schema, None)?;
                drop(mapped);
                all_batches.extend(batches);
            }
            let _ = self.pool.remove(&ch.dram_key).await;
        }
        guard.total_rows = 0;
        guard.total_bytes = 0;

        if all_batches.is_empty() {
            return Ok(0);
        }

        let merged = arrow_select::concat::concat_batches(&table_schema, &all_batches)
            .map_err(|e| Error::Cache(format!("DramTable compact concat failed: {e}")))?;

        for slice in chunk_record_batch(&merged, target) {
            let nrows = slice.num_rows() as u64;
            if nrows == 0 {
                continue;
            }
            let stats = compute_chunk_zone_stats(&slice, "created_at_ns");
            let encoded = encode_batches_arrow_file(
                &table_schema,
                std::slice::from_ref(&slice),
                target,
            )?;
            let bsize = encoded.len() as u64;
            let seq = self.seq.fetch_add(1, Ordering::Relaxed);
            let key = format!("{}_part_{seq:08}", self.table_key_prefix);
            self.pool.put(&key, &encoded, Some(0)).await?;
            guard.chunks.push(DramChunkHandle {
                dram_key: key,
                row_count: nrows,
                byte_size: bsize,
                stats,
            });
            guard.total_rows += nrows;
            guard.total_bytes += bsize;
        }

        let _ = self.pool.gc().await;
        Ok(guard.chunks.len())
    }
}

/// Decodes an Arrow IPC chunk from `MappedBytes`, gracefully handling chunks written BEFORE a later
/// `auto_add_columns` schema evolution by projecting only existing columns in the chunk and widening
/// missing columns with typed `NULL`s!
fn decode_dram_chunk_aligned(
    mapped: &crate::uri::MappedBytes,
    target_read_schema: &Arc<Schema>,
    requested_table_indices: Option<&[usize]>,
) -> Result<Vec<RecordBatch>> {
    // Fast path when no schema evolution added columns after this chunk was written
    if let Ok(batches) = decode_mapped_arrow_batches(mapped, requested_table_indices.map(|s| s.to_vec()))
    {
        let mut aligned = Vec::with_capacity(batches.len());
        for b in batches {
            aligned.push(align_existing_batch_to_schema(&b, target_read_schema)?);
        }
        return Ok(aligned);
    }

    // Schema evolution fallback: decode full chunk and align/widen to `target_read_schema`
    let full_batches = decode_mapped_arrow_batches(mapped, None)?;
    let mut aligned = Vec::with_capacity(full_batches.len());
    for b in full_batches {
        aligned.push(align_existing_batch_to_schema(&b, target_read_schema)?);
    }
    Ok(aligned)
}
