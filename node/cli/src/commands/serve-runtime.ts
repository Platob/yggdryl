import type { CliContext } from "../lib/context.js";
import { DEFAULT_DAEMON_HOST, DEFAULT_DAEMON_PORT } from "../lib/version.js";
import {
  computeServerReachability,
  formatReachabilityLines,
  parseListenAddress,
} from "../server/server-reach.js";

export interface ServeCommandOptions {
  addr?: string;
  port?: number;
  network?: boolean;
  background?: boolean;
  stop?: boolean;
  json?: boolean;
}

export async function runServeCommand(
  ctx: CliContext,
  opts: ServeCommandOptions,
): Promise<void> {
  const { out } = ctx;
  const { c } = out;

  if (opts.stop) {
    const res = await ctx.daemon.stopDaemon();
    if (opts.json) {
      out.json(res);
      return;
    }
    if (res.stopped) {
      out.println(
        `${c.boldGreen("✓")} Stopped Yggdryl daemon${res.pid ? ` (pid ${res.pid})` : ""}${res.endpoint ? ` at ${res.endpoint}` : ""}.`,
      );
    } else {
      out.println(c.yellow(res.reason ?? "Yggdryl daemon is not running."));
    }
    return;
  }

  let host = DEFAULT_DAEMON_HOST;
  let port = DEFAULT_DAEMON_PORT;
  if (opts.addr) {
    const parsed = parseListenAddress(opts.addr);
    host = parsed.host;
    port = parsed.port;
  }
  if (opts.network) {
    host = "0.0.0.0";
  }
  if (opts.port && Number.isFinite(opts.port) && opts.port > 0) {
    port = opts.port;
  }
  const addr = `${host}:${port}`;

  if (opts.background) {
    const started = await ctx.daemon.startDaemon({ addr, foreground: false });
    const reach = computeServerReachability({
      address: started.address,
      endpoint: started.endpoint,
      openaiEndpoint: started.openaiEndpoint,
      mcpEndpoint: started.mcpEndpoint,
    });

    if (opts.json) {
      out.json({
        ...started,
        reachability: reach,
      });
      return;
    }

    out.section(
      started.alreadyRunning
        ? "Yggdryl service is already running"
        : "Yggdryl service started in background",
    );
    out.kv("Process ID", String(started.pid || "active"));
    out.kv("Bind address", reach.address);
    for (const line of formatReachabilityLines(reach, c)) {
      out.println(line);
    }
    return;
  }

  const reach = computeServerReachability({ address: addr });
  if (!opts.json) {
    out.section("Starting Yggdryl service (foreground)");
    out.kv("Bind address", reach.address);
    for (const line of formatReachabilityLines(reach, c)) {
      out.println(line);
    }
    out.println(c.dim("  Press Ctrl+C to stop."));
  }

  const result = await ctx.daemon.startDaemon({
    addr,
    foreground: true,
    onStdout: (line) => {
      if (!opts.json) out.println(line);
    },
    onStderr: (line) => {
      if (!opts.json) out.errorln(line);
    },
  });

  if (opts.json) {
    out.json({ ...result, reachability: reach });
  }
}
