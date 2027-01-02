import { existsSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { collectNodeHostHardware, type WasmHostHardwareConfig } from "./host-hardware.js";
import { createWasiPreview1Imports, type WasiPreview1Context } from "./wasi-shim.js";

export {
  collectNodeHostHardware,
  type WasmHostHardwareConfig,
} from "./host-hardware.js";
export {
  classifyWasmStorageUri,
  inspectLocalModelHeaderViaWasm,
  isSingleFileTableCandidate,
  tryCompressViaWasm,
  tryConvertTableViaWasm,
  tryDecompressViaWasm,
  tryReadTableViaWasm,
  trySchemaTableViaWasm,
  tryStatsTableViaWasm,
  tryWriteTableViaWasm,
  type ResolvedLocalTarget,
} from "./node-fs-interop.js";

export class WasmExecutionError extends Error {
  constructor(
    message: string,
    public readonly method?: string,
  ) {
    super(message);
    this.name = "WasmExecutionError";
  }
}

interface RawYggdrylWasmExports {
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

export function resolveWasmBinaryPath(env: NodeJS.ProcessEnv = process.env): string {
  const custom = env["YGGDRYL_WASM_PATH"]?.trim();
  if (custom && existsSync(custom)) {
    return custom;
  }

  const here = path.dirname(fileURLToPath(import.meta.url));
  const pkgStaged = path.resolve(here, "..", "wasm", "yggdryl_wasm.wasm");
  if (existsSync(pkgStaged)) {
    return pkgStaged;
  }

  const repoRoot = path.resolve(here, "..", "..", "..");
  const releaseTarget = path.join(
    repoRoot,
    "rust",
    "target",
    "wasm32-wasip1",
    "release",
    "yggdryl_wasm.wasm",
  );
  if (existsSync(releaseTarget)) {
    return releaseTarget;
  }

  const debugTarget = path.join(
    repoRoot,
    "rust",
    "target",
    "wasm32-wasip1",
    "debug",
    "yggdryl_wasm.wasm",
  );
  if (existsSync(debugTarget)) {
    return debugTarget;
  }

  return pkgStaged;
}

/**
 * In-process Rust WebAssembly runtime wrapping `yggdryl` (`rust/core` + `rust/wasm`).
 */
export class YggdrylWasmCore {
  private readonly encoder = new TextEncoder();
  private readonly decoder = new TextDecoder();

  private constructor(
    private readonly exports: RawYggdrylWasmExports,
    private readonly wasiCtx: WasiPreview1Context,
    public readonly wasmPath: string,
  ) {}

  static loadSync(options?: {
    wasmPath?: string;
    env?: NodeJS.ProcessEnv;
    cwd?: string;
    syncHardware?: boolean;
  }): YggdrylWasmCore {
    const env = options?.env ?? process.env;
    const wasmPath = options?.wasmPath ?? resolveWasmBinaryPath(env);
    const wasmBytes = readFileSync(wasmPath);
    const mod = new WebAssembly.Module(wasmBytes);

    let instanceRef: WebAssembly.Instance | null = null;
    const wasiCtx = createWasiPreview1Imports(() => {
      if (!instanceRef) {
        throw new Error("WebAssembly memory accessed before instantiation");
      }
      return (instanceRef.exports as unknown as RawYggdrylWasmExports).memory;
    }, env);

    const instance = new WebAssembly.Instance(mod, {
      wasi_snapshot_preview1: wasiCtx.imports,
    });
    instanceRef = instance;

    const raw = instance.exports as unknown as RawYggdrylWasmExports;
    if (typeof raw._initialize === "function") {
      raw._initialize();
    }

    const core = new YggdrylWasmCore(raw, wasiCtx, wasmPath);
    if (options?.syncHardware !== false) {
      core.syncHostHardware(collectNodeHostHardware(env, options?.cwd ?? process.cwd()));
    }
    return core;
  }

  abiVersion(): number {
    return this.exports.yggdryl_wasm_abi_version();
  }

  private withAllocatedBytes<T>(data: Uint8Array, fn: (ptr: number, len: number) => T): T {
    const len = data.byteLength;
    if (len === 0) {
      return fn(0, 0);
    }
    const ptr = this.exports.yggdryl_wasm_alloc(len);
    try {
      new Uint8Array(this.exports.memory.buffer, ptr, len).set(data);
      return fn(ptr, len);
    } finally {
      this.exports.yggdryl_wasm_dealloc(ptr, len);
    }
  }

  private withAllocatedUtf8<T>(text: string, fn: (ptr: number, len: number) => T): T {
    return this.withAllocatedBytes(this.encoder.encode(text), fn);
  }

  private readJsonResult<T>(code: number, contextMethod?: string): T {
    const ptr = this.exports.yggdryl_wasm_result_ptr();
    const len = this.exports.yggdryl_wasm_result_len();
    const isErr = code !== 0 || this.exports.yggdryl_wasm_result_is_err() !== 0;
    const text =
      len > 0
        ? this.decoder.decode(new Uint8Array(this.exports.memory.buffer, ptr, len))
        : "";

    if (isErr) {
      this.exports.yggdryl_wasm_clear_buffers();
      let message = text || this.wasiCtx.lastStderr.trim() || "Unknown WASM error";
      if (text.startsWith("{")) {
        try {
          const parsed = JSON.parse(text) as { error?: string | { message?: string } };
          if (typeof parsed.error === "string") message = parsed.error;
          else if (parsed.error?.message) message = parsed.error.message;
        } catch {
          // Keep raw text
        }
      }
      throw new WasmExecutionError(message, contextMethod);
    }

    this.exports.yggdryl_wasm_clear_buffers();
    return (text ? JSON.parse(text) : {}) as T;
  }

  private readBinaryAndJsonResult<T = Record<string, unknown>>(
    code: number,
    contextMethod?: string,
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
      throw new WasmExecutionError(
        errText || this.wasiCtx.lastStderr.trim() || "Unknown WASM binary execution error",
        contextMethod,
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

  syncHostHardware(config?: WasmHostHardwareConfig): Record<string, unknown> {
    const payload = JSON.stringify(config ?? collectNodeHostHardware());
    const code = this.withAllocatedUtf8(payload, (ptr, len) =>
      this.exports.yggdryl_wasm_configure_host(ptr, len),
    );
    return this.readJsonResult<Record<string, unknown>>(code, "configure_host");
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
    const res = this.rpc<{ uuid: string }>("uuid.v7", {});
    return res.uuid;
  }

  nowNs(): string | number {
    const res = this.rpc<{ now_ns: string | number }>("time.now_ns", {});
    return res.now_ns;
  }

  readTableBytes(
    data: Uint8Array,
    options: Record<string, unknown> = {},
  ): Record<string, unknown> {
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

  inspectModelHeaderBytes(
    data: Uint8Array,
    format = "auto",
  ): Record<string, unknown> {
    const code = this.withAllocatedBytes(data, (dPtr, dLen) =>
      this.withAllocatedUtf8(format, (fPtr, fLen) =>
        this.exports.yggdryl_wasm_inspect_model_header(dPtr, dLen, fPtr, fLen),
      ),
    );
    return this.readJsonResult<Record<string, unknown>>(code, "inspect_model_header");
  }
}

let cachedWasmCore: YggdrylWasmCore | null = null;

export function getWasmCore(env: NodeJS.ProcessEnv = process.env): YggdrylWasmCore {
  if (!cachedWasmCore) {
    cachedWasmCore = YggdrylWasmCore.loadSync({ env });
  }
  return cachedWasmCore;
}

export function tryGetWasmCore(env: NodeJS.ProcessEnv = process.env): YggdrylWasmCore | null {
  try {
    return getWasmCore(env);
  } catch {
    return null;
  }
}
