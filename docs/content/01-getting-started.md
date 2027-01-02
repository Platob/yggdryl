# Getting Started & Installation

**Yggdryl** unifies hardware-adaptive 3-tier AI model inference, recursive RFC 9562 UUIDv7 multi-agent orchestration (`@A2A`), and universal zero-copy Apache Arrow / Parquet / DuckDB 2.0 / Apache Iceberg v3 data pipelines in two cleanly isolated workspaces: **`/rust`** and **`/node`**.

> [!TIP]
> Single-file tabular Data I/O, URI/ARN parsing, SQL expression evaluation, compression, 3-tier hardware topology, model placement planning, and `mem://` Apache Iceberg v3 execute **in-process via `@yggdryl/wasm` in under `5 ms`** without requiring a running background daemon. Starting `yggdryl serve` adds persistent OpenAI `/v1`, MCP `/mcp`, multi-table C++ DuckDB SQL, and local Candle GGUF/Safetensors LLM generation.

---

## One-Line Cross-Platform Install

### macOS, Linux & WSL

```bash
curl -fsSL https://platob.github.io/yggdryl/install.sh | sh
```

### Windows (PowerShell)

```powershell
irm https://platob.github.io/yggdryl/install.ps1 | iex
```

Installer flags:
- `--wasm-only` / `-WasmOnly` — Fast zero-daemon Rust WebAssembly + Node CLI setup (skips native C++ DuckDB daemon compilation when building from source)
- `--from-source` / `-FromSource` — Build directly from local checkout or `main`
- `--dir <path>` / `-InstallDir <path>` — Custom installation prefix (default `~/.yggdryl`)
- `--uninstall` / `-Uninstall` — Cleanly remove shims, runtime bundle, and `PATH` entry

---

## Prerequisites (For Building From Source)

| Toolchain | Minimum Version | Purpose |
| :--- | :--- | :--- |
| **Node.js & npm** | `Node.js >= 20.0.0` (`24 LTS` recommended) | Required for `@yggdryl/wasm`, `@yggdryl/site`, and `yggdryl` CLI |
| **Rust (`cargo` / `rustup`)** | `1.85+` (stable, optional for prebuilt/WASM install) | Building `yggdryl` core, `yggdryl-wasm` (`wasm32-wasip1`), and `yggdryl-daemon` |
| **Rust WASM Target** | `wasm32-wasip1` | `rustup target add wasm32-wasip1` for zero-copy WebAssembly compilation |

---

## Building Manually from Source

```bash
# 1. Compile the optimized Rust WebAssembly module & native service daemon
rustup target add wasm32-wasip1
cargo build --manifest-path rust/Cargo.toml -p yggdryl-wasm --target wasm32-wasip1 --release
cargo build --manifest-path rust/Cargo.toml -p yggdryl-daemon --release

# 2. Install & build the isolated /node workspace (@yggdryl/wasm, @yggdryl/site, yggdryl CLI)
npm --prefix node install
npm --prefix node run build

# 3. (Optional) Link `yggdryl` into your global PATH
npm --prefix node/cli link
```

Verify your installation across both workspaces:

```bash
cargo test --manifest-path rust/Cargo.toml --workspace
npm --prefix node test
yggdryl doctor
```

---

## 60-Second Tour

### 1. Inspect Live 3-Tier Hardware & Ranked Model Recommendations

```bash
yggdryl status
yggdryl hardware
yggdryl models recommend
yggdryl models show qwen3-30b-a3b-q4
```

Yggdryl probes your Tier 1 Accelerator VRAM (`CUDA`, `Metal`, `ROCm`), Tier 2 Host DRAM, and Tier 3 NVMe SSD streaming bandwidth, avoiding unified-memory double-counting on Apple Silicon and recommending models sustaining `>= 10 tok/s` ordered by intelligence index.

### 2. Universal Data Write, `MergeBy` Upsert & DuckDB 2.0 SQL

```bash
# Create a Parquet table directly via in-process Rust WebAssembly
yggdryl data write ./events.parquet --mode overwrite \
  --input '[{"id":1,"region":"eu","v":10},{"id":2,"region":"us","v":20}]'

# Partial-column MergeBy upsert: updates id=1 (preserving region="eu") and inserts id=3
yggdryl data write ./events.parquet --mode merge-by --by id --order-by v --keep last \
  --input '[{"id":1,"v":99},{"id":3,"region":"apac","v":30}]'

# Run analytical SQL over the Parquet dataset
yggdryl sql "SELECT region, COUNT(*) AS rows, SUM(v) AS total FROM './events.parquet' GROUP BY region ORDER BY total DESC"
```

### 3. Apache Iceberg v3 (`format-version: 3`) with Branches & Deletion Vectors

```bash
yggdryl iceberg init ./lake_orders --input '[{"id":101,"tier":"gold"},{"id":102,"tier":"bronze"}]'
yggdryl iceberg branch ./lake_orders staging
yggdryl iceberg delete-where ./lake_orders "tier = 'bronze'"
yggdryl iceberg snapshots ./lake_orders
```

### 4. Managed UUIDv7 Agents & Recursive `@A2A` Hierarchy

```bash
yggdryl agents create --name "architect" --role "Distributed Systems Architect"
yggdryl agents tree
yggdryl ask "Design a partitioned Iceberg v3 ingestion pipeline using merge-by"
```

### 5. Launch the Interactive Web Workbench, Terminal TUI, or GitHub Pages Portal

```bash
# 7-Section Interactive Web Workbench (http://127.0.0.1:41118)
yggdryl site --open

# 6-Section Terminal TUI Workbench
yggdryl tui

# Background OpenAI (/v1) + MCP (/mcp) + Web Workbench (GET /) Service (http://127.0.0.1:41117)
yggdryl serve --background

# Local GitHub Pages Documentation & Browser WASM Playground (http://127.0.0.1:41119)
yggdryl docs serve --open
```

---

## Dual Execution Modes: In-Process WASM vs Native Daemon

```mermaid
flowchart LR
  CLI["yggdryl CLI / Browser Playground"] --> Router["Hybrid Dispatcher"]
  Router -->|"Zero-Daemon <5ms"| WASM["@yggdryl/wasm (Rust wasm32-wasip1)"]
  Router -->|"Persistent Sessions / HTTP"| Daemon["yggdryl-daemon (Native Tokio + Candle + C++ DuckDB)"]
  WASM --> Core["yggdryl Rust Core (Arrow 60 / Parquet / Iceberg v3 / Placement / URI)"]
  Daemon --> Core
```

| Capability | `@yggdryl/wasm` (Zero-Daemon & Browser) | `yggdryl-daemon` (`yggdryl serve`) |
| :--- | :--- | :--- |
| 9-Format Single-File Table Read / Write / Convert (All 6 `WriteMode`s) | Yes (`< 5 ms` zero-copy linear memory) | Yes (plus multi-part folders & remote S3 streaming) |
| 3-Tier Topology Simulation, `TieredPlacementPlanner` & `MemoryLedger` | Yes | Yes (with live GPU NVML / Metal / ROCm telemetry) |
| `BaseURI` / `URL` / `URN` / AWS `Arn` & `MediaType` Inspection | Yes | Yes |
| Vectorized SQL Expression Evaluation & `mem://` Apache Iceberg v3 | Yes | Yes (plus full C++ DuckDB 2.0 multi-table SQL joins) |
| Gzip / Zstd / LZ4 Compression & GGUF / Safetensors Header Inspection | Yes | Yes |
| Local Candle GGUF / Safetensors LLM Generation, OpenAI `/v1` & MCP `/mcp` | Proxied / Schema Inspection | Yes (Full SSE streaming & persistent UUIDv7 agent sessions) |
