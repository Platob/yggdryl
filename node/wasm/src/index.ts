import { existsSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { collectNodeHostHardware, type WasmHostHardwareConfig } from "./host-hardware.js";
import {
  UniversalWasmExecutionError,
  WasmExecutionError,
  YggdrylUniversalWasmCore,
  filterPassthroughEnv,
  type RawYggdrylWasmExports,
  type UniversalWasiContext,
} from "./universal-core.js";
import { createWasiPreview1Imports } from "./wasi-shim.js";

export * from "./universal-core.js";
export {
  collectNodeHostHardware,
  type WasmHostHardwareConfig,
} from "./host-hardware.js";
export {
  createWasiPreview1Imports,
  type WasiPreview1Context,
} from "./wasi-shim.js";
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

export { UniversalWasmExecutionError, WasmExecutionError };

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
 * In-process Node.js WebAssembly runtime extending `YggdrylUniversalWasmCore`
 * with synchronous `.wasm` binary loading and host hardware synchronization.
 */
export class YggdrylWasmCore extends YggdrylUniversalWasmCore {
  private constructor(
    exports: RawYggdrylWasmExports,
    wasiCtx: UniversalWasiContext,
    public readonly wasmPath: string,
  ) {
    super(exports, wasiCtx);
  }

  static loadSync(options?: {
    wasmPath?: string;
    env?: NodeJS.ProcessEnv;
    cwd?: string;
    syncHardware?: boolean;
  }): YggdrylWasmCore {
    const env = options?.env ?? process.env;
    const wasmPath = options?.wasmPath ?? resolveWasmBinaryPath(env);
    const rawBuf = readFileSync(wasmPath);
    const wasmBytes = new Uint8Array(rawBuf.buffer, rawBuf.byteOffset, rawBuf.byteLength);
    const mod = new WebAssembly.Module(wasmBytes);

    let instanceRef: WebAssembly.Instance | null = null;
    const wasiCtx = createWasiPreview1Imports(() => {
      if (!instanceRef) {
        throw new Error("WebAssembly memory accessed before instantiation");
      }
      return (instanceRef.exports as unknown as RawYggdrylWasmExports).memory;
    }, filterPassthroughEnv(env));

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

  syncHostHardware(config?: WasmHostHardwareConfig): Record<string, unknown> {
    return this.configureHost(config ?? collectNodeHostHardware());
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
