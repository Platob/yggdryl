import { execFile } from "node:child_process";
import { accessSync, constants as fsConstants } from "node:fs";
import { readFile } from "node:fs/promises";
import http, { type IncomingMessage, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import {
  WasmExecutionError,
  collectNodeHostHardware,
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
import {
  SITE_APP_JS,
  SITE_FAVICON_SVG,
  SITE_INDEX_HTML,
  SITE_STYLES_CSS,
} from "./assets.js";

const execFileAsync = promisify(execFile);

export interface YggdrylSiteServerOptions {
  host?: string;
  port?: number;
  daemonUrl?: string;
  daemonBin?: string;
  env?: NodeJS.ProcessEnv;
  cwd?: string;
}

export interface YggdrylSiteServerHandle {
  readonly host: string;
  readonly port: number;
  readonly url: string;
  close(): Promise<void>;
}

function isReadableFile(p: string): boolean {
  try {
    accessSync(p, fsConstants.R_OK);
    return true;
  } catch {
    return false;
  }
}

function resolveRepoRootFromSite(startDir?: string): string {
  const moduleBase = path.resolve(
    path.dirname(fileURLToPath(import.meta.url)),
    "..",
    "..",
    "..",
  );
  const roots = startDir ? [startDir, moduleBase] : [moduleBase];
  for (const base of roots) {
    let current = base;
    for (let i = 0; i < 8; i++) {
      if (isReadableFile(path.join(current, "rust", "Cargo.toml"))) {
        return current;
      }
      const parent = path.dirname(current);
      if (parent === current) break;
      current = parent;
    }
  }
  return moduleBase;
}

function resolveDaemonBinaryForSite(env: NodeJS.ProcessEnv, cwd?: string): string | null {
  const explicit = env["YGGDRYL_DAEMON_BIN"]?.trim();
  if (explicit) {
    return isReadableFile(explicit) ? explicit : null;
  }
  const suffix = process.platform === "win32" ? ".exe" : "";
  const binName = `yggdryl-daemon${suffix}`;
  const root = resolveRepoRootFromSite(cwd);
  const rel = path.join(root, "rust", "target", "release", binName);
  if (isReadableFile(rel)) return rel;
  const dbg = path.join(root, "rust", "target", "debug", binName);
  if (isReadableFile(dbg)) return dbg;
  return null;
}

async function resolveLiveDaemonUrl(
  explicitUrl: string | undefined,
  env: NodeJS.ProcessEnv,
): Promise<string | null> {
  const candidates: string[] = [];
  if (explicitUrl?.trim()) candidates.push(explicitUrl.trim().replace(/\/$/, ""));
  if (env["YGGDRYL_DAEMON_URL"]?.trim()) {
    candidates.push(env["YGGDRYL_DAEMON_URL"].trim().replace(/\/$/, ""));
  }

  const cacheRoot =
    env["YGGDRYL_HOME_CACHE"]?.trim() || path.join(os.homedir(), ".cache", "yggdryl");
  try {
    const stateRaw = await readFile(path.join(cacheRoot, "daemon.json"), "utf8");
    const parsed = JSON.parse(stateRaw) as { endpoint?: string; address?: string };
    if (parsed.endpoint) candidates.push(parsed.endpoint.replace(/\/$/, ""));
    else if (parsed.address) {
      candidates.push(`http://${parsed.address.replace(/^0\.0\.0\.0:/, "127.0.0.1:")}`);
    }
  } catch {
    // No daemon.json
  }
  candidates.push("http://127.0.0.1:41117");

  for (const url of new Set(candidates)) {
    try {
      const resp = await fetch(`${url}/health`, {
        method: "GET",
        signal: AbortSignal.timeout(600),
      });
      if (resp.ok) return url;
    } catch {
      // Try next
    }
  }
  return null;
}

async function readRequestBody(req: IncomingMessage): Promise<string> {
  const chunks: Buffer[] = [];
  for await (const chunk of req) {
    chunks.push(typeof chunk === "string" ? Buffer.from(chunk) : chunk);
  }
  return Buffer.concat(chunks).toString("utf8");
}

function sendResponse(
  res: ServerResponse,
  status: number,
  contentType: string,
  body: string | Uint8Array,
): void {
  const buf = typeof body === "string" ? Buffer.from(body, "utf8") : body;
  res.writeHead(status, {
    "Content-Type": contentType,
    "Content-Length": buf.byteLength,
    "Access-Control-Allow-Origin": "*",
    "Access-Control-Allow-Methods": "GET, POST, OPTIONS",
    "Access-Control-Allow-Headers": "Content-Type, Accept, Authorization, MCP-Protocol-Version",
  });
  res.end(buf);
}

const WASM_DIRECT_RPC_METHODS = new Set([
  "system.status",
  "hardware.show",
  "devices.list",
  "devices.set",
  "memory.limits.show",
  "memory.limits.set",
  "memory.limits.reset",
  "models.list",
  "models.recommend",
  "models.search",
  "models.show",
  "models.families",
  "models.register",
  "models.hide",
  "models.unhide",
  "engine.status",
  "engine.ledger",
  "engine.admit",
  "engine.flex",
  "engine.goal",
  "uri.inspect",
  "expr.parse",
  "expr.eval",
  "dram.status",
  "dram.gc",
  "config.show",
  "config.set",
  "config.reset",
  "uuid.v7",
  "time.now_ns",
]);

function hasAwsDiscoveryContext(params: Record<string, unknown>, env: NodeJS.ProcessEnv): boolean {
  const provider = typeof params["provider"] === "string" ? params["provider"].trim().toLowerCase() : "";
  if (provider === "local") return false;
  if (provider === "aws" || provider === "bedrock" || provider === "sagemaker") return true;
  if (
    env["AWS_ACCESS_KEY_ID"]?.trim() ||
    env["AWS_PROFILE"]?.trim() ||
    env["AWS_WEB_IDENTITY_TOKEN_FILE"]?.trim() ||
    env["AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"]?.trim()
  ) {
    return true;
  }
  const home = env["HOME"]?.trim() || env["USERPROFILE"]?.trim() || os.homedir();
  const credsPath = env["AWS_SHARED_CREDENTIALS_FILE"]?.trim() || path.join(home, ".aws", "credentials");
  const cfgPath = env["AWS_CONFIG_FILE"]?.trim() || path.join(home, ".aws", "config");
  return isReadableFile(credsPath) || isReadableFile(cfgPath);
}

function rpcWasmWithDataFallback(
  wasm: YggdrylWasmCore,
  method: string,
  fallbackMethod: string,
  params: Record<string, unknown>,
): unknown {
  try {
    return wasm.rpc(method, params);
  } catch (err) {
    if (err instanceof WasmExecutionError && err.message.toLowerCase().includes("unknown")) {
      return wasm.rpc(fallbackMethod, params);
    }
    throw err;
  }
}

async function executeSiteRpc(
  method: string,
  params: Record<string, unknown>,
  wasm: YggdrylWasmCore | null,
  upstreamUrl: string | null,
  daemonBin: string | null,
  env: NodeJS.ProcessEnv,
  cwd: string,
): Promise<unknown> {
  // 1. If a live upstream yggdryl-daemon HTTP server is running, forward stateful calls directly
  if (upstreamUrl) {
    const resp = await fetch(`${upstreamUrl}/api/rpc`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
      signal: AbortSignal.timeout(60_000),
    });
    const parsed = (await resp.json()) as {
      result?: unknown;
      error?: { code?: number; message?: string } | string;
    };
    if (parsed.error) {
      const msg = typeof parsed.error === "string" ? parsed.error : (parsed.error.message ?? "RPC error");
      throw new Error(msg);
    }
    return "result" in parsed ? parsed.result : parsed;
  }

  // 2. In-process Rust WebAssembly (`@yggdryl/wasm`) execution for stateful session & data lab!
  if (wasm) {
    const m = method.trim();
    if (m === "data.read" || m === "table.read") {
      if (!params["sheet"]) {
        const r = await tryReadTableViaWasm(wasm, params, cwd);
        if (r !== null) return r;
      }
    } else if (m === "data.write" || m === "table.write") {
      if (!params["sheet"]) {
        const r = await tryWriteTableViaWasm(wasm, params, cwd);
        if (r !== null) return r;
      }
    } else if (m === "data.convert" || m === "table.convert") {
      if (!params["sheet"] && !params["source_sheet"] && !params["target_sheet"]) {
        const r = await tryConvertTableViaWasm(wasm, params, cwd);
        if (r !== null) return r;
      }
    } else if (m === "data.schema" || m === "table.schema") {
      if (!params["sheet"]) {
        const r = await trySchemaTableViaWasm(wasm, params, cwd);
        if (r !== null) return r;
      }
    } else if (m === "data.stats" || m === "table.stats") {
      if (!params["sheet"]) {
        const r = await tryStatsTableViaWasm(wasm, params, cwd);
        if (r !== null) return r;
      }
    } else if (m === "data.compress" || m === "fs.compress") {
      const r = await tryCompressViaWasm(wasm, params, cwd);
      if (r !== null) return r;
    } else if (m === "data.decompress" || m === "fs.decompress") {
      const r = await tryDecompressViaWasm(wasm, params, cwd);
      if (r !== null) return r;
    } else if (
      m === "data.ls" ||
      m === "fs.ls" ||
      m === "data.glob" ||
      m === "fs.glob" ||
      m === "data.zip" ||
      m === "fs.zip"
    ) {
      const u = String(params["uri"] ?? params["pattern"] ?? params["archive_uri"] ?? params["archive"] ?? "");
      if (u.toLowerCase().startsWith("mem://")) {
        const fallback = `data.${m.split(".")[1]}`;
        return rpcWasmWithDataFallback(wasm, m, fallback, params);
      }
    } else if (m.startsWith("fs.") || m === "table.compact") {
      const u = String(params["uri"] ?? params["source"] ?? "");
      if (u.toLowerCase().startsWith("mem://")) {
        return wasm.rpc(m, params);
      }
    } else if (m.startsWith("iceberg.")) {
      const u = typeof params["uri"] === "string" ? params["uri"] : "";
      if (u.toLowerCase().startsWith("mem://")) {
        return wasm.rpc(m, params);
      }
    } else if (m === "sql.query") {
      const bindings = (params["bindings"] ?? {}) as Record<string, unknown>;
      const bindKeys = Object.keys(bindings);
      const allMem = bindKeys.length > 0 && Object.values(bindings).every(
        (v) => typeof v === "string" && v.toLowerCase().startsWith("mem://"),
      );
      const out = params["out"] ?? params["output_uri"];
      if (!out && (allMem || Array.isArray(params["rows"]))) {
        return wasm.rpc("sql.query", params);
      }
    } else if (m === "models.list" && daemonBin && hasAwsDiscoveryContext(params, env)) {
      // Let daemonBin handle models.list so live AWS Bedrock & SageMaker models are included
    } else if (WASM_DIRECT_RPC_METHODS.has(m)) {
      return wasm.rpc(m, params);
    }
  }

  // 3. One-shot `yggdryl-daemon rpc` execution for native OS / C++ DuckDB / Agents / AI Memory / MCP
  if (daemonBin) {
    let stdout = "";
    try {
      const res = await execFileAsync(
        daemonBin,
        ["rpc", "--method", method, "--params", JSON.stringify(params)],
        { env, timeout: 90_000, maxBuffer: 64 * 1024 * 1024 },
      );
      stdout = res.stdout;
    } catch (err) {
      const childErr = err as Error & { stdout?: string; stderr?: string };
      if (childErr.stdout?.trim().startsWith("{")) {
        stdout = childErr.stdout;
      } else {
        throw new Error(childErr.stderr?.trim() || childErr.message);
      }
    }
    const parsed = JSON.parse(stdout.trim() || "{}") as {
      result?: unknown;
      error?: { code?: number; message?: string } | string;
    };
    if (parsed.error) {
      const msg = typeof parsed.error === "string" ? parsed.error : (parsed.error.message ?? "RPC failed");
      throw new Error(msg);
    }
    const baseResult = ("result" in parsed ? parsed.result : parsed) as Record<string, unknown>;
    if (method === "system.doctor" && wasm && Array.isArray(baseResult["checks"])) {
      baseResult["checks"] = [
        {
          name: "rust_wasm_core",
          status: "pass",
          detail: `@yggdryl/wasm ABI v${wasm.abiVersion()} active in Node Site server`,
        },
        ...(baseResult["checks"] as unknown[]),
      ];
    }
    return baseResult;
  }

  // 4. Pure WASM fallback when yggdryl-daemon binary is absent
  if (wasm) {
    if (method === "system.doctor") {
      const hw = collectNodeHostHardware(env, cwd);
      return {
        ok: true,
        checks: [
          {
            name: "rust_wasm_core",
            status: "pass",
            detail: `@yggdryl/wasm ABI v${wasm.abiVersion()} active in-process`,
          },
          {
            name: "host_topology",
            status: "pass",
            detail: `${hw.cpu_brand} (${hw.physical_cores}P/${hw.logical_cores}L cores)`,
          },
        ],
      };
    }
    if (method === "mcp.tools") {
      return {
        tools: [
          { name: "yggdryl_models", description: "Recommend, search, and inspect 3-tier model placement plans" },
          { name: "yggdryl_engine", description: "Inspect 3-tier MemoryLedger and simulate model admission" },
          { name: "yggdryl_uri", description: "Inspect URI/URL/URN/ARN and MediaType codecs" },
          { name: "yggdryl_sql", description: "Execute vectorized SQL queries over Arrow/Parquet/Iceberg tables" },
        ],
      };
    }
    if (method === "mcp.call") {
      const tool = String(params["name"] ?? params["tool"] ?? "");
      const args = (params["arguments"] ?? {}) as Record<string, unknown>;
      const out =
        tool === "yggdryl_models"
          ? wasm.rpc("models.recommend", args)
          : tool === "yggdryl_engine"
            ? wasm.rpc("engine.ledger", args)
            : tool === "yggdryl_uri"
              ? wasm.rpc("uri.inspect", args)
              : wasm.rpc("sql.query", args);
      return { tool, is_error: false, text: JSON.stringify(out, null, 2), result: out };
    }
    return wasm.rpc(method, params);
  }

  throw new Error(`No execution backend available for RPC method "${method}"`);
}

/**
 * Starts the interactive Yggdryl Web Workbench & API Server (`@yggdryl/site`),
 * backed by in-process `@yggdryl/wasm` + seamless `yggdryl-daemon` interop.
 */
export async function startYggdrylSiteServer(
  options: YggdrylSiteServerOptions = {},
): Promise<YggdrylSiteServerHandle> {
  const env = options.env ?? process.env;
  const cwd = options.cwd ?? process.cwd();
  const host = options.host ?? "127.0.0.1";
  const requestedPort = options.port ?? 41118;

  const wasm = tryGetWasmCore(env);
  if (wasm) {
    wasm.syncHostHardware(collectNodeHostHardware(env, cwd));
  }
  const daemonBin = options.daemonBin ?? resolveDaemonBinaryForSite(env, cwd);

  const server = http.createServer(async (req, res) => {
    try {
      const method = (req.method ?? "GET").toUpperCase();
      const urlPath = (req.url ?? "/").split("?")[0] || "/";

      if (method === "OPTIONS") {
        sendResponse(res, 204, "text/plain", "");
        return;
      }

      if (method === "GET" && (urlPath === "/" || urlPath === "/index.html")) {
        sendResponse(res, 200, "text/html; charset=utf-8", SITE_INDEX_HTML);
        return;
      }
      if (method === "GET" && urlPath === "/styles.css") {
        sendResponse(res, 200, "text/css; charset=utf-8", SITE_STYLES_CSS);
        return;
      }
      if (method === "GET" && urlPath === "/app.js") {
        sendResponse(res, 200, "application/javascript; charset=utf-8", SITE_APP_JS);
        return;
      }
      if (method === "GET" && urlPath === "/favicon.svg") {
        sendResponse(res, 200, "image/svg+xml", SITE_FAVICON_SVG);
        return;
      }

      const upstream = await resolveLiveDaemonUrl(options.daemonUrl, env);

      if (method === "GET" && urlPath === "/api/site-info") {
        sendResponse(
          res,
          200,
          "application/json",
          JSON.stringify({
            ok: true,
            site: "@yggdryl/site",
            version: "0.1.0",
            wasm: wasm
              ? { loaded: true, abiVersion: wasm.abiVersion(), wasmPath: wasm.wasmPath }
              : { loaded: false },
            upstreamDaemon: upstream,
            daemonBinaryAvailable: Boolean(daemonBin),
          }),
        );
        return;
      }

      if (method === "GET" && urlPath === "/health") {
        sendResponse(
          res,
          200,
          "application/json",
          JSON.stringify({
            status: "ok",
            ok: true,
            version: "0.1.0",
            wasmLoaded: Boolean(wasm),
            upstreamDaemon: upstream,
          }),
        );
        return;
      }

      if (method === "GET" && (urlPath === "/v1/models" || urlPath === "/inference/v1/models")) {
        if (upstream) {
          const r = await fetch(`${upstream}/v1/models`);
          sendResponse(res, r.status, "application/json", await r.text());
          return;
        }
        const list = (await executeSiteRpc(
          "models.list",
          {},
          wasm,
          null,
          daemonBin,
          env,
          cwd,
        )) as { models?: Array<{ spec?: { id?: string }; id?: string }> };
        const data = (list.models ?? []).map((m) => ({
          id: m.spec?.id ?? m.id ?? "model",
          object: "model",
          owned_by: "yggdryl",
        }));
        sendResponse(res, 200, "application/json", JSON.stringify({ object: "list", data }));
        return;
      }

      if (method === "POST" && urlPath === "/api/rpc") {
        const bodyText = await readRequestBody(req);
        let parsed: { id?: unknown; method?: string; params?: Record<string, unknown> };
        try {
          parsed = JSON.parse(bodyText || "{}") as typeof parsed;
        } catch (err) {
          sendResponse(
            res,
            400,
            "application/json",
            JSON.stringify({
              jsonrpc: "2.0",
              id: null,
              error: { code: -32700, message: `Invalid JSON: ${(err as Error).message}` },
            }),
          );
          return;
        }

        const rpcMethod = parsed.method?.trim();
        if (!rpcMethod) {
          sendResponse(
            res,
            400,
            "application/json",
            JSON.stringify({
              jsonrpc: "2.0",
              id: parsed.id ?? null,
              error: { code: -32600, message: "Missing JSON-RPC 'method'" },
            }),
          );
          return;
        }

        try {
          const result = await executeSiteRpc(
            rpcMethod,
            parsed.params ?? {},
            wasm,
            upstream,
            daemonBin,
            env,
            cwd,
          );
          sendResponse(
            res,
            200,
            "application/json",
            JSON.stringify({ jsonrpc: "2.0", id: parsed.id ?? 1, result }),
          );
        } catch (err) {
          const msg = err instanceof WasmExecutionError || err instanceof Error ? err.message : String(err);
          const code = msg.toLowerCase().includes("unknown") && msg.toLowerCase().includes("method") ? -32601 : -32000;
          sendResponse(
            res,
            200,
            "application/json",
            JSON.stringify({
              jsonrpc: "2.0",
              id: parsed.id ?? 1,
              error: { code, message: msg },
            }),
          );
        }
        return;
      }

      if (method === "POST" && urlPath === "/mcp") {
        const bodyText = await readRequestBody(req);
        if (upstream) {
          const r = await fetch(`${upstream}/mcp`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: bodyText,
          });
          sendResponse(res, r.status, "application/json", await r.text());
          return;
        }
        let mcpReq: { id?: unknown; method?: string; params?: Record<string, unknown> };
        try {
          mcpReq = JSON.parse(bodyText || "{}") as typeof mcpReq;
        } catch {
          sendResponse(
            res,
            400,
            "application/json",
            JSON.stringify({ jsonrpc: "2.0", id: null, error: { code: -32700, message: "Parse error" } }),
          );
          return;
        }
        if (mcpReq.method === "tools/list") {
          const toolsRes = await executeSiteRpc("mcp.tools", {}, wasm, null, daemonBin, env, cwd);
          sendResponse(
            res,
            200,
            "application/json",
            JSON.stringify({ jsonrpc: "2.0", id: mcpReq.id ?? 1, result: toolsRes }),
          );
          return;
        }
        if (mcpReq.method === "tools/call") {
          const callRes = await executeSiteRpc(
            "mcp.call",
            (mcpReq.params ?? {}) as Record<string, unknown>,
            wasm,
            null,
            daemonBin,
            env,
            cwd,
          );
          sendResponse(
            res,
            200,
            "application/json",
            JSON.stringify({
              jsonrpc: "2.0",
              id: mcpReq.id ?? 1,
              result: (callRes as { result?: unknown })?.result ?? callRes,
            }),
          );
          return;
        }
        sendResponse(
          res,
          200,
          "application/json",
          JSON.stringify({
            jsonrpc: "2.0",
            id: mcpReq.id ?? 1,
            result: { protocolVersion: "2024-11-05", serverInfo: { name: "yggdryl-site", version: "0.1.0" } },
          }),
        );
        return;
      }

      if (method === "POST" && urlPath === "/api/chat/stream") {
        const bodyText = await readRequestBody(req);
        if (upstream) {
          const upstreamResp = await fetch(`${upstream}/api/chat/stream`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: bodyText,
          });
          res.writeHead(upstreamResp.status, {
            "Content-Type": "text/event-stream",
            "Cache-Control": "no-cache",
            Connection: "keep-alive",
            "Access-Control-Allow-Origin": "*",
          });
          if (upstreamResp.body) {
            const reader = upstreamResp.body.getReader();
            while (true) {
              const { value, done } = await reader.read();
              if (done) break;
              if (value) res.write(value);
            }
          }
          res.end();
          return;
        }

        // One-shot fallback via agents.chat streamed as SSE frames
        res.writeHead(200, {
          "Content-Type": "text/event-stream",
          "Cache-Control": "no-cache",
          Connection: "keep-alive",
          "Access-Control-Allow-Origin": "*",
        });
        try {
          const params = JSON.parse(bodyText || "{}") as Record<string, unknown>;
          const chatRes = (await executeSiteRpc(
            "agents.chat",
            params,
            wasm,
            null,
            daemonBin,
            env,
            cwd,
          )) as Record<string, unknown>;
          const text = String(chatRes["content"] ?? chatRes["response"] ?? "");
          if (text) {
            res.write(`data: ${JSON.stringify({ type: "token", text })}\n\n`);
          }
          res.write(`data: ${JSON.stringify({ type: "done", response: chatRes })}\n\n`);
        } catch (err) {
          res.write(
            `data: ${JSON.stringify({ type: "error", message: (err as Error).message })}\n\n`,
          );
        }
        res.end();
        return;
      }

      sendResponse(
        res,
        404,
        "application/json",
        JSON.stringify({ error: "not_found", path: urlPath }),
      );
    } catch (err) {
      sendResponse(
        res,
        500,
        "application/json",
        JSON.stringify({ error: (err as Error).message }),
      );
    }
  });

  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(requestedPort, host, () => resolve());
  });

  const addr = server.address() as AddressInfo;
  const boundHost = host === "0.0.0.0" ? "127.0.0.1" : host;
  const url = `http://${boundHost}:${addr.port}`;

  return {
    host: addr.address,
    port: addr.port,
    url,
    async close() {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    },
  };
}
