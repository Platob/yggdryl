# Node.js & Rust WebAssembly Interop (`/node` <-> `/rust`)

Yggdryl isolates all Node.js, browser WebAssembly, interactive Web Workbench, and GitHub Pages tooling inside the root **`/node`** workspace (`node/package.json`), backed directly by **`rust/core`** (`yggdryl`) compiled to **`wasm32-wasip1`** via **`rust/wasm`** (`yggdryl-wasm`).

---

## 1. `/node` Workspace Package Architecture

| Package | Path | Exports | Purpose |
| :--- | :--- | :--- | :--- |
| **`@yggdryl/wasm`** | `node/wasm` | `@yggdryl/wasm`, `@yggdryl/wasm/browser`, `@yggdryl/wasm/wasm` | Zero-warning pure-TS WASI preview1 host table (Node + Browser), live Node `os` hardware probe sync, zero-copy linear-memory binary table/compression/header FFI, and in-browser virtual file store (`vfs`) |
| **`@yggdryl/site`** | `node/site` | `@yggdryl/site` | 7-Section Interactive Web Workbench server (`startYggdrylSiteServer`), GitHub Pages Markdown/HTML static site compiler (`buildGithubPagesDocs`), and local Pages preview server (`startDocsPreviewServer`) |
| **`yggdryl`** | `node/cli` | `bin: yggdryl` (`./dist/index.js`) | Built, publishable Node.js CLI package (`npm pack`) & 6-section interactive Terminal TUI importing `@yggdryl/wasm` and `@yggdryl/site` directly |

```mermaid
flowchart TB
  subgraph Rust["/rust Cargo Workspace"]
    Core["rust/core (yggdryl — native + wasm32-wasip1)"]
    WasmCrate["rust/wasm (yggdryl-wasm cdylib — 19 C-ABI exports)"]
    Daemon["rust/daemon (yggdryl-daemon HTTP /v1 /mcp /rpc)"]
    Core --> WasmCrate
    Core --> Daemon
  end

  subgraph Node["/node npm Workspace"]
    NodeWasm["node/wasm (@yggdryl/wasm + @yggdryl/wasm/browser)"]
    NodeSite["node/site (@yggdryl/site Workbench + Docs Builder)"]
    NodeCli["node/cli (yggdryl Built CLI + 6-Tab TUI)"]
    WasmCrate -->|"yggdryl_wasm.wasm"| NodeWasm
    NodeWasm --> NodeSite
    NodeWasm --> NodeCli
    NodeSite --> NodeCli
  end

  subgraph Pages["/docs GitHub Pages (main branch)"]
    StaticDocs["docs/*.html + docs/content/*.md"]
    BrowserPlay["docs/playground.html (100% Client-Side Rust WASM)"]
    NodeCli -->|"yggdryl docs build"| StaticDocs
    NodeWasm -->|"wasm-browser.js + yggdryl_wasm.wasm.gz"| BrowserPlay
  end
```

---

## 2. Why Pure-TypeScript `wasi_snapshot_preview1` (Zero `ExperimentalWarning`)?

Node.js's built-in `node:wasi` module prints an unavoidable `ExperimentalWarning: WASI is an experimental feature` to `stderr` on CLI startup, polluting `--json` pipelines and terminal UX—and `node:wasi` cannot run inside web browsers on GitHub Pages.

`@yggdryl/wasm` solves both problems simultaneously with two tiny, zero-dependency TypeScript WASI preview1 host tables:
- **Node Host (`node/wasm/src/wasi-shim.ts`)**: Uses `node:crypto` (`randomFillSync`) + `process.hrtime.bigint()` 64-bit nanosecond clocks + filtered `YGGDRYL_*`/`AWS_*`/`HF_*` environment passthrough.
- **Browser / Isomorphic Host (`node/wasm/src/browser.ts`)**: Uses Web Crypto `crypto.getRandomValues` (chunked cleanly in `64 KiB` blocks) + `performance.now()` nanosecond clocks, allowing the **exact same `yggdryl_wasm.wasm` binary** to run unmodified inside Chrome, Firefox, Safari, Edge, and Node.js!

---

## 3. The 19 Zero-Copy C-ABI Exports (`rust/wasm/src/lib.rs`)

Instead of serializing multi-megabyte Parquet, Arrow IPC, or Avro files as slow base64 strings inside JSON, `yggdryl-wasm` exposes linear-memory byte buffers directly:

| C-ABI Export | Signature | Role |
| :--- | :--- | :--- |
| `yggdryl_wasm_abi_version` | `() -> u32` | Returns ABI version (`1`) |
| `yggdryl_wasm_alloc` / `dealloc` | `(len) -> *mut u8` / `(ptr, len)` | Linear-memory guest heap allocation for zero-copy `Uint8Array.set(...)` input transfer |
| `yggdryl_wasm_result_ptr` / `len` / `is_err` | `() -> *const u8` / `usize` / `u32` | Reads structured JSON report or error diagnostic directly from guest memory |
| `yggdryl_wasm_bytes_ptr` / `len` | `() -> *const u8` / `usize` | Reads binary output payload (`.parquet`, `.arrow`, `.avro`, `.zst`, `.gz`, `.lz4`) directly as a `Uint8Array` view |
| `yggdryl_wasm_clear_buffers` | `()` | Releases thread-local result & binary output buffers immediately after host read |
| `yggdryl_wasm_configure_host` | `(json_ptr, json_len) -> u32` | Injects live Node `os` or simulated browser 3-tier hardware telemetry into `EngineSupervisor` |
| `yggdryl_wasm_rpc` | `(m_ptr, m_len, p_ptr, p_len) -> u32` | Dispatches 40+ control-plane RPC methods (`models.*`, `hardware.*`, `engine.*`, `iceberg.*`, `uri.*`, `expr.*`, `mcp.*`) |
| `yggdryl_wasm_read_table_bytes` | `(d_ptr, d_len, o_ptr, o_len) -> u32` | Streams Arrow 60 projection, SQL filter & `BySelector` read over raw format bytes |
| `yggdryl_wasm_write_table_bytes` | `(e_ptr, e_len, o_ptr, o_len) -> u32` | Executes all 6 `WriteMode`s (`Append`, `Overwrite`, `OverwriteRange`, `AppendBy`, `MergeBy`, `ErrorIfExists`) returning updated binary table bytes |
| `yggdryl_wasm_convert_table_bytes` | `(s_ptr, s_len, d_ptr, d_len, o_ptr, o_len) -> u32` | Transcodes/upserts between any pair of the 9 formats in linear memory |
| `yggdryl_wasm_schema_table_bytes` / `stats_table_bytes` | `(d_ptr, d_len, o_ptr, o_len) -> u32` | Infers Arrow schema & computes row/column/byte statistics |
| `yggdryl_wasm_compress_bytes` / `decompress_bytes` | `(d_ptr, d_len, o_ptr, o_len) -> u32` | Parallel-ready Gzip, Zstd, LZ4, Deflate & magic-byte Auto codec |
| `yggdryl_wasm_inspect_model_header` | `(d_ptr, d_len, f_ptr, f_len) -> u32` | Parses `.gguf` and `.safetensors` tensor & tokenizer headers from the leading file slice |

---

## 4. Programmatic Usage in Node.js (`@yggdryl/wasm`)

```typescript
import { getWasmCore, tryWriteTableViaWasm, tryReadTableViaWasm } from "@yggdryl/wasm";

// 1. Direct in-memory C-ABI usage
const wasm = getWasmCore();
const { data: parquetBytes, report } = wasm.writeTableBytes(null, {
  format: "parquet",
  mode: "overwrite",
  rows: [
    { id: 1, service: "gateway", latency_ns: 450_000 },
    { id: 2, service: "planner", latency_ns: 920_000 },
  ],
});
console.log("Wrote Parquet bytes:", parquetBytes.byteLength, report);

// 2. Direct Node filesystem zero-daemon table helpers
tryWriteTableViaWasm("./local_metrics.parquet", [
  { id: 1, latency_ns: 390_000 }, // partial-column upsert retains service="gateway"
], { mode: "merge_by", by: ["id"] });

const rows = tryReadTableViaWasm("./local_metrics.parquet", { where: "latency_ns < 500000" });
console.log(rows);
```
