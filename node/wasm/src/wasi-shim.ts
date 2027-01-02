import { randomFillSync } from "node:crypto";

const ERRNO_SUCCESS = 0;
const ERRNO_BADF = 8;
const ERRNO_INVAL = 28;
const ERRNO_NOSYS = 52;

const CLOCKID_REALTIME = 0;
const CLOCKID_MONOTONIC = 1;

const FILETYPE_CHARACTER_DEVICE = 2;

const PASSTHROUGH_ENV_PREFIXES = [
  "YGGDRYL_",
  "AWS_",
  "HF_",
  "HUGGING_FACE_",
  "CUDA_",
  "ROCR_",
  "HOME",
  "USERPROFILE",
  "NO_COLOR",
];

function collectFilteredEnvBytes(env: NodeJS.ProcessEnv): Uint8Array[] {
  const encoder = new TextEncoder();
  const entries: Uint8Array[] = [];
  for (const [key, val] of Object.entries(env)) {
    if (val === undefined) continue;
    if (PASSTHROUGH_ENV_PREFIXES.some((p) => key === p || key.startsWith(p))) {
      entries.push(encoder.encode(`${key}=${val}\0`));
    }
  }
  return entries;
}

export interface WasiPreview1Context {
  imports: WebAssembly.ModuleImports;
  readonly lastStderr: string;
  clearLogs(): void;
}

/**
 * Pure-TypeScript `wasi_snapshot_preview1` host table for Rust `wasm32-wasip1` reactor `cdylib`s.
 * Avoids Node's `node:wasi` `ExperimentalWarning` on stderr while providing full CSPRNG entropy,
 * 64-bit nanosecond wall-clock & monotonic timestamps, environment variables, and stdio capture.
 */
export function createWasiPreview1Imports(
  getMemory: () => WebAssembly.Memory,
  env: NodeJS.ProcessEnv = process.env,
): WasiPreview1Context {
  const decoder = new TextDecoder();
  const envEntries = collectFilteredEnvBytes(env);
  const monotonicOriginNs = process.hrtime.bigint();
  let stderrBuf = "";

  const view = () => new DataView(getMemory().buffer);
  const bytes = () => new Uint8Array(getMemory().buffer);

  const baseHandlers: Record<string, (...args: number[]) => number> = {
    args_sizes_get(argcPtr: number, argvBufSizePtr: number): number {
      const dv = view();
      dv.setUint32(argcPtr, 0, true);
      dv.setUint32(argvBufSizePtr, 0, true);
      return ERRNO_SUCCESS;
    },

    args_get(): number {
      return ERRNO_SUCCESS;
    },

    environ_sizes_get(countPtr: number, bufSizePtr: number): number {
      const dv = view();
      let totalBytes = 0;
      for (const e of envEntries) totalBytes += e.byteLength;
      dv.setUint32(countPtr, envEntries.length, true);
      dv.setUint32(bufSizePtr, totalBytes, true);
      return ERRNO_SUCCESS;
    },

    environ_get(environPtr: number, environBufPtr: number): number {
      const dv = view();
      const mem = bytes();
      let ptrOffset = environPtr;
      let bufOffset = environBufPtr;
      for (const entry of envEntries) {
        dv.setUint32(ptrOffset, bufOffset, true);
        ptrOffset += 4;
        mem.set(entry, bufOffset);
        bufOffset += entry.byteLength;
      }
      return ERRNO_SUCCESS;
    },

    clock_res_get(_clockId: number, resolutionPtr: number): number {
      const dv = view();
      dv.setBigUint64(resolutionPtr, 1n, true);
      return ERRNO_SUCCESS;
    },

    clock_time_get(clockId: number, _precisionLo: number, timePtr: number): number {
      // Note: WASI preview1 `precision` is i64; in JS WebAssembly BigInt ABI, i64 parameters arrive as BigInt!
      // Handle both (clockId, precisionBigInt, timePtr) -> 3 args!
      const ptr = typeof timePtr === "number" ? timePtr : (_precisionLo as unknown as number);
      const dv = view();
      let nowNs: bigint;
      if (clockId === CLOCKID_REALTIME) {
        nowNs = BigInt(Date.now()) * 1_000_000n + ((process.hrtime.bigint() - monotonicOriginNs) % 1_000_000n);
      } else if (clockId === CLOCKID_MONOTONIC) {
        nowNs = process.hrtime.bigint() - monotonicOriginNs;
      } else {
        nowNs = process.hrtime.bigint() - monotonicOriginNs;
      }
      dv.setBigUint64(ptr, nowNs >= 0n ? nowNs : 0n, true);
      return ERRNO_SUCCESS;
    },

    random_get(bufPtr: number, bufLen: number): number {
      if (bufLen > 0) {
        const slice = bytes().subarray(bufPtr, bufPtr + bufLen);
        randomFillSync(slice);
      }
      return ERRNO_SUCCESS;
    },

    fd_fdstat_get(fd: number, statPtr: number): number {
      if (fd === 0 || fd === 1 || fd === 2) {
        const dv = view();
        const mem = bytes();
        mem.fill(0, statPtr, statPtr + 24);
        dv.setUint8(statPtr, FILETYPE_CHARACTER_DEVICE);
        return ERRNO_SUCCESS;
      }
      return ERRNO_BADF;
    },

    fd_prestat_get(_fd: number, _bufPtr: number): number {
      return ERRNO_BADF;
    },

    fd_prestat_dir_name(): number {
      return ERRNO_BADF;
    },

    fd_write(fd: number, iovsPtr: number, iovsLen: number, nwrittenPtr: number): number {
      if (fd !== 1 && fd !== 2) {
        return ERRNO_BADF;
      }
      const dv = view();
      const mem = bytes();
      let total = 0;
      for (let i = 0; i < iovsLen; i++) {
        const base = dv.getUint32(iovsPtr + i * 8, true);
        const len = dv.getUint32(iovsPtr + i * 8 + 4, true);
        if (len > 0) {
          const chunk = mem.subarray(base, base + len);
          if (fd === 2) {
            stderrBuf += decoder.decode(chunk, { stream: true });
            if (stderrBuf.length > 16384) {
              stderrBuf = stderrBuf.slice(-8192);
            }
          }
          total += len;
        }
      }
      dv.setUint32(nwrittenPtr, total, true);
      return ERRNO_SUCCESS;
    },

    fd_read(_fd: number, _iovsPtr: number, _iovsLen: number, nreadPtr: number): number {
      view().setUint32(nreadPtr, 0, true);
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

    poll_oneoff(_inPtr: number, _outPtr: number, _nsubscriptions: number, neventsPtr: number): number {
      if (typeof neventsPtr === "number") {
        view().setUint32(neventsPtr, 0, true);
      }
      return ERRNO_INVAL;
    },

    proc_exit(code: number): never {
      throw new Error(`yggdryl-wasm reactor invoked proc_exit(${code}): ${stderrBuf.trim()}`);
    },
  };

  const proxyImports = new Proxy(baseHandlers, {
    get(target, prop) {
      if (typeof prop === "string" && prop in target) {
        return target[prop];
      }
      return () => ERRNO_NOSYS;
    },
  });

  return {
    imports: proxyImports as unknown as WebAssembly.ModuleImports,
    get lastStderr() {
      return stderrBuf;
    },
    clearLogs() {
      stderrBuf = "";
    },
  };
}
