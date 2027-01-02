import type { Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export function registerServeCommand(program: Command, getCtx: () => CliContext): void {
  program
    .command("serve")
    .summary("Start or stop the local Yggdryl daemon service (/v1 OpenAI, /mcp MCP, /api/rpc)")
    .description(
      "Manage the Yggdryl HTTP & streaming daemon exposing OpenAI-compatible /v1, Model Context Protocol /mcp, and JSON-RPC /api/rpc endpoints.",
    )
    .option("--addr <host:port>", "Bind host:port address (default: 127.0.0.1:41117)")
    .option("-p, --port <port>", "Override listen port", (v) => Number.parseInt(v, 10))
    .option("--network", "Expose daemon on local network (0.0.0.0)")
    .option("-b, --background", "Launch daemon in background and return when healthy")
    .option("--stop", "Stop a running background Yggdryl daemon")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runServeCommand } = await import("./serve-runtime.js");
      await runServeCommand(getCtx(), opts);
    });
}
