# Yggdryl Architecture & Implementation Guidelines

This document defines the core development philosophy, per-crate Rust workspace + Node CLI organization, domain-owned `Base*` trait hierarchy, 3-tier large-model inference (`DeviceTopology`, `TieredPlacementPlanner`, `MemoryLedger`, `TieredExpertBank`, `PromptLookupDrafter`, `EngineSupervisor`), 64-bit nanosecond timestamps, optimistic error-driven `BaseURI`/`URI` & `BaseTable`/`Table` storage I/O (`Append`, `Overwrite`, `OverwriteRange`, `AppendBy`, `MergeBy`, `ErrorIfExists` + `BySelector`), centralized TTL-cached `AwsContext`, pushed-down `BaseExpression`/`Expression` & DuckDB 2.0 SQL engine, and testing standards for **Yggdryl**.

---

## 1. Core Development Principles

Every contribution to **Yggdryl** must follow these foundational rules:

1. **Per-Crate `src/` and `tests/` Organization + Dedicated `/node` Workspace Separation (Mandatory Workspace Rule)**:
   - `rust/Cargo.toml` is a **pure Cargo workspace root** (`members = ["core", "daemon", "wasm", ...]`) and MUST NOT contain top-level `rust/src/` or `rust/tests/` directories.
   - Every Rust crate in the workspace resides in its own subdirectory (`rust/<crate>/`) with its own `Cargo.toml`, `src/`, and `tests/` folders (`rust/core/{src,tests}`, `rust/wasm/{src,tests}`, `rust/daemon/{src,tests}`).
   - Every domain module added to `rust/<crate>/src/<domain>` MUST have a corresponding isolated integration test suite in `rust/<crate>/tests/<domain>_tests.rs`.
   - All Node.js packages are isolated inside the dedicated top-level `node/` workspace (`node/package.json` with `workspaces = ["wasm", "site", "cli"]`):
     - `node/wasm/` (`@yggdryl/wasm`): optimized Rust WebAssembly library compiled directly from `rust/wasm` + `rust/core` (`wasm32-wasip1`) with zero-copy binary Arrow/Parquet/CSV/TSV/JSON/JSONL/Avro/Iceberg/Compression/Topology/Placement/URI interop.
     - `node/site/` (`@yggdryl/site`): self-contained 7-section interactive Web Workbench UI & hybrid `@yggdryl/wasm` + `yggdryl-daemon` HTTP/SSE/OpenAI/MCP API server (`yggdryl site` and `GET /` on `yggdryl serve`).
     - `node/cli/` (`yggdryl`): built Node.js CLI & 6-section interactive TUI package importing `@yggdryl/wasm` and `@yggdryl/site` directly in-process and seamlessly interoperating with `yggdryl-daemon` over HTTP/SSE, OpenAI `/v1`, MCP `/mcp`, and JSON-RPC.
2. **Domain-Owned `Base*` Traits & Unified Enums**:
   - Prefer crisp, cohesive domain names (`BaseURI` + `URI`, `BaseURL` + `URL`, `BaseURN` + `URN`, `BaseAwsCredentialProvider` + `AwsContext`, `BaseExpression` + `Expression`, `BaseTable` + `Table`, `BaseIcebergCatalog`, `BaseHardwareProbe` + `BasePlacementPlanner` + `TieredPlacementPlanner`, `BaseSpeculativeDrafter` + `PromptLookupDrafter`, `BaseEngine` + `Engine`, `BaseLlm` + `Llm`, `BaseAgent` + `Agent`, `BaseMcpServer` + `YggdrylMcpServer`).
   - Avoid detached dumping-ground `traits/` modules or side namespaces — every capability belongs directly to its canonical Yggdryl domain.
3. **Reuse & Enhance Centralized Core Abstractions First**:
   - Route all locators, `parents()` iterators, streamed `ls(recursive)`, `glob(pattern)`, and byte/mmap streams through `uri::{Scheme, BaseURI, URI, BaseURL, URL, BaseURN, URN}` and `aws::{Ari, Arn, Arl}`.
   - Route all AWS configuration, SigV4 signing, and credential resolution through the centralized, nanosecond-TTL-cached `aws::{AwsConfig, AwsContext, AwsCredentialManager, global_aws_context}` across S3, Bedrock, SageMaker, Glue, and Iceberg REST catalogs.
   - Route all string SQL/eval parsing, constant folding, zone-map pruning (`PruningVerdict`), Arrow `Schema`/`Field` metadata serialization, and streaming relational execution through `expr::{BaseExpression, Expression}` and `duckdb_ext::YggdrylDuckDb`.
   - Route structured file & folder datasets through `table::{BaseTable, Table}` across all 9 backends (`ArrowIpc`, `Iceberg`, `Dram`, `Parquet`, `Json`, `JsonLines`, `Csv`, `Tsv`, `Avro`) and all 6 generic write modes (`Append`, `Overwrite`, `OverwriteRange`, `AppendBy`, `MergeBy`, `ErrorIfExists`) with `BySelector`.
4. **Optimistic Error-Driven I/O (Minimize `exists()` & Metadata Round-Trips)**:
   - Prefer attempting reads/writes directly and handling `NotFound` errors to auto-create missing parent folders or tables rather than issuing preflight `exists()` or `HEAD`/stat calls.
   - Performing `ls(recursive)` on a single file yields a 1-element stream `[self]` if and only if the file exists (and an empty stream if missing).
5. **64-bit UTC Nanosecond Timestamps Project-Wide**:
   - Use signed 64-bit UTC nanosecond timestamps (`i64`, `TimeUnit::Nanosecond`, `monotonic_now_ns()`, Iceberg v3 `timestamptz_ns`, `_ns` column suffixes) consistently across tables, Iceberg v3, expressions, memory records, topology samples, ledger entries, `@A2A` wire frames, and TTL caches.
6. **Cross-Platform & Windows Mmap Safety**:
   - Always `drop(mapped)` (`MappedBytes`) or call `close_mmap()` immediately after decoding Arrow/GGUF batches and before any atomic rename, overwrite, or delete so Windows never holds active OS memory-map locks.

---

## 2. Workspace Layout

```text
/
├── .agents/rules/crate-organization.md
├── .gitattributes                 # Enforces LF on *.sh for cross-platform curl | sh compatibility
├── .github/workflows/
│   ├── pages.yml                  # Verifies /docs GitHub Pages build via Rust WASM + /node
│   └── release.yml                # Cross-platform Rust WASM + Node CLI + yggdryl-daemon release pipeline
├── AGENTS.md                      # Mandatory workspace & architecture rules
├── IMPLEMENTATION_GUIDELINES.md
├── README.md
├── install.ps1                    # Cross-platform Windows / PowerShell installer & uninstaller
├── install.sh                     # Cross-platform POSIX macOS / Linux / WSL installer & uninstaller
├── docs/                          # GitHub Pages Documentation & Client-Side Browser WASM Portal (main:/docs)
│   ├── README.md                  # Markdown documentation index
│   ├── content/                   # 12 canonical Markdown guides (01-getting-started .. 12-api-openai-mcp)
│   ├── assets/                    # Styles, search index, @yggdryl/wasm/browser & 3.8 MiB yggdryl_wasm.wasm.gz
│   └── *.html                     # Static documentation pages + playground.html + 404.html + sitemap.xml
├── node/                          # Dedicated Node.js workspace (`workspaces = ["wasm", "site", "cli"]`)
│   ├── package.json
│   ├── wasm/                      # `@yggdryl/wasm` — Optimized Rust WebAssembly built library for Node.js
│   │   ├── package.json
│   │   ├── scripts/sync-wasm.mjs  # Builds & stages `yggdryl_wasm.wasm` from `rust/wasm`
│   │   ├── wasm/                  # Staged release `yggdryl_wasm.wasm` binary
│   │   ├── src/                   # Zero-warning WASI preview1 shim, host hardware sync, zero-copy Node FS <-> WASM interop
│   │   └── tests/                 # Automated Vitest WebAssembly interop suite
│   ├── site/                      # `@yggdryl/site` — Interactive 7-Section Web Workbench & Hybrid WASM/Daemon Server
│   │   ├── package.json
│   │   ├── scripts/               # Static asset generator (`dist/public/{index.html,styles.css,app.js,favicon.svg}`)
│   │   ├── src/                   # Embedded asset store + Node HTTP/SSE/RPC/OpenAI/MCP workbench server
│   │   └── tests/                 # Live HTTP & 7-section Web Workbench Vitest integration suite
│   └── cli/                       # `yggdryl` — Built Node.js CLI & Multi-Section Interactive TUI package
│       ├── package.json           # Executable `"bin": { "yggdryl": "./dist/index.js" }` + `@yggdryl/wasm` + `@yggdryl/site`
│       ├── tsconfig.json
│       ├── src/
│       │   ├── index.ts           # Executable `yggdryl` entrypoint
│       │   ├── program.ts         # Modular Commander registrar with lazy runtime boundaries
│       │   ├── server/            # Hybrid `@yggdryl/wasm` in-process interop + `yggdryl-daemon` HTTP/SSE/RPC client
│       │   ├── commands/          # `status`, `serve`, `site`, `hardware`, `devices`, `memory`, `models`, `engine`, `agents`, `chat`/`ask`, `data`, `sql`, `iceberg`, `uri`, `ai-memory`, `dram`, `connections`, `hf`, `aws`, `mcp`, `config`, `doctor`, `docs`, `completion`
│       │   ├── lib/               # Terminal tables, residency/ledger bars, byte/context parsers, `--json` envelopes
│       │   └── tui/               # 6-section interactive Node TUI workbench
│       └── tests/                 # Automated Vitest CLI, TUI, edge-case & live WASM/daemon E2E test suites
└── rust/
    ├── Cargo.toml                 # Pure Cargo workspace manifest (`members = ["core", "daemon", "wasm"]`)
    ├── core/                      # Dual-target (`native` + `wasm32-wasip1`) core `yggdryl` library crate
    │   ├── Cargo.toml
    │   ├── src/                   # `error`, `config`, `aws`, `uri`, `media`, `compression`, `expr`, `duckdb_ext`, `table`, `iceberg`, `memory`, `hardware`, `hf`, `cache`, `source`, `model`, `llm`, `engine`, `agent`, `mcp`
    │   └── tests/                 # Isolated per-domain core integration tests (`<domain>_tests.rs`)
    ├── wasm/                      # Rust WebAssembly `cdylib` + `rlib` crate (`yggdryl-wasm`) wrapping `yggdryl` core
    │   ├── Cargo.toml
    │   ├── src/lib.rs             # Zero-copy linear-memory binary table/compression/header FFI & RPC dispatcher
    │   └── tests/wasm_tests.rs    # Isolated WebAssembly ABI & core interop tests
    └── daemon/                    # Headless Rust control-plane, OpenAI `/v1`, MCP `/mcp`, Web Site `GET /`, and JSON-RPC daemon (`yggdryl-daemon`)
        ├── Cargo.toml
        ├── build.rs               # Stages `duckdb.dll` alongside `yggdryl-daemon.exe` on Windows
        ├── src/
        └── tests/daemon_tests.rs
```

---

## 3. Testing & Release Standards

- **Per-Crate Isolated Domain Tests**: Every domain in `rust/core/src/` has an isolated integration test file in `rust/core/tests/`, WebAssembly C-ABI & binary table/model/URI interop are tested in `rust/wasm/tests/wasm_tests.rs`, and HTTP/OpenAI/MCP/RPC control-plane endpoints are tested in `rust/daemon/tests/daemon_tests.rs`.
- **Node WASM, Site, CLI & TUI Verification**: Inside `node/`, `npm run build`, `npm run typecheck`, `npm test` (Vitest across `@yggdryl/wasm`, `@yggdryl/site`, and `yggdryl` CLI), and `npm run pack:cli` verify both zero-daemon Rust WebAssembly execution, the 7-section Web Workbench site, and live `yggdryl-daemon` E2E interoperability.
- **Automated Releases**: Bumping `version` in `rust/Cargo.toml` on `main` triggers `.github/workflows/release.yml` to build `yggdryl_wasm.wasm`, `yggdryl-daemon`, `@yggdryl/wasm`, `@yggdryl/site`, and the `yggdryl` Node CLI package for macOS, Linux, and Windows.
