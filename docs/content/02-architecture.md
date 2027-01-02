# Core Architecture & `Base*` Trait Hierarchy

Yggdryl is engineered around strict workspace isolation, cohesive domain-owned `Base*` traits paired with unified dispatch enums, optimistic error-driven storage I/O, and project-wide 64-bit UTC nanosecond timestamps (`i64`).

---

## Dual-Root Workspace Organization (`/rust` & `/node`)

> [!IMPORTANT]
> `rust/Cargo.toml` is a **pure Cargo workspace manifest** (`members = ["core", "daemon", "wasm"]`) with zero top-level `rust/src/` or `rust/tests/` folders. Every Rust crate owns its dedicated `Cargo.toml`, `src/`, and isolated per-domain `tests/` suite, while all Node.js and WebAssembly interop packages live under the dedicated `/node` workspace.

```text
yggdryl/
├── docs/                          # GitHub Pages Documentation & Live Browser WASM Portal (main:/docs)
│   ├── content/                   # 12 canonical Markdown reference chapters
│   ├── assets/                    # Styles, search index, @yggdryl/wasm/browser & 3.8 MiB yggdryl_wasm.wasm.gz
│   └── *.html                     # Pre-rendered static documentation + playground.html
├── node/                          # Dedicated Node.js Workspace (workspaces = ["wasm", "site", "cli"])
│   ├── wasm/                      # @yggdryl/wasm — Node + Browser Rust WebAssembly runtime
│   ├── site/                      # @yggdryl/site — 7-Tab Web Workbench & GitHub Pages Static Builder
│   └── cli/                       # yggdryl — Packable Node CLI & 6-Section Terminal TUI
└── rust/                          # Pure Cargo Workspace (members = ["core", "daemon", "wasm"])
    ├── core/                      # Dual-target (native + wasm32-wasip1) core `yggdryl` crate
    ├── wasm/                      # `yggdryl-wasm` cdylib + rlib with 19 zero-copy C-ABI exports
    └── daemon/                    # `yggdryl-daemon` HTTP/1.1 + SSE + OpenAI /v1 + MCP /mcp server
```

---

## Domain-Owned `Base*` Traits & Unified Enums

Rather than scattering interfaces into detached `traits/` dumping grounds or side namespaces, every Yggdryl domain defines its own polymorphic `Base*` trait alongside a zero-overhead unified enum:

| Domain Module | `Base*` Polymorphic Trait | Unified Enum / Concrete Implementation | Responsibility |
| :--- | :--- | :--- | :--- |
| `uri` | `BaseURI`, `BaseURL`, `BaseURN` | `URI`, `URL`, `URN`, `Scheme` | Content-addressed & hierarchical locators, streamed `ls(recursive)`, `glob`, `parents()`, byte & `mmap` I/O |
| `aws` | `BaseAwsCredentialProvider` | `AwsContext`, `AwsCredentialManager`, `Ari`, `Arn`, `Arl` | Nanosecond-TTL credential caching, SigV4 request signing, S3 / Bedrock / SageMaker / Glue / Iceberg REST |
| `expr` | `BaseExpression` | `Expression`, `PruningVerdict` | SQL expression AST parsing, constant folding, Arrow batch evaluation, zone-map min/max pruning |
| `table` | `BaseTable` | `Table`, `WriteMode`, `BySelector` | Streamed Arrow 60 reads, 6-mode writes, conversions, auto-cast & schema evolution across 9 formats |
| `iceberg` | `BaseIcebergCatalog` | `IcebergTable`, `LocalIcebergCatalog`, `RestIcebergCatalog` | Apache Iceberg Format Version 3 (`timestamptz_ns`, `Variant`, roaring `DeletionVector`, branches, tags) |
| `hardware` | `BaseHardwareProbe`, `BasePlacementPlanner` | `SystemProbe`, `DeviceTopology`, `TieredPlacementPlanner` | 3-tier `DeviceVram` / `HostRam` / `VolumeSsd` probing, unified memory modeling, throughput & context planning |
| `engine` | `BaseEngine`, `BaseSpeculativeDrafter` | `Engine`, `LocalEngine`, `EngineSupervisor`, `PromptLookupDrafter`, `TieredExpertBank` | `MemoryLedger` 7-step admission, zero-copy MoE expert streaming, N-gram drafting, Candle execution |
| `llm` | `BaseLlm` | `Llm` | Unified chat templates, streaming token delta instrumentation, tool-call parsing & sampling |
| `agent` | `BaseAgent` | `Agent`, `AgentManager`, `MoeRouter`, `SelfCritic`, `SelfImprover` | RFC 9562 UUIDv7 stateful agents, recursive `@A2A` delegation, 34-column Arrow memory & GGUF consolidation |
| `mcp` | `BaseMcpServer` | `YggdrylMcpServer` | Model Context Protocol JSON-RPC 2.0 server over HTTP (`/mcp`) and `stdio` exposing 12 native tools |

```mermaid
flowchart TD
  URI["uri::{BaseURI, URI, BaseURL, BaseURN}"] --> Table["table::{BaseTable, Table}"]
  URI --> Iceberg["iceberg::{BaseIcebergCatalog, IcebergTable v3}"]
  AWS["aws::{AwsContext, SigV4, Arn}"] --> URI
  Expr["expr::{BaseExpression, Expression}"] --> Table
  Expr --> Iceberg
  Table --> Memory["memory::{ArrowMemoryStore, DramPool, MemoryLedger}"]
  HW["hardware::{DeviceTopology, TieredPlacementPlanner}"] --> Engine["engine::{BaseEngine, EngineSupervisor, TieredExpertBank}"]
  Memory --> Engine
  Engine --> Agent["agent::{BaseAgent, Agent, MoeRouter, @A2A}"]
  Agent --> MCP["mcp::YggdrylMcpServer & daemon::OpenAI /v1"]
  Table --> MCP
```

---

## Core Engineering Invariants

### 1. Optimistic Error-Driven I/O (Zero Preflight `exists()` Round-Trips)

Traditional storage wrappers issue redundant `HEAD` / `stat()` / `exists()` calls before every read or write, doubling local syscall latency and cloud S3 round-trips. Yggdryl enforces **optimistic I/O**:
- **Reads**: Open streams directly; on `NotFound`, `BaseTable::read` gracefully yields an empty `0`-row Arrow stream when reading uninitialized locations.
- **Writes**: Attempt target creation directly; on missing parent directories or uninitialized tables, auto-create parent paths or initialize table metadata atomically and retry once.
- **Single-File `ls(recursive)`**: Calling `uri.ls(true)` on a single file yields `[uri]` if and only if the file exists, and an empty stream otherwise.

### 2. Project-Wide 64-bit UTC Nanosecond Timestamps (`i64`)

Every timestamp across Yggdryl uses signed 64-bit UTC nanoseconds since the Unix epoch (`i64`, Arrow `DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC"))`, Iceberg v3 `timestamptz_ns`, `_ns` field suffixes):
- Valid range spans `1677-09-21` through `2262-04-11` at `1 ns` resolution without floating-point precision loss.
- Monotonic latency accounting uses `monotonic_now_ns()` across `MemoryLedger` claims, `AwsCredentialManager` TTL caches, `@A2A` wire envelopes, and compression telemetry.

### 3. Cross-Platform & Windows Memory-Map (`mmap`) Safety

On Windows (`NTFS`), an active OS file mapping (`CreateFileMapping` / `MapViewOfFile`) prevents atomic file replacement, truncation, or deletion (`ERROR_USER_MAPPED_FILE`). Every Yggdryl reader (`ArrowIpc`, `DramPool`, `GgufHeaderSummary`, `TieredExpertBank`) explicitly drops `MappedBytes` (`close_mmap()`) immediately after batch decoding and **before** any atomic rename, compaction swap, or `Overwrite` commit.
