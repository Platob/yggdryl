# Yggdryl Documentation & Interactive WebAssembly Portal

Welcome to the official **Yggdryl** documentation root (`docs/`), published directly by GitHub Pages from the `/docs` folder on the `main` branch (`docs/.nojekyll`).

This folder serves both as:
1. **Browseable GitHub Markdown Documentation** (`docs/content/*.md`) covering Yggdryl's 3-tier AI inference engine, crash-proof `MemoryLedger`, RFC 9562 UUIDv7 `@A2A` agents, universal 9-format `BaseTable` Data I/O (`Append`, `Overwrite`, `OverwriteRange`, `AppendBy`, `MergeBy`, `ErrorIfExists` + `BySelector`), DuckDB 2.0 SQL, Apache Iceberg v3, URI/AWS SigV4 abstractions, and Rust <-> Node.js WebAssembly interop.
2. **Branch-Published GitHub Pages Documentation & Live Browser WebAssembly Workbench** (`docs/index.html`, `docs/*.html`, `docs/playground.html`, `docs/assets/yggdryl_wasm.wasm.gz`), compiled directly by the `/node` workspace (`@yggdryl/wasm`, `@yggdryl/site`, and `yggdryl` CLI).

---

## Documentation Chapters

| # | Guide | HTML Page | Topics Covered |
| :- | :--- | :--- | :--- |
| **01** | [Getting Started & Installation](./content/01-getting-started.md) | [`getting-started.html`](./getting-started.html) | Workspace layout (`/rust` + `/node`), zero-daemon WASM vs `yggdryl-daemon`, quick-start commands |
| **02** | [Core Architecture & `Base*` Traits](./content/02-architecture.md) | [`architecture.html`](./architecture.html) | Per-crate isolation, domain-owned `Base*` traits & unified enums, optimistic I/O, 64-bit nanosecond timestamps |
| **03** | [3-Tier Hardware & Model Placement](./content/03-hardware-and-placement.md) | [`hardware-and-placement.html`](./hardware-and-placement.html) | `DeviceTopology` (`DeviceVram`, `HostRam`, `VolumeSsd`), `TieredPlacementPlanner`, quant-ladder ranking, MoE streaming |
| **04** | [Adaptive Engine & `MemoryLedger`](./content/04-engine-and-memory-ledger.md) | [`engine-and-memory-ledger.html`](./engine-and-memory-ledger.html) | `Committed` vs `Cache` accounting, `seconds_saved_per_byte`, 7-step transactional admission, `PromptLookupDrafter`, `SelfImprover` |
| **05** | [UUIDv7 Agents & Recursive `@A2A`](./content/05-agents-and-a2a.md) | [`agents-and-a2a.html`](./agents-and-a2a.html) | `agent://` locators, nested specialist hierarchy, `MoeRouter`, `SelfCritic`, 34-column Arrow memory & GGUF consolidation |
| **06** | [Universal 9-Format Data I/O & 6 Write Modes](./content/06-universal-data-io.md) | [`universal-data-io.html`](./universal-data-io.html) | Parquet, Arrow IPC, Iceberg v3, DRAM, Avro, JSON, JSONL, CSV, TSV + `BySelector` (`merge-by`, `append-by`, `overwrite-range`) |
| **07** | [DuckDB 2.0 SQL & Vectorized Expressions](./content/07-duckdb-sql-and-expressions.md) | [`duckdb-sql-and-expressions.html`](./duckdb-sql-and-expressions.html) | `BaseExpression`, constant folding, zone-map `PruningVerdict`, multi-URI `--bind` joins, streaming `--out` export |
| **08** | [Apache Iceberg v3 (`format-version: 3`)](./content/08-apache-iceberg-v3.md) | [`apache-iceberg-v3.html`](./apache-iceberg-v3.html) | `timestamptz_ns`, binary `Variant`, roaring `DeletionVector` (`delete-where`), partition transforms, branches, tags, compaction |
| **09** | [URI / URL / URN, AWS SigV4 & Cloud](./content/09-uri-aws-and-cloud.md) | [`uri-aws-and-cloud.html`](./uri-aws-and-cloud.html) | `BaseURI`/`URI`, `Ari`/`Arn`/`Arl`, `MediaType`, streamed `ls`/`glob`, nanosecond-TTL `AwsContext` & Hugging Face Hub |
| **10** | [Node.js & Rust WebAssembly Interop](./content/10-node-wasm-and-interop.md) | [`node-wasm-and-interop.html`](./node-wasm-and-interop.html) | `@yggdryl/wasm`, `@yggdryl/wasm/browser`, `@yggdryl/site`, `yggdryl` CLI, pure-TS WASI preview1 shim, 19 C-ABI exports |
| **11** | [CLI, Terminal TUI & Web Site Reference](./content/11-cli-tui-and-site-reference.md) | [`cli-reference.html`](./cli-reference.html) | Auto-generated 29-command CLI reference, 6-section TUI (`yggdryl tui`), 7-section Web Workbench (`yggdryl site`) |
| **12** | [OpenAI `/v1`, MCP `/mcp` & Coding Harnesses](./content/12-api-openai-mcp-and-connections.md) | [`api-openai-mcp.html`](./api-openai-mcp.html) | OpenAI SSE `/v1/chat/completions`, 12 built-in MCP tools, JSON-RPC `/rpc`, Claude Code / Cursor / OpenCode / Codex connections |
| **Lab** | **Interactive Browser WASM Playground** | [`playground.html`](./playground.html) | Run live 3-tier placement, 9-format Data I/O (`merge-by`), Iceberg v3 `mem://`, SQL expressions & URI parsing in-browser |

---

## Rebuilding & Previewing `/docs` Locally

All static documentation pages, live data snapshots, and the compact `3.8 MiB` `yggdryl_wasm.wasm.gz` browser engine in `docs/` are generated directly by the `/node` project implementations:

```bash
# Build static HTML docs + live @yggdryl/wasm snapshots + yggdryl_wasm.wasm.gz into ./docs
npm --prefix node run build:docs

# Launch local GitHub Pages preview server at http://127.0.0.1:41119
npm --prefix node run serve:docs
# or via the CLI directly:
node ./node/cli/dist/index.js docs serve --open
```
