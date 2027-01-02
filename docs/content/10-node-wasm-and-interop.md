# Pure Universal JavaScript & Rust WebAssembly Interop (`/node` <-> `/rust`)

Yggdryl isolates all JavaScript/TypeScript WebAssembly runtimes, static browser UI modules, Web Workbench servers, and CLI tooling inside the root **`/node`** workspace (`node/package.json`), backed directly by **`rust/core`** (`yggdryl`) compiled to **`wasm32-wasip1`** via **`rust/wasm`** (`yggdryl-wasm`).

Every shared library in `/node` exposes **100% pure universal ES modules**—containing **zero `node:*` imports, zero `Buffer` usage, and zero direct `process` references**—so the exact same compiled `.js` artifacts execute directly inside static GitHub Pages browsers (`https://platob.github.io/yggdryl/`), Web Workers, Edge runtimes, and Node.js 20+ with **zero bundler polyfills**.

---

## 1. `/node` Workspace Package & Subpath Export Architecture

| Package | Subpath Export | Environment | `node:*` Imports | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| **`@yggdryl/wasm`** | `@yggdryl/wasm/universal` | Browser, Workers, Edge, Node 20+ | **Zero** | `YggdrylUniversalWasmCore`, `createUniversalWasiPreview1Imports`, `loadYggdrylUniversalWasm`, C-ABI linear-memory FFI, in-memory `vfs`, and 3-tier `HARDWARE_SIMULATION_PRESETS` |
| **`@yggdryl/wasm`** | `@yggdryl/wasm/browser` | Browser, Static GitHub Pages, Node 20+ | **Zero** | Browser-friendly aliases (`YggdrylBrowserWasm`, `loadYggdrylBrowserWasm`) re-exporting `universal-core.js` with zero duplication |
| **`@yggdryl/wasm`** | `@yggdryl/wasm` (`.`) | Node.js 20+ | Node FS/OS thin layer | Extends `YggdrylUniversalWasmCore` with synchronous `.wasm` disk loading (`YggdrylWasmCore.loadSync`), live `os` hardware probing, and `Uint8Array` local file bridges |
| **`@yggdryl/site`** | `@yggdryl/site/universal` (`./browser`) | Browser, Static Pages, Node 20+ | **Zero** | Universal GFM `compileMarkdownToHtml`, `APP_WORKBENCH_CSS`/`JS`, `prerenderAppModelsHtml` (with `☁️ AWS Bedrock & SageMaker` badges), `DOC_CHAPTERS`, and `BUILTIN_MCP_TOOLS` |
| **`@yggdryl/site`** | `@yggdryl/site` (`.`) | Node.js 20+ | Node HTTP/FS builder | Re-exports `./universal` plus `startYggdrylSiteServer`, `buildGithubPagesDocs`, and `startDocsPreviewServer` |
| **`yggdryl`** | `bin: yggdryl` (`node/cli`) | Node.js 20+ CLI & TUI | Node CLI runtime | Publishable CLI (`yggdryl fs`, `yggdryl table`, `yggdryl sql`, `yggdryl aws`, `yggdryl models`) & 6-section interactive Terminal TUI |

```mermaid
flowchart TB
  subgraph Rust["/rust Cargo Workspace"]
    Core["rust/core (yggdryl — native + wasm32-wasip1)"]
    WasmCrate["rust/wasm (yggdryl-wasm cdylib — 19 C-ABI exports)"]
    Daemon["rust/daemon (yggdryl-daemon HTTP /v1 /mcp /rpc)"]
    Core --> WasmCrate
    Core --> Daemon
  end

  subgraph Universal["Pure Universal JS Modules (Zero node:* / Buffer / process)"]
    UnivWasm["@yggdryl/wasm/universal + /browser"]
    UnivSite["@yggdryl/site/universal + /browser"]
    WasmCrate -->|"yggdryl_wasm.wasm (.gz)"| UnivWasm
  end

  subgraph Node["Node.js Thin Host Adapters"]
    NodeWasm["@yggdryl/wasm (Node FS/OS thin wrapper)"]
    NodeSite["@yggdryl/site (Site & Docs HTTP servers)"]
    NodeCli["yggdryl CLI + 6-Section TUI (node/cli)"]
    UnivWasm --> NodeWasm
    UnivSite --> NodeSite
    NodeWasm --> NodeSite
    NodeWasm --> NodeCli
    NodeSite --> NodeCli
  end

  subgraph Pages["Static GitHub Pages (https://platob.github.io/yggdryl/)"]
    BrowserApp["docs/index.html + docs/playground.html"]
    UnivWasm -->|"universal-core.js + wasm-browser.js"| BrowserApp
    UnivSite -->|"app-workbench.js + docs.js"| BrowserApp
  end
```

---

## 2. Pure Universal `wasi_snapshot_preview1` (`createUniversalWasiPreview1Imports`)

Node.js's built-in `node:wasi` prints an unavoidable `ExperimentalWarning: WASI is an experimental feature` to `stderr` (breaking clean `--json` pipelines) and cannot execute inside static browser pages.

`@yggdryl/wasm/universal` implements a single, unified, zero-dependency `wasi_snapshot_preview1` host table (`node/wasm/src/universal-core.ts`) shared identically by both browser and Node.js runtimes:
- **CSPRNG Entropy**: Uses standard `globalThis.crypto.getRandomValues` (automatically chunked in `64 KiB` slices per Web Crypto spec).
- **64-Bit Nanosecond Clocks**: Combines `Date.now()` wall-clock epoch time with `globalThis.performance.now()` monotonic sub-millisecond precision to supply 64-bit UTC nanosecond timestamps (`i64` / `BigUint64`) across `CLOCKID_REALTIME` and `CLOCKID_MONOTONIC`.
- **Automatic `.wasm.gz` Streaming Decompression**: `loadYggdrylUniversalWasm` transparently unpacks `yggdryl_wasm.wasm.gz` client-side via Web standard `DecompressionStream("gzip")` or streams uncompressed `.wasm` modules via `WebAssembly.instantiateStreaming`.

---

## 3. The 19 Zero-Copy C-ABI Exports (`rust/wasm/src/lib.rs`)

Instead of base64-encoding multi-megabyte Parquet, Arrow IPC, or Avro payloads inside JSON strings, `YggdrylUniversalWasmCore` exchanges raw `Uint8Array` views directly across WebAssembly linear memory:

| C-ABI Export | Signature | Role |
| :--- | :--- | :--- |
| `yggdryl_wasm_abi_version` | `() -> u32` | Returns ABI version (`1`) |
| `yggdryl_wasm_alloc` / `dealloc` | `(len) -> *mut u8` / `(ptr, len)` | Guest heap allocation for zero-copy `Uint8Array.set(...)` input transfer |
| `yggdryl_wasm_result_ptr` / `len` / `is_err` | `() -> *const u8` / `usize` / `u32` | Reads structured JSON report or error diagnostic directly from guest memory |
| `yggdryl_wasm_bytes_ptr` / `len` | `() -> *const u8` / `usize` | Reads binary output payload (`.parquet`, `.arrow`, `.avro`, `.gz`, `.lz4`) directly as a `Uint8Array` slice |
| `yggdryl_wasm_clear_buffers` | `()` | Releases guest result & binary buffers immediately after host read |
| `yggdryl_wasm_configure_host` | `(json_ptr, json_len) -> u32` | Injects live Node `os` or simulated browser 3-tier hardware telemetry into `EngineSupervisor` |
| `yggdryl_wasm_rpc` | `(m_ptr, m_len, p_ptr, p_len) -> u32` | Dispatches control-plane RPC methods (`models.*`, `hardware.*`, `engine.*`, `table.*`, `fs.*`, `iceberg.*`, `uri.*`, `expr.*`) |
| `yggdryl_wasm_read_table_bytes` | `(d_ptr, d_len, o_ptr, o_len) -> u32` | Streams Arrow 60 projection, SQL filter & `BySelector` read over raw format bytes |
| `yggdryl_wasm_write_table_bytes` | `(e_ptr, e_len, o_ptr, o_len) -> u32` | Executes all 6 `WriteMode`s (`Append`, `Overwrite`, `OverwriteRange`, `AppendBy`, `MergeBy`, `ErrorIfExists`) |
| `yggdryl_wasm_convert_table_bytes` | `(s_ptr, s_len, d_ptr, d_len, o_ptr, o_len) -> u32` | Transcodes/upserts between tabular formats directly in linear memory |
| `yggdryl_wasm_schema_table_bytes` / `stats_table_bytes` | `(d_ptr, d_len, o_ptr, o_len) -> u32` | Infers `< 65 KB` compacted Arrow schema & computes column zone-map statistics |
| `yggdryl_wasm_compress_bytes` / `decompress_bytes` | `(d_ptr, d_len, o_ptr, o_len) -> u32` | Pure-Rust Gzip, LZ4, Deflate & magic-byte Auto codec |
| `yggdryl_wasm_inspect_model_header` | `(d_ptr, d_len, f_ptr, f_len) -> u32` | Parses `.gguf` and `.safetensors` tensor & tokenizer headers from a leading `Uint8Array` file slice |

---

## 4. Programmatic Usage Across Static Browsers & Node.js

### Static Browser / Edge / Universal ES Module (`@yggdryl/wasm/universal` & `@yggdryl/site/universal`)

```typescript
import {
  HARDWARE_SIMULATION_PRESETS,
  loadYggdrylUniversalWasm,
} from "@yggdryl/wasm/universal";
import {
  BUILTIN_MCP_TOOLS,
  DOC_CHAPTERS,
  compileMarkdownToHtml,
} from "@yggdryl/site/universal";

// Works directly in <script type="module"> on GitHub Pages AND in Node.js 20+:
const wasm = await loadYggdrylUniversalWasm("./assets/yggdryl_wasm.wasm.gz", {
  hardwarePreset: "apple_m4_max_64g",
});

console.log("UUIDv7:", wasm.uuidV7(), "Chapters:", DOC_CHAPTERS.length, "MCP Tools:", BUILTIN_MCP_TOOLS.length);

wasm.vfsWriteTable("metrics.parquet", [
  { id: 1, service: "gateway", latency_ns: 450_000 },
  { id: 2, service: "planner", latency_ns: 920_000 },
], { mode: "overwrite" });

const rendered = compileMarkdownToHtml("# Live Report\n\n> [!TIP]\n> Compiled with zero `node:*` imports!");
console.log(wasm.vfsReadTable("metrics.parquet"), rendered.html);
```

### Node.js Synchronous Host & Zero-Daemon File Helpers (`@yggdryl/wasm`)

```typescript
import { getWasmCore, tryWriteTableViaWasm, tryReadTableViaWasm } from "@yggdryl/wasm";

const wasm = getWasmCore();

await tryWriteTableViaWasm(wasm, {
  uri: "./local_metrics.parquet",
  mode: "merge-by",
  by: "id",
  rows: [{ id: 1, latency_ns: 390_000 }],
});

const res = await tryReadTableViaWasm(wasm, {
  uri: "./local_metrics.parquet",
  where: "latency_ns < 500000",
});
console.log(res?.rows);
```
