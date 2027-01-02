# Yggdryl

[![Web App & Live WASM](https://img.shields.io/badge/Web_App_%26_Live_WASM-platob.github.io%2Fyggdryl-38bdf8?style=flat-square)](https://platob.github.io/yggdryl/)
[![Documentation](https://img.shields.io/badge/Docs-12_Chapters_%2B_CLI_Ref-34d399?style=flat-square)](https://platob.github.io/yggdryl/docs-home.html)
[![Rust + WASM](https://img.shields.io/badge/Rust-Native_%2B_wasm32--wasip1-f97316?style=flat-square)](rust/Cargo.toml)
[![Node Workspace](https://img.shields.io/badge/Node.js-%3E%3D20.0_(@yggdryl%2Fwasm_%2B_CLI)-a78bfa?style=flat-square)](node/package.json)
[![License](https://img.shields.io/badge/License-Apache_2.0-blue?style=flat-square)](LICENSE)

**Yggdryl** is an autonomous, hardware-adaptive **3-tier AI inference engine**, **recursive RFC 9562 UUIDv7 multi-agent (`@A2A`) runtime**, and **universal zero-copy Apache Arrow 60 / Parquet / DuckDB 2.0 / Apache Iceberg v3 data platform** engineered in pure Rust with full Node.js and in-browser WebAssembly interoperability.

- **Live Model Explorer & Browser WASM App**: **[https://platob.github.io/yggdryl/](https://platob.github.io/yggdryl/)**
- **Full Documentation Portal (12 Guides)**: **[https://platob.github.io/yggdryl/docs-home.html](https://platob.github.io/yggdryl/docs-home.html)**
- **5-Lab Client-Side Rust WASM Playground**: **[https://platob.github.io/yggdryl/playground.html](https://platob.github.io/yggdryl/playground.html)**
- **Architecture & Workspace Rules**: [IMPLEMENTATION_GUIDELINES.md](IMPLEMENTATION_GUIDELINES.md) · [AGENTS.md](AGENTS.md) · [docs/README.md](docs/README.md)

---

## Cross-Platform Installation

### macOS, Linux & WSL (One-Liner)

```bash
curl -fsSL https://platob.github.io/yggdryl/install.sh | sh
```

### Windows PowerShell (One-Liner)

```powershell
irm https://platob.github.io/yggdryl/install.ps1 | iex
```

<details>
<summary><strong>Installer Options, Custom Prefix, Fast WASM-Only Mode &amp; Uninstall</strong></summary>

Both [`install.sh`](install.sh) and [`install.ps1`](install.ps1) automatically download verified SHA-256 prebuilt release bundles when available and fall back seamlessly to local/source installation (even unpacking the precompiled WebAssembly core when `cargo` is not installed):

```bash
# macOS / Linux / WSL custom options
curl -fsSL https://platob.github.io/yggdryl/install.sh | sh -s -- --wasm-only
./install.sh --from-source --dir "$HOME/.yggdryl"
./install.sh --uninstall
```

```powershell
# Windows PowerShell custom options
.\install.ps1 -FromSource -WasmOnly
.\install.ps1 -InstallDir "$HOME\.yggdryl"
.\install.ps1 -Uninstall
```

| Flag (`install.sh` / `install.ps1`) | Description |
| :--- | :--- |
| `--version <tag>` / `-Version <tag>` | Install a specific release tag (e.g. `v0.1.0`, default: `latest`) |
| `--dir <path>` / `-InstallDir <path>` | Target installation prefix (default: `~/.yggdryl` or `$YGGDRYL_INSTALL_DIR`) |
| `--from-source` / `-FromSource` | Build directly from the local repository checkout or `main` branch |
| `--wasm-only` / `-WasmOnly` | Fast zero-daemon `@yggdryl/wasm` + `yggdryl` CLI install (skips native C++ DuckDB daemon build) |
| `--no-modify-path` / `-NoModifyPath` | Do not modify shell profiles or Windows User `PATH` |
| `--uninstall` / `-Uninstall` | Stop background daemon, remove shims & runtime bundle, and clean `PATH` |

</details>

### Building Manually from Source

```bash
# 1. Build optimized Rust WebAssembly library (wasm32-wasip1) & native Tokio/Candle/DuckDB daemon
rustup target add wasm32-wasip1
cargo build --manifest-path rust/Cargo.toml -p yggdryl-wasm --target wasm32-wasip1 --release
cargo build --manifest-path rust/Cargo.toml -p yggdryl-daemon --release

# 2. Install, build & optionally link the isolated /node workspace
npm --prefix node install
npm --prefix node run build
npm --prefix node/cli link
```

---

## Repository & Workspace Architecture

Yggdryl is organized into cleanly isolated root workspaces with zero side namespaces:

```text
yggdryl/
├── install.sh / install.ps1       # Cross-platform macOS / Linux / WSL / Windows installers
├── docs/                          # GitHub Pages App Shell, 5-Lab WASM Bench & 12-Chapter Docs (main:/docs)
│   ├── index.html                 # Desktop-grade Models Explorer, Connections, Chat, Data & Engine UI
│   ├── docs-home.html             # Documentation overview & chapter directory
│   ├── playground.html            # 5-Lab 100% client-side Rust WebAssembly benchmark bench
│   ├── content/                   # 12 canonical Markdown guides (01-getting-started .. 12-api-openai-mcp)
│   └── assets/                    # @yggdryl/wasm/browser + 3.80 MiB yggdryl_wasm.wasm.gz + search index
├── node/                          # Dedicated Node.js Workspace (workspaces = ["wasm", "site", "cli"])
│   ├── wasm/                      # @yggdryl/wasm — Node + Browser zero-copy Rust WebAssembly runtime
│   ├── site/                      # @yggdryl/site — 7-Section Web Workbench server & GitHub Pages compiler
│   └── cli/                       # yggdryl — Packable Node CLI (29 commands) & 6-Section Terminal TUI
└── rust/                          # Pure Cargo Workspace (members = ["core", "daemon", "wasm"])
    ├── core/                      # Dual-target (native + wasm32-wasip1) core `yggdryl` crate
    ├── wasm/                      # `yggdryl-wasm` cdylib + rlib with 19 zero-copy C-ABI exports
    └── daemon/                    # `yggdryl-daemon` HTTP/1.1 + SSE + OpenAI /v1 + MCP /mcp + DuckDB/Candle
```

### Hybrid Execution: `<5ms` In-Process Rust WASM + Persistent Native Daemon

- **`@yggdryl/wasm` (`node/wasm` & `@yggdryl/wasm/browser`)**: Executes single-file 9-format Table I/O (all 6 `WriteMode`s + `BySelector`), `BaseURI`/AWS `Arn`/`MediaType` inspection, vectorized SQL expressions, `mem://` Apache Iceberg v3, Gzip/LZ4/Deflate compression, `.gguf`/`.safetensors` header parsing, and 3-tier `TieredPlacementPlanner` calculations **in-process in `<5ms` with zero daemon startup** (and runs identically inside web browsers on GitHub Pages!).
- **`yggdryl-daemon` (`yggdryl serve`)**: Provides persistent local Candle GGUF/Safetensors LLM inference, multi-table C++ DuckDB 2.0 analytical SQL joins, stateful UUIDv7 `@A2A` agent sessions, OpenAI-compatible `/v1` SSE endpoints, and Model Context Protocol `/mcp` + `stdio` serving.

---

## Core Capabilities & Quick Start

### 1. 3-Tier Hardware Topology, Large-Model Placement & `MemoryLedger`

Yggdryl models **Tier 1 `DeviceVram`** (`CUDA`, `Metal`, `ROCm`), **Tier 2 `HostRam`**, and **Tier 3 `VolumeSsd`** (avoiding unified-memory double-counting on Apple Silicon), negotiates power-of-two context windows (`"64K of 256K"`) and KV quantization (`Fp16`/`Q8_0`/`Q4_0`), streams sparse-MoE experts via OS `mmap` (`TieredExpertBank`), accelerates decoding with zero-VRAM `PromptLookupDrafter`, and prevents OOM crashes via 7-step transactional **`MemoryLedger`** admission (`Committed` vs `seconds_saved_per_byte`-ranked `Cache` claims).

```bash
yggdryl status
yggdryl hardware
yggdryl memory set --vram-max 16GiB --ram-max 48GiB --ram-reserve 4GiB
yggdryl models recommend
yggdryl models show qwen3-30b-a3b-q4
yggdryl models plan qwen3-235b-a22b-q4 --context 64k
yggdryl engine ledger
yggdryl engine flex
```

### 2. Universal 9-Format `BaseTable` Data I/O & All 6 Generic Write Modes

Stream reads, writes, schema inference, zone-map stats, and conversions across **Parquet**, **Arrow IPC**, **Apache Iceberg v3**, **Auto-Spill DRAM**, **Avro**, **JSONL**, **JSON**, **CSV**, and **TSV** (plus chained `.gz`/`.zst`/`.lz4` compression and `.zip#entry` virtual archives) with **all 6 generic `WriteMode`s**:
- `append` · `overwrite` · `overwrite-range` · `append-by` (insert-if-absent) · `merge-by` (upsert + partial-column retention + schema evolution) · `error-if-exists`

```bash
# 1. Create a Parquet dataset (runs in-process via @yggdryl/wasm in <5ms)
yggdryl data write ./events.parquet --mode overwrite \
  --input '[{"id":1,"region":"eu","tier":"gold","v":10},{"id":2,"region":"us","tier":"silver","v":20}]'

# 2. Partial-column MergeBy upsert: updates id=1 (retaining region="eu" & tier="gold") + evolves column `note`
yggdryl data write ./events.parquet --mode merge-by --by id --order-by v --keep last \
  --input '[{"id":1,"v":99,"note":"upgraded"}]'

# 3. AppendBy: skips existing id=2 and inserts new id=3
yggdryl data write ./events.parquet --mode append-by --by id \
  --input '[{"id":2,"region":"us","tier":"ignored","v":999},{"id":3,"region":"apac","tier":"gold","v":35}]'

# 4. OverwriteRange: replaces matching SQL range while preserving untouched partitions
yggdryl data write ./events.parquet --mode overwrite-range --where "region IN ('us')" \
  --input '[{"id":20,"region":"us","tier":"platinum","v":250,"note":"replaced"}]'

# 5. Read & transcode across formats and compression codecs
yggdryl data read ./events.parquet
yggdryl data convert ./events.parquet ./events.avro --mode overwrite
yggdryl data convert ./events.parquet ./events.jsonl.gz --mode overwrite
```

### 3. DuckDB 2.0 Analytical SQL & Multi-URI Bindings

```bash
# Direct analytical SQL over local, compressed, or cloud files
yggdryl sql "SELECT region, COUNT(*) AS rows, SUM(v) AS total FROM './events.parquet' GROUP BY region ORDER BY total DESC"

# Multi-format --bind joins with streaming --out materialization using merge-by
yggdryl sql "SELECT e.region, SUM(e.v) AS total FROM ev e GROUP BY 1" \
  --bind ev=./events.parquet \
  --out ./region_totals.arrow \
  --mode merge-by --by region
```

### 4. Native Apache Iceberg v3 (`format-version: 3`)

Supports 64-bit UTC nanosecond timestamps (`timestamptz_ns`), binary `Variant` columns, roaring `DeletionVector` row-level deletes (`delete-where` without rewriting Parquet files), partition transforms (`identity`, `bucket[N]`, `truncate[W]`, `hour`, `day`, `month`, `year`), branches, tags, compaction, and snapshot expiration:

```bash
yggdryl iceberg init ./lake_orders --input '[{"id":101,"tier":"gold","amount":240},{"id":102,"tier":"bronze","amount":40}]'
yggdryl iceberg partition-spec ./lake_orders --set "bucket[8](id),identity(tier)"
yggdryl iceberg branch ./lake_orders staging
yggdryl iceberg delete-where ./lake_orders "tier = 'bronze'"
yggdryl iceberg query ./lake_orders
yggdryl iceberg snapshots ./lake_orders
```

### 5. Managed RFC 9562 UUIDv7 Agents, `@A2A` Hierarchy & 34-Column Arrow AI Memory

```bash
yggdryl agents create --name "architect" --role "Distributed Data & AI Systems Architect"
yggdryl agents child create architect --name "iceberg-expert" --role "Apache Iceberg v3 & DuckDB Specialist"
yggdryl agents tree
yggdryl agents route architect "Compact Iceberg v3 manifests and emit roaring deletion vectors"
yggdryl ask "Design an incremental Parquet-to-Iceberg merge-by pipeline"

# 34-column Arrow IPC + Iceberg v3 episodic & semantic AI memory
yggdryl ai-memory remember "Use 64-bit UTC nanosecond timestamps across all lakehouse tables" --tags "iceberg,timestamps"
yggdryl ai-memory recall "nanosecond timestamps"
```

### 6. Interactive Web Workbench, Terminal TUI, OpenAI `/v1`, MCP `/mcp` & Coding Harnesses

```bash
# Launch the 7-section local Web Workbench (http://127.0.0.1:41118) or 6-section Terminal TUI
yggdryl site --open
yggdryl tui

# Start background OpenAI (/v1) + 12-Tool MCP (/mcp) + JSON-RPC (/rpc) service (http://127.0.0.1:41117)
yggdryl serve --background

# Connect local AI coding harnesses in one command
yggdryl connections connect claude-code
yggdryl connections connect cursor
yggdryl connections connect opencode
yggdryl connections connect codex
yggdryl mcp tools

# Inspect any URI, URL, URN, or AWS ARN
yggdryl uri inspect "arn:aws:s3:::yggdryl-lakehouse/tables/events/part-01.parquet.zst"
```

---

## Programmatic Node.js & Browser WebAssembly SDK (`@yggdryl/wasm`)

```typescript
// Isomorphic in both Node.js 20+ and modern web browsers (zero backend required):
import { loadYggdrylBrowserWasm } from "@yggdryl/wasm/browser";

const wasm = await loadYggdrylBrowserWasm("./assets/yggdryl_wasm.wasm.gz", {
  hardwarePreset: "apple_m4_max_64g",
});

// 1. 3-Tier model recommendations & placement plan
const recs = wasm.rpc("models.recommend", { limit: 3 });

// 2. Zero-copy virtual Parquet / Arrow / Avro / Gzip-JSONL Table I/O with MergeBy
wasm.vfsWriteTable("metrics.parquet", [{ id: 1, service: "api", latency_ms: 18 }], { mode: "overwrite" });
wasm.vfsWriteTable("metrics.parquet", [{ id: 1, latency_ms: 11 }], { mode: "merge_by", by: ["id"] });
const table = wasm.vfsReadTable("metrics.parquet");

// 3. In-memory Apache Iceberg v3 with branches & roaring DeletionVectors
wasm.rpc("data.write", {
  uri: "mem://sdk/orders_v3",
  format: "iceberg",
  mode: "overwrite",
  rows: [{ id: 1, status: "active" }, { id: 2, status: "stale" }],
});
wasm.rpc("iceberg.delete_where", { uri: "mem://sdk/orders_v3", where: "status = 'stale'" });
const activeOrders = wasm.rpc("iceberg.query", { uri: "mem://sdk/orders_v3" });
```

---

## CLI Command Directory (29 Top-Level Commands)

| Domain Group | Commands |
| :--- | :--- |
| **Service, Web Site, Status & Hardware** | `status` · `serve` · `site` · `hardware` · `devices` · `memory` · `doctor` |
| **Managed Models & 3-Tier Engine** | `models` · `pull` · `engine` · `finetune` · `benchmark` |
| **UUIDv7 Agents, `@A2A` & Chat** | `ask` · `chat` · `tui` · `agents` |
| **Universal Data I/O, SQL, Iceberg v3 & URI** | `data` · `sql` · `iceberg` · `uri` |
| **AI Memory, DRAM, Harnesses, Cloud & Docs** | `ai-memory` · `dram` · `connections` · `hf` · `aws` · `mcp` · `config` · `docs` · `completion` |

See the full auto-generated flag & subcommand reference at **[https://platob.github.io/yggdryl/cli-reference.html](https://platob.github.io/yggdryl/cli-reference.html)** (or run `yggdryl <command> --help`).

---

## Verification & Testing

```bash
# Run all isolated per-domain Rust tests (core + wasm + daemon) & Clippy lints
cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --manifest-path rust/Cargo.toml --workspace

# Build, typecheck, regenerate /docs GitHub Pages portal, and run all Node/WASM/CLI Vitest suites
npm --prefix node run build:docs
npm --prefix node run typecheck
npm --prefix node test
npm --prefix node run pack:cli -- --dry-run
```

---

## License

Licensed under the [Apache License 2.0](LICENSE).