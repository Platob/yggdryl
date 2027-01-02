# Yggdryl

**Yggdryl** is an autonomous, hardware-adaptive AI inference, recursive multi-agent (`@A2A`), and universal columnar data framework organized into two cleanly isolated root workspaces:
- **`/rust`** (`rust/core`, `rust/wasm`, `rust/daemon`): Dual-target pure-Rust core (`native` + `wasm32-wasip1`), optimized WebAssembly library (`yggdryl-wasm`), and headless Tokio HTTP/1.1 + SSE + OpenAI (`/v1`) + MCP (`/mcp`) + DuckDB/Candle/Iceberg service daemon (`yggdryl-daemon`).
- **`/node`** (`node/wasm`, `node/site`, `node/cli`): Dedicated Node.js workspace housing `@yggdryl/wasm` (Node + Browser zero-copy Rust WebAssembly library compiled directly from `rust/core`), `@yggdryl/site` (7-section interactive Web Workbench & GitHub Pages static site generator), and `yggdryl` (`node/cli`, built Node.js CLI package & 6-section interactive TUI workbench).
- **`/docs`** ([docs/README.md](docs/README.md)): Full 12-chapter GitHub Pages documentation portal & client-side Browser WebAssembly Playground (`docs/index.html`, `docs/playground.html`, `docs/assets/yggdryl_wasm.wasm.gz`, `docs/content/*.md`), generated via `/node` (`npm --prefix node run build:docs`) and published directly from `main:/docs`.

See [docs/README.md](docs/README.md), [IMPLEMENTATION_GUIDELINES.md](IMPLEMENTATION_GUIDELINES.md), and [AGENTS.md](AGENTS.md) for full documentation, architecture, and workspace rules.

---

## Architecture Highlights

- **Full Rust + Full Node.js Interop (`node/wasm` + `node/site` + `node/cli` <-> `rust/core` + `rust/wasm` + `rust/daemon`)**:
  - **`node/wasm` (`@yggdryl/wasm`)**: Release-optimized Rust WebAssembly library compiled directly from `rust/core` (`wasm32-wasip1`) with zero-warning pure-TypeScript WASI preview1 host bindings, live Node `os` hardware topology sync, and zero-copy `Uint8Array` Arrow/Parquet/CSV/TSV/JSON/JSONL/Avro/Iceberg/Compression/URI/SQL/Placement execution.
  - **`node/site` (`@yggdryl/site`)**: Self-contained 7-section interactive Web Workbench (`Overview & Topology`, `Models & 3-Tier Placement`, `Engine & MemoryLedger`, `UUIDv7 Agents & Streaming Chat`, `Universal 9-Format Data I/O Lab`, `DuckDB SQL & Iceberg v3`, `AI Memory, URI, MCP & Docs`) served via `yggdryl site` and `yggdryl serve`.
  - **`node/cli` (`yggdryl`)**: Packable/publishable Node.js CLI package (`bin: yggdryl`) and 6-section interactive TUI workbench executing single-file/in-memory Data I/O, URI/ARN parsing, SQL expressions, compression, 3-tier hardware topology, model placement, and header inspection **in-process via `@yggdryl/wasm` in `<1ms`**, while interoperating seamlessly with `yggdryl-daemon` for persistent HTTP/OpenAI/MCP serving, Candle local LLM inference, multi-table C++ DuckDB SQL, and UUIDv7 multi-agent sessions.
  - **`rust/core` (`yggdryl`) & `rust/daemon` (`yggdryl-daemon`)**: First-class pure-Rust core library with per-domain integration suites (`rust/core/tests/<domain>_tests.rs`) and headless control-plane daemon.
- **3-Tier Large-Model Inference & Crash-Proof `MemoryLedger` (`hardware`, `memory`, `engine`)**:
  - **`DeviceTopology` & `TieredPlacementPlanner`**: Models `DeviceVram`, `HostRam`, `VolumeSsd`, and Apple Silicon Unified Memory without double-counting; plans `WholeInDevice`, `DevicePlusHostRam`, `StreamedFromRam`, and `StreamedFromSsd`; auto-negotiates power-of-two context windows (`"64K of 256K"`) and `Fp16`/`Q8_0`/`Q4_0` KV precision; and ranks models in the `>= 10 tok/s` usable tier by intelligence index with quant-ladder deduplication.
  - **`MemoryLedger` & `EngineSupervisor`**: Separates non-yieldable `Committed` working sets from `seconds_saved_per_byte`-ranked `Cache` claims, executes 7-step transactional capacity negotiation + `flex_idle()` reclamation, configurable RAM/VRAM `MemoryLimits`, and active device selection.
  - **`TieredExpertBank`, `PromptLookupDrafter` & `LocalEngine`**: Zero-copy OS `mmap` sparse-MoE expert indexing with Markov/EMA cross-layer prefetching, zero-VRAM N-gram speculative drafting, standalone GGUF embedded `tokenizer.ggml.*` reconstruction, chunked micro-batch prefill, shared prefix KV continuation, and out-of-core streaming GGUF rewriting (`SelfImprover`).
- **Managed RFC 9562 UUIDv7 Agents & Recursive `@A2A` Hierarchy (`agent`)**:
  - URI-addressed stateful agents backed by 34-column Arrow IPC + Iceberg v3 memory, zero-copy `fork`/templates, recursive nested specialist child CRUD (`tree`, `child`, `route`, `delegate`, `optimize`), `Autonomous`/`Guided` modes, `MoeRouter`, `SelfCritic`, and memory-to-GGUF `consolidate`.
- **Universal `BaseTable` & `Table` Across 9 Formats & 6 Generic I/O Modes (`table`, `duckdb_ext`, `iceberg`, `expr`)**:
  - Streamed Arrow 60 reads, writes, conversions, auto-cast, optimistic auto-create, and schema evolution across **Arrow IPC**, **Apache Iceberg v3**, **Auto-Spill Mmap DRAM**, **Parquet**, **JSON**, **JSON Lines**, **CSV**, **TSV**, and **Avro** (plus `.gz`/`.zst`/`.lz4` and `.zip#entry` virtual archives).
  - Generic `WriteMode`s across every format: `Append`, `Overwrite`, `OverwriteRange`, `AppendBy` (skip existing keys), `MergeBy` (upsert + partial-column retention), and `ErrorIfExists`, driven by generic `BySelector` (`--by`, `--order-by`, `--keep first|last`).

---

## Quick Start

```bash
# 1. Build the Rust WebAssembly core & native daemon, and verify the Rust workspace
cargo build --manifest-path rust/Cargo.toml -p yggdryl-wasm --target wasm32-wasip1 --release
cargo build --manifest-path rust/Cargo.toml -p yggdryl-daemon --release
cargo test --manifest-path rust/Cargo.toml --workspace

# 2. Install, build, test & pack the Node packages inside /node
npm --prefix node install
npm --prefix node run build
npm --prefix node test
npm --prefix node run pack:cli

# 3. Inspect 3-tier hardware, model recommendations, and service status
node ./node/cli/dist/index.js status
node ./node/cli/dist/index.js hardware
node ./node/cli/dist/index.js models recommend
node ./node/cli/dist/index.js models show qwen3-30b-a3b-q4

# 4. Universal Data Read/Write (in-process Rust WASM!) & DuckDB 2.0 SQL with generic I/O modes & BySelector
node ./node/cli/dist/index.js data write ./events.parquet --mode overwrite --input '[{"id":1,"region":"eu","v":10}]'
node ./node/cli/dist/index.js data write ./events.parquet --mode merge-by --by id --order-by v --keep last --input '[{"id":1,"v":99},{"id":2,"region":"us","v":20}]'
node ./node/cli/dist/index.js sql "SELECT region, SUM(v) AS total FROM './events.parquet' GROUP BY region"

# 5. Launch the Interactive Web Workbench, OpenAI (/v1) & MCP (/mcp) Server, Terminal TUI, or GitHub Pages Docs
node ./node/cli/dist/index.js site --open
node ./node/cli/dist/index.js serve --background
node ./node/cli/dist/index.js tui
npm --prefix node run build:docs
node ./node/cli/dist/index.js docs serve --open
```

---

## License

Licensed under the [Apache License 2.0](LICENSE).