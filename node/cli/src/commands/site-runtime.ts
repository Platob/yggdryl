import { spawn } from "node:child_process";
import { startYggdrylSiteServer } from "@yggdryl/site";
import type { CliContext } from "../lib/context.js";
import { getWasmRuntimeStatus } from "../server/wasm-interop.js";

function openInDefaultBrowser(url: string): void {
  try {
    if (process.platform === "win32") {
      const child = spawn("cmd", ["/c", "start", "", url], { detached: true, stdio: "ignore" });
      child.unref();
    } else if (process.platform === "darwin") {
      const child = spawn("open", [url], { detached: true, stdio: "ignore" });
      child.unref();
    } else {
      const child = spawn("xdg-open", [url], { detached: true, stdio: "ignore" });
      child.unref();
    }
  } catch {
    // Ignore headless browser open failures
  }
}

export async function runSiteCommand(
  ctx: CliContext,
  opts: {
    host?: string;
    port?: number;
    daemonUrl?: string;
    open?: boolean;
    smokeExit?: boolean;
    json?: boolean;
  },
): Promise<void> {
  const handle = await startYggdrylSiteServer({
    host: opts.host ?? "127.0.0.1",
    port: Number.isFinite(opts.port) ? opts.port : 41118,
    daemonUrl: opts.daemonUrl,
    env: ctx.env,
    cwd: ctx.cwd,
  });

  const wasm = getWasmRuntimeStatus(ctx.env);

  if (opts.json) {
    ctx.out.json({
      ok: true,
      url: handle.url,
      host: handle.host,
      port: handle.port,
      wasm,
    });
  } else {
    const { out } = ctx;
    const { c } = out;
    out.section("Yggdryl Interactive Web Workbench Site");
    out.kv("Workbench URL", c.boldCyan(handle.url));
    out.kv("OpenAI API (/v1)", `${handle.url}/v1`);
    out.kv("MCP HTTP (/mcp)", `${handle.url}/mcp`);
    out.kv("JSON-RPC (/api/rpc)", `${handle.url}/api/rpc`);
    out.kv(
      "Rust WASM core",
      wasm.loaded
        ? `${c.boldGreen("● loaded")} ${c.dim(`(@yggdryl/wasm ABI v${wasm.abiVersion ?? 1})`)}`
        : c.yellow("○ standby"),
    );
    if (!opts.smokeExit) {
      out.println();
      out.println(c.dim("  Press Ctrl+C to stop the Yggdryl Web Workbench server."));
    }
  }

  if (opts.open) {
    openInDefaultBrowser(handle.url);
  }

  if (opts.smokeExit) {
    await handle.close();
    return;
  }

  await new Promise<void>((resolve) => {
    const stop = () => {
      process.off("SIGINT", stop);
      process.off("SIGTERM", stop);
      void handle.close().then(() => resolve());
    };
    process.on("SIGINT", stop);
    process.on("SIGTERM", stop);
  });
}
