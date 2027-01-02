//! Physics-driven 3-tier placement planner (`BasePlacementPlanner`, `TieredPlacementPlanner`)
//! partitioning dense & sparse-MoE weights across `DeviceVram`, `HostRam`, and `VolumeSsd`,
//! negotiating `KvCachePrecision` + power-of-two `served_context_tokens`, estimating bandwidth-bound
//! decode/prefill throughput, and ranking models by intelligence within Yggdryl's `>= 10 tok/s` usable tier.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::hardware::topology::DeviceTopology;
use crate::model::{
    GgufHeaderSummary, KvCachePrecision, ModelArchitectureGeometry, ModelSpec, SpeculativeMethod,
};

/// 3-tier execution residency strategy selected by `TieredPlacementPlanner`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlacementMode {
    /// 100% of model weights, negotiated KV cache, and scratch arena reside in Device VRAM (or wired unified GPU pool).
    WholeInDevice,
    /// Shared layers + hot layers/experts reside in Device VRAM while spillover layers/experts reside in Host DRAM.
    DevicePlusHostRam,
    /// CPU/Host-RAM execution where all weights reside in Host DRAM without SSD I/O during decode.
    StreamedFromRam,
    /// Shared layers + hot `TieredExpertBank` reside in VRAM/RAM while cold sparse-MoE experts stream from NVMe SSD `mmap`.
    StreamedFromSsd,
    /// Model cannot fit its minimum safe resident floor (`minimum_resident_bytes + min_kv`) on this topology.
    Unfit {
        /// Human-readable explanation of the capacity bottleneck.
        reason: String,
    },
}

impl fmt::Display for PlacementMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WholeInDevice => write!(f, "whole_in_device"),
            Self::DevicePlusHostRam => write!(f, "device_plus_host_ram"),
            Self::StreamedFromRam => write!(f, "streamed_from_ram"),
            Self::StreamedFromSsd => write!(f, "streamed_from_ssd"),
            Self::Unfit { reason } => write!(f, "unfit ({reason})"),
        }
    }
}

/// Formats a context length in tokens as compact `"64K"`, `"256K"`, `"1M"`, etc.
pub fn format_context_tokens(tokens: usize) -> String {
    if tokens >= 1024 * 1024 && tokens.is_multiple_of(1024 * 1024) {
        format!("{}M", tokens / (1024 * 1024))
    } else if tokens >= 1_000_000 && tokens.is_multiple_of(1_000_000) {
        format!("{}M", tokens / 1_000_000)
    } else if tokens >= 1024 && tokens.is_multiple_of(1024) {
        format!("{}K", tokens / 1024)
    } else if tokens >= 1000 && tokens.is_multiple_of(1000) {
        format!("{}K", tokens / 1000)
    } else if tokens >= 1024 {
        format!("{}K", tokens / 1024)
    } else {
        tokens.to_string()
    }
}

/// Complete 3-tier placement, KV negotiation, and throughput prediction for a model on a `DeviceTopology`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlacementPlan {
    pub model_id: String,
    pub mode: PlacementMode,
    /// Weight + KV + arena bytes placed in `DeviceVram`.
    pub vram_bytes: u64,
    /// Weight + KV + expert-cache bytes placed in `HostRam`.
    pub host_ram_bytes: u64,
    /// Cold weight/expert bytes left on `VolumeSsd` for zero-copy `mmap` streaming.
    pub ssd_streamed_bytes: u64,
    /// Negotiated KV-cache byte budget.
    pub kv_cache_bytes: u64,
    /// Negotiated KV-cache numeric precision (`Fp16`, `Q8_0`, `Q4_0`).
    pub kv_precision: KvCachePrecision,
    /// Model's native architectural maximum context length.
    pub native_context_tokens: usize,
    /// Negotiated served power-of-two context length safe against OOM.
    pub served_context_tokens: usize,
    /// Number of transformer layers placed primarily on Device VRAM.
    pub device_layers: u32,
    /// Number of transformer layers placed primarily in Host RAM.
    pub host_ram_layers: u32,
    /// Number of transformer layers whose cold experts stream from SSD.
    pub ssd_layers: u32,
    /// Percentage of routed MoE experts resident in fast memory (`VRAM + HostRam`, `0.0..=100.0`).
    pub resident_experts_pct: f32,
    /// Active speculative decoding method factored into decode speed.
    pub speculative_method: SpeculativeMethod,
    /// Predicted autoregressive decode speed in tokens/sec.
    pub estimated_decode_tok_per_sec: f64,
    /// Predicted chunked prefill throughput in tokens/sec.
    pub estimated_prefill_tok_per_sec: f64,
    /// Quality-adjusted capability score (`0.0..=100.0`).
    pub intelligence_index: f32,
    /// `true` when model fits and achieves Yggdryl's interactive threshold (`>= 10.0 tok/s`).
    pub usable_interactive: bool,
    /// Human-readable placement & context summary.
    pub summary: String,
}

impl PlacementPlan {
    /// Returns `true` when the model is runnable (`!matches!(self.mode, PlacementMode::Unfit { .. })`).
    pub fn is_runnable(&self) -> bool {
        !matches!(self.mode, PlacementMode::Unfit { .. })
    }

    /// Formats the negotiated vs. native context window (e.g. `"64K of 256K"` or `"128K of 128K"`).
    pub fn context_window_label(&self) -> String {
        format!(
            "{} of {}",
            format_context_tokens(self.served_context_tokens),
            format_context_tokens(self.native_context_tokens)
        )
    }
}

/// Ranked model recommendation produced by `BasePlacementPlanner::recommend_models`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRecommendation {
    /// 1-based recommendation rank.
    pub rank: usize,
    /// Selected model specification (best quant-ladder rung for this hardware).
    pub spec: ModelSpec,
    /// Computed 3-tier `PlacementPlan`.
    pub plan: PlacementPlan,
    /// Human-readable selection rationale.
    pub rationale: String,
}

/// Domain-owned trait for 3-tier hardware-aware model placement and recommendation.
pub trait BasePlacementPlanner: Send + Sync {
    /// Plans 3-tier residency, KV quantization, served context, and tok/s for `spec` on `topology`.
    fn plan_model(&self, topology: &DeviceTopology, spec: &ModelSpec) -> PlacementPlan;

    /// Refines a `PlacementPlan` using exact parsed `GgufHeaderSummary` geometry and byte size.
    fn plan_with_gguf_header(
        &self,
        topology: &DeviceTopology,
        spec: &ModelSpec,
        header: &GgufHeaderSummary,
    ) -> PlacementPlan;

    /// Recommends and ranks candidate local models for `topology`, prioritizing models in the
    /// `>= 10 tok/s` usable tier ordered by `intelligence_index` with quant-ladder deduplication.
    fn recommend_models(
        &self,
        topology: &DeviceTopology,
        candidates: &[ModelSpec],
    ) -> Vec<ModelRecommendation>;
}

/// Physics-based 3-tier placement planner for Yggdryl's hardware-adaptive runtime.
#[derive(Debug, Clone)]
pub struct TieredPlacementPlanner {
    /// Minimum interactive decode throughput threshold in tokens/sec (default: `10.0`).
    pub usable_min_tok_per_sec: f64,
    /// Minimum safe served context floor in tokens (default: `512`).
    pub min_context_floor_tokens: usize,
}

impl Default for TieredPlacementPlanner {
    fn default() -> Self {
        Self {
            usable_min_tok_per_sec: 10.0,
            min_context_floor_tokens: 512,
        }
    }
}

impl TieredPlacementPlanner {
    /// Creates a `TieredPlacementPlanner` with custom usable tok/s threshold and context floor.
    pub fn new(usable_min_tok_per_sec: f64, min_context_floor_tokens: usize) -> Self {
        Self {
            usable_min_tok_per_sec: usable_min_tok_per_sec.max(1.0),
            min_context_floor_tokens: min_context_floor_tokens.max(256),
        }
    }

    fn negotiate_best_context_and_kv(
        kv_budget_bytes: u64,
        kv_elems_per_tok: u64,
        native_ctx: usize,
        min_floor: usize,
    ) -> (usize, KvCachePrecision, u64) {
        let native = native_ctx.max(256);
        let floor = min_floor.min(native).max(256);
        if kv_elems_per_tok == 0 {
            return (native, KvCachePrecision::Fp16, 0);
        }

        // Build descending power-of-two rungs from `native` down to `floor`.
        let mut rungs = Vec::with_capacity(16);
        rungs.push(native);
        let mut p = 1usize << (usize::BITS - 1 - native.leading_zeros());
        while p >= floor {
            if p < native {
                rungs.push(p);
            }
            if p == floor || p <= 256 {
                break;
            }
            p /= 2;
        }
        if rungs.last().copied() != Some(floor) {
            rungs.push(floor);
        }

        for ctx in rungs {
            for prec in [
                KvCachePrecision::Fp16,
                KvCachePrecision::Q8_0,
                KvCachePrecision::Q4_0,
            ] {
                let bytes = ((kv_elems_per_tok as f64)
                    * (ctx as f64)
                    * prec.bytes_per_element())
                .ceil() as u64;
                if bytes <= kv_budget_bytes {
                    return (ctx, prec, bytes);
                }
            }
        }

        let min_bytes = ((kv_elems_per_tok as f64)
            * (floor as f64)
            * KvCachePrecision::Q4_0.bytes_per_element())
        .ceil() as u64;
        (floor, KvCachePrecision::Q4_0, min_bytes)
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_internal(
        &self,
        topology: &DeviceTopology,
        spec: &ModelSpec,
        geom: ModelArchitectureGeometry,
        total_weights: u64,
        active_weights: u64,
        min_resident: u64,
        native_ctx: usize,
    ) -> PlacementPlan {
        const SCRATCH_ARENA_BYTES: u64 = 64 * 1024 * 1024;
        if spec.location.is_remote_endpoint() {
            return PlacementPlan {
                model_id: spec.id.clone(),
                mode: PlacementMode::Unfit {
                    reason: "remote cloud endpoint is not placed on local 3-tier hardware"
                        .to_string(),
                },
                vram_bytes: 0,
                host_ram_bytes: 0,
                ssd_streamed_bytes: 0,
                kv_cache_bytes: 0,
                kv_precision: KvCachePrecision::Fp16,
                native_context_tokens: native_ctx,
                served_context_tokens: 0,
                device_layers: 0,
                host_ram_layers: 0,
                ssd_layers: 0,
                resident_experts_pct: 0.0,
                speculative_method: SpeculativeMethod::None,
                estimated_decode_tok_per_sec: 0.0,
                estimated_prefill_tok_per_sec: 0.0,
                intelligence_index: geom.intelligence_index,
                usable_interactive: false,
                summary: "remote cloud model".to_string(),
            };
        }

        let min_floor_ctx = self.min_context_floor_tokens.min(native_ctx).max(256);
        let kv_elems = geom.kv_elements_per_token();
        let min_kv_bytes = ((kv_elems as f64)
            * (min_floor_ctx as f64)
            * KvCachePrecision::Q4_0.bytes_per_element())
        .ceil() as u64;

        let raw_vram = topology.device_vram_available_bytes();
        let raw_ram = topology.host_ram_available_bytes();
        let raw_ssd = topology.ssd_available_bytes();

        let (vram_budget, extra_ram_budget) = if topology.is_unified_memory {
            let safe_pool = ((raw_ram as f64) * 0.90) as u64;
            let wired_gpu = ((raw_vram as f64) * 0.96) as u64;
            let v_b = wired_gpu.min(safe_pool);
            (v_b, safe_pool.saturating_sub(v_b))
        } else {
            let v_b = ((raw_vram as f64) * 0.93) as u64;
            let r_b = ((raw_ram as f64) * 0.88) as u64;
            (v_b, r_b)
        };
        let total_fast_budget = vram_budget.saturating_add(extra_ram_budget);
        let total_all_tiers = total_fast_budget.saturating_add(raw_ssd);

        let min_required_fast = min_resident.saturating_add(min_kv_bytes);
        if total_fast_budget < min_required_fast || total_all_tiers < total_weights {
            let reason = format!(
                "requires {} MiB minimum fast resident floor ({} MiB total weights), only {} MiB fast memory available",
                min_required_fast / (1024 * 1024),
                total_weights / (1024 * 1024),
                total_fast_budget / (1024 * 1024)
            );
            return PlacementPlan {
                model_id: spec.id.clone(),
                mode: PlacementMode::Unfit {
                    reason: reason.clone(),
                },
                vram_bytes: 0,
                host_ram_bytes: 0,
                ssd_streamed_bytes: 0,
                kv_cache_bytes: 0,
                kv_precision: KvCachePrecision::Q4_0,
                native_context_tokens: native_ctx,
                served_context_tokens: 0,
                device_layers: 0,
                host_ram_layers: 0,
                ssd_layers: 0,
                resident_experts_pct: 0.0,
                speculative_method: SpeculativeMethod::None,
                estimated_decode_tok_per_sec: 0.0,
                estimated_prefill_tok_per_sec: 0.0,
                intelligence_index: geom.intelligence_index,
                usable_interactive: false,
                summary: format!("{}: unfit — {reason}", spec.id),
            };
        }

        let num_layers = geom.num_layers.max(1);
        let shared_weights = if geom.is_moe {
            ((total_weights as f64) * geom.shared_weight_ratio.clamp(0.01, 1.0)) as u64
        } else {
            total_weights
        };
        let routed_total = total_weights.saturating_sub(shared_weights);

        let mode: PlacementMode;
        let vram_weight_bytes: u64;
        let ram_weight_bytes: u64;
        let ssd_streamed_bytes: u64;
        let served_ctx: usize;
        let kv_prec: KvCachePrecision;
        let kv_bytes: u64;
        let kv_in_vram: bool;
        let device_layers: u32;
        let host_ram_layers: u32;
        let ssd_layers: u32;
        let resident_experts_pct: f32;

        // Tier Case 1: WholeInDevice (100% weights + arena + KV in DeviceVram)
        if vram_budget > 0
            && total_weights
                .saturating_add(SCRATCH_ARENA_BYTES)
                .saturating_add(min_kv_bytes)
                <= vram_budget
        {
            mode = PlacementMode::WholeInDevice;
            vram_weight_bytes = total_weights;
            ram_weight_bytes = 0;
            ssd_streamed_bytes = 0;
            let kv_headroom = vram_budget
                .saturating_sub(total_weights)
                .saturating_sub(SCRATCH_ARENA_BYTES);
            (served_ctx, kv_prec, kv_bytes) =
                Self::negotiate_best_context_and_kv(kv_headroom, kv_elems, native_ctx, min_floor_ctx);
            kv_in_vram = true;
            device_layers = num_layers;
            host_ram_layers = 0;
            ssd_layers = 0;
            resident_experts_pct = 100.0;
        }
        // Tier Case 2: DevicePlusHostRam (all weights fit in DeviceVram + HostRam, zero SSD streaming)
        else if vram_budget > 0
            && total_weights
                .saturating_add(SCRATCH_ARENA_BYTES)
                .saturating_add(min_kv_bytes)
                <= total_fast_budget
        {
            mode = PlacementMode::DevicePlusHostRam;
            ssd_streamed_bytes = 0;
            let target_kv_reserve = ((kv_elems as f64)
                * ((native_ctx.min(32_768)) as f64)
                * KvCachePrecision::Q8_0.bytes_per_element())
            .ceil() as u64;
            let vram_for_arena_and_kv = vram_budget
                .saturating_sub(shared_weights.min(vram_budget / 2))
                .min(SCRATCH_ARENA_BYTES.saturating_add(target_kv_reserve.max(min_kv_bytes)))
                .max(SCRATCH_ARENA_BYTES.saturating_add(min_kv_bytes).min(vram_budget));

            if vram_budget >= SCRATCH_ARENA_BYTES.saturating_add(min_kv_bytes) {
                kv_in_vram = true;
                let max_vram_weights = vram_budget.saturating_sub(vram_for_arena_and_kv);
                vram_weight_bytes = total_weights.min(max_vram_weights);
                ram_weight_bytes = total_weights.saturating_sub(vram_weight_bytes);
                let kv_budget = vram_budget
                    .saturating_sub(vram_weight_bytes)
                    .saturating_sub(SCRATCH_ARENA_BYTES);
                (served_ctx, kv_prec, kv_bytes) = Self::negotiate_best_context_and_kv(
                    kv_budget,
                    kv_elems,
                    native_ctx,
                    min_floor_ctx,
                );
            } else {
                kv_in_vram = false;
                vram_weight_bytes = vram_budget;
                ram_weight_bytes = total_weights.saturating_sub(vram_weight_bytes);
                let kv_budget = extra_ram_budget
                    .saturating_sub(ram_weight_bytes)
                    .saturating_sub(SCRATCH_ARENA_BYTES);
                (served_ctx, kv_prec, kv_bytes) = Self::negotiate_best_context_and_kv(
                    kv_budget,
                    kv_elems,
                    native_ctx,
                    min_floor_ctx,
                );
            }

            let vram_frac = (vram_weight_bytes as f64) / (total_weights.max(1) as f64);
            device_layers = ((num_layers as f64) * vram_frac).round() as u32;
            host_ram_layers = num_layers.saturating_sub(device_layers);
            ssd_layers = 0;
            resident_experts_pct = 100.0;
        }
        // Tier Case 3: StreamedFromRam (CPU-only host where 100% of weights fit in HostRam)
        else if vram_budget == 0
            && total_weights
                .saturating_add(SCRATCH_ARENA_BYTES)
                .saturating_add(min_kv_bytes)
                <= total_fast_budget
        {
            mode = PlacementMode::StreamedFromRam;
            vram_weight_bytes = 0;
            ram_weight_bytes = total_weights;
            ssd_streamed_bytes = 0;
            kv_in_vram = false;
            let kv_budget = total_fast_budget
                .saturating_sub(total_weights)
                .saturating_sub(SCRATCH_ARENA_BYTES);
            (served_ctx, kv_prec, kv_bytes) =
                Self::negotiate_best_context_and_kv(kv_budget, kv_elems, native_ctx, min_floor_ctx);
            device_layers = 0;
            host_ram_layers = num_layers;
            ssd_layers = 0;
            resident_experts_pct = 100.0;
        }
        // Tier Case 4: StreamedFromSsd (sparse-MoE 3-tier streaming: shared + hot expert bank in VRAM/RAM, cold experts in SSD mmap)
        else {
            mode = PlacementMode::StreamedFromSsd;
            let max_kv_share = total_fast_budget
                .saturating_sub(min_resident)
                .min(total_fast_budget / 5)
                .saturating_add(min_kv_bytes);
            (served_ctx, kv_prec, kv_bytes) = Self::negotiate_best_context_and_kv(
                max_kv_share,
                kv_elems,
                native_ctx.min(65_536),
                min_floor_ctx,
            );

            let arena_and_kv = SCRATCH_ARENA_BYTES.saturating_add(kv_bytes);
            if vram_budget >= arena_and_kv {
                kv_in_vram = true;
                vram_weight_bytes = vram_budget.saturating_sub(arena_and_kv).min(total_weights);
                ram_weight_bytes =
                    extra_ram_budget.min(total_weights.saturating_sub(vram_weight_bytes));
            } else {
                kv_in_vram = false;
                vram_weight_bytes = vram_budget.min(total_weights);
                let ram_for_weights = extra_ram_budget.saturating_sub(arena_and_kv);
                ram_weight_bytes =
                    ram_for_weights.min(total_weights.saturating_sub(vram_weight_bytes));
            }
            let fast_weights = vram_weight_bytes.saturating_add(ram_weight_bytes);
            ssd_streamed_bytes = total_weights.saturating_sub(fast_weights);

            let fast_routed = fast_weights.saturating_sub(shared_weights);
            resident_experts_pct = if routed_total > 0 {
                (((fast_routed as f64) / (routed_total as f64)) * 100.0).clamp(1.0, 99.9) as f32
            } else {
                (((fast_weights as f64) / (total_weights.max(1) as f64)) * 100.0).clamp(1.0, 99.9)
                    as f32
            };

            device_layers = if vram_weight_bytes >= shared_weights && vram_budget > 0 {
                ((num_layers as f64) * ((vram_weight_bytes as f64) / (total_weights.max(1) as f64)))
                    .ceil() as u32
            } else {
                0
            };
            let ram_l = ((num_layers as f64)
                * ((ram_weight_bytes as f64) / (total_weights.max(1) as f64)))
                .round() as u32;
            host_ram_layers = ram_l.min(num_layers.saturating_sub(device_layers));
            ssd_layers = num_layers
                .saturating_sub(device_layers)
                .saturating_sub(host_ram_layers)
                .max(1);
        }

        let final_vram_bytes = if kv_in_vram {
            vram_weight_bytes
                .saturating_add(kv_bytes)
                .saturating_add(SCRATCH_ARENA_BYTES)
        } else {
            vram_weight_bytes
        };
        let final_ram_bytes = if kv_in_vram {
            ram_weight_bytes
        } else {
            ram_weight_bytes
                .saturating_add(kv_bytes)
                .saturating_add(SCRATCH_ARENA_BYTES)
        };

        // Bandwidth + Compute + Speculative throughput model.
        let bw_vram = (topology.device_bandwidth_bytes_per_sec().max(1) as f64) * 0.78;
        let bw_ram = (topology.host_ram_bandwidth_bytes_per_sec().max(1) as f64) * 0.75;
        let bw_ssd = (topology.ssd_bandwidth_bytes_per_sec().max(1) as f64) * 0.68;

        let (active_vram_read, active_ram_read, active_ssd_read) = if geom.is_moe && routed_total > 0
        {
            let active_routed = active_weights.saturating_sub(shared_weights) as f64;
            let shared_f = shared_weights as f64;
            let shared_in_vram = (vram_weight_bytes.min(shared_weights)) as f64;
            let shared_in_ram = (shared_f - shared_in_vram).max(0.0);

            let vram_exp = vram_weight_bytes.saturating_sub(shared_weights) as f64;
            let ram_exp = ram_weight_bytes
                .saturating_sub(shared_weights.saturating_sub(vram_weight_bytes))
                as f64;
            let routed_f = routed_total as f64;

            // Power-law expert skew + Markov prefetch locality boosts hot-tier hit rate (`frac^0.75`).
            let p_vram = ((vram_exp / routed_f).clamp(0.0, 1.0)).powf(0.75);
            let p_fast = (((vram_exp + ram_exp) / routed_f).clamp(0.0, 1.0)).powf(0.78);
            let p_ram = (p_fast - p_vram).max(0.0);
            let p_ssd = (1.0 - p_fast).max(0.0);

            (
                shared_in_vram + active_routed * p_vram,
                shared_in_ram + active_routed * p_ram,
                active_routed * p_ssd,
            )
        } else {
            (
                vram_weight_bytes as f64,
                ram_weight_bytes as f64,
                ssd_streamed_bytes as f64,
            )
        };

        let avg_kv_tokens = (served_ctx / 4).clamp(128, 2048) as f64;
        let active_kv_read = avg_kv_tokens * (kv_elems as f64) * kv_prec.bytes_per_element();
        let (kv_t_vram, kv_t_ram) = if kv_in_vram && topology.device_bandwidth_bytes_per_sec() > 0 {
            (active_kv_read / bw_vram, 0.0)
        } else {
            (0.0, active_kv_read / bw_ram)
        };

        let t_mem_sec = (if topology.device_bandwidth_bytes_per_sec() > 0 {
            active_vram_read / bw_vram
        } else {
            active_vram_read / bw_ram
        }) + (active_ram_read / bw_ram)
            + (active_ssd_read / bw_ssd)
            + kv_t_vram
            + kv_t_ram;

        let tflops = topology.estimated_compute_tflops().max(0.2);
        let active_params = (geom.active_params_millions.max(1) as f64) * 1_000_000.0;
        let t_compute_sec = (2.0 * active_params) / (tflops * 1.0e12 * 0.45);

        let drafter_extra = geom.speculative_method.extra_drafter_vram_bytes();
        let active_speculative = if drafter_extra == 0
            || total_fast_budget
                >= final_vram_bytes
                    .saturating_add(final_ram_bytes)
                    .saturating_add(drafter_extra)
        {
            geom.speculative_method
        } else {
            SpeculativeMethod::PromptLookup
        };

        let spec_mult = if matches!(mode, PlacementMode::StreamedFromSsd) {
            1.0 + (active_speculative.expected_decode_speedup() - 1.0) * 0.45
        } else {
            active_speculative.expected_decode_speedup()
        };

        let raw_decode_tps = (1.0 / (t_mem_sec + t_compute_sec).max(1.0e-6)) * spec_mult;
        let estimated_decode_tok_per_sec = (raw_decode_tps * 100.0).round() / 100.0;

        let prefill_chunk = 512.0f64;
        let prefill_compute_sec = (2.0 * active_params * prefill_chunk) / (tflops * 1.0e12 * 0.62);
        let prefill_ssd_sec = if ssd_streamed_bytes > 0 {
            (ssd_streamed_bytes as f64) / bw_ssd
        } else {
            0.0
        };
        let raw_prefill_tps =
            prefill_chunk / (prefill_compute_sec + prefill_ssd_sec + t_mem_sec).max(1.0e-6);
        let estimated_prefill_tok_per_sec = (raw_prefill_tps * 10.0).round() / 10.0;

        let adjusted_intel =
            (geom.intelligence_index * kv_prec.quality_retention()).clamp(0.0, 100.0);
        let usable_interactive = estimated_decode_tok_per_sec >= self.usable_min_tok_per_sec;
        let ctx_label = format!(
            "{} of {}",
            format_context_tokens(served_ctx),
            format_context_tokens(native_ctx)
        );
        let summary = format!(
            "{} [{}]: {:.1} tok/s decode ({:.0} tok/s prefill), ctx {} @ {}, VRAM={} MiB / RAM={} MiB / SSD={} MiB, intel={:.1}",
            spec.id,
            mode,
            estimated_decode_tok_per_sec,
            estimated_prefill_tok_per_sec,
            ctx_label,
            kv_prec,
            final_vram_bytes / (1024 * 1024),
            final_ram_bytes / (1024 * 1024),
            ssd_streamed_bytes / (1024 * 1024),
            adjusted_intel
        );

        PlacementPlan {
            model_id: spec.id.clone(),
            mode,
            vram_bytes: final_vram_bytes,
            host_ram_bytes: final_ram_bytes,
            ssd_streamed_bytes,
            kv_cache_bytes: kv_bytes,
            kv_precision: kv_prec,
            native_context_tokens: native_ctx,
            served_context_tokens: served_ctx,
            device_layers,
            host_ram_layers,
            ssd_layers,
            resident_experts_pct,
            speculative_method: active_speculative,
            estimated_decode_tok_per_sec,
            estimated_prefill_tok_per_sec,
            intelligence_index: adjusted_intel,
            usable_interactive,
            summary,
        }
    }
}

fn canonical_quant_ladder_base_id(model_id: &str) -> String {
    let lower = model_id.trim().to_ascii_lowercase();
    for suffix in [
        "-q8_0", "-q8", "-q6_k", "-q6k", "-q5_k_m", "-q5km", "-q4_k_m", "-q4km", "-q4_0", "-q4",
        "-q3_k", "-q3k", "-q2_k", "-q2k", "-fp16", "-bf16", "-fp32",
    ] {
        if let Some(stripped) = lower.strip_suffix(suffix) {
            if !stripped.is_empty() {
                return stripped.to_string();
            }
        }
    }
    lower
}

impl BasePlacementPlanner for TieredPlacementPlanner {
    fn plan_model(&self, topology: &DeviceTopology, spec: &ModelSpec) -> PlacementPlan {
        let geom = spec.geometry();
        let total_weights = spec.total_weight_bytes();
        let active_weights = spec.active_weight_bytes();
        let min_resident = spec.minimum_resident_bytes();
        let native_ctx = spec.capabilities.context_length.max(512);
        self.plan_internal(
            topology,
            spec,
            geom,
            total_weights,
            active_weights,
            min_resident,
            native_ctx,
        )
    }

    fn plan_with_gguf_header(
        &self,
        topology: &DeviceTopology,
        spec: &ModelSpec,
        header: &GgufHeaderSummary,
    ) -> PlacementPlan {
        let mut geom = spec.geometry();
        if let Some(layers) = header.block_count {
            if layers > 0 {
                geom.num_layers = layers;
            }
        }
        if let Some(heads) = header.attention_head_count {
            if heads > 0 {
                geom.num_attention_heads = heads;
            }
        }
        if let Some(kv_heads) = header.attention_head_count_kv {
            if kv_heads > 0 {
                geom.num_kv_heads = kv_heads;
            }
        }
        if let Some(emb_len) = header.embedding_length {
            if emb_len > 0 {
                geom.hidden_size = emb_len;
                if let Some(hd) = emb_len.checked_div(geom.num_attention_heads) {
                    geom.head_dim = hd.max(64);
                }
            }
        }
        if let Some(exp_cnt) = header.expert_count {
            if exp_cnt > 1 {
                geom.is_moe = true;
                geom.num_experts = exp_cnt;
                geom.num_active_experts = header.expert_used_count.unwrap_or(2).max(1);
            }
        }

        let total_weights = if header.file_size_bytes > 0 {
            header.file_size_bytes
        } else {
            spec.total_weight_bytes()
        };
        let active_weights = if geom.is_moe {
            let ratio = ((geom.num_active_experts as f64) / (geom.num_experts.max(1) as f64))
                .max(geom.shared_weight_ratio);
            let shared = ((total_weights as f64) * geom.shared_weight_ratio) as u64;
            let routed = total_weights.saturating_sub(shared);
            shared.saturating_add(((routed as f64) * ratio) as u64)
        } else {
            total_weights
        };
        let min_resident = if geom.is_moe {
            let shared =
                ((total_weights as f64) * geom.shared_weight_ratio.clamp(0.01, 1.0)) as u64;
            let active_routed = active_weights.saturating_sub(shared);
            shared
                .saturating_add((active_routed / 4).max(32 * 1024 * 1024))
                .saturating_add(64 * 1024 * 1024)
        } else {
            total_weights.saturating_add(64 * 1024 * 1024)
        };
        let native_ctx = header
            .context_length
            .map_or(spec.capabilities.context_length, |c| c as usize)
            .max(512);

        self.plan_internal(
            topology,
            spec,
            geom,
            total_weights,
            active_weights,
            min_resident,
            native_ctx,
        )
    }

    fn recommend_models(
        &self,
        topology: &DeviceTopology,
        candidates: &[ModelSpec],
    ) -> Vec<ModelRecommendation> {
        let mut ladders: BTreeMap<String, Vec<(ModelSpec, PlacementPlan)>> = BTreeMap::new();
        for spec in candidates {
            if spec.location.is_remote_endpoint() {
                continue;
            }
            let plan = self.plan_model(topology, spec);
            if !plan.is_runnable() {
                continue;
            }
            let base_key = canonical_quant_ladder_base_id(&spec.id);
            ladders.entry(base_key).or_default().push((spec.clone(), plan));
        }

        let mut selected: Vec<(ModelSpec, PlacementPlan)> = Vec::with_capacity(ladders.len());
        for (_, mut rungs) in ladders {
            let has_usable = rungs.iter().any(|(_, p)| p.usable_interactive);
            if has_usable {
                rungs.retain(|(_, p)| p.usable_interactive);
                rungs.sort_by(|a, b| {
                    b.1.intelligence_index
                        .partial_cmp(&a.1.intelligence_index)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| {
                            b.1.estimated_decode_tok_per_sec
                                .partial_cmp(&a.1.estimated_decode_tok_per_sec)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                });
            } else {
                rungs.sort_by(|a, b| {
                    b.1.estimated_decode_tok_per_sec
                        .partial_cmp(&a.1.estimated_decode_tok_per_sec)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| {
                            b.1.intelligence_index
                                .partial_cmp(&a.1.intelligence_index)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                });
            }
            if let Some(winner) = rungs.into_iter().next() {
                selected.push(winner);
            }
        }

        selected.sort_by(|a, b| match (a.1.usable_interactive, b.1.usable_interactive) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (true, true) => b
                .1
                .intelligence_index
                .partial_cmp(&a.1.intelligence_index)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    b.1.estimated_decode_tok_per_sec
                        .partial_cmp(&a.1.estimated_decode_tok_per_sec)
                        .unwrap_or(std::cmp::Ordering::Equal)
                }),
            (false, false) => b
                .1
                .estimated_decode_tok_per_sec
                .partial_cmp(&a.1.estimated_decode_tok_per_sec)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    b.1.intelligence_index
                        .partial_cmp(&a.1.intelligence_index)
                        .unwrap_or(std::cmp::Ordering::Equal)
                }),
        });

        selected
            .into_iter()
            .enumerate()
            .map(|(idx, (spec, plan))| {
                let tier_tag = if plan.usable_interactive {
                    "usable interactive tier (>=10 tok/s)"
                } else {
                    "heavy out-of-core tier (<10 tok/s)"
                };
                let rationale = format!(
                    "#{} [{}]: '{}' -> {} @ {:.1} tok/s, ctx {}, intel {:.1}",
                    idx + 1,
                    tier_tag,
                    spec.id,
                    plan.mode,
                    plan.estimated_decode_tok_per_sec,
                    plan.context_window_label(),
                    plan.intelligence_index
                );
                ModelRecommendation {
                    rank: idx + 1,
                    spec,
                    plan,
                    rationale,
                }
            })
            .collect()
    }
}
