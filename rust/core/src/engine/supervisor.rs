//! Central runtime `EngineSupervisor` coupling live 3-tier `DeviceTopology`, user-configurable
//! `MemoryLimits`, active device selection, single-authority `MemoryLedger`, and
//! `TieredPlacementPlanner` for crash-proof OOM admission and context negotiation.

use std::sync::{Mutex, RwLock};

use crate::error::{Error, Result};
use crate::hardware::{
    BaseHardwareProbe, BasePlacementPlanner, DeviceTopology, ModelRecommendation,
    PhysicalStoreKind, PlacementPlan, TieredPlacementPlanner,
};
use crate::memory::{AdmissionOutcome, AdmissionRequest, AdmittedReservation, MemoryLedger, MemoryLimits};
use crate::model::ModelSpec;

/// Central runtime supervisor coupling live `DeviceTopology`, configurable `MemoryLimits`,
/// active device selection, single-authority `MemoryLedger`, and `TieredPlacementPlanner`.
pub struct EngineSupervisor {
    topology: RwLock<DeviceTopology>,
    ledger: Mutex<MemoryLedger>,
    limits: RwLock<MemoryLimits>,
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
        Self::with_topology(topology)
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
            ledger: Mutex::new(ledger),
            limits: RwLock::new(MemoryLimits::default()),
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
            Some(p) => DeviceTopology::from_probe(p),
            None => DeviceTopology::discover_fast(),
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

    /// Runs transactional 7-step `MemoryLedger` admission for `spec`.
    pub fn admit_model(
        &self,
        spec: &ModelSpec,
        prompt_tokens: usize,
        requested_max_tokens: usize,
    ) -> Result<AdmittedReservation> {
        let store = self.preferred_store(spec);
        let req = AdmissionRequest::for_model(spec, store, prompt_tokens, requested_max_tokens);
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
