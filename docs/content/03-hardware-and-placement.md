# 3-Tier Hardware Topology & Large-Model Placement

Yggdryl's inference subsystem enables running dense and sparse Mixture-of-Experts (MoE) models far larger than GPU VRAM by explicitly modeling a **3-tier physical memory hierarchy** and computing deterministic throughput, KV precision, and layer/expert residency plans before allocating a single byte.

---

## 1. `DeviceTopology`: Modeling VRAM, Host DRAM & NVMe SSD

`SystemProbe` and `DeviceTopology` model up to three physical memory stores:

1. **Tier 1 — `PhysicalStoreKind::DeviceVram`**: Discrete GPU HBM/GDDR (`CUDA`, `ROCm`) or unified accelerator working set (`Metal`). Highest bandwidth (`400 GB/s – 4,800 GB/s`), lowest latency.
2. **Tier 2 — `PhysicalStoreKind::HostRam`**: System DDR4/DDR5 DRAM (`40 GB/s – 460 GB/s`). Holds overflow dense layers, warm sparse-MoE routed experts, and extended prefix KV caches.
3. **Tier 3 — `PhysicalStoreKind::VolumeSsd`**: High-throughput NVMe SSD (`3.5 GB/s – 14.0 GB/s`) accessed via zero-copy page-aligned `mmap` streaming (`TieredExpertBank`).

> [!NOTE]
> **Apple Silicon & Unified Memory Anti-Double-Counting**: When `is_unified_memory == true` (e.g., Apple M-series SoCs), `DeviceTopology` recognizes that Metal GPU allocations and CPU DRAM share a single physical LPDDR pool. `TieredPlacementPlanner` never sums `VRAM + RAM` on unified architectures, preventing out-of-memory over-admission.

---

## 2. `TieredPlacementPlanner` Residency Modes

When you run `yggdryl models show <model>` or `yggdryl models plan <model> --context 64k`, `TieredPlacementPlanner` evaluates four residency strategies:

| Residency Mode | Layer & Expert Split | When Selected |
| :--- | :--- | :--- |
| **`WholeInDevice`** | `100%` weights + active KV cache pinned in Tier 1 `DeviceVram` | Total quantized weights + negotiated KV cache fit inside configured VRAM budget |
| **`DevicePlusHostRam`** | Attention + hot dense layers + KV cache in `DeviceVram`; overflow blocks / MoE experts in `HostRam` | Model exceeds VRAM alone (`e.g. 30B–70B` on `24 GiB` GPU) but fits within `VRAM + HostRam` |
| **`StreamedFromRam`** | CPU/Accelerator execution streaming layer/expert slices directly from pinned `HostRam` | CPU-only hosts or zero-VRAM edge deployments with ample system RAM |
| **`StreamedFromSsd`** | Hot attention & shared experts in `DeviceVram`/`HostRam`; cold sparse-MoE experts streamed via OS `mmap` from `VolumeSsd` | Frontier MoE models (`e.g. 235B-A22B`) where active per-token parameters (`~10%`) fit in fast memory while total weights reside on NVMe |

---

## 3. Negotiated Context Windows, KV Quantization & Quant-Ladder Ranking

Rather than failing when a model's maximum training context (`256K` or `1M` tokens) would overflow VRAM, Yggdryl automatically **negotiates**:
- **Power-of-Two Served Context (`served_context_tokens`)**: Selects the largest power-of-two context (`256K -> 128K -> 64K -> 32K -> 16K -> 8K -> 4K`) sustainable within remaining tier budgets, reported clearly as `"64K of 256K"`.
- **Adaptive KV Cache Precision**: Steps KV precision from `Fp16` -> `Q8_0` -> `Q4_0` when doing so unlocks a wider context window or keeps all attention layers inside Tier 1 VRAM.
- **Usable-Tier Intelligence Ranking (`>= 10 tok/s`)**: `yggdryl models recommend` filters candidates to placements sustaining at least `10.0 tokens/sec`, deduplicates quantization rungs per model family (picking the highest-quality quantization `Q8_0 > Q6_K > Q4_K_M` that stays above the usability floor), and sorts by intelligence index.

<!-- YGGDRYL_LIVE_PLACEMENT_MATRIX -->

---

## 4. `TieredExpertBank`: Sparse-MoE Prefetching & Zero-Copy `mmap`

For sparse Mixture-of-Experts architectures (such as `Qwen3-30B-A3B` or `Qwen3-235B-A22B`), only a small subset of routed experts activate per token:
- **`TieredExpertBank`** indexes every GGUF expert tensor slice by `(layer_idx, expert_idx)` directly over page-aligned OS `mmap` regions without copying inactive weights into heap memory.
- **Cross-Layer Markov + EMA Activation Predictor**: Tracks first-order transition probabilities between router selections in layer $L$ and layer $L+1$, issuing asynchronous prefetch hints ahead of the forward pass to hide PCIe / NVMe latency.

---

## CLI & Programmatic Usage

```bash
# Inspect 3-tier hardware stores and configured memory ceilings
yggdryl hardware
yggdryl devices
yggdryl memory set --vram-max 16GiB --ram-max 48GiB --ram-reserve 4GiB

# Rank best models for your hardware and inspect detailed tier placement
yggdryl models recommend --limit 10
yggdryl models plan qwen3-30b-a3b-q4 --context 64k

# Inspect any local .gguf or .safetensors header in <1ms via @yggdryl/wasm
yggdryl models inspect-header ./weights/model-q4_k_m.gguf
```

### Simulating Hardware Topologies in Node.js or Browser (`@yggdryl/wasm/browser`)

```typescript
import { loadYggdrylBrowserWasm } from "@yggdryl/wasm/browser";

const wasm = await loadYggdrylBrowserWasm("./assets/yggdryl_wasm.wasm", {
  hardwarePreset: "rtx4090_workstation",
});

const recs = wasm.rpc("models.recommend", { limit: 5 });
const plan = wasm.rpc("models.show", { model: "qwen3-30b-a3b-q4" });
console.log(recs, plan);
```
