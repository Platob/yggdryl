//! Central runtime `EngineSupervisor` coupling live 3-tier `DeviceTopology`, user-configurable
//! `MemoryLimits`, auto-adaptive `WorkerResourceBounds`, active device selection,
//! single-authority `MemoryLedger`, and `TieredPlacementPlanner` for crash-proof OOM admission
//! and context negotiation.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::hardware::{
    BaseHardwareProbe, BasePlacementPlanner, DeviceTopology, ModelRecommendation,
    PhysicalStoreKind, PlacementPlan, TieredPlacementPlanner,
};
use crate::memory::{
    AdmissionOutcome, AdmissionRequest, AdmittedReservation, MemoryLedger, MemoryLimits,
};
use crate::model::ModelSpec;

/// Auto-adaptive worker hardware resource bounds governing `EngineSupervisor` memory limits,
/// OS RAM safety floor, worker CPU thread count, micro-batch prefill chunk size, and context window bounds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerResourceBounds {
    /// Maximum fraction of available host RAM allocatable to local inference (default: `0.78`).
    pub max_ram_fraction: f64,
    /// Maximum fraction of accelerator VRAM allocatable to local inference (default: `0.90`).
    pub max_vram_fraction: f64,
    /// Minimum free OS RAM safety floor in bytes left untouched to prevent worker OOM (default: `1 GiB`).
    pub min_free_os_ram_bytes: u64,
    /// Optional explicit upper bound on CPU worker threads (`None` = auto-tuned to host cores).
    pub max_threads: Option<usize>,
    /// Minimum CPU worker threads (default: `1`).
    pub min_threads: usize,
    /// Maximum micro-batch prefill chunk size in tokens (default: `512`).
    pub max_prefill_chunk_size: usize,
    /// Minimum negotiated context window tokens (default: `256`).
    pub min_context_tokens: usize,
    /// Optional explicit upper bound on negotiated context window tokens.
    pub max_context_tokens: Option<usize>,
    /// Dynamically scales memory limits, worker threads, and prefill chunk size under live RAM pressure (default: `true`).
    pub auto_scale_to_worker: bool,
}

impl Default for WorkerResourceBounds {
    fn default() -> Self {
        Self {
            max_ram_fraction: 0.78,
            max_vram_fraction: 0.90,
            min_free_os_ram_bytes: 1024 * 1024 * 1024,
            max_threads: None,
            min_threads: 1,
            max_prefill_chunk_size: 512,
            min_context_tokens: 256,
            max_context_tokens: None,
            auto_scale_to_worker: true,
        }
    }
}

impl WorkerResourceBounds {
    /// Clamps fractions, thread counts, chunk sizes, and context bounds into safe operating ranges.
    pub fn sanitized(&self) -> Self {
        let min_threads = self.min_threads.max(1);
        let max_threads = self.max_threads.map(|t| t.max(min_threads));
        let min_ctx = self.min_context_tokens.max(16);
        let max_ctx = self.max_context_tokens.map(|c| c.max(min_ctx));
        Self {
            max_ram_fraction: self.max_ram_fraction.clamp(0.10, 0.95),
            max_vram_fraction: self.max_vram_fraction.clamp(0.10, 0.98),
            min_free_os_ram_bytes: self.min_free_os_ram_bytes,
            max_threads,
            min_threads,
            max_prefill_chunk_size: self.max_prefill_chunk_size.max(16),
            min_context_tokens: min_ctx,
            max_context_tokens: max_ctx,
            auto_scale_to_worker: self.auto_scale_to_worker,
        }
    }
}

/// Concrete `MemoryLimits` and runtime execution parameters computed by [`EngineSupervisor::apply_worker_bounds`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedWorkerBounds {
    /// Safe `MemoryLimits` applied to `EngineSupervisor` and `MemoryLedger`.
    pub memory_limits: MemoryLimits,
    /// Recommended worker CPU inference threads after pressure adaptation.
    pub recommended_threads: usize,
    /// Recommended prefill micro-batch chunk size in tokens after pressure adaptation.
    pub recommended_prefill_chunk_size: usize,
    /// Effective context window ceiling in tokens (`None` = unconstrained up to model/ledger limit).
    pub effective_context_cap: Option<usize>,
    /// `true` when host RAM headroom triggered conservative thread & prefill scaling.
    pub high_ram_pressure: bool,
}

/// Central runtime supervisor coupling live `DeviceTopology`, configurable `MemoryLimits`,
/// `WorkerResourceBounds`, active device selection, single-authority `MemoryLedger`, and `TieredPlacementPlanner`.
pub struct EngineSupervisor {
    topology: RwLock<DeviceTopology>,
    is_live_host_topology: AtomicBool,
    ledger: Mutex<MemoryLedger>,
    limits: RwLock<MemoryLimits>,
    worker_bounds: RwLock<Option<WorkerResourceBounds>>,
    recommended_threads: AtomicUsize,
    recommended_prefill_chunk_size: AtomicUsize,
    active_devices: RwLock<Option<Vec<String>>>,
    planner: TieredPlacementPlanner,
}

impl Default for EngineSupervisor {
    fn default() -> Self {
        Self::discover()
    }
}

impl EngineSupervisor {
    /// Discovers host 3-tier topology and initializes a single-authority `EngineSupervisor`.
    pub fn discover() -> Self {
        let topology = DeviceTopology::discover_fast();
        let sup = Self::with_topology(topology);
        sup.is_live_host_topology.store(true, Ordering::Relaxed);
        sup
    }

    /// Creates an `EngineSupervisor` from a `BaseHardwareProbe`.
    pub fn from_probe(probe: &dyn BaseHardwareProbe) -> Self {
        let topology = DeviceTopology::from_probe(probe);
        Self::with_topology(topology)
    }

    /// Creates an `EngineSupervisor` over an explicit (live or synthetic) `DeviceTopology`.
    pub fn with_topology(topology: DeviceTopology) -> Self {
        let ledger = MemoryLedger::from_topology(&topology);
        Self {
            topology: RwLock::new(topology),
            is_live_host_topology: AtomicBool::new(false),
            ledger: Mutex::new(ledger),
            limits: RwLock::new(MemoryLimits::default()),
            worker_bounds: RwLock::new(None),
            recommended_threads: AtomicUsize::new(0),
            recommended_prefill_chunk_size: AtomicUsize::new(0),
            active_devices: RwLock::new(None),
            planner: TieredPlacementPlanner::default(),
        }
    }

    /// Returns the raw unfiltered hardware `DeviceTopology` snapshot.
    pub fn raw_topology(&self) -> DeviceTopology {
        self.topology
            .read()
            .map(|t| t.clone())
            .unwrap_or_else(|_| DeviceTopology::discover_fast())
    }

    /// Returns the effective `DeviceTopology` reflecting `active_devices` selection and `MemoryLimits`.
    pub fn topology(&self) -> DeviceTopology {
        let raw = self.raw_topology();
        let active = self.active_devices();
        let filtered = raw.with_active_devices(active.as_deref());
        let limits = self.memory_limits();
        limits.apply_to_topology(&filtered)
    }

    fn sync_ledger_to_effective_state(&self) {
        let raw = self.raw_topology();
        let active = self.active_devices();
        let filtered = raw.with_active_devices(active.as_deref());
        let limits = self.memory_limits();
        if let Ok(mut l_guard) = self.ledger.lock() {
            l_guard.update_from_topology_with_limits(&filtered, &limits);
        }
    }

    /// Refreshes the underlying `DeviceTopology` and updates `MemoryLedger` store capacities.
    pub fn refresh_topology(&self, probe: Option<&dyn BaseHardwareProbe>) -> DeviceTopology {
        let fresh = match probe {
            Some(p) => {
                self.is_live_host_topology.store(false, Ordering::Relaxed);
                DeviceTopology::from_probe(p)
            }
            None => {
                self.is_live_host_topology.store(true, Ordering::Relaxed);
                DeviceTopology::discover_fast()
            }
        };
        if let Ok(mut t_guard) = self.topology.write() {
            *t_guard = fresh;
        }
        self.sync_ledger_to_effective_state();
        self.topology()
    }

    /// Returns a snapshot of the configured `MemoryLimits`.
    pub fn memory_limits(&self) -> MemoryLimits {
        self.limits
            .read()
            .map(|l| l.clone())
            .unwrap_or_default()
    }

    /// Applies updated `MemoryLimits` and synchronizes `MemoryLedger` capacities immediately.
    pub fn set_memory_limits(&self, limits: MemoryLimits) {
        if let Ok(mut guard) = self.limits.write() {
            *guard = limits;
        }
        self.sync_ledger_to_effective_state();
    }

    /// Computes safe `MemoryLimits` from live `SystemProbe` / topology RAM & VRAM, updates
    /// `self.set_memory_limits(...)`, and tunes worker CPU threads and micro-batch prefill chunk size
    /// under RAM pressure so larger local models (`smollm2-360m-q4`, `qwen2.5-0.5b-q4`, `qwen2.5-1.5b-q4`)
    /// never OOM the worker.
    pub fn apply_worker_bounds(&self, bounds: &WorkerResourceBounds) -> AppliedWorkerBounds {
        const GIB: u64 = 1024 * 1024 * 1024;
        let clean = bounds.sanitized();

        if self.is_live_host_topology.load(Ordering::Relaxed) {
            let fresh = DeviceTopology::discover_fast();
            if let Ok(mut t_guard) = self.topology.write() {
                *t_guard = fresh;
            }
        }

        let raw_topo = self.raw_topology();
        let active = self.active_devices();
        let filtered = raw_topo.with_active_devices(active.as_deref());

        let total_ram = filtered
            .profile
            .total_memory_bytes
            .max(filtered.host_ram_available_bytes());
        let avail_ram = filtered.host_ram_available_bytes();
        let raw_vram = filtered.device_vram_available_bytes();

        let safe_ram_max = if clean.auto_scale_to_worker {
            let after_os_floor = avail_ram.saturating_sub(clean.min_free_os_ram_bytes);
            let by_avail_frac = ((avail_ram as f64) * clean.max_ram_fraction) as u64;
            let by_total_frac = ((total_ram as f64) * clean.max_ram_fraction) as u64;
            after_os_floor.min(by_total_frac).min(by_avail_frac.max(after_os_floor.min(by_avail_frac)))
        } else {
            ((total_ram as f64) * clean.max_ram_fraction) as u64
        };

        let (vram_max_bytes, vram_reserve_bytes) = if raw_vram > 0 {
            let safe_vram = ((raw_vram as f64) * clean.max_vram_fraction) as u64;
            (
                Some(safe_vram),
                Some(raw_vram.saturating_sub(safe_vram)),
            )
        } else {
            (None, None)
        };

        let limits = MemoryLimits {
            ram_max_bytes: Some(safe_ram_max),
            ram_reserve_bytes: Some(clean.min_free_os_ram_bytes),
            vram_max_bytes,
            vram_reserve_bytes,
            per_device_vram_max: BTreeMap::new(),
        };
        self.set_memory_limits(limits.clone());

        let avail_ratio = if total_ram > 0 {
            (avail_ram as f64) / (total_ram as f64)
        } else {
            1.0
        };
        let extreme_ram_pressure = safe_ram_max < GIB || avail_ratio < 0.15;
        let high_ram_pressure = extreme_ram_pressure || safe_ram_max < 2 * GIB || avail_ratio < 0.25;

        let phys_cores = filtered.profile.physical_cores.max(1);
        let logical_cores = filtered.profile.logical_cores.max(phys_cores);
        let thread_ceiling = clean.max_threads.unwrap_or(logical_cores).max(clean.min_threads);

        let base_threads = if clean.auto_scale_to_worker {
            if extreme_ram_pressure {
                (phys_cores / 2).max(1)
            } else if high_ram_pressure {
                ((phys_cores * 3) / 4).max(1)
            } else {
                phys_cores
            }
        } else {
            clean.max_threads.unwrap_or(phys_cores)
        };
        let recommended_threads = base_threads.clamp(clean.min_threads, thread_ceiling);

        let recommended_prefill_chunk_size = if clean.auto_scale_to_worker {
            if extreme_ram_pressure {
                clean.max_prefill_chunk_size.min(64)
            } else if high_ram_pressure {
                clean.max_prefill_chunk_size.min(128)
            } else if safe_ram_max < 4 * GIB {
                clean.max_prefill_chunk_size.min(256)
            } else {
                clean.max_prefill_chunk_size
            }
        } else {
            clean.max_prefill_chunk_size
        }
        .max(16);

        let effective_context_cap = if clean.auto_scale_to_worker && extreme_ram_pressure {
            Some(clean.max_context_tokens.unwrap_or(1024).min(1024).max(clean.min_context_tokens))
        } else if clean.auto_scale_to_worker && high_ram_pressure {
            Some(clean.max_context_tokens.unwrap_or(2048).min(2048).max(clean.min_context_tokens))
        } else {
            clean.max_context_tokens
        };

        self.recommended_threads
            .store(recommended_threads, Ordering::Relaxed);
        self.recommended_prefill_chunk_size
            .store(recommended_prefill_chunk_size, Ordering::Relaxed);
        if let Ok(mut b_guard) = self.worker_bounds.write() {
            let mut stored = clean;
            if effective_context_cap.is_some() {
                stored.max_context_tokens = effective_context_cap;
            }
            *b_guard = Some(stored);
        }

        AppliedWorkerBounds {
            memory_limits: limits,
            recommended_threads,
            recommended_prefill_chunk_size,
            effective_context_cap,
            high_ram_pressure,
        }
    }

    /// Returns the active `WorkerResourceBounds` if [`EngineSupervisor::apply_worker_bounds`] was applied.
    pub fn worker_bounds(&self) -> Option<WorkerResourceBounds> {
        self.worker_bounds.read().ok().and_then(|g| g.clone())
    }

    /// Returns the pressure-adapted worker CPU thread count if `apply_worker_bounds` was applied.
    pub fn recommended_worker_threads(&self) -> Option<usize> {
        let v = self.recommended_threads.load(Ordering::Relaxed);
        if v > 0 { Some(v) } else { None }
    }

    /// Returns the pressure-adapted prefill micro-batch chunk size if `apply_worker_bounds` was applied.
    pub fn recommended_prefill_chunk_size(&self) -> Option<usize> {
        let v = self.recommended_prefill_chunk_size.load(Ordering::Relaxed);
        if v > 0 { Some(v) } else { None }
    }

    /// Returns `(total_committed_bytes, total_cache_bytes)` currently claimed across all `MemoryLedger` entries.
    pub fn ledger_usage_totals(&self) -> (u64, u64) {
        self.with_ledger(|ledger| {
            let mut committed = 0u64;
            let mut cache = 0u64;
            for entry in ledger.entries() {
                if entry.kind.is_committed() {
                    committed = committed.saturating_add(entry.bytes);
                } else {
                    cache = cache.saturating_add(entry.bytes);
                }
            }
            (committed, cache)
        })
        .unwrap_or((0, 0))
    }

    /// Resets `MemoryLimits` globally (`device = None`) or for a specific store/tier (`device = Some(...)`),
    /// returning the updated `MemoryLimits`.
    pub fn reset_memory_limits(&self, device: Option<&str>) -> MemoryLimits {
        if let Ok(mut guard) = self.limits.write() {
            match device.map(|d| d.trim().to_ascii_lowercase()) {
                None => {
                    *guard = MemoryLimits::default();
                }
                Some(ref d) if d.is_empty() || d == "all" => {
                    *guard = MemoryLimits::default();
                }
                Some(ref d) if d == "ram" || d == "ram0" || d == "host_ram" => {
                    guard.ram_max_bytes = None;
                    guard.ram_reserve_bytes = None;
                }
                Some(ref d) if d == "vram" || d == "gpu" || d == "device_vram" => {
                    guard.vram_max_bytes = None;
                    guard.vram_reserve_bytes = None;
                    guard.per_device_vram_max.clear();
                }
                Some(dev_id) => {
                    guard.per_device_vram_max.remove(&dev_id);
                }
            }
        }
        self.sync_ledger_to_effective_state();
        self.memory_limits()
    }

    /// Returns the currently selected store/device IDs (`None` = automatic all devices).
    pub fn active_devices(&self) -> Option<Vec<String>> {
        self.active_devices
            .read()
            .ok()
            .and_then(|g| g.clone())
    }

    /// Sets the active device selection (`None`, empty, or `["auto"]`/`["all"]` restores automatic all-device mode)
    /// and updates `MemoryLedger` store capacities immediately.
    pub fn set_active_devices(&self, selection: Option<Vec<String>>) {
        let normalized = selection.and_then(|list| {
            let cleaned: Vec<String> = list
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if cleaned.is_empty()
                || cleaned
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case("auto") || s.eq_ignore_ascii_case("all"))
            {
                None
            } else {
                Some(cleaned)
            }
        });
        if let Ok(mut guard) = self.active_devices.write() {
            *guard = normalized;
        }
        self.sync_ledger_to_effective_state();
    }

    /// Accesses the `TieredPlacementPlanner`.
    pub const fn planner(&self) -> &TieredPlacementPlanner {
        &self.planner
    }

    /// Computes a 3-tier `PlacementPlan` for `spec` on the effective `DeviceTopology`.
    pub fn plan_model(&self, spec: &ModelSpec) -> PlacementPlan {
        let topo = self.topology();
        self.planner.plan_model(&topo, spec)
    }

    /// Recommends and ranks candidate models for the effective `DeviceTopology`.
    pub fn recommend_models(&self, candidates: &[ModelSpec]) -> Vec<ModelRecommendation> {
        let topo = self.topology();
        self.planner.recommend_models(&topo, candidates)
    }

    /// Chooses the primary fast `PhysicalStoreKind` (`DeviceVram` when present and able to host
    /// the resident floor, otherwise `HostRam`) for `spec`.
    pub fn preferred_store(&self, spec: &ModelSpec) -> PhysicalStoreKind {
        let topo = self.topology();
        let vram = topo.device_vram_available_bytes();
        if vram > 0 && spec.minimum_resident_bytes() <= vram {
            PhysicalStoreKind::DeviceVram
        } else {
            PhysicalStoreKind::HostRam
        }
    }

    /// Runs transactional 7-step `MemoryLedger` admission for `spec` (honoring active `WorkerResourceBounds`).
    pub fn admit_model(
        &self,
        spec: &ModelSpec,
        prompt_tokens: usize,
        requested_max_tokens: usize,
    ) -> Result<AdmittedReservation> {
        let store = self.preferred_store(spec);
        let mut req = AdmissionRequest::for_model(spec, store, prompt_tokens, requested_max_tokens);
        if let Some(bounds) = self.worker_bounds() {
            let min_ctx = bounds.min_context_tokens.max(256).min(req.native_context_tokens);
            req.min_context_tokens = min_ctx;
            if let Some(max_ctx) = bounds.max_context_tokens {
                let capped = max_ctx.max(min_ctx).min(req.native_context_tokens);
                req.requested_context_tokens = req.requested_context_tokens.min(capped);
            }
        }
        let mut guard = self
            .ledger
            .lock()
            .map_err(|_| Error::Engine("EngineSupervisor ledger lock poisoned".to_string()))?;
        match guard.negotiate_admission(&req)? {
            AdmissionOutcome::Admitted(res) => Ok(res),
        }
    }

    /// Marks a resident model as idle (`idle = true`) or busy (`idle = false`) inside `MemoryLedger`.
    pub fn mark_model_idle(&self, model_id: &str, idle: bool) {
        if let Ok(mut guard) = self.ledger.lock() {
            guard.mark_model_idle(model_id, idle);
        }
    }

    /// Flexes idle KV and cache claims back to their floor bytes, returning bytes reclaimed.
    pub fn flex_idle(&self, model_id: Option<&str>) -> u64 {
        self.ledger
            .lock()
            .map(|mut guard| guard.flex_idle(model_id))
            .unwrap_or(0)
    }

    /// Releases all ledger reservations owned by `model_id`, returning bytes freed.
    pub fn release_model(&self, model_id: &str) -> u64 {
        self.ledger
            .lock()
            .map(|mut guard| guard.release_model(model_id))
            .unwrap_or(0)
    }

    /// Executes a closure against the underlying `MemoryLedger` for fine-grained cache registration or inspection.
    pub fn with_ledger<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&mut MemoryLedger) -> R,
    {
        let mut guard = self
            .ledger
            .lock()
            .map_err(|_| Error::Engine("EngineSupervisor ledger lock poisoned".to_string()))?;
        Ok(f(&mut guard))
    }
}
