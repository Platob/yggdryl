import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { isRecord, pickNum, pickStr } from "../lib/normalize.js";
import { DaemonManager } from "./daemon-manager.js";
import {
  type ChatStreamEvent,
  type ChatStreamParams,
  DaemonRpcError,
  type HealthStatus,
  type RpcCallOptions,
  type RpcTransport,
} from "./types.js";
import { tryDispatchRpcViaWasm } from "./wasm-interop.js";

const execFileAsync = promisify(execFile);

function unwrapRpcEnvelope<T>(method: string, payload: unknown): T {
  if (isRecord(payload) && ("jsonrpc" in payload || "result" in payload || "error" in payload)) {
    if (isRecord(payload["error"])) {
      const errObj = payload["error"];
      const code = pickNum(errObj, "code") ?? -32000;
      const msg = pickStr(errObj, "message") ?? "Daemon RPC error";
      throw new DaemonRpcError(method, code, msg, errObj["data"]);
    }
    if (typeof payload["error"] === "string" && payload["error"].length > 0) {
      const msg = payload["error"];
      const code = msg.includes("unknown RPC method") ? -32601 : -32000;
      throw new DaemonRpcError(method, code, msg);
    }
    if ("result" in payload) {
      return payload["result"] as T;
    }
  }
  return payload as T;
}

function normalizeStreamEvent(raw: Record<string, unknown>): ChatStreamEvent {
  const rawType = pickStr(raw, "type", "event") ?? "delta";
  const content = pickStr(raw, "content", "delta", "text", "token");
  const validTypes = new Set(["start", "delta", "token", "thinking", "tool", "done", "error"]);
  const type = (validTypes.has(rawType) ? rawType : "delta") as ChatStreamEvent["type"];
  return {
    ...raw,
    type,
    content,
    delta: pickStr(raw, "delta", "content", "text", "token"),
    text: pickStr(raw, "text", "content", "delta"),
    model: pickStr(raw, "model", "modelId", "model_id"),
    agentId: pickStr(raw, "agentId", "agent_id"),
    error: pickStr(raw, "error", "message"),
  };
}

/**
 * Unified Yggdryl Hybrid Interop Client (`@yggdryl/wasm` + `yggdryl-daemon`):
 * - Strategy W0: Always-safe zero-state Rust WebAssembly execution (`uri.inspect`, `expr.parse`, `expr.eval`, `uuid.v7`, `time.now_ns`)
 * - Strategy A: Live HTTP JSON-RPC (`POST <endpoint>/api/rpc`) & Streaming (`POST <endpoint>/api/chat/stream`)
 * - Strategy B: Auto-Start Background Daemon when requested (`autoServe: true` or `YGGDRYL_AUTO_SERVE=1`)
 * - Strategy W1: In-process zero-spawn `@yggdryl/wasm` execution for single-file/mem Data I/O, Compression, 3-Tier Topology, Placement & Model Catalog
 * - Strategy C: Native One-Shot CLI RPC (`yggdryl-daemon rpc --method <m> --params <json>`), with WASM fallback if native binary is not installed
 */
export class DaemonClient implements RpcTransport {
  private nextId = 1;
  private cachedEndpoint: string | null = null;

  constructor(
    public readonly manager: DaemonManager = new DaemonManager(),
    private readonly env: NodeJS.ProcessEnv = process.env,
    private readonly cwd: string = process.cwd(),
  ) {}

  async health(): Promise<HealthStatus | null> {
    const status = await this.manager.probeHealth(this.cachedEndpoint ?? undefined, 1500);
    if (status?.endpoint) {
      this.cachedEndpoint = status.endpoint.replace(/\/$/, "");
    }
    return status;
  }

  private async resolveLiveHttpEndpoint(options?: RpcCallOptions): Promise<string | null> {
    if (this.cachedEndpoint) {
      const quick = await this.manager.probeHealth(this.cachedEndpoint, 1500);
      if (quick) {
        return this.cachedEndpoint;
      }
      this.cachedEndpoint = null;
    }

    const status = await this.manager.probeHealth(undefined, 1500);
    if (status?.endpoint) {
      this.cachedEndpoint = status.endpoint.replace(/\/$/, "");
      return this.cachedEndpoint;
    }

    const shouldAutoServe =
      Boolean(options?.autoServe) || this.env["YGGDRYL_AUTO_SERVE"] === "1";

    if (shouldAutoServe) {
      const started = await this.manager.startDaemon({ foreground: false });
      this.cachedEndpoint = started.endpoint.replace(/\/$/, "");
      return this.cachedEndpoint;
    }

    return null;
  }

  async call<T = unknown>(
    method: string,
    params: Record<string, unknown> = {},
    options?: RpcCallOptions,
  ): Promise<T> {
    const forceHttp = this.env["YGGDRYL_FORCE_HTTP"] === "1";
    const forceWasm = this.env["YGGDRYL_ENGINE_MODE"] === "wasm";

    if (forceWasm) {
      const wasmFirst = await tryDispatchRpcViaWasm<T>(method, params, {
        env: this.env,
        cwd: this.cwd,
        forceFallback: true,
      });
      if (wasmFirst.handled) {
        return wasmFirst.result;
      }
    }

    const endpoint = await this.resolveLiveHttpEndpoint(options);
    if (endpoint) {
      return await this.callHttp<T>(endpoint, method, params, options?.timeoutMs);
    }

    if (forceHttp) {
      const candidate = await this.manager.resolveCandidateEndpoint();
      throw new Error(
        `Yggdryl HTTP daemon is not reachable at ${candidate}. Run \`yggdryl serve --background\` or unset YGGDRYL_FORCE_HTTP.`,
      );
    }

    const explicitBin = this.env["YGGDRYL_DAEMON_BIN"]?.trim() ?? "";
    const hasCustomScriptBin = /\.(mjs|cjs|js|cmd|bat)$/i.test(explicitBin);

    // Strategy W1: In-process zero-spawn Rust WebAssembly (`@yggdryl/wasm`)
    if (!hasCustomScriptBin) {
      const wasmOffline = await tryDispatchRpcViaWasm<T>(method, params, {
        env: this.env,
        cwd: this.cwd,
        hasLiveHttpDaemon: false,
      });
      if (wasmOffline.handled) {
        return wasmOffline.result;
      }
    }

    // Strategy C: Native Rust `yggdryl-daemon rpc`, falling back to WASM if binary is absent
    try {
      return await this.callDirectCli<T>(method, params, options?.timeoutMs);
    } catch (err) {
      if (err instanceof Error && err.message.includes("Could not locate `yggdryl-daemon`")) {
        const wasmFallback = await tryDispatchRpcViaWasm<T>(method, params, {
          env: this.env,
          cwd: this.cwd,
          forceFallback: true,
        });
        if (wasmFallback.handled) {
          return wasmFallback.result;
        }
      }
      throw err;
    }
  }

  private async callHttp<T>(
    endpoint: string,
    method: string,
    params: Record<string, unknown>,
    timeoutMs = 120_000,
  ): Promise<T> {
    const id = this.nextId++;
    const response = await fetch(`${endpoint}/api/rpc`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Accept: "application/json",
      },
      body: JSON.stringify({
        jsonrpc: "2.0",
        id,
        method,
        params,
      }),
      signal: AbortSignal.timeout(timeoutMs),
    });

    const text = await response.text();
    let parsed: unknown;
    try {
      parsed = text ? JSON.parse(text) : {};
    } catch {
      throw new Error(
        `Invalid JSON from ${endpoint}/api/rpc for ${method} (HTTP ${response.status}): ${text.slice(0, 240)}`,
      );
    }

    if (!response.ok && !(isRecord(parsed) && "error" in parsed)) {
      throw new Error(`HTTP ${response.status} calling ${method}: ${text.slice(0, 240)}`);
    }

    return unwrapRpcEnvelope<T>(method, parsed);
  }

  private async callDirectCli<T>(
    method: string,
    params: Record<string, unknown>,
    timeoutMs = 120_000,
  ): Promise<T> {
    const rawBin = this.manager.resolveBinary();
    const rpcArgs = ["rpc", "--method", method, "--params", JSON.stringify(params)];
    const isNodeScript = /\.(mjs|cjs|js)$/i.test(rawBin);
    const isWinBatch = process.platform === "win32" && /\.(cmd|bat)$/i.test(rawBin);

    const file = isNodeScript ? process.execPath : rawBin;
    const args = isNodeScript ? [rawBin, ...rpcArgs] : rpcArgs;

    try {
      const { stdout } = await execFileAsync(file, args, {
        env: this.env,
        timeout: timeoutMs,
        maxBuffer: 64 * 1024 * 1024,
        shell: isWinBatch,
      });

      const trimmed = stdout.trim();
      if (!trimmed) {
        return {} as T;
      }

      // Support either single JSON payload or last JSON line if logs precede it
      try {
        const parsed = JSON.parse(trimmed) as unknown;
        return unwrapRpcEnvelope<T>(method, parsed);
      } catch {
        const lines = trimmed
          .split(/\r?\n/)
          .map((l) => l.trim())
          .filter((l) => l.startsWith("{") || l.startsWith("["));
        const last = lines[lines.length - 1];
        if (last) {
          const parsed = JSON.parse(last) as unknown;
          return unwrapRpcEnvelope<T>(method, parsed);
        }
        throw new Error(`Failed to parse JSON output from \`${rawBin} rpc --method ${method}\`.`);
      }
    } catch (err) {
      if (err instanceof DaemonRpcError) {
        throw err;
      }
      const errno = err as NodeJS.ErrnoException & { stderr?: string; stdout?: string };
      if (errno.code === "ENOENT") {
        throw new Error(
          `Could not locate \`yggdryl-daemon\` binary (searched YGGDRYL_DAEMON_BIN, rust/target/{release,debug}, and PATH). Build the daemon with \`cargo build --manifest-path rust/Cargo.toml\` or start an HTTP daemon.`,
        );
      }
      if (errno.stdout) {
        try {
          const parsed = JSON.parse(errno.stdout.trim()) as unknown;
          return unwrapRpcEnvelope<T>(method, parsed);
        } catch (inner) {
          if (inner instanceof DaemonRpcError) throw inner;
        }
      }
      const detail = errno.stderr?.trim() || errno.message || String(err);
      throw new Error(`Daemon RPC (${method}) failed: ${detail}`);
    }
  }

  async streamChat(
    params: ChatStreamParams,
    onEvent: (event: ChatStreamEvent) => void,
    options?: RpcCallOptions,
  ): Promise<Record<string, unknown> | void> {
    const endpoint = await this.resolveLiveHttpEndpoint(options);
    if (!endpoint) {
      // Fallback to one-shot agents.chat RPC when no background HTTP server is running
      const result = await this.call<Record<string, unknown>>(
        "agents.chat",
        {
          prompt: params.prompt,
          agent: params.agent,
          model: params.model,
          max_tokens: params.maxTokens,
          maxTokens: params.maxTokens,
          temperature: params.temperature,
          system: params.system,
        },
        options,
      );
      const reply =
        pickStr(result, "response", "content", "reply", "text", "output") ?? "";
      if (reply) {
        onEvent({
          type: "delta",
          content: reply,
          delta: reply,
          text: reply,
          model: pickStr(result, "model", "modelId", "model_id"),
          agentId: pickStr(result, "agentId", "agent_id"),
        });
      }
      onEvent({
        type: "done",
        model: pickStr(result, "model", "modelId", "model_id"),
        agentId: pickStr(result, "agentId", "agent_id"),
        stats: isRecord(result["stats"]) ? result["stats"] : result,
      });
      return result;
    }

    const response = await fetch(`${endpoint}/api/chat/stream`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Accept: "text/event-stream, application/x-ndjson, application/json",
      },
      body: JSON.stringify({
        prompt: params.prompt,
        agent: params.agent,
        model: params.model,
        max_tokens: params.maxTokens,
        maxTokens: params.maxTokens,
        temperature: params.temperature,
        system: params.system,
      }),
    });

    if (!response.ok) {
      const errText = await response.text();
      throw new Error(`Streaming chat failed (HTTP ${response.status}): ${errText}`);
    }

    if (!response.body) {
      const text = await response.text();
      if (text.trim()) {
        const parsed = JSON.parse(text) as Record<string, unknown>;
        const evt = normalizeStreamEvent(parsed);
        onEvent(evt);
        return parsed;
      }
      return;
    }

    const decoder = new TextDecoder();
    let buffer = "";
    let finalSummary: Record<string, unknown> | undefined;

    const handleLine = (line: string) => {
      const trimmed = line.trim();
      if (!trimmed || trimmed.startsWith(":")) return;
      const payloadStr = trimmed.startsWith("data:") ? trimmed.slice(5).trim() : trimmed;
      if (!payloadStr || payloadStr === "[DONE]") {
        onEvent({ type: "done" });
        return;
      }
      try {
        const parsed = JSON.parse(payloadStr) as unknown;
        if (isRecord(parsed)) {
          const evt = normalizeStreamEvent(parsed);
          if (evt.type === "error") {
            throw new Error(evt.error ?? "Streaming chat error");
          }
          if (evt.type === "done") {
            finalSummary = parsed;
          }
          onEvent(evt);
        }
      } catch (e) {
        if (e instanceof Error && e.message !== "Unexpected end of JSON input" && !e.name.includes("SyntaxError")) {
          throw e;
        }
      }
    };

    for await (const chunk of response.body) {
      buffer += decoder.decode(chunk as Uint8Array, { stream: true });
      const lines = buffer.split(/\r?\n/);
      buffer = lines.pop() ?? "";
      for (const line of lines) {
        handleLine(line);
      }
    }
    if (buffer.trim()) {
      handleLine(buffer);
    }

    return finalSummary;
  }
}
