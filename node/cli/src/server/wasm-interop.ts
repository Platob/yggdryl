import { existsSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import {
  WasmExecutionError,
  classifyWasmStorageUri,
  collectNodeHostHardware,
  inspectLocalModelHeaderViaWasm,
  tryCompressViaWasm,
  tryConvertTableViaWasm,
  tryDecompressViaWasm,
  tryGetWasmCore,
  tryReadTableViaWasm,
  trySchemaTableViaWasm,
  tryStatsTableViaWasm,
  tryWriteTableViaWasm,
  type YggdrylWasmCore,
} from "@yggdryl/wasm";
import { isRecord, pickStr } from "../lib/normalize.js";
import { resolveYggdrylCacheDir } from "./daemon-manager.js";
import { DaemonRpcError } from "./types.js";

export interface WasmRuntimeStatus {
  loaded: boolean;
  abiVersion?: number;
  wasmPath?: string;
}

export function getWasmRuntimeStatus(env: NodeJS.ProcessEnv = process.env): WasmRuntimeStatus {
  const core = tryGetWasmCore(env);
  if (!core) {
    return { loaded: false };
  }
  return {
    loaded: true,
    abiVersion: core.abiVersion(),
    wasmPath: core.wasmPath,
  };
}

function hasPersistentDaemonOverrides(env: NodeJS.ProcessEnv): boolean {
  const cacheDir = resolveYggdrylCacheDir(env);
  return (
    existsSync(path.join(cacheDir, "model_overrides.json")) ||
    existsSync(path.join(cacheDir, "model_folders.json")) ||
    existsSync(path.join(cacheDir, "config.toml"))
  );
}

/**
 * Checks whether `models.list` should route to `yggdryl-daemon` so live discovered
 * AWS Bedrock & SageMaker models are included alongside local 3-tier models.
 */
export function shouldRouteModelsListToDaemon(
  params: Record<string, unknown>,
  env: NodeJS.ProcessEnv,
): boolean {
  const provider = (pickStr(params, "provider") ?? "").trim().toLowerCase();
  if (provider === "local") {
    return false;
  }
  if (provider === "aws" || provider === "bedrock" || provider === "sagemaker") {
    return true;
  }
  if (
    env["AWS_ACCESS_KEY_ID"]?.trim() ||
    env["AWS_PROFILE"]?.trim() ||
    env["AWS_WEB_IDENTITY_TOKEN_FILE"]?.trim() ||
    env["AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"]?.trim()
  ) {
    return true;
  }
  const home = env["HOME"]?.trim() || env["USERPROFILE"]?.trim() || os.homedir();
  const credsFile =
    env["AWS_SHARED_CREDENTIALS_FILE"]?.trim() || path.join(home, ".aws", "credentials");
  const cfgFile = env["AWS_CONFIG_FILE"]?.trim() || path.join(home, ".aws", "config");
  return existsSync(credsFile) || existsSync(cfgFile);
}

function rpcWasmWithDataFallback<T>(
  wasm: YggdrylWasmCore,
  method: string,
  fallbackMethod: string,
  params: Record<string, unknown>,
): T {
  try {
    return wasm.rpc<T>(method, params);
  } catch (err) {
    if (err instanceof WasmExecutionError && err.message.toLowerCase().includes("unknown")) {
      return wasm.rpc<T>(fallbackMethod, params);
    }
    throw err;
  }
}

/**
 * Purely functional RPC methods that can ALWAYS execute in-process via `@yggdryl/wasm`
 * even when a background HTTP daemon is running.
 */
const ALWAYS_WASM_METHODS = new Set([
  "uri.inspect",
  "expr.parse",
  "expr.eval",
  "uuid.v7",
  "time.now_ns",
]);

/**
 * Read-only hardware, placement, model catalog, and ledger methods that run directly
 * inside `@yggdryl/wasm` whenever no live daemon or custom override file requires native sync
 * (or as fallback when `yggdryl-daemon` binary is absent).
 */
const STATELESS_CATALOG_WASM_METHODS = new Set([
  "system.status",
  "hardware.show",
  "devices.list",
  "memory.limits.show",
  "models.list",
  "models.recommend",
  "models.search",
  "models.show",
  "models.families",
  "engine.status",
  "engine.ledger",
  "engine.admit",
  "config.show",
]);

export interface WasmDispatchContext {
  env: NodeJS.ProcessEnv;
  cwd?: string;
  /** When true, native `yggdryl-daemon` binary was not found, so WASM acts as universal fallback. */
  forceFallback?: boolean;
  /** When true, a live HTTP daemon is active; only run zero-state functional methods in WASM. */
  hasLiveHttpDaemon?: boolean;
}

/**
 * Attempts to execute `method` in-process using the compiled Rust WebAssembly core (`@yggdryl/wasm`).
 * Returns `{ handled: true, result }` when executed in WASM, or `{ handled: false }` when the call
 * should be routed to `yggdryl-daemon`.
 */
export async function tryDispatchRpcViaWasm<T = unknown>(
  method: string,
  params: Record<string, unknown>,
  ctx: WasmDispatchContext,
): Promise<{ handled: true; result: T } | { handled: false }> {
  if (ctx.env["YGGDRYL_DISABLE_WASM"] === "1") {
    return { handled: false };
  }

  const wasm = tryGetWasmCore(ctx.env);
  if (!wasm) {
    return { handled: false };
  }

  const cwd = ctx.cwd ?? process.cwd();
  const trimmed = method.trim();

  try {
    // 1. Always-safe functional methods
    if (ALWAYS_WASM_METHODS.has(trimmed)) {
      return { handled: true, result: wasm.rpc<T>(trimmed, params) };
    }

    if (ctx.hasLiveHttpDaemon && ctx.env["YGGDRYL_ENGINE_MODE"] !== "wasm") {
      return { handled: false };
    }

    // 2. Zero-copy single-file & mem:// Table I/O, Filesystem & Compression interop
    switch (trimmed) {
      case "data.read":
      case "table.read": {
        if (!params["sheet"]) {
          const res = await tryReadTableViaWasm(wasm, params, cwd);
          if (res !== null) return { handled: true, result: res as T };
        }
        break;
      }
      case "data.write":
      case "table.write": {
        if (!params["sheet"]) {
          const res = await tryWriteTableViaWasm(wasm, params, cwd);
          if (res !== null) return { handled: true, result: res as T };
        }
        break;
      }
      case "data.convert":
      case "table.convert": {
        if (!params["sheet"] && !params["source_sheet"] && !params["target_sheet"]) {
          const res = await tryConvertTableViaWasm(wasm, params, cwd);
          if (res !== null) return { handled: true, result: res as T };
        }
        break;
      }
      case "data.schema":
      case "table.schema": {
        if (!params["sheet"]) {
          const res = await trySchemaTableViaWasm(wasm, params, cwd);
          if (res !== null) return { handled: true, result: res as T };
        }
        break;
      }
      case "data.stats":
      case "table.stats": {
        if (!params["sheet"]) {
          const res = await tryStatsTableViaWasm(wasm, params, cwd);
          if (res !== null) return { handled: true, result: res as T };
        }
        break;
      }
      case "data.compress":
      case "fs.compress": {
        const res = await tryCompressViaWasm(wasm, params, cwd);
        if (res !== null) return { handled: true, result: res as T };
        break;
      }
      case "data.decompress":
      case "fs.decompress": {
        const res = await tryDecompressViaWasm(wasm, params, cwd);
        if (res !== null) return { handled: true, result: res as T };
        break;
      }
      case "data.ls":
      case "fs.ls":
      case "data.glob":
      case "fs.glob":
      case "data.zip":
      case "fs.zip": {
        const u = pickStr(params, "uri", "pattern", "archive_uri", "archive") ?? "";
        if (u.toLowerCase().startsWith("mem://")) {
          const sub = trimmed.split(".")[1]!;
          return {
            handled: true,
            result: rpcWasmWithDataFallback<T>(wasm, trimmed, `data.${sub}`, params),
          };
        }
        break;
      }
      case "fs.cat":
      case "fs.put":
      case "fs.cp":
      case "fs.mv":
      case "fs.rm":
      case "fs.stat":
      case "fs.hash":
      case "table.compact": {
        const u = pickStr(params, "uri", "source") ?? "";
        if (u.toLowerCase().startsWith("mem://")) {
          return { handled: true, result: wasm.rpc<T>(trimmed, params) };
        }
        break;
      }
      default:
        break;
    }

    // 3. Apache Iceberg v3 on `mem://` URIs
    if (trimmed.startsWith("iceberg.")) {
      const u = pickStr(params, "uri") ?? "";
      if (u.toLowerCase().startsWith("mem://")) {
        return { handled: true, result: wasm.rpc<T>(trimmed, params) };
      }
    }

    // 4. Inline SQL over `rows` or `mem://` URI without external file bindings
    if (trimmed === "sql.query") {
      const bindings = isRecord(params["bindings"]) ? params["bindings"] : {};
      const outUri = pickStr(params, "out", "output_uri", "outputUri");
      const boundUri = pickStr(params, "uri");
      const hasExternalBindings = Object.keys(bindings).length > 0;
      if (!hasExternalBindings && !outUri && (!boundUri || boundUri.toLowerCase().startsWith("mem://"))) {
        if (Array.isArray(params["rows"]) || (boundUri && boundUri.toLowerCase().startsWith("mem://"))) {
          return { handled: true, result: wasm.rpc<T>("sql.query", params) };
        }
      }
    }

    // 5. Hardware topology, placement, model catalog & ledger when no persistent overrides file exists
    // (or when forced fallback because yggdryl-daemon binary is not installed).
    // Route `models.list` to daemon whenever AWS provider or AWS credentials are present!
    if (STATELESS_CATALOG_WASM_METHODS.has(trimmed)) {
      if (
        trimmed === "models.list" &&
        !ctx.forceFallback &&
        shouldRouteModelsListToDaemon(params, ctx.env)
      ) {
        return { handled: false };
      }

      if (ctx.forceFallback || !hasPersistentDaemonOverrides(ctx.env)) {
        wasm.syncHostHardware(collectNodeHostHardware(ctx.env, cwd));
        const res = wasm.rpc<Record<string, unknown>>(trimmed, params);

        // Enrich `models.show` with leading-slice local `.gguf` / `.safetensors` binary header inspection
        if (trimmed === "models.show") {
          const query = pickStr(params, "model", "id", "name") ?? "";
          const target = classifyWasmStorageUri(query, cwd);
          if (target.kind === "file" && target.filePath && existsSync(target.filePath)) {
            const hdr = await inspectLocalModelHeaderViaWasm(wasm, target.filePath);
            if (hdr) {
              res["header"] = hdr["header"] ?? hdr;
            }
          }
        }
        return { handled: true, result: res as T };
      }
    }

    // 6. Universal WASM fallback when native daemon binary is absent (`forceFallback === true`)
    if (ctx.forceFallback) {
      if (trimmed === "system.doctor") {
        const hw = collectNodeHostHardware(ctx.env, cwd);
        return {
          handled: true,
          result: {
            ok: true,
            checks: [
              {
                name: "rust_wasm_core",
                status: "pass",
                detail: `@yggdryl/wasm ABI v${wasm.abiVersion()} loaded (${wasm.wasmPath})`,
              },
              {
                name: "host_topology",
                status: "pass",
                detail: `${hw.cpu_brand} (${hw.physical_cores}P/${hw.logical_cores}L cores, ${(hw.total_memory_bytes / 1024 ** 3).toFixed(1)} GiB RAM)`,
              },
              {
                name: "native_daemon",
                status: "warn",
                detail: "yggdryl-daemon binary not built; running in pure Node + Rust WebAssembly mode",
              },
            ],
          } as T,
        };
      }

      if (
        trimmed === "memory.limits.set" ||
        trimmed === "memory.limits.reset" ||
        trimmed === "devices.set" ||
        trimmed === "models.register" ||
        trimmed === "models.hide" ||
        trimmed === "models.unhide"
      ) {
        return { handled: true, result: wasm.rpc<T>(trimmed, params) };
      }
    }
  } catch (err) {
    if (err instanceof WasmExecutionError) {
      // If WASM specifically reports an unsupported native feature (e.g. zstd or excel), let native daemon handle it
      if (
        (err.message.toLowerCase().includes("unsupported") ||
          err.message.toLowerCase().includes("unknown")) &&
        !ctx.forceFallback
      ) {
        return { handled: false };
      }
      throw new DaemonRpcError(trimmed, -32000, err.message);
    }
    throw err;
  }

  return { handled: false };
}
