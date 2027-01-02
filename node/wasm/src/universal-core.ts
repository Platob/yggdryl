/**
 * Pure Universal JavaScript / TypeScript WebAssembly core for `@yggdryl/wasm`.
 *
 * Contains ZERO `node:*` imports, ZERO `Buffer` usage, and ZERO `process` references so the
 * compiled ES module (`dist/universal-core.js`) runs identically in static browsers
 * (`https://platob.github.io/yggdryl/`), Web Workers, Deno/Bun/Edge runtimes, and Node.js 20+
 * with zero bundler polyfills.
 */

export interface UniversalHostHardwareConfig {
  os: string;
  arch: string;
  cpu_brand: string;
  physical_cores: number;
  logical_cores: number;
  total_memory_bytes: number;
  available_memory_bytes: number;
  accelerator?: string;
  gpu_vram_bytes?: number | null;
  disk_name?: string;
  disk_mount?: string;
  disk_total_bytes?: number;
  disk_available_bytes?: number;
  disk_bandwidth_bytes_per_sec?: number;
}

export type BrowserHostHardwareConfig = UniversalHostHardwareConfig;

const GIB = 1024 * 1024 * 1024;

export interface HardwarePresetDescriptor {
  label: string;
  description: string;
  machineName: string;
  chipLabel: string;
  memoryLabel: string;
  diskLabel: string;
  config: UniversalHostHardwareConfig;
}

export const HARDWARE_SIMULATION_PRESETS: Record<string, HardwarePresetDescriptor> = {
  apple_m4_max_64g: {
    label: "16-inch MacBook Pro — Apple M4 Max (64 GB Unified + 378 GB Free SSD)",
    description: "Unified Metal VRAM/DRAM pool + 7.4 GB/s Apple Fabric NVMe SSD",
    machineName: "16-inch MacBook Pro",
    chipLabel: "Apple M4 Max",
    memoryLabel: "64 GB",
    diskLabel: "378 GB",
    config: {
      os: "macos",
      arch: "aarch64",
      cpu_brand: "Apple M4 Max",
      physical_cores: 16,
      logical_cores: 16,
      total_memory_bytes: 64 * GIB,
      available_memory_bytes: 56 * GIB,
      accelerator: "metal",
      gpu_vram_bytes: 48 * GIB,
      disk_name: "Apple Fabric SSD",
      disk_mount: "/",
      disk_total_bytes: 1024 * GIB,
      disk_available_bytes: 378 * GIB,
      disk_bandwidth_bytes_per_sec: Math.round(7.4 * GIB),
    },
  },
  rtx4090_workstation: {
    label: "Workstation — RTX 4090 (24 GB VRAM + 64 GB DDR5 + Gen4 NVMe)",
    description: "Discrete CUDA Tier 1 + DDR5 Tier 2 + 7.0 GB/s PCIe 4.0 NVMe Tier 3",
    machineName: "Linux Workstation",
    chipLabel: "RTX 4090 24G + Ryzen 9",
    memoryLabel: "24 GB VRAM + 64 GB",
    diskLabel: "1.4 TB",
    config: {
      os: "linux",
      arch: "x86_64",
      cpu_brand: "AMD Ryzen 9 9950X 16-Core Processor",
      physical_cores: 16,
      logical_cores: 32,
      total_memory_bytes: 64 * GIB,
      available_memory_bytes: 54 * GIB,
      accelerator: "cuda",
      gpu_vram_bytes: 24 * GIB,
      disk_name: "PCIe Gen4 NVMe",
      disk_mount: "/",
      disk_total_bytes: 2048 * GIB,
      disk_available_bytes: 1400 * GIB,
      disk_bandwidth_bytes_per_sec: Math.round(7.0 * GIB),
    },
  },
  apple_m4_max_128g: {
    label: "Mac Studio — Apple M4 Max (128 GB Unified Memory + 1.5 TB Free SSD)",
    description: "Unified Metal VRAM/DRAM pool without double-counting + Apple fabric NVMe",
    machineName: "Mac Studio",
    chipLabel: "Apple M4 Max",
    memoryLabel: "128 GB",
    diskLabel: "1.5 TB",
    config: {
      os: "macos",
      arch: "aarch64",
      cpu_brand: "Apple M4 Max (16-core CPU / 40-core GPU)",
      physical_cores: 16,
      logical_cores: 16,
      total_memory_bytes: 128 * GIB,
      available_memory_bytes: 108 * GIB,
      accelerator: "metal",
      gpu_vram_bytes: 96 * GIB,
      disk_name: "Apple Fabric SSD",
      disk_mount: "/",
      disk_total_bytes: 2048 * GIB,
      disk_available_bytes: 1500 * GIB,
      disk_bandwidth_bytes_per_sec: Math.round(7.4 * GIB),
    },
  },
  consumer_laptop_8g: {
    label: "Laptop — RTX 4060 Mobile (8 GB VRAM + 16 GB RAM + 640 GB SSD)",
    description: "Constrained edge 3-tier topology highlighting MoE expert streaming",
    machineName: "Creator Laptop",
    chipLabel: "RTX 4060 8G + Core Ultra 7",
    memoryLabel: "8 GB VRAM + 16 GB",
    diskLabel: "640 GB",
    config: {
      os: "windows",
      arch: "x86_64",
      cpu_brand: "Intel Core Ultra 7 155H",
      physical_cores: 8,
      logical_cores: 16,
      total_memory_bytes: 16 * GIB,
      available_memory_bytes: 11 * GIB,
      accelerator: "cuda",
      gpu_vram_bytes: 8 * GIB,
      disk_name: "NVMe M.2 SSD",
      disk_mount: "C:\\",
      disk_total_bytes: 1024 * GIB,
      disk_available_bytes: 640 * GIB,
      disk_bandwidth_bytes_per_sec: Math.round(3.5 * GIB),
    },
  },
  dual_h100_server: {
    label: "AI Node — Dual H100 (160 GB HBM3 + 512 GB DDR5 + Gen5 NVMe)",
    description: "Datacenter HBM3 Tier 1 + 12-channel DDR5 Tier 2 + 12.4 GB/s PCIe 5.0 NVMe",
    machineName: "2x H100 GPU Node",
    chipLabel: "Dual NVIDIA H100 + EPYC",
    memoryLabel: "160 GB HBM3 + 512 GB",
    diskLabel: "6.8 TB",
    config: {
      os: "linux",
      arch: "x86_64",
      cpu_brand: "AMD EPYC 9654 96-Core Processor",
      physical_cores: 96,
      logical_cores: 192,
      total_memory_bytes: 512 * GIB,
      available_memory_bytes: 460 * GIB,
      accelerator: "cuda",
      gpu_vram_bytes: 160 * GIB,
      disk_name: "Enterprise PCIe Gen5 NVMe",
      disk_mount: "/data",
      disk_total_bytes: 8192 * GIB,
      disk_available_bytes: 6800 * GIB,
      disk_bandwidth_bytes_per_sec: Math.round(12.4 * GIB),
    },
  },
};

export class UniversalWasmExecutionError extends Error {
  constructor(
    message: string,
    public readonly method?: string,
  ) {
    super(message);
    this.name = "UniversalWasmExecutionError";
  }
}

export const BrowserWasmExecutionError = UniversalWasmExecutionError;
export type BrowserWasmExecutionError = UniversalWasmExecutionError;

export const WasmExecutionError = UniversalWasmExecutionError;
export type WasmExecutionError = UniversalWasmExecutionError;

export interface RawYggdrylWasmExports {
  memory: WebAssembly.Memory;
  _initialize?: () => void;
  yggdryl_wasm_abi_version: () => number;
  yggdryl_wasm_alloc: (len: number) => number;
  yggdryl_wasm_dealloc: (ptr: number, len: number) => void;
  yggdryl_wasm_result_ptr: () => number;
  yggdryl_wasm_result_len: () => number;
  yggdryl_wasm_result_is_err: () => number;
  yggdryl_wasm_bytes_ptr: () => number;
  yggdryl_wasm_bytes_len: () => number;
  yggdryl_wasm_clear_buffers: () => void;
  yggdryl_wasm_configure_host: (jsonPtr: number, jsonLen: number) => number;
  yggdryl_wasm_rpc: (
    methodPtr: number,
    methodLen: number,
    paramsPtr: number,
    paramsLen: number,
  ) => number;
  yggdryl_wasm_read_table_bytes: (
    dataPtr: number,
    dataLen: number,
    optsPtr: number,
    optsLen: number,
  ) => number;
  yggdryl_wasm_write_table_bytes: (
    existingPtr: number,
    existingLen: number,
    optsPtr: number,
    optsLen: number,
  ) => number;
  yggdryl_wasm_convert_table_bytes: (
    srcPtr: number,
    srcLen: number,
    dstExistingPtr: number,
    dstExistingLen: number,
    optsPtr: number,
    optsLen: number,
  ) => number;
  yggdryl_wasm_schema_table_bytes: (
    dataPtr: number,
    dataLen: number,
    optsPtr: number,
    optsLen: number,
  ) => number;
  yggdryl_wasm_stats_table_bytes: (
    dataPtr: number,
    dataLen: number,
    optsPtr: number,
    optsLen: number,
  ) => number;
  yggdryl_wasm_compress_bytes: (
    dataPtr: number,
    dataLen: number,
    optsPtr: number,
    optsLen: number,
  ) => number;
  yggdryl_wasm_decompress_bytes: (
    dataPtr: number,
    dataLen: number,
    optsPtr: number,
    optsLen: number,
  ) => number;
  yggdryl_wasm_inspect_model_header: (
    dataPtr: number,
    dataLen: number,
    fmtPtr: number,
    fmtLen: number,
  ) => number;
}

export interface UniversalWasiContext {
  imports: WebAssembly.ModuleImports;
  readonly lastStderr: string;
  clearLogs(): void;
}

export type BrowserWasiContext = UniversalWasiContext;

export const PASSTHROUGH_ENV_PREFIXES = [
  "YGGDRYL_",
  "AWS_",
  "HF_",
  "HUGGING_FACE_",
  "CUDA_",
  "ROCR_",
  "HOME",
  "USERPROFILE",
  "NO_COLOR",
] as const;

export function filterPassthroughEnv(
  env: Record<string, string | undefined> = {},
): Record<string, string> {
  const filtered: Record<string, string> = {};
  for (const [key, val] of Object.entries(env)) {
    if (val === undefined) continue;
    if (PASSTHROUGH_ENV_PREFIXES.some((p) => key === p || key.startsWith(p))) {
      filtered[key] = val;
    }
  }
  return filtered;
}

const ERRNO_SUCCESS = 0;
const ERRNO_BADF = 8;
const ERRNO_INVAL = 28;
const ERRNO_NOSYS = 52;
const CLOCKID_REALTIME = 0;
const FILETYPE_CHARACTER_DEVICE = 2;

function fillUniversalCryptoRandom(target: Uint8Array): void {
  const cryptoObj = globalThis.crypto;
  if (cryptoObj && typeof cryptoObj.getRandomValues === "function") {
    // Web Crypto enforces max 65536 bytes per getRandomValues invocation.
    for (let offset = 0; offset < target.byteLength; offset += 65536) {
      const end = Math.min(offset + 65536, target.byteLength);
      cryptoObj.getRandomValues(target.subarray(offset, end));
    }
    return;
  }
  for (let i = 0; i < target.byteLength; i++) {
    target[i] = Math.floor(Math.random() * 256);
  }
}

function universalMonotonicNowNs(): bigint {
  const perfNowMs =
    typeof globalThis.performance !== "undefined" && typeof globalThis.performance.now === "function"
      ? globalThis.performance.now()
      : Date.now();
  return BigInt(Math.max(0, Math.floor(perfNowMs * 1_000_000)));
}

/**
 * Pure universal JavaScript `wasi_snapshot_preview1` host table for `wasm32-wasip1` reactor `cdylib`s.
 * Uses `globalThis.crypto.getRandomValues` and `performance.now()` with zero `node:*` dependencies.
 */
export function createUniversalWasiPreview1Imports(
  getMemory: () => WebAssembly.Memory,
  envVars: Record<string, string | undefined> = {},
): UniversalWasiContext {
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  const envEntries: Uint8Array[] = [];
  for (const [k, v] of Object.entries(envVars)) {
    if (v !== undefined) {
      envEntries.push(encoder.encode(`${k}=${v}\0`));
    }
  }
  const originMonoNs = universalMonotonicNowNs();
  let stderrBuf = "";

  const view = () => new DataView(getMemory().buffer);
  const bytes = () => new Uint8Array(getMemory().buffer);

  const baseHandlers: Record<string, (...args: Array<number | bigint>) => number> = {
    args_sizes_get(argcPtr, argvBufSizePtr): number {
      const dv = view();
      dv.setUint32(Number(argcPtr), 0, true);
      dv.setUint32(Number(argvBufSizePtr), 0, true);
      return ERRNO_SUCCESS;
    },
    args_get(): number {
      return ERRNO_SUCCESS;
    },
    environ_sizes_get(countPtr, bufSizePtr): number {
      const dv = view();
      let total = 0;
      for (const e of envEntries) total += e.byteLength;
      dv.setUint32(Number(countPtr), envEntries.length, true);
      dv.setUint32(Number(bufSizePtr), total, true);
      return ERRNO_SUCCESS;
    },
    environ_get(environPtr, environBufPtr): number {
      const dv = view();
      const mem = bytes();
      let ptrOffset = Number(environPtr);
      let bufOffset = Number(environBufPtr);
      for (const entry of envEntries) {
        dv.setUint32(ptrOffset, bufOffset, true);
        ptrOffset += 4;
        mem.set(entry, bufOffset);
        bufOffset += entry.byteLength;
      }
      return ERRNO_SUCCESS;
    },
    clock_res_get(_clockId, resolutionPtr): number {
      view().setBigUint64(Number(resolutionPtr), 1n, true);
      return ERRNO_SUCCESS;
    },
    clock_time_get(clockId, arg1, arg2): number {
      const ptr = typeof arg2 === "number" ? arg2 : Number(arg1);
      const cid = Number(clockId);
      const elapsedNs = universalMonotonicNowNs() - originMonoNs;
      const nowNs =
        cid === CLOCKID_REALTIME
          ? BigInt(Date.now()) * 1_000_000n + (elapsedNs % 1_000_000n)
          : elapsedNs;
      view().setBigUint64(ptr, nowNs >= 0n ? nowNs : 0n, true);
      return ERRNO_SUCCESS;
    },
    random_get(bufPtr, bufLen): number {
      const ptr = Number(bufPtr);
      const len = Number(bufLen);
      if (len > 0) {
        fillUniversalCryptoRandom(bytes().subarray(ptr, ptr + len));
      }
      return ERRNO_SUCCESS;
    },
    fd_fdstat_get(fd, statPtr): number {
      const nfd = Number(fd);
      const ptr = Number(statPtr);
      if (nfd === 0 || nfd === 1 || nfd === 2) {
        bytes().fill(0, ptr, ptr + 24);
        view().setUint8(ptr, FILETYPE_CHARACTER_DEVICE);
        return ERRNO_SUCCESS;
      }
      return ERRNO_BADF;
    },
    fd_prestat_get(): number {
      return ERRNO_BADF;
    },
    fd_prestat_dir_name(): number {
      return ERRNO_BADF;
    },
    fd_write(fd, iovsPtr, iovsLen, nwrittenPtr): number {
      const nfd = Number(fd);
      if (nfd !== 1 && nfd !== 2) return ERRNO_BADF;
      const dv = view();
      const mem = bytes();
      const baseIov = Number(iovsPtr);
      const count = Number(iovsLen);
      let total = 0;
      for (let i = 0; i < count; i++) {
        const ptr = dv.getUint32(baseIov + i * 8, true);
        const len = dv.getUint32(baseIov + i * 8 + 4, true);
        if (len > 0) {
          if (nfd === 2) {
            stderrBuf += decoder.decode(mem.subarray(ptr, ptr + len), { stream: true });
            if (stderrBuf.length > 16384) stderrBuf = stderrBuf.slice(-8192);
          }
          total += len;
        }
      }
      dv.setUint32(Number(nwrittenPtr), total, true);
      return ERRNO_SUCCESS;
    },
    fd_read(_fd, _iovsPtr, _iovsLen, nreadPtr): number {
      view().setUint32(Number(nreadPtr), 0, true);
      return ERRNO_SUCCESS;
    },
    fd_close(): number {
      return ERRNO_BADF;
    },
    fd_seek(): number {
      return ERRNO_BADF;
    },
    sched_yield(): number {
      return ERRNO_SUCCESS;
    },
    poll_oneoff(_inPtr, _outPtr, _nsubs, neventsPtr): number {
      if (neventsPtr !== undefined) {
        view().setUint32(Number(neventsPtr), 0, true);
      }
      return ERRNO_INVAL;
    },
    proc_exit(code): never {
      throw new Error(`yggdryl-wasm invoked proc_exit(${String(code)}): ${stderrBuf.trim()}`);
    },
  };

  const imports = new Proxy(baseHandlers, {
    get(target, prop) {
      if (typeof prop === "string" && prop in target) {
        return target[prop];
      }
      return () => ERRNO_NOSYS;
    },
  }) as unknown as WebAssembly.ModuleImports;

  return {
    imports,
    get lastStderr() {
      return stderrBuf;
    },
    clearLogs() {
      stderrBuf = "";
    },
  };
}

export interface VirtualFileMetadata {
  name: string;
  format: string;
  compression: string | null;
  byteLength: number;
  updatedAtIso: string;
}

export function parseVirtualFileTarget(fileName: string): {
  format: string;
  compression: "gzip" | "zstd" | "lz4" | null;
} {
  let lower = (fileName.split("#")[0]?.split("?")[0] ?? fileName).trim().toLowerCase();
  let compression: "gzip" | "zstd" | "lz4" | null = null;
  if (lower.endsWith(".gz") || lower.endsWith(".gzip")) {
    compression = "gzip";
    lower = lower.replace(/\.(gzip|gz)$/, "");
  } else if (lower.endsWith(".zst") || lower.endsWith(".zstd")) {
    compression = "zstd";
    lower = lower.replace(/\.(zstd|zst)$/, "");
  } else if (lower.endsWith(".lz4")) {
    compression = "lz4";
    lower = lower.replace(/\.lz4$/, "");
  }

  if (lower.endsWith(".parquet") || lower.endsWith(".pq")) return { format: "parquet", compression };
  if (lower.endsWith(".arrow") || lower.endsWith(".ipc") || lower.endsWith(".feather")) {
    return { format: "arrow", compression };
  }
  if (lower.endsWith(".avro")) return { format: "avro", compression };
  if (lower.endsWith(".xlsx") || lower.endsWith(".xlsm") || lower.endsWith(".xls")) {
    return { format: "excel", compression };
  }
  if (lower.endsWith(".jsonl") || lower.endsWith(".ndjson")) return { format: "jsonl", compression };
  if (lower.endsWith(".json")) return { format: "json", compression };
  if (lower.endsWith(".csv")) return { format: "csv", compression };
  if (lower.endsWith(".tsv")) return { format: "tsv", compression };
  return { format: "parquet", compression };
}

/**
 * Unified zero-copy WebAssembly C-ABI runtime shared across Browser, Edge, and Node.js.
 */
export class YggdrylUniversalWasmCore {
  protected readonly encoder = new TextEncoder();
  protected readonly decoder = new TextDecoder();
  private readonly vfsStore = new Map<string, { bytes: Uint8Array; updatedAtIso: string }>();

  constructor(
    protected readonly exports: RawYggdrylWasmExports,
    protected readonly wasiCtx: UniversalWasiContext,
  ) {}

  abiVersion(): number {
    return this.exports.yggdryl_wasm_abi_version();
  }

  protected withAllocatedBytes<T>(data: Uint8Array, fn: (ptr: number, len: number) => T): T {
    const len = data.byteLength;
    if (len === 0) return fn(0, 0);
    const ptr = this.exports.yggdryl_wasm_alloc(len);
    try {
      new Uint8Array(this.exports.memory.buffer, ptr, len).set(data);
      return fn(ptr, len);
    } finally {
      this.exports.yggdryl_wasm_dealloc(ptr, len);
    }
  }

  protected withAllocatedUtf8<T>(text: string, fn: (ptr: number, len: number) => T): T {
    return this.withAllocatedBytes(this.encoder.encode(text), fn);
  }

  protected readJsonResult<T>(code: number, method?: string): T {
    const ptr = this.exports.yggdryl_wasm_result_ptr();
    const len = this.exports.yggdryl_wasm_result_len();
    const isErr = code !== 0 || this.exports.yggdryl_wasm_result_is_err() !== 0;
    const text =
      len > 0 ? this.decoder.decode(new Uint8Array(this.exports.memory.buffer, ptr, len)) : "";

    if (isErr) {
      this.exports.yggdryl_wasm_clear_buffers();
      let message = text || this.wasiCtx.lastStderr.trim() || "Unknown WASM error";
      if (text.startsWith("{")) {
        try {
          const parsed = JSON.parse(text) as { error?: string | { message?: string } };
          if (typeof parsed.error === "string") message = parsed.error;
          else if (parsed.error?.message) message = parsed.error.message;
        } catch {
          // retain raw text
        }
      }
      throw new UniversalWasmExecutionError(message, method);
    }

    this.exports.yggdryl_wasm_clear_buffers();
    return (text ? JSON.parse(text) : {}) as T;
  }

  protected readBinaryAndJsonResult<T = Record<string, unknown>>(
    code: number,
    method?: string,
  ): { data: Uint8Array; report: T } {
    const resPtr = this.exports.yggdryl_wasm_result_ptr();
    const resLen = this.exports.yggdryl_wasm_result_len();
    const isErr = code !== 0 || this.exports.yggdryl_wasm_result_is_err() !== 0;

    if (isErr) {
      const errText =
        resLen > 0
          ? this.decoder.decode(new Uint8Array(this.exports.memory.buffer, resPtr, resLen))
          : "";
      this.exports.yggdryl_wasm_clear_buffers();
      throw new UniversalWasmExecutionError(
        errText || this.wasiCtx.lastStderr.trim() || "Unknown WASM binary error",
        method,
      );
    }

    const jsonText =
      resLen > 0
        ? this.decoder.decode(new Uint8Array(this.exports.memory.buffer, resPtr, resLen))
        : "{}";
    const bPtr = this.exports.yggdryl_wasm_bytes_ptr();
    const bLen = this.exports.yggdryl_wasm_bytes_len();
    const outBytes =
      bLen > 0 ? new Uint8Array(this.exports.memory.buffer, bPtr, bLen).slice() : new Uint8Array(0);
    this.exports.yggdryl_wasm_clear_buffers();
    return {
      data: outBytes,
      report: JSON.parse(jsonText) as T,
    };
  }

  configureHost(config: UniversalHostHardwareConfig): Record<string, unknown> {
    const payload = JSON.stringify(config);
    const code = this.withAllocatedUtf8(payload, (ptr, len) =>
      this.exports.yggdryl_wasm_configure_host(ptr, len),
    );
    return this.readJsonResult<Record<string, unknown>>(code, "configure_host");
  }

  applyHardwarePreset(presetId: string): Record<string, unknown> {
    const preset = HARDWARE_SIMULATION_PRESETS[presetId];
    if (!preset) {
      throw new UniversalWasmExecutionError(
        `Unknown hardware preset "${presetId}". Available: ${Object.keys(HARDWARE_SIMULATION_PRESETS).join(", ")}`,
        "applyHardwarePreset",
      );
    }
    return this.configureHost(preset.config);
  }

  rpc<T = Record<string, unknown>>(method: string, params: Record<string, unknown> = {}): T {
    const paramsJson = JSON.stringify(params);
    const code = this.withAllocatedUtf8(method, (mPtr, mLen) =>
      this.withAllocatedUtf8(paramsJson, (pPtr, pLen) =>
        this.exports.yggdryl_wasm_rpc(mPtr, mLen, pPtr, pLen),
      ),
    );
    return this.readJsonResult<T>(code, method);
  }

  inspectUri(uri: string): Record<string, unknown> {
    return this.rpc("uri.inspect", { uri });
  }

  parseExpression(expr: string): Record<string, unknown> {
    return this.rpc("expr.parse", { expr });
  }

  evaluateSql(
    query: string,
    rowsOrOptions?: Array<Record<string, unknown>> | Record<string, unknown>,
  ): Record<string, unknown> {
    const params = Array.isArray(rowsOrOptions)
      ? { query, rows: rowsOrOptions }
      : { query, ...(rowsOrOptions ?? {}) };
    return this.rpc("expr.eval", params);
  }

  uuidV7(): string {
    return this.rpc<{ uuid: string }>("uuid.v7", {}).uuid;
  }

  nowNs(): string | number {
    return this.rpc<{ now_ns: string | number }>("time.now_ns", {}).now_ns;
  }

  readTableBytes(data: Uint8Array, options: Record<string, unknown> = {}): Record<string, unknown> {
    const optsJson = JSON.stringify(options);
    const code = this.withAllocatedBytes(data, (dPtr, dLen) =>
      this.withAllocatedUtf8(optsJson, (oPtr, oLen) =>
        this.exports.yggdryl_wasm_read_table_bytes(dPtr, dLen, oPtr, oLen),
      ),
    );
    return this.readJsonResult<Record<string, unknown>>(code, "read_table_bytes");
  }

  writeTableBytes(
    existingBytes: Uint8Array | null | undefined,
    options: Record<string, unknown>,
  ): { data: Uint8Array; report: Record<string, unknown> } {
    const existing = existingBytes ?? new Uint8Array(0);
    const optsJson = JSON.stringify(options);
    const code = this.withAllocatedBytes(existing, (ePtr, eLen) =>
      this.withAllocatedUtf8(optsJson, (oPtr, oLen) =>
        this.exports.yggdryl_wasm_write_table_bytes(ePtr, eLen, oPtr, oLen),
      ),
    );
    return this.readBinaryAndJsonResult(code, "write_table_bytes");
  }

  convertTableBytes(
    sourceBytes: Uint8Array,
    targetExistingBytes: Uint8Array | null | undefined,
    options: Record<string, unknown> = {},
  ): { data: Uint8Array; report: Record<string, unknown> } {
    const existing = targetExistingBytes ?? new Uint8Array(0);
    const optsJson = JSON.stringify(options);
    const code = this.withAllocatedBytes(sourceBytes, (sPtr, sLen) =>
      this.withAllocatedBytes(existing, (dPtr, dLen) =>
        this.withAllocatedUtf8(optsJson, (oPtr, oLen) =>
          this.exports.yggdryl_wasm_convert_table_bytes(sPtr, sLen, dPtr, dLen, oPtr, oLen),
        ),
      ),
    );
    return this.readBinaryAndJsonResult(code, "convert_table_bytes");
  }

  inferTableSchemaBytes(
    data: Uint8Array,
    options: Record<string, unknown> = {},
  ): Record<string, unknown> {
    const optsJson = JSON.stringify(options);
    const code = this.withAllocatedBytes(data, (dPtr, dLen) =>
      this.withAllocatedUtf8(optsJson, (oPtr, oLen) =>
        this.exports.yggdryl_wasm_schema_table_bytes(dPtr, dLen, oPtr, oLen),
      ),
    );
    return this.readJsonResult<Record<string, unknown>>(code, "schema_table_bytes");
  }

  tableStatsBytes(
    data: Uint8Array,
    options: Record<string, unknown> = {},
  ): Record<string, unknown> {
    const optsJson = JSON.stringify(options);
    const code = this.withAllocatedBytes(data, (dPtr, dLen) =>
      this.withAllocatedUtf8(optsJson, (oPtr, oLen) =>
        this.exports.yggdryl_wasm_stats_table_bytes(dPtr, dLen, oPtr, oLen),
      ),
    );
    return this.readJsonResult<Record<string, unknown>>(code, "stats_table_bytes");
  }

  compressBytes(
    data: Uint8Array,
    options: { codec?: string; level?: string } = {},
  ): { data: Uint8Array; report: Record<string, unknown> } {
    const optsJson = JSON.stringify(options);
    const code = this.withAllocatedBytes(data, (dPtr, dLen) =>
      this.withAllocatedUtf8(optsJson, (oPtr, oLen) =>
        this.exports.yggdryl_wasm_compress_bytes(dPtr, dLen, oPtr, oLen),
      ),
    );
    return this.readBinaryAndJsonResult(code, "compress_bytes");
  }

  decompressBytes(
    data: Uint8Array,
    options: { codec?: string } = {},
  ): { data: Uint8Array; report: Record<string, unknown> } {
    const optsJson = JSON.stringify(options);
    const code = this.withAllocatedBytes(data, (dPtr, dLen) =>
      this.withAllocatedUtf8(optsJson, (oPtr, oLen) =>
        this.exports.yggdryl_wasm_decompress_bytes(dPtr, dLen, oPtr, oLen),
      ),
    );
    return this.readBinaryAndJsonResult(code, "decompress_bytes");
  }

  inspectModelHeaderBytes(data: Uint8Array, format = "auto"): Record<string, unknown> {
    const code = this.withAllocatedBytes(data, (dPtr, dLen) =>
      this.withAllocatedUtf8(format, (fPtr, fLen) =>
        this.exports.yggdryl_wasm_inspect_model_header(dPtr, dLen, fPtr, fLen),
      ),
    );
    return this.readJsonResult<Record<string, unknown>>(code, "inspect_model_header");
  }

  // ---------------------------------------------------------------------------
  // In-Memory Virtual File System (`vfs`) for Universal Multi-Step Table I/O
  // ---------------------------------------------------------------------------

  private decodeStoredTableBytes(fileName: string): {
    rawTableBytes: Uint8Array | null;
    format: string;
    compression: "gzip" | "zstd" | "lz4" | null;
  } {
    const { format, compression } = parseVirtualFileTarget(fileName);
    const entry = this.vfsStore.get(fileName);
    if (!entry || entry.bytes.byteLength === 0) {
      return { rawTableBytes: null, format, compression };
    }
    if (!compression) {
      return { rawTableBytes: entry.bytes, format, compression };
    }
    const { data } = this.decompressBytes(entry.bytes, { codec: compression });
    return { rawTableBytes: data, format, compression };
  }

  private encodeStoredTableBytes(
    fileName: string,
    rawTableBytes: Uint8Array,
  ): { storedBytes: Uint8Array; format: string; compression: "gzip" | "zstd" | "lz4" | null } {
    const { format, compression } = parseVirtualFileTarget(fileName);
    if (!compression) {
      return { storedBytes: rawTableBytes, format, compression: null };
    }
    const { data } = this.compressBytes(rawTableBytes, { codec: compression });
    return { storedBytes: data, format, compression };
  }

  vfsList(): VirtualFileMetadata[] {
    const out: VirtualFileMetadata[] = [];
    for (const [name, entry] of this.vfsStore.entries()) {
      const { format, compression } = parseVirtualFileTarget(name);
      out.push({
        name,
        format,
        compression,
        byteLength: entry.bytes.byteLength,
        updatedAtIso: entry.updatedAtIso,
      });
    }
    return out.sort((a, b) => a.name.localeCompare(b.name));
  }

  vfsGet(fileName: string): Uint8Array | null {
    return this.vfsStore.get(fileName)?.bytes ?? null;
  }

  vfsSet(fileName: string, bytes: Uint8Array): void {
    this.vfsStore.set(fileName, {
      bytes: bytes.slice(),
      updatedAtIso: new Date().toISOString(),
    });
  }

  vfsDelete(fileName: string): boolean {
    return this.vfsStore.delete(fileName);
  }

  vfsClear(): void {
    this.vfsStore.clear();
  }

  vfsWriteTable(
    fileName: string,
    rows: Array<Record<string, unknown>>,
    options: Record<string, unknown> = {},
  ): Record<string, unknown> {
    const { rawTableBytes, format, compression } = this.decodeStoredTableBytes(fileName);
    const { data, report } = this.writeTableBytes(rawTableBytes, {
      format,
      ...options,
      rows,
    });
    const { storedBytes } = this.encodeStoredTableBytes(fileName, data);
    this.vfsSet(fileName, storedBytes);
    return {
      ...report,
      file: fileName,
      format,
      compression,
      stored_bytes: storedBytes.byteLength,
    };
  }

  vfsReadTable(fileName: string, options: Record<string, unknown> = {}): Record<string, unknown> {
    const { rawTableBytes, format } = this.decodeStoredTableBytes(fileName);
    if (!rawTableBytes || rawTableBytes.byteLength === 0) {
      return { rows: [], row_count: 0, columns: [], file: fileName, exists: false };
    }
    const res = this.readTableBytes(rawTableBytes, { format, ...options });
    return { ...res, file: fileName, exists: true };
  }

  vfsConvertTable(
    sourceFile: string,
    targetFile: string,
    options: Record<string, unknown> = {},
  ): Record<string, unknown> {
    const src = this.decodeStoredTableBytes(sourceFile);
    if (!src.rawTableBytes) {
      throw new UniversalWasmExecutionError(
        `Virtual source file "${sourceFile}" does not exist`,
        "vfsConvertTable",
      );
    }
    const dst = this.decodeStoredTableBytes(targetFile);
    const { data, report } = this.convertTableBytes(src.rawTableBytes, dst.rawTableBytes, {
      src_format: src.format,
      dst_format: dst.format,
      ...options,
    });
    const { storedBytes } = this.encodeStoredTableBytes(targetFile, data);
    this.vfsSet(targetFile, storedBytes);
    return {
      ...report,
      source_file: sourceFile,
      target_file: targetFile,
      target_format: dst.format,
      target_compression: dst.compression,
      stored_bytes: storedBytes.byteLength,
    };
  }

  vfsSchema(fileName: string): Record<string, unknown> {
    const { rawTableBytes, format } = this.decodeStoredTableBytes(fileName);
    if (!rawTableBytes) {
      throw new UniversalWasmExecutionError(`Virtual file "${fileName}" not found`, "vfsSchema");
    }
    return this.inferTableSchemaBytes(rawTableBytes, { format });
  }

  vfsStats(fileName: string): Record<string, unknown> {
    const { rawTableBytes, format } = this.decodeStoredTableBytes(fileName);
    if (!rawTableBytes) {
      throw new UniversalWasmExecutionError(`Virtual file "${fileName}" not found`, "vfsStats");
    }
    return this.tableStatsBytes(rawTableBytes, { format });
  }
}

export async function unwrapWasmOrGzipBytes(
  source: BufferSource,
): Promise<Uint8Array<ArrayBuffer>> {
  const rawView =
    source instanceof ArrayBuffer
      ? new Uint8Array(source)
      : new Uint8Array(source.buffer, source.byteOffset, source.byteLength);

  // 1. Standard WebAssembly magic (`\0asm` = 0x00 0x61 0x73 0x6d)
  if (
    rawView.byteLength >= 4 &&
    rawView[0] === 0x00 &&
    rawView[1] === 0x61 &&
    rawView[2] === 0x73 &&
    rawView[3] === 0x6d
  ) {
    const copy = new Uint8Array(rawView.byteLength);
    copy.set(rawView);
    return copy;
  }

  // 2. Gzip magic (`0x1f 0x8b`) — decompress via Web standard DecompressionStream("gzip")
  if (rawView.byteLength >= 2 && rawView[0] === 0x1f && rawView[1] === 0x8b) {
    if (typeof globalThis.DecompressionStream !== "function") {
      throw new UniversalWasmExecutionError(
        "Environment lacks Web DecompressionStream('gzip') required to unpack .wasm.gz",
        "loadYggdrylUniversalWasm",
      );
    }
    const blobBytes = new Uint8Array(rawView.byteLength);
    blobBytes.set(rawView);
    const stream = new Blob([blobBytes]).stream().pipeThrough(new DecompressionStream("gzip"));
    const ab = await new Response(stream).arrayBuffer();
    return new Uint8Array(ab);
  }

  const copy = new Uint8Array(rawView.byteLength);
  copy.set(rawView);
  return copy;
}

export function instantiateYggdrylUniversalWasmSync(
  source: BufferSource | WebAssembly.Module,
  options?: {
    env?: Record<string, string | undefined>;
    hardwarePreset?: string;
    hardwareConfig?: UniversalHostHardwareConfig;
  },
): { exports: RawYggdrylWasmExports; wasiCtx: UniversalWasiContext; core: YggdrylUniversalWasmCore } {
  const mod = source instanceof WebAssembly.Module ? source : new WebAssembly.Module(source);
  let instanceRef: WebAssembly.Instance | null = null;
  const wasiCtx = createUniversalWasiPreview1Imports(() => {
    if (!instanceRef) {
      throw new Error("WebAssembly memory accessed before instantiation");
    }
    return (instanceRef.exports as unknown as RawYggdrylWasmExports).memory;
  }, options?.env);

  const instance = new WebAssembly.Instance(mod, {
    wasi_snapshot_preview1: wasiCtx.imports,
  });
  instanceRef = instance;

  const raw = instance.exports as unknown as RawYggdrylWasmExports;
  if (typeof raw._initialize === "function") {
    raw._initialize();
  }

  const core = new YggdrylUniversalWasmCore(raw, wasiCtx);
  if (options?.hardwareConfig) {
    core.configureHost(options.hardwareConfig);
  } else if (options?.hardwarePreset && HARDWARE_SIMULATION_PRESETS[options.hardwarePreset]) {
    core.applyHardwarePreset(options.hardwarePreset);
  }
  return { exports: raw, wasiCtx, core };
}

export async function loadYggdrylUniversalWasm(
  source: string | URL | BufferSource | WebAssembly.Module,
  options?: {
    env?: Record<string, string | undefined>;
    hardwarePreset?: string;
    hardwareConfig?: UniversalHostHardwareConfig;
  },
): Promise<YggdrylUniversalWasmCore> {
  let instanceRef: WebAssembly.Instance | null = null;
  const wasiCtx = createUniversalWasiPreview1Imports(() => {
    if (!instanceRef) {
      throw new Error("WebAssembly memory accessed before instantiation");
    }
    return (instanceRef.exports as unknown as RawYggdrylWasmExports).memory;
  }, options?.env);

  const importObject: WebAssembly.Imports = {
    wasi_snapshot_preview1: wasiCtx.imports,
  };

  let instance: WebAssembly.Instance;
  if (source instanceof WebAssembly.Module) {
    instance = await WebAssembly.instantiate(source, importObject);
  } else if (typeof source === "string" || source instanceof URL) {
    const urlStr = source.toString();
    const resp = await fetch(urlStr);
    if (!resp.ok) {
      throw new UniversalWasmExecutionError(
        `Failed to fetch WebAssembly bundle from ${urlStr} (HTTP ${resp.status})`,
        "loadYggdrylUniversalWasm",
      );
    }
    const isGzipUrl = /\.gz(?:$|\?)/i.test(urlStr);
    if (!isGzipUrl && typeof WebAssembly.instantiateStreaming === "function") {
      try {
        const streamed = await WebAssembly.instantiateStreaming(resp.clone(), importObject);
        instance = streamed.instance;
      } catch {
        const unpacked = await unwrapWasmOrGzipBytes(await resp.arrayBuffer());
        const compiled = await WebAssembly.instantiate(unpacked, importObject);
        instance = compiled.instance;
      }
    } else {
      const unpacked = await unwrapWasmOrGzipBytes(await resp.arrayBuffer());
      const compiled = await WebAssembly.instantiate(unpacked, importObject);
      instance = compiled.instance;
    }
  } else {
    const unpacked = await unwrapWasmOrGzipBytes(source);
    const compiled = await WebAssembly.instantiate(unpacked, importObject);
    instance = compiled.instance;
  }

  instanceRef = instance;
  const raw = instance.exports as unknown as RawYggdrylWasmExports;
  if (typeof raw._initialize === "function") {
    raw._initialize();
  }

  const runtime = new YggdrylUniversalWasmCore(raw, wasiCtx);
  if (options?.hardwareConfig) {
    runtime.configureHost(options.hardwareConfig);
  } else {
    const presetKey = options?.hardwarePreset ?? "rtx4090_workstation";
    if (HARDWARE_SIMULATION_PRESETS[presetKey]) {
      runtime.applyHardwarePreset(presetKey);
    }
  }
  return runtime;
}
