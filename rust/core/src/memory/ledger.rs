//! Single-authority `MemoryLedger` and configurable `MemoryLimits` separating non-yieldable
//! `Committed` allocations from rank-scored yieldable `Cache` claims (`seconds_saved_per_byte`)
//! and executing Yggdryl's 7-step transactional capacity negotiation + `flex_idle()` memory reclamation.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::hardware::{DeviceTopology, PhysicalStoreKind};
use crate::iceberg::monotonic_now_ns;
use crate::model::{KvCachePrecision, ModelSpec};

/// User-configurable host RAM and accelerator VRAM capacity ceilings and reserves governing
/// `MemoryLedger` budgets and `EngineSupervisor` topology projection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryLimits {
    /// Optional hard cap on Host RAM bytes usable by Yggdryl.
    pub ram_max_bytes: Option<u64>,
    /// Optional reserved Host RAM headroom bytes left untouched for the OS.
    pub ram_reserve_bytes: Option<u64>,
    /// Optional hard cap on Device VRAM bytes usable by Yggdryl.
    pub vram_max_bytes: Option<u64>,
    /// Optional reserved Device VRAM headroom bytes left untouched.
    pub vram_reserve_bytes: Option<u64>,
    /// Optional per-device VRAM byte caps keyed by store ID (e.g. `"vram0"`).
    pub per_device_vram_max: BTreeMap<String, u64>,
}

impl MemoryLimits {
    /// Returns `true` when no custom memory limits or reserves are configured.
    pub fn is_unconstrained(&self) -> bool {
        self.ram_max_bytes.is_none()
            && self.ram_reserve_bytes.is_none()
            && self.vram_max_bytes.is_none()
            && self.vram_reserve_bytes.is_none()
            && self.per_device_vram_max.is_empty()
    }

    /// Computes effective Host RAM byte budget from `raw_available` and default safety ratio.
    pub fn effective_ram_budget(&self, raw_available: u64, default_ratio: f64) -> u64 {
        let mut budget = match (self.ram_reserve_bytes, self.ram_max_bytes) {
            (Some(reserve), _) => raw_available.saturating_sub(reserve),
            (None, Some(_)) => raw_available,
            (None, None) => ((raw_available as f64) * default_ratio) as u64,
        };
        if let Some(max_b) = self.ram_max_bytes {
            budget = budget.min(max_b);
        }
        budget
    }

    /// Computes effective Device VRAM byte budget for `store_id` from `raw_available` and default safety ratio.
    pub fn effective_vram_budget(
        &self,
        store_id: &str,
        raw_available: u64,
        default_ratio: f64,
    ) -> u64 {
        let dev_cap = self.per_device_vram_max.get(store_id).copied();
        let mut budget = match (self.vram_reserve_bytes, self.vram_max_bytes.or(dev_cap)) {
            (Some(reserve), _) => raw_available.saturating_sub(reserve),
            (None, Some(_)) => raw_available,
            (None, None) => ((raw_available as f64) * default_ratio) as u64,
        };
        if let Some(max_b) = self.vram_max_bytes {
            budget = budget.min(max_b);
        }
        if let Some(d_max) = dev_cap {
            budget = budget.min(d_max);
        }
        budget
    }

    /// Projects a `DeviceTopology` with store `available_bytes` clamped to configured `MemoryLimits`.
    pub fn apply_to_topology(&self, topology: &DeviceTopology) -> DeviceTopology {
        if self.is_unconstrained() {
            return topology.clone();
        }
        let mut out = topology.clone();
        for store in &mut out.stores {
            match store.kind {
                PhysicalStoreKind::HostRam => {
                    let mut avail = store.sample.available_bytes;
                    if let Some(res) = self.ram_reserve_bytes {
                        avail = avail.saturating_sub(res);
                    }
                    if let Some(max_b) = self.ram_max_bytes {
                        avail = avail.min(max_b);
                    }
                    store.sample.available_bytes = avail;
                    out.profile.available_memory_bytes = avail;
                }
                PhysicalStoreKind::DeviceVram => {
                    let mut avail = store.sample.available_bytes;
                    if let Some(res) = self.vram_reserve_bytes {
                        avail = avail.saturating_sub(res);
                    }
                    if let Some(max_b) = self.vram_max_bytes {
                        avail = avail.min(max_b);
                    }
                    if let Some(&dev_max) = self.per_device_vram_max.get(&store.id) {
                        avail = avail.min(dev_max);
                    }
                    store.sample.available_bytes = avail;
                    out.profile.gpu_vram_bytes = Some(avail);
                }
                PhysicalStoreKind::VolumeSsd => {}
            }
        }
        out
    }
}

/// Non-yieldable memory claims required for safe active model execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommittedCategory {
    /// Always-resident shared transformer weights (embeddings, attention, norms, shared FFN, router gates, LM head).
    SharedWeights,
    /// Minimum resident ping-pong expert bank floor required for sparse-MoE streaming.
    ExpertBankFloor,
    /// Active sequence KV-cache state floor for the negotiated context window & KV precision.
    SequenceStateFloor,
    /// Per-pass forward activation & chunked-prefill scratch arena.
    ScratchArena,
}

/// Yieldable opportunistic caches ranked by `seconds_saved_per_byte` for deterministic eviction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheCategory {
    /// Pre-allocated idle compute graph / micro-batch execution slots.
    IdleGraphSlots,
    /// Reusable multi-turn conversation prefix KV-cache blocks.
    PrefixKvCache,
    /// Auxiliary speculative drafter weights currently idle between requests.
    IdleDrafter,
    /// Elastic Host-RAM / VRAM hot MoE expert cache above `ExpertBankFloor`.
    ExpertBankCache,
}

/// Classification of a `MemoryLedger` allocation entry (`Committed` vs `Cache`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "category", rename_all = "snake_case")]
pub enum LedgerEntryKind {
    /// Non-yieldable committed working set of an active or resident model.
    Committed(CommittedCategory),
    /// Yieldable cache claim ordered by `seconds_saved_per_byte`.
    Cache(CacheCategory),
}

impl LedgerEntryKind {
    /// Returns `true` if this entry is a yieldable cache claim.
    pub const fn is_cache(self) -> bool {
        matches!(self, Self::Cache(_))
    }

    /// Returns `true` if this entry is a committed allocation.
    pub const fn is_committed(self) -> bool {
        matches!(self, Self::Committed(_))
    }
}

/// Tracked byte claim registered inside `MemoryLedger`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedgerEntry {
    /// Unique ledger entry identifier.
    pub id: String,
    /// Owning model ID (or `"shared"`).
    pub model_id: String,
    /// Physical tier backing this allocation.
    pub store: PhysicalStoreKind,
    /// Entry classification (`Committed` vs `Cache`).
    pub kind: LedgerEntryKind,
    /// Currently claimed bytes.
    pub bytes: u64,
    /// Minimum floor bytes to retain during dynamic shrink / `flex_idle()` (`0` for pure caches).
    pub floor_bytes: u64,
    /// Economic eviction utility (`recompute_or_reload_seconds / bytes`); lowest value yields first.
    pub seconds_saved_per_byte: f64,
    /// 64-bit nanosecond timestamp of last touch (used for LRU prefix & idle model ordering).
    pub last_touched_ns: i64,
    /// When `true`, protected from Step 1 unspared LRU prefix sweep (e.g. active session prefix).
    pub spared: bool,
}

/// Structured capacity admission request evaluated by `MemoryLedger::negotiate_admission`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdmissionRequest {
    pub model_id: String,
    pub store: PhysicalStoreKind,
    pub shared_weights_bytes: u64,
    pub expert_bank_floor_bytes: u64,
    pub expert_bank_desired_cache_bytes: u64,
    pub scratch_arena_bytes: u64,
    pub native_context_tokens: usize,
    pub requested_context_tokens: usize,
    pub min_context_tokens: usize,
    pub prompt_tokens: usize,
    pub requested_max_tokens: usize,
    pub preferred_kv_precision: KvCachePrecision,
    pub kv_elements_per_token: u64,
    pub spared_prefix_ids: Vec<String>,
}

impl AdmissionRequest {
    /// Builds a physics-accurate `AdmissionRequest` directly from a `ModelSpec`.
    pub fn for_model(
        spec: &ModelSpec,
        store: PhysicalStoreKind,
        prompt_tokens: usize,
        requested_max_tokens: usize,
    ) -> Self {
        const ARENA_BYTES: u64 = 64 * 1024 * 1024;
        let geom = spec.geometry();
        let total = spec.total_weight_bytes();
        let native_ctx = spec.capabilities.context_length.max(512);
        let min_ctx = 512.min(native_ctx).max(256);
        let desired_ctx = prompt_tokens
            .saturating_add(requested_max_tokens.max(128))
            .max(min_ctx)
            .min(native_ctx);

        let (shared_bytes, expert_floor, expert_cache) = if geom.is_moe {
            let shared = ((total as f64) * geom.shared_weight_ratio.clamp(0.01, 1.0)) as u64;
            let min_res = spec.minimum_resident_bytes();
            let floor = min_res.saturating_sub(shared).saturating_sub(ARENA_BYTES);
            let remaining_routed = total.saturating_sub(shared).saturating_sub(floor);
            (shared, floor, remaining_routed)
        } else {
            (total, 0, 0)
        };

        Self {
            model_id: spec.id.clone(),
            store,
            shared_weights_bytes: shared_bytes,
            expert_bank_floor_bytes: expert_floor,
            expert_bank_desired_cache_bytes: expert_cache,
            scratch_arena_bytes: ARENA_BYTES,
            native_context_tokens: native_ctx,
            requested_context_tokens: desired_ctx,
            min_context_tokens: min_ctx,
            prompt_tokens,
            requested_max_tokens,
            preferred_kv_precision: KvCachePrecision::Fp16,
            kv_elements_per_token: geom.kv_elements_per_token(),
            spared_prefix_ids: Vec::new(),
        }
    }
}

/// Successful transactional reservation committed by `MemoryLedger::negotiate_admission`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdmittedReservation {
    pub reservation_id: String,
    pub model_id: String,
    pub store: PhysicalStoreKind,
    pub committed_bytes: u64,
    pub expert_cache_bytes: u64,
    pub negotiated_context_tokens: usize,
    pub negotiated_kv_precision: KvCachePrecision,
    pub kv_floor_bytes: u64,
    pub evicted_entry_ids: Vec<String>,
    pub evicted_idle_models: Vec<String>,
    pub steps_executed: Vec<String>,
    pub admitted_at_ns: i64,
}

/// Typed outcome of `MemoryLedger::negotiate_admission`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AdmissionOutcome {
    /// Request was admitted and committed into the ledger.
    Admitted(AdmittedReservation),
}

impl fmt::Display for AdmissionOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Admitted(res) => write!(
                f,
                "admitted '{}' on {} ({} bytes committed, ctx={}, kv={})",
                res.model_id,
                res.store,
                res.committed_bytes,
                res.negotiated_context_tokens,
                res.negotiated_kv_precision
            ),
        }
    }
}

fn round_power_of_two_context(desired: usize, cap: usize, floor: usize) -> usize {
    let cap = cap.max(floor).max(256);
    let target = desired.clamp(floor.min(cap), cap);
    let mut p = 256usize;
    while p < target && p.saturating_mul(2) <= cap {
        p = p.saturating_mul(2);
    }
    if p < target {
        cap
    } else {
        p.min(cap)
    }
}

fn kv_bytes_for(elements_per_token: u64, context_tokens: usize, precision: KvCachePrecision) -> u64 {
    ((elements_per_token as f64) * (context_tokens as f64) * precision.bytes_per_element()).ceil()
        as u64
}

/// Single-authority memory budget ledger enforcing committed vs. cache invariants and
/// Yggdryl's 7-step capacity negotiation across `DeviceVram`, `HostRam`, and unified memory.
#[derive(Debug, Clone)]
pub struct MemoryLedger {
    capacities: BTreeMap<PhysicalStoreKind, u64>,
    is_unified_memory: bool,
    entries: BTreeMap<String, LedgerEntry>,
    idle_models: HashMap<String, i64>,
    seq_counter: u64,
}

impl MemoryLedger {
    /// Initializes a `MemoryLedger` from a `DeviceTopology` snapshot (applying safe OS headroom).
    pub fn from_topology(topology: &DeviceTopology) -> Self {
        Self::from_topology_with_limits(topology, &MemoryLimits::default())
    }

    /// Initializes a `MemoryLedger` from a `DeviceTopology` snapshot governed by user `MemoryLimits`.
    pub fn from_topology_with_limits(topology: &DeviceTopology, limits: &MemoryLimits) -> Self {
        let mut capacities = BTreeMap::new();
        let vram_store = topology.store(PhysicalStoreKind::DeviceVram);
        let vram_id = vram_store.map_or("vram0", |s| s.id.as_str());
        let vram = topology.device_vram_available_bytes();
        let ram = topology.host_ram_available_bytes();
        let ssd = topology.ssd_available_bytes();

        if topology.is_unified_memory {
            let safe_ram = limits.effective_ram_budget(ram, 0.90);
            capacities.insert(PhysicalStoreKind::HostRam, safe_ram);
            if vram > 0 {
                let safe_vram = limits.effective_vram_budget(vram_id, vram, 1.0).min(safe_ram);
                capacities.insert(PhysicalStoreKind::DeviceVram, safe_vram);
            }
        } else {
            if vram > 0 {
                capacities.insert(
                    PhysicalStoreKind::DeviceVram,
                    limits.effective_vram_budget(vram_id, vram, 0.94),
                );
            }
            capacities.insert(
                PhysicalStoreKind::HostRam,
                limits.effective_ram_budget(ram, 0.90),
            );
        }
        if ssd > 0 {
            capacities.insert(PhysicalStoreKind::VolumeSsd, ssd);
        }

        Self {
            capacities,
            is_unified_memory: topology.is_unified_memory,
            entries: BTreeMap::new(),
            idle_models: HashMap::new(),
            seq_counter: 0,
        }
    }

    /// Creates a `MemoryLedger` with explicit per-store byte budgets.
    pub fn with_store_budgets(
        capacities: BTreeMap<PhysicalStoreKind, u64>,
        is_unified_memory: bool,
    ) -> Self {
        Self {
            capacities,
            is_unified_memory,
            entries: BTreeMap::new(),
            idle_models: HashMap::new(),
            seq_counter: 0,
        }
    }

    /// Refreshes store capacity ceilings from a fresh `DeviceTopology` snapshot.
    pub fn update_from_topology(&mut self, topology: &DeviceTopology) {
        self.update_from_topology_with_limits(topology, &MemoryLimits::default());
    }

    /// Refreshes store capacity ceilings from `topology` and `limits` while retaining active reservations.
    pub fn update_from_topology_with_limits(
        &mut self,
        topology: &DeviceTopology,
        limits: &MemoryLimits,
    ) {
        let refreshed = Self::from_topology_with_limits(topology, limits);
        self.capacities = refreshed.capacities;
        self.is_unified_memory = refreshed.is_unified_memory;
    }

    /// Total configured budget ceiling for `store`.
    pub fn capacity_bytes(&self, store: PhysicalStoreKind) -> u64 {
        self.capacities.get(&store).copied().unwrap_or(0)
    }

    /// Total non-yieldable `Committed` bytes currently held in `store`.
    pub fn committed_bytes(&self, store: PhysicalStoreKind) -> u64 {
        self.entries
            .values()
            .filter(|e| e.store == store && e.kind.is_committed())
            .map(|e| e.bytes)
            .sum()
    }

    /// Total yieldable `Cache` bytes currently held in `store`.
    pub fn cache_bytes(&self, store: PhysicalStoreKind) -> u64 {
        self.entries
            .values()
            .filter(|e| e.store == store && e.kind.is_cache())
            .map(|e| e.bytes)
            .sum()
    }

    /// Total bytes (`Committed + Cache`) currently claimed in `store`.
    pub fn used_bytes(&self, store: PhysicalStoreKind) -> u64 {
        self.entries
            .values()
            .filter(|e| e.store == store)
            .map(|e| e.bytes)
            .sum()
    }

    /// Free unclaimed bytes currently available in `store` (accounting for unified memory sharing).
    pub fn available_bytes(&self, store: PhysicalStoreKind) -> u64 {
        let store_cap = self.capacity_bytes(store);
        if store_cap == 0 {
            return 0;
        }
        if self.is_unified_memory
            && matches!(
                store,
                PhysicalStoreKind::DeviceVram | PhysicalStoreKind::HostRam
            )
        {
            let pool_cap = self
                .capacity_bytes(PhysicalStoreKind::HostRam)
                .max(store_cap);
            let combined_used = self
                .used_bytes(PhysicalStoreKind::DeviceVram)
                .saturating_add(self.used_bytes(PhysicalStoreKind::HostRam));
            let pool_free = pool_cap.saturating_sub(combined_used);
            let store_free = store_cap.saturating_sub(self.used_bytes(store));
            pool_free.min(store_free)
        } else {
            store_cap.saturating_sub(self.used_bytes(store))
        }
    }

    /// Returns all active ledger entries in deterministic ID order.
    pub fn entries(&self) -> Vec<&LedgerEntry> {
        self.entries.values().collect()
    }

    /// Registers or replaces a `LedgerEntry` directly (e.g. prefix KV block or expert bank cache).
    pub fn register_entry(&mut self, entry: LedgerEntry) {
        self.entries.insert(entry.id.clone(), entry);
    }

    /// Marks `model_id` as idle (`idle = true`, eligible for Step 5 LRU model eviction & `flex_idle`)
    /// or actively running (`idle = false`).
    pub fn mark_model_idle(&mut self, model_id: &str, idle: bool) {
        let now = monotonic_now_ns();
        if idle {
            self.idle_models.insert(model_id.to_string(), now);
        } else {
            self.idle_models.remove(model_id);
        }
        for entry in self.entries.values_mut() {
            if entry.model_id == model_id {
                entry.last_touched_ns = now;
            }
        }
    }

    /// Releases all committed and cache entries owned by `model_id`, returning total bytes freed.
    pub fn release_model(&mut self, model_id: &str) -> u64 {
        self.idle_models.remove(model_id);
        let keys: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, e)| e.model_id == model_id)
            .map(|(k, _)| k.clone())
            .collect();
        let mut freed = 0u64;
        for k in keys {
            if let Some(removed) = self.entries.remove(&k) {
                freed = freed.saturating_add(removed.bytes);
            }
        }
        freed
    }

    /// Flexes idle allocations (`model_id = None` for all idle models, or a specific `model_id`)
    /// back down to their `floor_bytes`, releasing pure caches (`floor_bytes == 0`) and shrinking
    /// over-provisioned sequence KV / expert caches. Returns total bytes reclaimed.
    pub fn flex_idle(&mut self, model_id: Option<&str>) -> u64 {
        let target_models: HashSet<String> = match model_id {
            Some(id) => HashSet::from([id.to_string()]),
            None => self.idle_models.keys().cloned().collect(),
        };
        if target_models.is_empty() {
            return 0;
        }

        let mut reclaimed = 0u64;
        let mut to_remove = Vec::new();

        for (id, entry) in &mut self.entries {
            if !target_models.contains(&entry.model_id) {
                continue;
            }
            let shrinkable = matches!(
                entry.kind,
                LedgerEntryKind::Cache(_)
                    | LedgerEntryKind::Committed(CommittedCategory::SequenceStateFloor)
            );
            if !shrinkable {
                continue;
            }
            if entry.bytes > entry.floor_bytes {
                reclaimed = reclaimed.saturating_add(entry.bytes - entry.floor_bytes);
                entry.bytes = entry.floor_bytes;
            }
            if entry.bytes == 0 && entry.kind.is_cache() {
                to_remove.push(id.clone());
            }
        }

        for id in to_remove {
            self.entries.remove(&id);
        }
        reclaimed
    }

    fn shares_pool_with(&self, a: PhysicalStoreKind, b: PhysicalStoreKind) -> bool {
        a == b
            || (self.is_unified_memory
                && matches!(
                    a,
                    PhysicalStoreKind::DeviceVram | PhysicalStoreKind::HostRam
                )
                && matches!(
                    b,
                    PhysicalStoreKind::DeviceVram | PhysicalStoreKind::HostRam
                ))
    }

    /// Executes Yggdryl's 7-step transactional capacity negotiation:
    /// 1. Release unspared LRU `PrefixKvCache` entries.
    /// 2. Yield lowest-value `Cache` entries in ascending `seconds_saved_per_byte` order.
    /// 3. Shrink `ExpertBankCache` allocations toward their committed floor.
    /// 4. Negotiate served power-of-two context window & KV precision (`Fp16 -> Q8_0 -> Q4_0`).
    /// 5. Evict LRU idle resident models (`evicted_idle_models`) and re-negotiate context/KV.
    /// 6. Reject safely with typed `Error::CapacityShortage` or `Error::ContextLengthExceeded`.
    /// 7. Commit atomic reservation (`SharedWeights`, `ExpertBankFloor`, `SequenceStateFloor`, `ScratchArena`, `ExpertBankCache`).
    pub fn negotiate_admission(&mut self, req: &AdmissionRequest) -> Result<AdmissionOutcome> {
        let native_ctx = req.native_context_tokens.max(256);
        if req.prompt_tokens >= native_ctx {
            return Err(Error::ContextLengthExceeded {
                prompt_tokens: req.prompt_tokens,
                requested_max_tokens: req.requested_max_tokens,
                served_context_tokens: native_ctx,
                native_context_tokens: native_ctx,
            });
        }

        let mut working = self.clone();
        let mut evicted_entry_ids = Vec::new();
        let mut evicted_idle_models = Vec::new();
        let mut steps_executed = Vec::new();

        let existing_same_model: Vec<String> = working
            .entries
            .iter()
            .filter(|(_, e)| e.model_id == req.model_id && e.store == req.store)
            .map(|(k, _)| k.clone())
            .collect();
        for k in existing_same_model {
            working.entries.remove(&k);
        }

        let min_ctx = req.min_context_tokens.max(256).min(native_ctx);
        let desired_tokens = req
            .requested_context_tokens
            .max(req.prompt_tokens.saturating_add(req.requested_max_tokens.max(1)))
            .min(native_ctx);
        let mut ctx = round_power_of_two_context(desired_tokens, native_ctx, min_ctx);
        let mut kv_prec = req.preferred_kv_precision;
        let mut expert_cache_grant = req.expert_bank_desired_cache_bytes;

        let base_committed = req
            .shared_weights_bytes
            .saturating_add(req.expert_bank_floor_bytes)
            .saturating_add(req.scratch_arena_bytes);

        let needed_total = |c: usize, p: KvCachePrecision, exp_cache: u64| -> u64 {
            base_committed
                .saturating_add(kv_bytes_for(req.kv_elements_per_token, c, p))
                .saturating_add(exp_cache)
        };

        // Step 1: Release unspared LRU PrefixKvCache entries.
        if working.available_bytes(req.store) < needed_total(ctx, kv_prec, expert_cache_grant) {
            let spared_set: HashSet<&str> =
                req.spared_prefix_ids.iter().map(String::as_str).collect();
            let mut unspared_prefixes: Vec<(String, i64)> = working
                .entries
                .values()
                .filter(|e| {
                    working.shares_pool_with(e.store, req.store)
                        && e.kind == LedgerEntryKind::Cache(CacheCategory::PrefixKvCache)
                        && !e.spared
                        && !spared_set.contains(e.id.as_str())
                })
                .map(|e| (e.id.clone(), e.last_touched_ns))
                .collect();
            unspared_prefixes.sort_by_key(|(_, ts)| *ts);

            let mut step1_freed = 0u64;
            for (id, _) in unspared_prefixes {
                if working.available_bytes(req.store)
                    >= needed_total(ctx, kv_prec, expert_cache_grant)
                {
                    break;
                }
                if let Some(removed) = working.entries.remove(&id) {
                    step1_freed = step1_freed.saturating_add(removed.bytes);
                    evicted_entry_ids.push(id);
                }
            }
            if step1_freed > 0 {
                steps_executed.push(format!("step1_release_lru_prefixes({step1_freed}B)"));
            }
        }

        // Step 2: Yield lowest-value Cache entries in ascending `seconds_saved_per_byte` rank order.
        if working.available_bytes(req.store) < needed_total(ctx, kv_prec, expert_cache_grant) {
            let spared_set: HashSet<&str> =
                req.spared_prefix_ids.iter().map(String::as_str).collect();
            let mut ranked_caches: Vec<(String, f64, i64)> = working
                .entries
                .values()
                .filter(|e| {
                    working.shares_pool_with(e.store, req.store)
                        && matches!(
                            e.kind,
                            LedgerEntryKind::Cache(
                                CacheCategory::IdleGraphSlots
                                    | CacheCategory::IdleDrafter
                                    | CacheCategory::PrefixKvCache
                            )
                        )
                        && !spared_set.contains(e.id.as_str())
                })
                .map(|e| (e.id.clone(), e.seconds_saved_per_byte, e.last_touched_ns))
                .collect();
            ranked_caches.sort_by(|a, b| {
                a.1.partial_cmp(&b.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.2.cmp(&b.2))
            });

            let mut step2_freed = 0u64;
            for (id, _, _) in ranked_caches {
                if working.available_bytes(req.store)
                    >= needed_total(ctx, kv_prec, expert_cache_grant)
                {
                    break;
                }
                if let Some(removed) = working.entries.remove(&id) {
                    step2_freed = step2_freed.saturating_add(removed.bytes);
                    evicted_entry_ids.push(id);
                }
            }
            if step2_freed > 0 {
                steps_executed.push(format!("step2_yield_ranked_caches({step2_freed}B)"));
            }
        }

        // Step 3: Shrink existing ExpertBankCache entries toward floor_bytes and trim requested expert_cache_grant.
        if working.available_bytes(req.store) < needed_total(ctx, kv_prec, expert_cache_grant) {
            let mut expert_caches: Vec<(String, f64)> = working
                .entries
                .values()
                .filter(|e| {
                    working.shares_pool_with(e.store, req.store)
                        && e.kind == LedgerEntryKind::Cache(CacheCategory::ExpertBankCache)
                        && e.bytes > e.floor_bytes
                })
                .map(|e| (e.id.clone(), e.seconds_saved_per_byte))
                .collect();
            expert_caches
                .sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));

            let mut step3_freed = 0u64;
            for (id, _) in expert_caches {
                let avail = working.available_bytes(req.store);
                let req_bytes = needed_total(ctx, kv_prec, expert_cache_grant);
                if avail >= req_bytes {
                    break;
                }
                let deficit = req_bytes - avail;
                if let Some(entry) = working.entries.get_mut(&id) {
                    let shrinkable = entry.bytes.saturating_sub(entry.floor_bytes);
                    let delta = shrinkable.min(deficit);
                    entry.bytes -= delta;
                    step3_freed = step3_freed.saturating_add(delta);
                    if entry.bytes == 0 {
                        working.entries.remove(&id);
                        evicted_entry_ids.push(id);
                    }
                }
            }

            let avail = working.available_bytes(req.store);
            let min_needed_without_new_exp_cache = needed_total(ctx, kv_prec, 0);
            if expert_cache_grant > 0 && avail < needed_total(ctx, kv_prec, expert_cache_grant) {
                let trimmed_grant = avail.saturating_sub(min_needed_without_new_exp_cache);
                let reduced = expert_cache_grant.saturating_sub(trimmed_grant);
                expert_cache_grant = trimmed_grant;
                step3_freed = step3_freed.saturating_add(reduced);
            }
            if step3_freed > 0 {
                steps_executed.push(format!("step3_shrink_expert_bank({step3_freed}B)"));
            }
        }

        let negotiate_ctx_and_kv = |avail: u64,
                                    start_ctx: usize,
                                    start_prec: KvCachePrecision|
         -> (usize, KvCachePrecision, bool) {
            let mut cur_ctx = start_ctx;
            loop {
                let mut p_opt = Some(start_prec);
                while let Some(p) = p_opt {
                    let req_b = base_committed
                        .saturating_add(kv_bytes_for(req.kv_elements_per_token, cur_ctx, p));
                    if req_b <= avail {
                        return (cur_ctx, p, true);
                    }
                    p_opt = p.downgrade();
                }
                if cur_ctx <= min_ctx {
                    break;
                }
                let next_ctx = (cur_ctx / 2).max(min_ctx);
                if next_ctx == cur_ctx {
                    break;
                }
                cur_ctx = next_ctx;
            }
            (min_ctx, KvCachePrecision::Q4_0, false)
        };

        // Step 4: Negotiate served power-of-two context & KV precision (`Fp16 -> Q8_0 -> Q4_0`).
        if working.available_bytes(req.store) < needed_total(ctx, kv_prec, expert_cache_grant) {
            expert_cache_grant = 0;
            let avail = working.available_bytes(req.store);
            let (new_ctx, new_prec, fits) = negotiate_ctx_and_kv(avail, ctx, kv_prec);
            if fits && new_ctx > req.prompt_tokens {
                if new_ctx != ctx || new_prec != kv_prec {
                    steps_executed.push(format!(
                        "step4_negotiate_kv(ctx={ctx}->{new_ctx}, kv={kv_prec}->{new_prec})"
                    ));
                }
                ctx = new_ctx;
                kv_prec = new_prec;
            }
        }

        // Step 5: Evict LRU idle resident models when capacity is still insufficient or prompt exceeds constricted ctx.
        if working.available_bytes(req.store) < needed_total(ctx, kv_prec, expert_cache_grant)
            || req.prompt_tokens >= ctx
        {
            let mut idle_candidates: Vec<(String, i64)> = working
                .idle_models
                .iter()
                .filter(|(m, _)| m.as_str() != req.model_id)
                .map(|(m, ts)| (m.clone(), *ts))
                .collect();
            idle_candidates.sort_by_key(|(_, ts)| *ts);

            let desired_renegotiated_ctx =
                round_power_of_two_context(desired_tokens, native_ctx, min_ctx);
            for (idle_model, _) in idle_candidates {
                let freed = working.release_model(&idle_model);
                if freed > 0 {
                    evicted_idle_models.push(idle_model.clone());
                    steps_executed
                        .push(format!("step5_evict_idle_model({idle_model}, {freed}B)"));
                }
                let avail = working.available_bytes(req.store);
                let (new_ctx, new_prec, fits) = negotiate_ctx_and_kv(
                    avail,
                    desired_renegotiated_ctx,
                    req.preferred_kv_precision,
                );
                if fits {
                    ctx = new_ctx;
                    kv_prec = new_prec;
                    if req.prompt_tokens < ctx {
                        break;
                    }
                }
            }
        }

        // Step 6: Final safety validation -> typed `CapacityShortage` or `ContextLengthExceeded`.
        let final_avail = working.available_bytes(req.store);
        let floor_required = base_committed.saturating_add(kv_bytes_for(
            req.kv_elements_per_token,
            min_ctx,
            KvCachePrecision::Q4_0,
        ));
        if final_avail < floor_required {
            return Err(Error::CapacityShortage {
                resource: req.store.to_string(),
                required_bytes: floor_required,
                available_bytes: final_avail,
            });
        }

        let cur_required = needed_total(ctx, kv_prec, expert_cache_grant);
        if final_avail < cur_required {
            expert_cache_grant = 0;
            let (new_ctx, new_prec, fits) = negotiate_ctx_and_kv(final_avail, ctx, kv_prec);
            if !fits {
                return Err(Error::CapacityShortage {
                    resource: req.store.to_string(),
                    required_bytes: floor_required,
                    available_bytes: final_avail,
                });
            }
            ctx = new_ctx;
            kv_prec = new_prec;
        }

        if req.prompt_tokens >= ctx {
            return Err(Error::ContextLengthExceeded {
                prompt_tokens: req.prompt_tokens,
                requested_max_tokens: req.requested_max_tokens,
                served_context_tokens: ctx,
                native_context_tokens: native_ctx,
            });
        }

        // Step 7: Commit atomic reservation into the ledger.
        working.seq_counter += 1;
        let seq = working.seq_counter;
        let now_ns = monotonic_now_ns();
        let kv_floor = kv_bytes_for(req.kv_elements_per_token, ctx, kv_prec);
        let min_kv_floor = kv_bytes_for(req.kv_elements_per_token, min_ctx, kv_prec);

        if req.shared_weights_bytes > 0 {
            working.register_entry(LedgerEntry {
                id: format!("{}:shared_weights", req.model_id),
                model_id: req.model_id.clone(),
                store: req.store,
                kind: LedgerEntryKind::Committed(CommittedCategory::SharedWeights),
                bytes: req.shared_weights_bytes,
                floor_bytes: req.shared_weights_bytes,
                seconds_saved_per_byte: f64::INFINITY,
                last_touched_ns: now_ns,
                spared: true,
            });
        }
        if req.expert_bank_floor_bytes > 0 {
            working.register_entry(LedgerEntry {
                id: format!("{}:expert_floor", req.model_id),
                model_id: req.model_id.clone(),
                store: req.store,
                kind: LedgerEntryKind::Committed(CommittedCategory::ExpertBankFloor),
                bytes: req.expert_bank_floor_bytes,
                floor_bytes: req.expert_bank_floor_bytes,
                seconds_saved_per_byte: f64::INFINITY,
                last_touched_ns: now_ns,
                spared: true,
            });
        }
        if kv_floor > 0 {
            working.register_entry(LedgerEntry {
                id: format!("{}:kv_state", req.model_id),
                model_id: req.model_id.clone(),
                store: req.store,
                kind: LedgerEntryKind::Committed(CommittedCategory::SequenceStateFloor),
                bytes: kv_floor,
                floor_bytes: min_kv_floor.min(kv_floor),
                seconds_saved_per_byte: f64::INFINITY,
                last_touched_ns: now_ns,
                spared: true,
            });
        }
        if req.scratch_arena_bytes > 0 {
            working.register_entry(LedgerEntry {
                id: format!("{}:scratch_arena", req.model_id),
                model_id: req.model_id.clone(),
                store: req.store,
                kind: LedgerEntryKind::Committed(CommittedCategory::ScratchArena),
                bytes: req.scratch_arena_bytes,
                floor_bytes: req.scratch_arena_bytes,
                seconds_saved_per_byte: f64::INFINITY,
                last_touched_ns: now_ns,
                spared: true,
            });
        }

        let post_commit_avail = working.available_bytes(req.store);
        let final_expert_cache = expert_cache_grant.min(post_commit_avail);
        if final_expert_cache > 0 {
            working.register_entry(LedgerEntry {
                id: format!("{}:expert_cache", req.model_id),
                model_id: req.model_id.clone(),
                store: req.store,
                kind: LedgerEntryKind::Cache(CacheCategory::ExpertBankCache),
                bytes: final_expert_cache,
                floor_bytes: 0,
                seconds_saved_per_byte: 1.0e-7,
                last_touched_ns: now_ns,
                spared: false,
            });
        }

        working.idle_models.remove(&req.model_id);
        steps_executed.push(format!("step7_commit(res-{seq})"));

        let committed_total = base_committed.saturating_add(kv_floor);
        let reservation = AdmittedReservation {
            reservation_id: format!("res-{seq}"),
            model_id: req.model_id.clone(),
            store: req.store,
            committed_bytes: committed_total,
            expert_cache_bytes: final_expert_cache,
            negotiated_context_tokens: ctx,
            negotiated_kv_precision: kv_prec,
            kv_floor_bytes: kv_floor,
            evicted_entry_ids,
            evicted_idle_models,
            steps_executed,
            admitted_at_ns: now_ns,
        };

        *self = working;
        Ok(AdmissionOutcome::Admitted(reservation))
    }
}
