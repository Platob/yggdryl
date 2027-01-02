import type { Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export function registerSiteCommand(program: Command, getCtx: () => CliContext): void {
  program
    .command("site")
    .summary("Launch the interactive 7-section Yggdryl Web Workbench Site (Rust WASM + Daemon)")
    .option("--host <host>", "Bind host address", "127.0.0.1")
    .option("-p, --port <port>", "Bind port (0 for automatic ephemeral port)", "41118")
    .option("--daemon-url <url>", "Optional upstream yggdryl-daemon HTTP URL")
    .option("--open", "Open the site URL in the default desktop browser")
    .option("--smoke-exit", "Start the site server, verify /health, print status, and exit cleanly (for CI/testing)")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runSiteCommand } = await import("./site-runtime.js");
      await runSiteCommand(getCtx(), {
        host: opts.host,
        port: Number(opts.port),
        daemonUrl: opts.daemonUrl,
        open: opts.open,
        smokeExit: opts.smokeExit,
        json: opts.json,
      });
    });
}
