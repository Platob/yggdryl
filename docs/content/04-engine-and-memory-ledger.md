# Adaptive 3-Tier Engine & Crash-Proof `MemoryLedger`

Out-of-memory crashes during local LLM serving typically happen because model weights, growing KV caches, speculative drafters, and analytical query buffers allocate independently without a single source of truth. Yggdryl solves this with a single-authority **`MemoryLedger`** governed by **`EngineSupervisor`**.

---

## 1. `MemoryLedger`: `Committed` vs `Cache` Claims

Every byte residing in `DeviceVram`, `HostRam`, or `VolumeSsd` is tracked in `MemoryLedger` under one of two claim classes:

| Claim Kind | Evictable? | Examples | Eviction Priority |
| :--- | :--- | :--- | :--- |
| **`LedgerClaimKind::Committed`** | **No** (Pinned while active) | Active model dense weights, in-flight request KV slots, active DuckDB/Arrow spill guard | Never evicted until model unload or request completion |
| **`LedgerClaimKind::Cache`** | **Yes** (Reclaimable on demand) | Idle prefix KV caches, warm standby MoE expert pages, standby model weights | Ranked ascending by **`seconds_saved_per_byte`** (least reload cost per byte freed first) |

```mermaid
flowchart LR
  Req["Model Load / Context Growth Request"] --> Step1["1. Check Free Store Capacity"]
  Step1 -->|"Insufficient"| Step2["2. Rank Cache Claims by seconds_saved_per_byte"]
  Step2 --> Step3["3. Evict Lowest-Value Idle Prefix KV & Warm Experts"]
  Step3 --> Step4["4. Negotiate KV Quantization (Fp16 -> Q8_0 -> Q4_0)"]
  Step4 --> Step5["5. Negotiate Power-of-Two Context Window"]
  Step5 --> Step6["6. Spill Overflow Layers / Experts to HostRam & VolumeSsd"]
  Step6 --> Step7["7. Commit Transactional Reservation or Reject Cleanly (Zero OOM)"]
  Step1 -->|"Fits"| Step7
```

> [!IMPORTANT]
> **7-Step Transactional Capacity Negotiation**: Reservations across multiple physical stores (`DeviceVram` + `HostRam` + `VolumeSsd`) succeed atomically or roll back completely—guaranteeing zero partial leaks and zero OS OOM kills.

---

## 2. `PromptLookupDrafter`: Zero-VRAM Speculative Decoding

Traditional speculative decoding requires loading a second neural draft model (`0.5B–1.5B`), consuming precious VRAM and complicating tokenizer alignment. Yggdryl includes **`PromptLookupDrafter`** (`BaseSpeculativeDrafter`):
- Builds an incremental suffix/N-gram index over the system prompt, RAG/code context, and generated tokens so far.
- Proposes `4–8` draft continuation tokens in `< 20 µs` using **zero GPU VRAM**.
- Particularly effective on coding, SQL refactoring, JSON extraction, and multi-turn `@A2A` agent workflows where identifiers and schema names repeat frequently (`2.1x – 3.4x` speedup).

---

## 3. `LocalEngine` Execution Enhancements

`LocalEngine` (`rust/core/src/engine/local.rs`) integrates directly with Candle and Yggdryl's `MemoryLedger`:
- **Standalone GGUF Embedded Tokenizer Reconstruction**: Reconstructs BPE/SentencePiece vocabularies directly from `tokenizer.ggml.*` GGUF metadata headers—eliminating external `tokenizer.json` network fetches for offline local GGUF files.
- **Chunked Micro-Batch Prefill**: Splits long prompts (`32K–256K` tokens) into bounded micro-batches (`512–2048` tokens) so activation peaks never exceed the `MemoryLedger` ceiling.
- **Shared Prefix KV Continuation**: Retains tokenized system-prompt and tool-definition KV blocks as reclaimable `Cache` claims in `MemoryLedger`, skipping redundant prefill on follow-up turns.

---

## 4. `SelfImprover`: Out-of-Core Streaming GGUF Specialization

`SelfImprover` (`yggdryl engine improve` / `yggdryl finetune`) specializes and re-quantizes GGUF models (`shrink`, `balanced`, `boost` presets across `2`, `3`, `4`, `6`, or `8` bits) using an **out-of-core streaming tensor pipeline**:
- Streams one tensor block at a time from source URI to destination URI rather than loading the entire model into RAM.
- Allows quantizing or consolidating a `70B` GGUF file on a `16 GiB` laptop without swapping.

---

## CLI Operations

```bash
# Inspect live per-tier Committed vs Reclaimable Cache utilization
yggdryl engine status
yggdryl engine ledger

# Reclaim all idle cache claims back to the committed baseline
yggdryl engine flex

# Tune adaptive scheduler goal & memory ceilings
yggdryl engine goal low_latency
yggdryl memory set --vram-max 20GiB --ram-max 48GiB --ram-reserve 6GiB

# Benchmark prefill & decode throughput
yggdryl benchmark qwen3-8b-q4 --prompt-tokens 512 --gen-tokens 128

# Stream-quantize or specialize a local GGUF model out-of-core
yggdryl finetune --source ./base.gguf --target ./specialized-q4.gguf --preset shrink --bits 4
```
