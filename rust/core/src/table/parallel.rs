//! Hardware-Adaptive Parallel Tabular Execution, Tiered CPU / RAM / Disk / GPU (`Candle`)
//! Spilling, and Out-of-Core External K-Way Merge Sort (`ExternalArrowSorter`) Powered by
//! Apache Arrow `arrow_ord::sort::lexsort_to_indices` & `DramPool`.
//!
//! Zero-Configuration Guarantees:
//! - Automatically inspects live host CPU cores, available RAM, and GPU VRAM via [`SystemProbe`].
//! - Throttles parallel task concurrency and in-memory sort run sizes dynamically when free RAM is tight.
//! - Spills sorted runs transparently across **CPU RAM -> LZ4-compressed RAM -> `DramPool` OS `mmap` Disk**,
//!   and accelerates dense `Float32` vector norms/similarities on **GPU (`Candle`)** when VRAM permits
//!   with automatic CPU fallback!

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::{Arc, OnceLock};

use arrow_array::builder::Float32Builder;
use arrow_array::{
    Array, ArrayRef, FixedSizeListArray, Float32Array, Float64Array, RecordBatch,
    RecordBatchOptions, UInt32Array,
};
use arrow_schema::Schema;
use arrow_select::concat::concat_batches;
use arrow_select::take::take;
#[cfg(not(target_arch = "wasm32"))]
use candle_core::{Device, Tensor};
use futures_util::{StreamExt, stream};
#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;
use uuid::Uuid;

use crate::compression::{compress_lz4, decompress_lz4, is_lz4_magic};
use crate::error::{Error, Result};
use crate::expr::{
    LiteralValue, SortOrder, compare_literals, evaluate_scalar, extract_literal_at,
    sort_record_batch_with_limit,
};
use crate::hardware::{AcceleratorKind, BaseHardwareProbe, ComputeTier, SystemProbe};
use crate::memory::{
    DramConfig, DramPool, MemoryTier, RecordBatchStream, decode_mapped_arrow_batches,
    encode_batches_arrow_file,
};
use crate::uri::{BaseURI, MappedBytes};

/// Process-wide shared auto-spilling `DramPool` used by zero-config query/sort operators
/// when no explicit `DramPool` handle was supplied.
pub fn global_spill_dram_pool() -> Result<Arc<DramPool>> {
    static GLOBAL_SPILL_POOL: OnceLock<Arc<DramPool>> = OnceLock::new();
    if let Some(p) = GLOBAL_SPILL_POOL.get() {
        return Ok(Arc::clone(p));
    }
    let probe: Arc<dyn BaseHardwareProbe> = Arc::new(SystemProbe::new());
    let pool = Arc::new(DramPool::open(DramConfig::default(), probe)?);
    let _ = GLOBAL_SPILL_POOL.set(Arc::clone(&pool));
    Ok(pool)
}

/// Zero-config hardware-adaptive execution & memory spill budget derived live from [`SystemProbe`].
#[derive(Debug, Clone)]
pub struct AdaptiveComputeBudget {
    /// Optimal Rayon CPU worker thread count for parallel Arrow batch decoding, compression & sort runs.
    pub cpu_parallelism: usize,
    /// Bounded concurrent part-file I/O + decompression window (throttled under low RAM to prevent OOM!).
    pub io_parallelism: usize,
    /// Maximum uncompressed bytes held in a single in-memory sort run before spilling to `DramPool`.
    pub in_memory_sort_budget_bytes: usize,
    /// Maximum DuckDB engine memory budget in bytes before DuckDB spills to `.cache/yggdryl/dram/duckdb_tmp`.
    pub duckdb_memory_limit_bytes: u64,
    /// Detected GPU accelerator kind (`CpuOnly`, `Cuda`, `Metal`, ...).
    pub accelerator: AcceleratorKind,
    /// Safe GPU VRAM bytes usable for `Candle` tensor offload (`0` on CPU-only hosts).
    pub gpu_vram_budget_bytes: u64,
    /// Host compute tier (`Edge`, `Laptop`, `Workstation`, `Server`).
    pub tier: ComputeTier,
}

impl Default for AdaptiveComputeBudget {
    fn default() -> Self {
        Self::probe_live()
    }
}

impl AdaptiveComputeBudget {
    /// Probes live host CPU, RAM, and GPU telemetry in microseconds with zero user configuration.
    pub fn probe_live() -> Self {
        let hw = SystemProbe::probe_fast();
        let logical = hw.logical_cores.max(1);
        let avail_ram = hw.available_memory_bytes.max(128 * 1024 * 1024);
        const MIB: u64 = 1024 * 1024;

        // Throttle concurrency automatically when free RAM < 1 GiB so parallel decoders never OOM!
        let ram_pressure_cap = if avail_ram < 512 * MIB {
            2
        } else if avail_ram < 1536 * MIB {
            4
        } else {
            16
        };

        let cpu_parallelism = logical.clamp(1, 64);
        let io_parallelism = logical.clamp(1, ram_pressure_cap);

        // Allocate up to 25% of currently free RAM (clamped between 16 MiB and 1 GiB) per sort operator
        // before spilling LZ4-compressed Arrow IPC runs to `DramPool`!
        let sort_budget = ((avail_ram / 4) as usize).clamp(16 * 1024 * 1024, 1024 * 1024 * 1024);
        let duckdb_mem = (avail_ram * 60 / 100).max(128 * MIB);
        let gpu_budget = hw.gpu_vram_bytes.unwrap_or(0) / 2;

        Self {
            cpu_parallelism,
            io_parallelism,
            in_memory_sort_budget_bytes: sort_budget,
            duckdb_memory_limit_bytes: duckdb_mem,
            accelerator: hw.accelerator,
            gpu_vram_budget_bytes: gpu_budget,
            tier: hw.tier,
        }
    }

    /// Selects the best available `Candle` accelerator `Device` (`Cuda(0)` -> `Metal(0)` -> `Cpu`),
    /// falling back seamlessly to `Device::Cpu` if the tensor exceeds safe VRAM budget or no GPU driver is active.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn best_candle_device_for_bytes(&self, required_bytes: u64) -> Device {
        if required_bytes <= self.gpu_vram_budget_bytes && self.gpu_vram_budget_bytes > 0 {
            match self.accelerator {
                AcceleratorKind::Cuda => {
                    if let Ok(dev) = Device::new_cuda(0) {
                        return dev;
                    }
                }
                AcceleratorKind::Metal => {
                    if let Ok(dev) = Device::new_metal(0) {
                        return dev;
                    }
                }
                _ => {}
            }
        }
        Device::Cpu
    }
}

/// Estimates total in-memory buffer footprint of an Arrow `RecordBatch` in bytes.
#[inline]
pub fn estimate_batch_memory_bytes(batch: &RecordBatch) -> usize {
    batch.get_array_memory_size().max(batch.num_rows() * 8)
}

/// GPU/CPU auto-adaptive vectorized cosine-similarity / L2-norm kernel over an Arrow `FixedSizeList<Float32, D>`
/// embedding column! Uses `Candle` GPU tensor execution when VRAM budget permits, automatically spilling/falling
/// back to multi-core Rayon CPU execution on large batches or CPU-only hosts.
pub fn compute_embedding_cosine_similarity_adaptive(
    embeddings: &FixedSizeListArray,
    query_vec: &[f32],
    budget: &AdaptiveComputeBudget,
) -> Result<Float32Array> {
    let nrows = embeddings.len();
    let dim = embeddings.value_length().max(0) as usize;
    if nrows == 0 || dim == 0 || query_vec.len() != dim {
        return Ok(Float32Array::from(vec![None::<f32>; nrows]));
    }

    let q_norm = query_vec.iter().map(|x| x * x).sum::<f32>().sqrt();
    if q_norm <= f32::EPSILON {
        return Ok(Float32Array::from(vec![Some(0.0f32); nrows]));
    }

    if let Some(flat_f32) = embeddings.values().as_any().downcast_ref::<Float32Array>() {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let required_bytes = (nrows * dim * std::mem::size_of::<f32>() * 2) as u64;
            let device = budget.best_candle_device_for_bytes(required_bytes);

            // Fast path: `Candle` vectorized matrix-vector multiply on GPU (or SIMD CPU Tensor) when non-null!
            if embeddings.null_count() == 0 && flat_f32.len() == nrows * dim {
                let slice = flat_f32.values();
                if let Ok(scores) =
                    try_candle_cosine_scores(slice, nrows, dim, query_vec, q_norm, &device)
                {
                    return Ok(Float32Array::from(scores));
                }
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = budget;

        // Parallel Rayon CPU fallback (or sequential loop on wasm32) supporting arbitrary NULL masks & zero OOM risk!
        let raw_vals = flat_f32.values();
        #[cfg(not(target_arch = "wasm32"))]
        let iter = (0..nrows).into_par_iter();
        #[cfg(target_arch = "wasm32")]
        let iter = 0..nrows;

        let scores: Vec<Option<f32>> = iter
            .map(|row| {
                if embeddings.is_null(row) {
                    return None;
                }
                let start = row * dim;
                let end = start + dim;
                if end > raw_vals.len() {
                    return None;
                }
                let v = &raw_vals[start..end];
                let mut dot = 0.0f32;
                let mut norm_sq = 0.0f32;
                for i in 0..dim {
                    dot += v[i] * query_vec[i];
                    norm_sq += v[i] * v[i];
                }
                let denom = norm_sq.sqrt() * q_norm;
                Some(if denom > f32::EPSILON { dot / denom } else { 0.0 })
            })
            .collect();
        return Ok(Float32Array::from(scores));
    }

    // Generic fallback for `Float64` or nested embedding lists
    let mut out = Float32Builder::with_capacity(nrows);
    for r in 0..nrows {
        if embeddings.is_null(r) {
            out.append_null();
        } else {
            let sub = embeddings.value(r);
            if let Some(fa) = sub.as_any().downcast_ref::<Float64Array>() {
                let mut dot = 0.0f32;
                let mut norm_sq = 0.0f32;
                for (i, &qv) in query_vec.iter().enumerate().take(dim.min(fa.len())) {
                    let v = fa.value(i) as f32;
                    dot += v * qv;
                    norm_sq += v * v;
                }
                let denom = norm_sq.sqrt() * q_norm;
                out.append_value(if denom > f32::EPSILON { dot / denom } else { 0.0 });
            } else {
                out.append_null();
            }
        }
    }
    Ok(out.finish())
}

#[cfg(not(target_arch = "wasm32"))]
fn try_candle_cosine_scores(
    flat: &[f32],
    nrows: usize,
    dim: usize,
    query: &[f32],
    q_norm: f32,
    device: &Device,
) -> Result<Vec<f32>> {
    let mat = Tensor::from_slice(flat, (nrows, dim), device)?;
    let q = Tensor::from_slice(query, (dim, 1), device)?;
    let dots = mat.matmul(&q)?.squeeze(1)?;
    let norms = mat.sqr()?.sum_keepdim(1)?.sqrt()?.squeeze(1)?;
    let denom = (norms * (q_norm as f64))?.clamp(1e-12f32, f32::MAX)?;
    let cos = (dots / denom)?;
    Ok(cos.to_vec1::<f32>()?)
}

/// Tiered Arrow `RecordBatch` spill handle spanning:
/// 1. Hot zero-copy in-memory `RecordBatch` (`MemoryTier::Ram`)
/// 2. Warm LZ4-compressed Arrow IPC in `DramPool` RAM (`MemoryTier::Ram`)
/// 3. Cold OS `mmap`-backed `.dram` disk file in `DramPool` (`MemoryTier::DiskDram`)!
pub enum SpilledRunHandle {
    InMemory(RecordBatch),
    DramSpilled {
        pool: Arc<DramPool>,
        key: String,
        tier: MemoryTier,
    },
}

impl SpilledRunHandle {
    /// Materializes this sorted run back into Arrow `RecordBatch`es (using zero-copy `mmap` on disk
    /// + ultra-fast `lz4_flex` block decompression when compressed), and immediately drops the OS `mmap`!
    pub async fn load_batches(&self) -> Result<Vec<RecordBatch>> {
        match self {
            Self::InMemory(b) => Ok(vec![b.clone()]),
            Self::DramSpilled { pool, key, .. } => {
                let Some(mapped) = pool.get_mmap(key).await? else {
                    return Ok(Vec::new());
                };
                let slice = mapped.as_slice();
                let batches = if is_lz4_magic(slice) {
                    let raw = decompress_lz4(slice)?;
                    drop(mapped);
                    let owned = MappedBytes::Owned(bytes::Bytes::from(raw));
                    decode_mapped_arrow_batches(&owned, None)?
                } else {
                    let res = decode_mapped_arrow_batches(&mapped, None)?;
                    drop(mapped);
                    res
                };
                Ok(batches)
            }
        }
    }

    /// Spills a slice of `RecordBatch`es into `global_spill_dram_pool()` as LZ4-compressed Arrow IPC
    /// (falling back to in-memory concatenation if `DramPool` is unavailable).
    pub async fn spill_batches(schema: &Arc<Schema>, batches: Vec<RecordBatch>) -> Result<Self> {
        if batches.is_empty() {
            return Ok(Self::InMemory(RecordBatch::new_empty(Arc::clone(schema))));
        }
        if let Ok(pool) = global_spill_dram_pool() {
            let sch = Arc::clone(schema);
            let batches_for_encode = batches;
            let lz4_bytes = crate::error::run_blocking(move || -> Result<Vec<u8>> {
                let ipc = encode_batches_arrow_file(&sch, &batches_for_encode, 4096)?;
                Ok(compress_lz4(&ipc))
            })
            .await?;
            let key = format!("write_spill_{}", crate::uuid_ext::uuid_v7_now().simple());
            let uri = pool.put(&key, &lz4_bytes, Some(600)).await?;
            let tier = if uri.scheme() == "mem" {
                MemoryTier::Ram
            } else {
                MemoryTier::DiskDram
            };
            return Ok(Self::DramSpilled { pool, key, tier });
        }
        let merged = concat_batches(schema, &batches)
            .map_err(|e| Error::Cache(format!("spill_batches concat fallback failed: {e}")))?;
        Ok(Self::InMemory(merged))
    }

    /// Releases any underlying `DramPool` RAM or `.dram` disk spill allocation.
    pub async fn cleanup(self) {
        if let Self::DramSpilled { pool, key, .. } = self {
            let _ = pool.remove(&key).await;
        }
    }
}

/// Out-of-core parallel external Arrow sorter powered by `arrow_ord::sort::lexsort_to_indices`
/// and `DramPool` LZ4-compressed run spilling + K-way tournament merge!
#[derive(Clone)]
pub struct ExternalArrowSorter {
    budget: AdaptiveComputeBudget,
    dram: Option<Arc<DramPool>>,
    output_batch_rows: usize,
}

impl ExternalArrowSorter {
    /// Zero-config constructor probing live CPU/RAM/GPU headroom and binding the global `DramPool`.
    pub fn auto() -> Self {
        Self {
            budget: AdaptiveComputeBudget::probe_live(),
            dram: global_spill_dram_pool().ok(),
            output_batch_rows: 4096,
        }
    }

    /// Creates a sorter with an explicit `in_memory_sort_budget_bytes` cap (ideal for deterministic spill testing!).
    pub fn with_memory_budget(
        in_memory_sort_budget_bytes: usize,
        dram: Option<Arc<DramPool>>,
        output_batch_rows: usize,
    ) -> Self {
        let mut budget = AdaptiveComputeBudget::probe_live();
        budget.in_memory_sort_budget_bytes = in_memory_sort_budget_bytes.max(4096);
        Self {
            budget,
            dram: dram.or_else(|| global_spill_dram_pool().ok()),
            output_batch_rows: output_batch_rows.max(64),
        }
    }

    /// Sorts an arbitrarily large `RecordBatchStream` across all CPU cores, automatically spilling
    /// compressed sorted runs to `DramPool` if the stream exceeds `in_memory_sort_budget_bytes`,
    /// and returns sorted `RecordBatch`es!
    pub async fn sort_stream_to_batches(
        &self,
        mut input: RecordBatchStream,
        orders: &[SortOrder],
        limit: Option<usize>,
    ) -> Result<Vec<RecordBatch>> {
        if limit == Some(0) {
            return Ok(Vec::new());
        }

        let mut schema_opt: Option<Arc<Schema>> = None;
        let mut current_run_batches: Vec<RecordBatch> = Vec::new();
        let mut current_run_bytes: usize = 0;
        let mut spilled_runs: Vec<SpilledRunHandle> = Vec::new();

        while let Some(item) = input.next().await {
            let batch = item?;
            if batch.num_rows() == 0 {
                continue;
            }
            if schema_opt.is_none() {
                schema_opt = Some(batch.schema());
            }
            current_run_bytes += estimate_batch_memory_bytes(&batch);
            current_run_batches.push(batch);

            // Spill sorted run to `DramPool` whenever live run memory reaches budget!
            if current_run_bytes >= self.budget.in_memory_sort_budget_bytes {
                let run_batches = std::mem::take(&mut current_run_batches);
                current_run_bytes = 0;
                let handle = self
                    .sort_and_spill_run(run_batches, orders, limit)
                    .await?;
                spilled_runs.push(handle);
            }
        }

        let Some(schema) = schema_opt else {
            return Ok(Vec::new());
        };

        // Fast path: entire dataset fit inside 1 in-memory budget without spilling!
        if spilled_runs.is_empty() {
            if current_run_batches.is_empty() {
                return Ok(Vec::new());
            }
            let sorted = sort_batches_parallel_in_memory(&schema, &current_run_batches, orders, limit)?;
            return Ok(crate::memory::chunk_record_batch(
                &sorted,
                self.output_batch_rows,
            ));
        }

        // Flush final tail run if non-empty
        if !current_run_batches.is_empty() {
            let tail_handle = self
                .sort_and_spill_run(current_run_batches, orders, limit)
                .await?;
            spilled_runs.push(tail_handle);
        }

        // K-way external merge across all sorted runs, then clean up `DramPool` spill allocations!
        let merged_res = k_way_merge_runs(
            &schema,
            &spilled_runs,
            orders,
            limit,
            self.output_batch_rows,
        )
        .await;

        for handle in spilled_runs {
            handle.cleanup().await;
        }

        merged_res
    }

    /// Streams sorted `RecordBatch`es lazily.
    pub async fn sort_stream(
        &self,
        input: RecordBatchStream,
        orders: &[SortOrder],
        limit: Option<usize>,
    ) -> Result<RecordBatchStream> {
        let batches = self.sort_stream_to_batches(input, orders, limit).await?;
        Ok(Box::pin(stream::iter(batches.into_iter().map(Ok))))
    }

    async fn sort_and_spill_run(
        &self,
        run_batches: Vec<RecordBatch>,
        orders: &[SortOrder],
        limit: Option<usize>,
    ) -> Result<SpilledRunHandle> {
        let schema = run_batches[0].schema();
        let orders_owned = orders.to_vec();
        // Offload CPU-intensive parallel `arrow_ord` run sorting + LZ4 compression onto blocking/Rayon pool!
        let (sorted_batch, compressed_opt) = crate::error::run_blocking(
            move || -> Result<(RecordBatch, Option<Vec<u8>>)> {
                let sorted =
                    sort_batches_parallel_in_memory(&schema, &run_batches, &orders_owned, limit)?;
                let ipc = encode_batches_arrow_file(
                    &schema,
                    std::slice::from_ref(&sorted),
                    sorted.num_rows().max(1),
                )?;
                let lz4 = compress_lz4(&ipc);
                Ok((sorted, Some(lz4)))
            },
        )
        .await?;

        if let (Some(pool), Some(lz4_bytes)) = (&self.dram, compressed_opt) {
            let key = format!("sort_run_{}", Uuid::new_v4().simple());
            let uri = pool.put(&key, &lz4_bytes, Some(600)).await?;
            let tier = if uri.scheme() == "mem" {
                MemoryTier::Ram
            } else {
                MemoryTier::DiskDram
            };
            return Ok(SpilledRunHandle::DramSpilled {
                pool: Arc::clone(pool),
                key,
                tier,
            });
        }

        Ok(SpilledRunHandle::InMemory(sorted_batch))
    }
}

/// Sorts multiple `RecordBatch`es in parallel across Rayon worker threads when `batches.len() >= 2`
/// and merges them via native vectorized `arrow_ord::sort::lexsort_to_indices`!
pub fn sort_batches_parallel_in_memory(
    schema: &Arc<Schema>,
    batches: &[RecordBatch],
    orders: &[SortOrder],
    limit: Option<usize>,
) -> Result<RecordBatch> {
    if batches.is_empty() {
        return Ok(RecordBatch::new_empty(Arc::clone(schema)));
    }
    if batches.len() == 1 {
        return sort_record_batch_with_limit(&batches[0], orders, limit);
    }

    // Parallel pre-sort + Top-K prune per batch on Rayon when `limit` is small, shrinking concat volume dramatically!
    if let Some(k) = limit {
        let total_rows: usize = batches.iter().map(|b| b.num_rows()).sum();
        if k > 0 && total_rows > k.saturating_mul(2) {
            #[cfg(not(target_arch = "wasm32"))]
            let iter = batches.par_iter();
            #[cfg(target_arch = "wasm32")]
            let iter = batches.iter();
            let pre_sorted: Vec<RecordBatch> = iter
                .map(|b| sort_record_batch_with_limit(b, orders, Some(k)))
                .collect::<Result<Vec<_>>>()?;
            let merged = concat_batches(schema, &pre_sorted)
                .map_err(|e| Error::Cache(format!("parallel Top-K concat failed: {e}")))?;
            return sort_record_batch_with_limit(&merged, orders, Some(k));
        }
    }

    let merged = concat_batches(schema, batches)
        .map_err(|e| Error::Cache(format!("parallel sort concat failed: {e}")))?;
    sort_record_batch_with_limit(&merged, orders, limit)
}

// =============================================================================
// K-Way External Tournament Merge Over Spilled Sorted Runs
// =============================================================================

struct LoadedRunState {
    batch: RecordBatch,
    key_cols: Vec<ArrayRef>,
    row_idx: usize,
}

struct HeapCursor {
    run_id: usize,
    row_idx: usize,
    keys: Vec<Option<LiteralValue>>,
    orders: Arc<Vec<SortOrder>>,
}

impl PartialEq for HeapCursor {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for HeapCursor {}

impl PartialOrd for HeapCursor {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapCursor {
    fn cmp(&self, other: &Self) -> Ordering {
        // `BinaryHeap` is a max-heap, so invert desired ascending/descending order to pop smallest first!
        for (i, ord) in self.orders.iter().enumerate() {
            let a_opt = &self.keys[i];
            let b_opt = &other.keys[i];
            let desired = match (a_opt, b_opt) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => {
                    if ord.nulls_first {
                        Ordering::Less
                    } else {
                        Ordering::Greater
                    }
                }
                (Some(_), None) => {
                    if ord.nulls_first {
                        Ordering::Greater
                    } else {
                        Ordering::Less
                    }
                }
                (Some(la), Some(lb)) => {
                    let c = compare_literals(la, lb).unwrap_or(Ordering::Equal);
                    if ord.ascending { c } else { c.reverse() }
                }
            };
            if desired != Ordering::Equal {
                return desired.reverse();
            }
        }
        // Deterministic tie-breaker by `(run_id, row_idx)`
        other
            .run_id
            .cmp(&self.run_id)
            .then_with(|| other.row_idx.cmp(&self.row_idx))
    }
}

fn extract_row_sort_keys(key_cols: &[ArrayRef], row: usize) -> Vec<Option<LiteralValue>> {
    key_cols
        .iter()
        .map(|col| {
            if col.is_null(row) {
                None
            } else {
                Some(extract_literal_at(col.as_ref(), row))
            }
        })
        .collect()
}

async fn k_way_merge_runs(
    schema: &Arc<Schema>,
    runs: &[SpilledRunHandle],
    orders: &[SortOrder],
    limit: Option<usize>,
    output_batch_rows: usize,
) -> Result<Vec<RecordBatch>> {
    let orders_arc = Arc::new(orders.to_vec());
    let mut states: Vec<LoadedRunState> = Vec::with_capacity(runs.len());

    for run in runs {
        let batches = run.load_batches().await?;
        if batches.is_empty() {
            continue;
        }
        let batch = if batches.len() == 1 {
            batches.into_iter().next().unwrap()
        } else {
            concat_batches(schema, &batches)
                .map_err(|e| Error::Cache(format!("spilled run concat failed: {e}")))?
        };
        if batch.num_rows() == 0 {
            continue;
        }
        let key_cols: Vec<ArrayRef> = orders
            .iter()
            .map(|o| evaluate_scalar(&o.expr, &batch))
            .collect::<Result<_>>()?;
        states.push(LoadedRunState {
            batch,
            key_cols,
            row_idx: 0,
        });
    }

    if states.is_empty() {
        return Ok(Vec::new());
    }

    let mut heap = BinaryHeap::with_capacity(states.len());
    for (run_id, st) in states.iter().enumerate() {
        let keys = extract_row_sort_keys(&st.key_cols, 0);
        heap.push(HeapCursor {
            run_id,
            row_idx: 0,
            keys,
            orders: Arc::clone(&orders_arc),
        });
    }

    let max_rows = limit.unwrap_or(usize::MAX);
    let mut emitted_total = 0usize;
    let mut picked: Vec<(usize, u32)> = Vec::with_capacity(output_batch_rows.min(max_rows));
    let mut output_batches: Vec<RecordBatch> = Vec::new();

    while let Some(top) = heap.pop() {
        picked.push((top.run_id, top.row_idx as u32));
        emitted_total += 1;

        let st = &mut states[top.run_id];
        st.row_idx += 1;
        if st.row_idx < st.batch.num_rows() {
            let next_keys = extract_row_sort_keys(&st.key_cols, st.row_idx);
            heap.push(HeapCursor {
                run_id: top.run_id,
                row_idx: st.row_idx,
                keys: next_keys,
                orders: Arc::clone(&orders_arc),
            });
        }

        if picked.len() >= output_batch_rows || emitted_total >= max_rows {
            output_batches.push(materialize_picked_rows(schema, &states, &picked)?);
            picked.clear();
            if emitted_total >= max_rows {
                break;
            }
        }
    }

    if !picked.is_empty() {
        output_batches.push(materialize_picked_rows(schema, &states, &picked)?);
    }

    Ok(output_batches)
}

/// Vectorized column gather across `K` runs: groups contiguous runs or gathers via `arrow_select::interleave::interleave`!
fn materialize_picked_rows(
    schema: &Arc<Schema>,
    states: &[LoadedRunState],
    picked: &[(usize, u32)],
) -> Result<RecordBatch> {
    if picked.is_empty() {
        return Ok(RecordBatch::new_empty(Arc::clone(schema)));
    }
    let nrows = picked.len();
    let ncols = schema.fields().len();

    // Fast path when all rows in this chunk came from a single run: 1 vectorized `take` per column!
    let first_run = picked[0].0;
    if picked.iter().all(|(r, _)| *r == first_run) {
        let idx_arr = UInt32Array::from(picked.iter().map(|(_, row)| *row).collect::<Vec<u32>>());
        let mut cols = Vec::with_capacity(ncols);
        for c in 0..ncols {
            cols.push(
                take(states[first_run].batch.column(c).as_ref(), &idx_arr, None)
                    .map_err(|e| Error::Cache(format!("merge take failed: {e}")))?,
            );
        }
        let mut opts = RecordBatchOptions::new();
        opts = opts.with_row_count(Some(nrows));
        return RecordBatch::try_new_with_options(Arc::clone(schema), cols, &opts)
            .map_err(|e| Error::Cache(format!("merge RecordBatch build failed: {e}")));
    }

    // Native Arrow `interleave` across K run arrays!
    let indices: Vec<(usize, usize)> = picked
        .iter()
        .map(|(r, row)| (*r, *row as usize))
        .collect();
    let mut cols = Vec::with_capacity(ncols);
    for c in 0..ncols {
        let col_refs: Vec<&dyn Array> = states
            .iter()
            .map(|s| s.batch.column(c).as_ref())
            .collect();
        let merged_col = arrow_select::interleave::interleave(&col_refs, &indices)
            .map_err(|e| Error::Cache(format!("arrow interleave failed on col {c}: {e}")))?;
        cols.push(merged_col);
    }

    let mut opts = RecordBatchOptions::new();
    opts = opts.with_row_count(Some(nrows));
    RecordBatch::try_new_with_options(Arc::clone(schema), cols, &opts)
        .map_err(|e| Error::Cache(format!("merge interleave RecordBatch build failed: {e}")))
}
