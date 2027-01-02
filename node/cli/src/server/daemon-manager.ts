import { spawn } from "node:child_process";
import { accessSync, constants as fsConstants } from "node:fs";
import { mkdir, readFile, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { pickNum, pickStr, isRecord } from "../lib/normalize.js";
import { DEFAULT_DAEMON_ADDR, DEFAULT_DAEMON_ENDPOINT } from "../lib/version.js";
import type {
  DaemonLifecycle,
  DaemonStateFile,
  HealthStatus,
  StartDaemonOptions,
  StartDaemonResult,
  StopDaemonResult,
} from "./types.js";

function isReadableFile(filePath: string): boolean {
  try {
    accessSync(filePath, fsConstants.R_OK);
    return true;
  } catch {
    return false;
  }
}

export function resolveRepoRoot(startDir?: string): string {
  const moduleBase = path.resolve(
    path.dirname(fileURLToPath(import.meta.url)),
    "..",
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

/**
 * Discovers `yggdryl-daemon` binary in exact priority order:
 * 1. process.env.YGGDRYL_DAEMON_BIN
 * 2. <repoRoot>/rust/target/release/yggdryl-daemon(.exe)
 * 3. <repoRoot>/rust/target/debug/yggdryl-daemon(.exe)
 * 4. yggdryl-daemon on PATH
 */
export function resolveDaemonBinary(
  env: NodeJS.ProcessEnv = process.env,
  repoRoot?: string,
): string {
  const explicit = env["YGGDRYL_DAEMON_BIN"]?.trim();
  if (explicit) {
    return explicit;
  }

  const exeSuffix = process.platform === "win32" ? ".exe" : "";
  const binName = `yggdryl-daemon${exeSuffix}`;
  const root = resolveRepoRoot(repoRoot);

  const releaseBin = path.join(root, "rust", "target", "release", binName);
  if (isReadableFile(releaseBin)) {
    return releaseBin;
  }

  const debugBin = path.join(root, "rust", "target", "debug", binName);
  if (isReadableFile(debugBin)) {
    return debugBin;
  }

  return "yggdryl-daemon";
}

export function resolveYggdrylCacheDir(env: NodeJS.ProcessEnv = process.env): string {
  const custom = env["YGGDRYL_HOME_CACHE"]?.trim();
  if (custom) {
    return custom;
  }
  return path.join(os.homedir(), ".cache", "yggdryl");
}

export function resolveDaemonStateFile(env: NodeJS.ProcessEnv = process.env): string {
  return path.join(resolveYggdrylCacheDir(env), "daemon.json");
}

export async function readDaemonStateFile(stateFilePath: string): Promise<DaemonStateFile | null> {
  try {
    const content = await readFile(stateFilePath, "utf8");
    const parsed = JSON.parse(content) as unknown;
    if (!isRecord(parsed)) return null;
    const pid = pickNum(parsed, "pid") ?? 0;
    const address = pickStr(parsed, "address", "addr") ?? DEFAULT_DAEMON_ADDR;
    const endpoint =
      pickStr(parsed, "endpoint", "url") ?? `http://${address.replace(/^0\.0\.0\.0:/, "127.0.0.1:")}`;
    return {
      pid,
      version: pickStr(parsed, "version"),
      address,
      endpoint: endpoint.replace(/\/$/, ""),
      openaiEndpoint: pickStr(parsed, "openaiEndpoint", "openai_endpoint"),
      mcpEndpoint: pickStr(parsed, "mcpEndpoint", "mcp_endpoint"),
      startedAtNs: parsed["startedAtNs"] as number | string | undefined ?? (parsed["started_at_ns"] as number | string | undefined),
    };
  } catch {
    return null;
  }
}

export async function probeHttpHealth(
  endpoint: string,
  timeoutMs = 1500,
): Promise<HealthStatus | null> {
  const cleanEndpoint = endpoint.replace(/\/$/, "");
  try {
    const response = await fetch(`${cleanEndpoint}/health`, {
      method: "GET",
      headers: { Accept: "application/json" },
      signal: AbortSignal.timeout(timeoutMs),
    });
    if (!response.ok) {
      return null;
    }
    const body = (await response.json()) as unknown;
    if (!isRecord(body)) {
      return { status: "ok", ok: true, endpoint: cleanEndpoint };
    }
    return {
      status: pickStr(body, "status") ?? "ok",
      ok: true,
      pid: pickNum(body, "pid"),
      version: pickStr(body, "version"),
      address: pickStr(body, "address", "addr"),
      endpoint: pickStr(body, "endpoint") ?? cleanEndpoint,
      openaiEndpoint: pickStr(body, "openaiEndpoint", "openai_endpoint") ?? `${cleanEndpoint}/v1`,
      mcpEndpoint: pickStr(body, "mcpEndpoint", "mcp_endpoint") ?? `${cleanEndpoint}/mcp`,
      startedAtNs: (body["startedAtNs"] ?? body["started_at_ns"]) as number | string | undefined,
      activeModel: (body["activeModel"] ?? body["active_model"] ?? null) as string | null,
      activeAgent: (body["activeAgent"] ?? body["active_agent"] ?? null) as string | null,
      uptimeMs: pickNum(body, "uptimeMs", "uptime_ms"),
      ...body,
    };
  } catch {
    return null;
  }
}

export class DaemonManager implements DaemonLifecycle {
  constructor(
    private readonly env: NodeJS.ProcessEnv = process.env,
    private readonly repoRoot?: string,
  ) {}

  resolveBinary(): string {
    return resolveDaemonBinary(this.env, this.repoRoot);
  }

  resolveStateFile(): string {
    return resolveDaemonStateFile(this.env);
  }

  async readState(): Promise<DaemonStateFile | null> {
    return readDaemonStateFile(this.resolveStateFile());
  }

  async resolveCandidateEndpoint(): Promise<string> {
    const envUrl = this.env["YGGDRYL_DAEMON_URL"]?.trim();
    if (envUrl) {
      return envUrl.replace(/\/$/, "");
    }
    const state = await this.readState();
    if (state?.endpoint) {
      return state.endpoint.replace(/\/$/, "");
    }
    return DEFAULT_DAEMON_ENDPOINT;
  }

  async probeHealth(endpoint?: string, timeoutMs = 1500): Promise<HealthStatus | null> {
    const target = endpoint ?? (await this.resolveCandidateEndpoint());
    return probeHttpHealth(target, timeoutMs);
  }

  async startDaemon(options: StartDaemonOptions = {}): Promise<StartDaemonResult> {
    const addr = options.addr ?? DEFAULT_DAEMON_ADDR;
    const stateFile = options.stateFile ?? this.resolveStateFile();
    const localEndpoint = `http://${addr.replace(/^0\.0\.0\.0:/, "127.0.0.1:")}`;

    if (!options.foreground) {
      const existing = await probeHttpHealth(localEndpoint, 1000);
      if (existing) {
        return {
          pid: existing.pid ?? 0,
          address: existing.address ?? addr,
          endpoint: existing.endpoint ?? localEndpoint,
          openaiEndpoint: existing.openaiEndpoint ?? `${localEndpoint}/v1`,
          mcpEndpoint: existing.mcpEndpoint ?? `${localEndpoint}/mcp`,
          version: existing.version,
          alreadyRunning: true,
        };
      }
    }

    await mkdir(path.dirname(stateFile), { recursive: true });
    const bin = this.resolveBinary();
    const args = [
      "serve",
      "--addr",
      addr,
      "--state-file",
      stateFile,
      "--print-ready-json",
    ];

    if (options.foreground) {
      return await new Promise<StartDaemonResult>((resolve, reject) => {
        const child = spawn(bin, args, {
          env: this.env,
          stdio: ["ignore", "pipe", "pipe"],
        });

        let buffer = "";
        child.stdout?.on("data", (chunk: Buffer) => {
          const text = chunk.toString("utf8");
          buffer += text;
          const lines = buffer.split(/\r?\n/);
          buffer = lines.pop() ?? "";
          for (const line of lines) {
            options.onStdout?.(line);
          }
        });
        child.stderr?.on("data", (chunk: Buffer) => {
          for (const line of chunk.toString("utf8").split(/\r?\n/)) {
            if (line) options.onStderr?.(line);
          }
        });
        child.on("error", (err) => reject(err));
        child.on("exit", (code) => {
          if (code !== 0 && code !== null) {
            reject(new Error(`yggdryl-daemon exited with code ${code}`));
          } else {
            resolve({
              pid: child.pid ?? 0,
              address: addr,
              endpoint: localEndpoint,
              openaiEndpoint: `${localEndpoint}/v1`,
              mcpEndpoint: `${localEndpoint}/mcp`,
            });
          }
        });
      });
    }

    // Background daemon launch
    const timeoutMs = options.timeoutMs ?? 12000;
    return await new Promise<StartDaemonResult>((resolve, reject) => {
      const child = spawn(bin, args, {
        env: this.env,
        detached: true,
        stdio: ["ignore", "pipe", "pipe"],
      });

      let settled = false;
      let stdoutBuf = "";
      let stderrBuf = "";

      const timer = setTimeout(() => {
        if (!settled) {
          settled = true;
          cleanup();
          reject(
            new Error(
              `Timed out after ${timeoutMs}ms waiting for yggdryl-daemon to start (${bin}). ${stderrBuf.trim()}`,
            ),
          );
        }
      }, timeoutMs);

      const cleanup = () => {
        clearTimeout(timer);
        child.stdout?.removeAllListeners();
        child.stderr?.removeAllListeners();
        child.stdout?.destroy();
        child.stderr?.destroy();
        child.unref();
      };

      const finishFromMeta = async (meta?: Record<string, unknown>) => {
        const endpoint =
          pickStr(meta, "endpoint") ??
          localEndpoint;
        // Wait briefly for /health to confirm live socket readiness
        for (let attempt = 0; attempt < 15; attempt++) {
          const health = await probeHttpHealth(endpoint, 800);
          if (health) {
            if (!settled) {
              settled = true;
              cleanup();
              resolve({
                pid: health.pid ?? pickNum(meta, "pid") ?? child.pid ?? 0,
                address: health.address ?? pickStr(meta, "address", "addr") ?? addr,
                endpoint: health.endpoint ?? endpoint,
                openaiEndpoint:
                  health.openaiEndpoint ??
                  pickStr(meta, "openaiEndpoint", "openai_endpoint") ??
                  `${endpoint}/v1`,
                mcpEndpoint:
                  health.mcpEndpoint ??
                  pickStr(meta, "mcpEndpoint", "mcp_endpoint") ??
                  `${endpoint}/mcp`,
                version: health.version ?? pickStr(meta, "version"),
              });
            }
            return;
          }
          await new Promise((r) => setTimeout(r, 120));
        }

        if (!settled) {
          settled = true;
          cleanup();
          resolve({
            pid: pickNum(meta, "pid") ?? child.pid ?? 0,
            address: pickStr(meta, "address", "addr") ?? addr,
            endpoint,
            openaiEndpoint: pickStr(meta, "openaiEndpoint", "openai_endpoint") ?? `${endpoint}/v1`,
            mcpEndpoint: pickStr(meta, "mcpEndpoint", "mcp_endpoint") ?? `${endpoint}/mcp`,
            version: pickStr(meta, "version"),
          });
        }
      };

      child.stdout?.on("data", (chunk: Buffer) => {
        stdoutBuf += chunk.toString("utf8");
        const lines = stdoutBuf.split(/\r?\n/);
        stdoutBuf = lines.pop() ?? "";
        for (const line of lines) {
          const trimmed = line.trim();
          if (trimmed.startsWith("{") && trimmed.endsWith("}")) {
            try {
              const parsed = JSON.parse(trimmed) as unknown;
              if (isRecord(parsed)) {
                void finishFromMeta(parsed);
              }
            } catch {
              // Ignore non-JSON lines
            }
          }
        }
      });

      child.stderr?.on("data", (chunk: Buffer) => {
        stderrBuf += chunk.toString("utf8");
      });

      child.on("error", (err) => {
        if (!settled) {
          settled = true;
          clearTimeout(timer);
          reject(err);
        }
      });

      child.on("exit", (code) => {
        if (!settled) {
          settled = true;
          clearTimeout(timer);
          reject(
            new Error(
              `yggdryl-daemon exited prematurely with code ${code ?? "unknown"}: ${stderrBuf.trim()}`,
            ),
          );
        }
      });
    });
  }

  async stopDaemon(): Promise<StopDaemonResult> {
    const stateFile = this.resolveStateFile();
    const state = await readDaemonStateFile(stateFile);
    const endpoint = state?.endpoint ?? (await this.resolveCandidateEndpoint());
    const health = await probeHttpHealth(endpoint, 1200);

    if (!health && !state) {
      return { stopped: false, reason: "Yggdryl daemon is not currently running." };
    }

    const pid = health?.pid ?? state?.pid;

    if (health) {
      try {
        await fetch(`${endpoint}/api/rpc`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            jsonrpc: "2.0",
            id: 1,
            method: "system.shutdown",
            params: {},
          }),
          signal: AbortSignal.timeout(2000),
        });
      } catch {
        // Ignore socket close during shutdown
      }
    }

    if (pid && pid > 0) {
      try {
        process.kill(pid, "SIGTERM");
      } catch {
        // Process already terminated
      }
    }

    try {
      await rm(stateFile, { force: true });
    } catch {
      // Ignore cleanup error
    }

    return {
      stopped: true,
      pid,
      endpoint,
    };
  }
}
