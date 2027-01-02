//! Out-of-core `TieredExpertBank`, tensor `WeightRole` classifier, zero-copy GGUF `mmap` slice
//! indexing, Markov/EMA `ExpertPrefetcher`, and dynamic `release_running` bank shrinking.

use std::collections::HashMap;
use std::io::Cursor;

use candle_core::quantized::gguf_file;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::iceberg::monotonic_now_ns;
use crate::uri::{BaseURI, MappedBytes, URL};

/// Structural role of a tensor within a dense or sparse-MoE transformer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeightRole {
    /// Input token / positional embedding lookup table.
    Embedding,
    /// Self-attention projections (`q`, `k`, `v`, `o`, MLA `kv_a` / `kv_b`).
    Attention,
    /// LayerNorm / RMSNorm scale or bias vectors.
    Norm,
    /// Dense FFN or always-active shared MoE expert FFN matrices.
    SharedFfn,
    /// Sparse-MoE router gating network (`ffn_gate_inp`, `.mlp.gate.weight`).
    MoeRouterGate,
    /// Sparse-MoE conditionally routed expert slice `(layer, expert)`.
    MoeRoutedExpert {
        /// 0-based transformer block index.
        layer: u32,
        /// 0-based routed expert index within `layer`.
        expert: u32,
    },
    /// Final language-model vocabulary projection head (`output.weight` / `lm_head`).
    OutputHead,
    /// Native Multi-Token Prediction (MTP) speculative head tensor.
    MtpHead,
}

impl WeightRole {
    /// Returns `true` when this tensor must stay pinned in always-resident shared memory.
    pub const fn is_always_active_shared(self) -> bool {
        !matches!(self, Self::MoeRoutedExpert { .. })
    }

    /// Classifies a GGUF or Safetensors tensor name into its structural `WeightRole`.
    pub fn classify(name: &str) -> Self {
        let lower = name.trim().to_ascii_lowercase();

        if lower.starts_with("mtp.") || lower.contains(".mtp.") || lower.contains("mtp_head") {
            return Self::MtpHead;
        }
        if lower == "output.weight"
            || lower == "output.bias"
            || lower.starts_with("lm_head.")
            || lower.ends_with(".lm_head.weight")
        {
            return Self::OutputHead;
        }
        if lower.contains("token_embd")
            || lower.contains("embed_tokens")
            || lower == "wte.weight"
            || lower.contains("pos_embd")
        {
            return Self::Embedding;
        }
        if lower.contains("ffn_gate_inp")
            || lower.contains("shared_expert_gate")
            || lower.contains(".router.")
            || lower.ends_with(".mlp.gate.weight")
            || lower.ends_with(".block_sparse_moe.gate.weight")
        {
            return Self::MoeRouterGate;
        }
        if lower.contains("norm") {
            return Self::Norm;
        }
        if lower.contains("attn_") || lower.contains("self_attn") {
            return Self::Attention;
        }

        if let Some(layer) = extract_layer_index(&lower) {
            if lower.contains("_exps") || lower.contains("ffn_experts") {
                return Self::MoeRoutedExpert { layer, expert: 0 };
            }
            if let Some(expert) = extract_expert_index(&lower) {
                return Self::MoeRoutedExpert { layer, expert };
            }
        }

        if lower.contains("ffn_")
            || lower.contains("mlp.")
            || lower.contains("shexp")
            || lower.contains("shared_experts")
        {
            return Self::SharedFfn;
        }

        Self::SharedFfn
    }
}

fn extract_layer_index(lower: &str) -> Option<u32> {
    let rest = lower
        .strip_prefix("blk.")
        .or_else(|| lower.strip_prefix("model.layers."))
        .or_else(|| lower.strip_prefix("layers."))?;
    rest.split('.').next()?.parse::<u32>().ok()
}

fn extract_expert_index(lower: &str) -> Option<u32> {
    let parts: Vec<&str> = lower.split('.').collect();
    for win in parts.windows(2) {
        if matches!(
            win[0],
            "experts" | "ffn_gate" | "ffn_up" | "ffn_down" | "expert"
        ) {
            if let Ok(exp_id) = win[1].parse::<u32>() {
                return Some(exp_id);
            }
        }
    }
    None
}

/// Active physical residency tier of a tensor slice inside `TieredExpertBank`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpertResidency {
    /// Pinned in Accelerator Device VRAM (or wired unified GPU pool).
    Vram,
    /// Promoted into bounded Host DRAM expert cache.
    HostRam,
    /// Backed by zero-copy OS read-only SSD `mmap` without heap allocation.
    SsdMmap,
}

/// Zero-copy byte-range descriptor for a tensor or subdivided MoE expert inside a memory-mapped `.gguf`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TensorSliceDescriptor {
    pub name: String,
    pub role: WeightRole,
    pub dtype: String,
    pub shape: Vec<usize>,
    pub byte_offset: u64,
    pub byte_len: u64,
    pub residency: ExpertResidency,
}

/// Predictive Markov transition + Exponential Moving Average (EMA) expert activation tracker
/// driving speculative cross-layer MoE expert prefetching from SSD `mmap` into Host RAM.
#[derive(Debug, Clone, Default)]
pub struct ExpertPrefetcher {
    ema_hotness: HashMap<(u32, u32), f64>,
    transitions: HashMap<(u32, u32), HashMap<u32, u64>>,
    prev_layer_observation: Option<(u32, Vec<u32>)>,
    total_observations: u64,
}

impl ExpertPrefetcher {
    /// Creates a new `ExpertPrefetcher`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Total router activation events observed so far.
    pub const fn total_observations(&self) -> u64 {
        self.total_observations
    }

    /// Records router activation of `active_experts` at `layer`, updating EMA hotness and
    /// `(layer - 1, prev_expert) -> (layer, next_expert)` Markov co-activation counts.
    pub fn observe_activation(&mut self, layer: u32, active_experts: &[u32]) {
        self.total_observations = self.total_observations.saturating_add(1);
        let decay = 0.92;
        for ((l, _), score) in &mut self.ema_hotness {
            if *l == layer {
                *score *= decay;
            }
        }
        for &exp in active_experts {
            let entry = self.ema_hotness.entry((layer, exp)).or_insert(0.0);
            *entry += (1.0 - decay) * 10.0;
        }

        if let Some((prev_l, prev_exps)) = &self.prev_layer_observation {
            if *prev_l + 1 == layer {
                for &pe in prev_exps {
                    let next_map = self.transitions.entry((*prev_l, pe)).or_default();
                    for &ne in active_experts {
                        *next_map.entry(ne).or_insert(0) += 1;
                    }
                }
            }
        }
        self.prev_layer_observation = Some((layer, active_experts.to_vec()));
    }

    /// Predicts the top-`top_k` most likely experts in `current_layer + 1` given `current_experts`
    /// by combining first-order Markov transition probabilities with next-layer EMA hotness.
    pub fn predict_next_layer_experts(
        &self,
        current_layer: u32,
        current_experts: &[u32],
        top_k: usize,
    ) -> Vec<u32> {
        if top_k == 0 {
            return Vec::new();
        }
        let next_layer = current_layer.saturating_add(1);
        let mut candidate_scores: HashMap<u32, f64> = HashMap::new();

        for &ce in current_experts {
            if let Some(next_counts) = self.transitions.get(&(current_layer, ce)) {
                let total: u64 = next_counts.values().sum::<u64>().max(1);
                for (&ne, &cnt) in next_counts {
                    *candidate_scores.entry(ne).or_insert(0.0) += (cnt as f64) / (total as f64) * 5.0;
                }
            }
        }

        for (&(l, exp), &ema) in &self.ema_hotness {
            if l == next_layer && ema > 0.0 {
                *candidate_scores.entry(exp).or_insert(0.0) += ema * 0.25;
            }
        }

        let mut ranked: Vec<(u32, f64)> = candidate_scores.into_iter().collect();
        ranked.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        ranked.into_iter().take(top_k).map(|(e, _)| e).collect()
    }

    /// Returns the `limit` hottest `(layer, expert)` pairs ordered by EMA score.
    pub fn hottest_experts(&self, limit: usize) -> Vec<((u32, u32), f64)> {
        let mut list: Vec<((u32, u32), f64)> = self
            .ema_hotness
            .iter()
            .map(|(&k, &v)| (k, v))
            .collect();
        list.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        list.truncate(limit);
        list
    }
}

#[derive(Debug, Clone)]
struct CachedExpertBuffer {
    bytes: Vec<u8>,
    last_touched_ns: i64,
}

/// Out-of-core 3-tier GGUF weight & sparse-MoE expert bank indexing tensor byte slices over a
/// read-only OS memory map (`MappedBytes`) and managing a bounded Host-RAM cache with dynamic shrink.
pub struct TieredExpertBank {
    mapped: Option<MappedBytes>,
    file_size_bytes: u64,
    descriptors: Vec<TensorSliceDescriptor>,
    expert_slice_indices: HashMap<(u32, u32), Vec<usize>>,
    host_ram_cache: HashMap<(u32, u32), CachedExpertBuffer>,
    host_ram_cached_bytes: u64,
    host_ram_budget_bytes: u64,
    host_ram_floor_bytes: u64,
    shared_pinned_bytes: u64,
    routed_expert_total_bytes: u64,
    prefetcher: ExpertPrefetcher,
    cache_hits: u64,
    ssd_faults: u64,
}

impl TieredExpertBank {
    /// Opens any GGUF `URL` via read-only `read_mmap()`, indexing every shared and MoE expert
    /// byte range in O(num_tensors) without loading tensor payloads into heap RAM.
    pub async fn open_gguf_url(
        url: &URL,
        host_ram_budget_bytes: u64,
        host_ram_floor_bytes: u64,
    ) -> Result<Self> {
        let mapped = url.read_mmap().await?;
        Self::from_mapped_gguf(mapped, host_ram_budget_bytes, host_ram_floor_bytes)
    }

    /// Indexes a `MappedBytes` GGUF buffer without copying tensor weights into heap memory.
    pub fn from_mapped_gguf(
        mapped: MappedBytes,
        host_ram_budget_bytes: u64,
        host_ram_floor_bytes: u64,
    ) -> Result<Self> {
        let raw = mapped.as_slice();
        if raw.len() < 4 || &raw[..4] != b"GGUF" {
            return Err(Error::Engine(
                "TieredExpertBank requires a valid GGUF header".to_string(),
            ));
        }
        let file_size_bytes = raw.len() as u64;
        let mut cursor = Cursor::new(raw);
        let content = gguf_file::Content::read(&mut cursor)
            .map_err(|e| Error::Engine(format!("GGUF header parse failed: {e}")))?;

        let mut names: Vec<String> = content.tensor_infos.keys().cloned().collect();
        names.sort();

        let mut descriptors = Vec::with_capacity(names.len());
        let mut expert_slice_indices: HashMap<(u32, u32), Vec<usize>> = HashMap::new();
        let mut shared_pinned_bytes = 0u64;
        let mut routed_expert_total_bytes = 0u64;

        for name in names {
            let Some(info) = content.tensor_infos.get(&name) else {
                continue;
            };
            let dims = info.shape.dims().to_vec();
            let bs = info.ggml_dtype.block_size().max(1);
            let total_bytes =
                (info.shape.elem_count().div_ceil(bs) * info.ggml_dtype.type_size()) as u64;
            let base_offset = content.tensor_data_offset.saturating_add(info.offset);
            if base_offset.saturating_add(total_bytes) > file_size_bytes {
                return Err(Error::Engine(format!(
                    "tensor '{name}' slice [{base_offset}..{}) exceeds GGUF file size {file_size_bytes}",
                    base_offset + total_bytes
                )));
            }

            let dtype_str = format!("{:?}", info.ggml_dtype);
            let role = WeightRole::classify(&name);
            let lower = name.to_ascii_lowercase();
            let is_packed_exps =
                (lower.contains("_exps") || lower.contains("ffn_experts")) && dims.len() == 3;

            if let WeightRole::MoeRoutedExpert { layer, .. } = role {
                if is_packed_exps && dims[0] >= 2 && total_bytes.is_multiple_of(dims[0] as u64) {
                    let num_exps = dims[0] as u32;
                    let per_exp_bytes = total_bytes / (num_exps as u64);
                    let slice_shape = dims[1..].to_vec();
                    for exp in 0..num_exps {
                        let idx = descriptors.len();
                        let exp_role = WeightRole::MoeRoutedExpert { layer, expert: exp };
                        descriptors.push(TensorSliceDescriptor {
                            name: format!("{name}[expert={exp}]"),
                            role: exp_role,
                            dtype: dtype_str.clone(),
                            shape: slice_shape.clone(),
                            byte_offset: base_offset + (exp as u64) * per_exp_bytes,
                            byte_len: per_exp_bytes,
                            residency: ExpertResidency::SsdMmap,
                        });
                        expert_slice_indices
                            .entry((layer, exp))
                            .or_default()
                            .push(idx);
                        routed_expert_total_bytes =
                            routed_expert_total_bytes.saturating_add(per_exp_bytes);
                    }
                    continue;
                }
            }

            let residency = if role.is_always_active_shared() {
                shared_pinned_bytes = shared_pinned_bytes.saturating_add(total_bytes);
                ExpertResidency::Vram
            } else {
                routed_expert_total_bytes = routed_expert_total_bytes.saturating_add(total_bytes);
                ExpertResidency::SsdMmap
            };

            let idx = descriptors.len();
            if let WeightRole::MoeRoutedExpert { layer, expert } = role {
                expert_slice_indices
                    .entry((layer, expert))
                    .or_default()
                    .push(idx);
            }
            descriptors.push(TensorSliceDescriptor {
                name,
                role,
                dtype: dtype_str,
                shape: dims,
                byte_offset: base_offset,
                byte_len: total_bytes,
                residency,
            });
        }

        let floor = host_ram_floor_bytes.min(host_ram_budget_bytes);
        Ok(Self {
            mapped: Some(mapped),
            file_size_bytes,
            descriptors,
            expert_slice_indices,
            host_ram_cache: HashMap::new(),
            host_ram_cached_bytes: 0,
            host_ram_budget_bytes,
            host_ram_floor_bytes: floor,
            shared_pinned_bytes,
            routed_expert_total_bytes,
            prefetcher: ExpertPrefetcher::new(),
            cache_hits: 0,
            ssd_faults: 0,
        })
    }

    /// Total memory-mapped GGUF file size in bytes.
    pub const fn file_size_bytes(&self) -> u64 {
        self.file_size_bytes
    }

    /// Always-active shared tensor bytes (embeddings, attention, norms, router gates, LM head).
    pub const fn shared_pinned_bytes(&self) -> u64 {
        self.shared_pinned_bytes
    }

    /// Total bytes across all routed MoE expert slices.
    pub const fn routed_expert_total_bytes(&self) -> u64 {
        self.routed_expert_total_bytes
    }

    /// Bytes currently cached in the bounded Host-RAM expert bank.
    pub const fn host_ram_cached_bytes(&self) -> u64 {
        self.host_ram_cached_bytes
    }

    /// Current Host-RAM expert cache ceiling in bytes.
    pub const fn host_ram_budget_bytes(&self) -> u64 {
        self.host_ram_budget_bytes
    }

    /// Total Host-RAM cache hits vs. SSD mmap page faults `(cache_hits, ssd_faults)`.
    pub const fn cache_telemetry(&self) -> (u64, u64) {
        (self.cache_hits, self.ssd_faults)
    }

    /// Indexed tensor/expert slice descriptors.
    pub fn descriptors(&self) -> &[TensorSliceDescriptor] {
        &self.descriptors
    }

    /// Mutable access to the predictive `ExpertPrefetcher`.
    pub fn prefetcher_mut(&mut self) -> &mut ExpertPrefetcher {
        &mut self.prefetcher
    }

    /// Shared reference to the predictive `ExpertPrefetcher`.
    pub fn prefetcher(&self) -> &ExpertPrefetcher {
        &self.prefetcher
    }

    /// Returns a zero-copy byte slice directly into the read-only OS memory map for descriptor `index`.
    pub fn tensor_mmap_slice(&self, index: usize) -> Option<&[u8]> {
        let mapped = self.mapped.as_ref()?;
        let desc = self.descriptors.get(index)?;
        let start = desc.byte_offset as usize;
        let end = start.saturating_add(desc.byte_len as usize);
        mapped.as_slice().get(start..end)
    }

    /// Fetches concatenated quantized weight bytes for `(layer, expert)`, serving from the
    /// Host-RAM expert bank on hit or faulting from the zero-copy SSD `mmap` and promoting into RAM.
    pub fn fetch_expert_bytes(&mut self, layer: u32, expert: u32) -> Result<Vec<u8>> {
        let now = monotonic_now_ns();
        if let Some(hit) = self.host_ram_cache.get_mut(&(layer, expert)) {
            hit.last_touched_ns = now;
            self.cache_hits = self.cache_hits.saturating_add(1);
            return Ok(hit.bytes.clone());
        }

        let indices = self
            .expert_slice_indices
            .get(&(layer, expert))
            .cloned()
            .ok_or_else(|| {
                Error::Engine(format!(
                    "routed MoE expert (layer={layer}, expert={expert}) not found in GGUF index"
                ))
            })?;
        let mapped = self
            .mapped
            .as_ref()
            .ok_or_else(|| Error::Engine("TieredExpertBank mmap handle is closed".to_string()))?;
        let raw = mapped.as_slice();

        let total_len: usize = indices
            .iter()
            .map(|&i| self.descriptors[i].byte_len as usize)
            .sum();
        let mut payload = Vec::with_capacity(total_len);
        for &idx in &indices {
            let d = &self.descriptors[idx];
            let s = d.byte_offset as usize;
            let e = s + (d.byte_len as usize);
            payload.extend_from_slice(&raw[s..e]);
        }
        self.ssd_faults = self.ssd_faults.saturating_add(1);

        self.promote_expert_buffer(layer, expert, payload.clone(), now);
        Ok(payload)
    }

    fn promote_expert_buffer(&mut self, layer: u32, expert: u32, bytes: Vec<u8>, now_ns: i64) {
        let needed = bytes.len() as u64;
        if needed == 0 || needed > self.host_ram_budget_bytes {
            return;
        }
        if self.host_ram_cached_bytes.saturating_add(needed) > self.host_ram_budget_bytes {
            let target = self.host_ram_budget_bytes.saturating_sub(needed);
            self.evict_down_to(target);
        }
        if self.host_ram_cached_bytes.saturating_add(needed) <= self.host_ram_budget_bytes {
            if let Some(indices) = self.expert_slice_indices.get(&(layer, expert)) {
                for &idx in indices {
                    self.descriptors[idx].residency = ExpertResidency::HostRam;
                }
            }
            if let Some(prev) = self.host_ram_cache.insert(
                (layer, expert),
                CachedExpertBuffer {
                    bytes,
                    last_touched_ns: now_ns,
                },
            ) {
                self.host_ram_cached_bytes = self
                    .host_ram_cached_bytes
                    .saturating_sub(prev.bytes.len() as u64);
            }
            self.host_ram_cached_bytes = self.host_ram_cached_bytes.saturating_add(needed);
        }
    }

    /// Observes `active_experts` at `current_layer`, predicts `current_layer + 1` experts via
    /// Markov/EMA `ExpertPrefetcher`, and promotes up to `prefetch_top_k` predicted experts from SSD `mmap` into Host RAM.
    pub fn observe_and_prefetch(
        &mut self,
        current_layer: u32,
        active_experts: &[u32],
        prefetch_top_k: usize,
    ) -> usize {
        self.prefetcher
            .observe_activation(current_layer, active_experts);
        let predicted = self.prefetcher.predict_next_layer_experts(
            current_layer,
            active_experts,
            prefetch_top_k,
        );
        let next_layer = current_layer.saturating_add(1);
        let mut promoted = 0usize;
        for exp in predicted {
            if self.host_ram_cache.contains_key(&(next_layer, exp)) {
                continue;
            }
            if self.expert_slice_indices.contains_key(&(next_layer, exp))
                && self.fetch_expert_bytes(next_layer, exp).is_ok()
            {
                promoted += 1;
            }
        }
        promoted
    }

    fn evict_down_to(&mut self, target_bytes: u64) -> u64 {
        if self.host_ram_cached_bytes <= target_bytes {
            return 0;
        }
        let mut candidates: Vec<((u32, u32), f64, i64)> = self
            .host_ram_cache
            .iter()
            .map(|(&key, buf)| {
                let ema = self
                    .prefetcher
                    .ema_hotness
                    .get(&key)
                    .copied()
                    .unwrap_or(0.0);
                (key, ema, buf.last_touched_ns)
            })
            .collect();
        candidates.sort_by(|a, b| {
            a.1.partial_cmp(&b.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.2.cmp(&b.2))
        });

        let mut released = 0u64;
        for (key, _, _) in candidates {
            if self.host_ram_cached_bytes <= target_bytes {
                break;
            }
            if let Some(removed) = self.host_ram_cache.remove(&key) {
                let len = removed.bytes.len() as u64;
                self.host_ram_cached_bytes = self.host_ram_cached_bytes.saturating_sub(len);
                released = released.saturating_add(len);
                if let Some(indices) = self.expert_slice_indices.get(&key) {
                    for &idx in indices {
                        self.descriptors[idx].residency = ExpertResidency::SsdMmap;
                    }
                }
            }
        }
        released
    }

    /// Dynamically shrinks the running Host-RAM expert cache under `MemoryLedger` Step 3 pressure
    /// down to `target_max_bytes.max(self.host_ram_floor_bytes)`, returning bytes released back to OS/ledger.
    pub fn release_running(&mut self, target_max_bytes: u64) -> u64 {
        let clamped_target = target_max_bytes.max(self.host_ram_floor_bytes);
        self.host_ram_budget_bytes = clamped_target;
        self.evict_down_to(clamped_target)
    }

    /// Explicitly drops the underlying OS read-only `MappedBytes` handle so Windows file operations never contend.
    pub fn close_mmap(&mut self) {
        self.mapped = None;
    }
}
