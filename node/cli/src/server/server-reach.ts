import os from "node:os";
import { DEFAULT_DAEMON_HOST, DEFAULT_DAEMON_PORT } from "../lib/version.js";
import type { Colorizer } from "../lib/output.js";

export interface ReachabilitySummary {
  address: string;
  host: string;
  port: number;
  isNetworkExposed: boolean;
  localEndpoint: string;
  lanEndpoint: string | null;
  openaiEndpoint: string;
  mcpEndpoint: string;
  rpcEndpoint: string;
  sshTunnelHint: string;
}

function detectLanIpv4(): string | null {
  try {
    const nets = os.networkInterfaces();
    for (const entries of Object.values(nets)) {
      if (!entries) continue;
      for (const net of entries) {
        if (net.family === "IPv4" && !net.internal && net.address) {
          return net.address;
        }
      }
    }
  } catch {
    // Ignore network interface inspection errors in restricted sandboxes
  }
  return null;
}

export function parseListenAddress(addr?: string, endpoint?: string): { host: string; port: number } {
  if (endpoint) {
    try {
      const url = new URL(endpoint);
      return {
        host: url.hostname || DEFAULT_DAEMON_HOST,
        port: url.port ? Number(url.port) : DEFAULT_DAEMON_PORT,
      };
    } catch {
      // Fall through to addr parsing
    }
  }

  if (addr) {
    const trimmed = addr.trim();
    const lastColon = trimmed.lastIndexOf(":");
    if (lastColon > 0) {
      const rawHost = trimmed.slice(0, lastColon).replace(/^\[|\]$/g, "");
      const rawPort = Number(trimmed.slice(lastColon + 1));
      if (Number.isFinite(rawPort) && rawPort > 0) {
        return { host: rawHost || DEFAULT_DAEMON_HOST, port: rawPort };
      }
    }
  }

  return { host: DEFAULT_DAEMON_HOST, port: DEFAULT_DAEMON_PORT };
}

export function computeServerReachability(options: {
  address?: string;
  endpoint?: string;
  openaiEndpoint?: string;
  mcpEndpoint?: string;
  hostname?: string;
  username?: string;
}): ReachabilitySummary {
  const { host, port } = parseListenAddress(options.address, options.endpoint);
  const isWildcard = host === "0.0.0.0" || host === "::";
  const isLoopback = host === "127.0.0.1" || host === "localhost" || host === "::1";
  const isNetworkExposed = isWildcard || !isLoopback;

  const localHost = isWildcard ? "127.0.0.1" : host;
  const localEndpoint = options.endpoint?.replace("://0.0.0.0:", "://127.0.0.1:") ?? `http://${localHost}:${port}`;
  const lanIp = isNetworkExposed ? (isWildcard ? detectLanIpv4() : host) : null;
  const lanEndpoint = lanIp ? `http://${lanIp}:${port}` : null;

  const openaiEndpoint = options.openaiEndpoint ?? `${localEndpoint.replace(/\/$/, "")}/v1`;
  const mcpEndpoint = options.mcpEndpoint ?? `${localEndpoint.replace(/\/$/, "")}/mcp`;
  const rpcEndpoint = `${localEndpoint.replace(/\/$/, "")}/api/rpc`;

  let user = options.username;
  if (!user) {
    try {
      user = os.userInfo().username;
    } catch {
      user = "user";
    }
  }
  const machineHost = options.hostname ?? (lanIp ?? (os.hostname() || "yggdryl-host"));
  const sshTunnelHint = `ssh -N -L ${port}:127.0.0.1:${port} ${user}@${machineHost}`;

  return {
    address: `${host}:${port}`,
    host,
    port,
    isNetworkExposed,
    localEndpoint,
    lanEndpoint,
    openaiEndpoint,
    mcpEndpoint,
    rpcEndpoint,
    sshTunnelHint,
  };
}

export function formatReachabilityLines(reach: ReachabilitySummary, c: Colorizer): string[] {
  const lines: string[] = [
    `  ${c.dim("On this computer:".padEnd(20))} ${c.cyan(reach.localEndpoint)}`,
    `  ${c.dim("OpenAI API (/v1):".padEnd(20))} ${c.cyan(reach.openaiEndpoint)}`,
    `  ${c.dim("MCP HTTP (/mcp):".padEnd(20))} ${c.cyan(reach.mcpEndpoint)}`,
    `  ${c.dim("JSON-RPC (/api/rpc):".padEnd(20))} ${c.dim(reach.rpcEndpoint)}`,
  ];
  if (reach.lanEndpoint) {
    lines.push(`  ${c.dim("Local network:".padEnd(20))} ${c.green(reach.lanEndpoint)}`);
  }
  lines.push(`  ${c.dim("SSH tunnel:".padEnd(20))} ${c.dim(reach.sshTunnelHint)}`);
  return lines;
}
