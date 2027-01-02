import { Option, type Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export function registerMcpCommand(program: Command, getCtx: () => CliContext): void {
  const mcp = program
    .command("mcp")
    .summary("Model Context Protocol (MCP) server, tools, resources, prompts & client snippets");

  mcp
    .command("serve")
    .summary("Serve Yggdryl MCP tools/resources over stdio or HTTP `/mcp`")
    .option("--addr <host:port>", "Bind HTTP address (default: 127.0.0.1:41117)")
    .option("--stdio", "Run MCP JSON-RPC transport over stdin/stdout")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runMcpServe } = await import("./mcp-runtime.js");
      await runMcpServe(getCtx(), opts);
    });

  mcp
    .command("tools")
    .summary("List MCP tools exposed by Yggdryl")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runMcpList } = await import("./mcp-runtime.js");
      await runMcpList(getCtx(), "tools", opts);
    });

  mcp
    .command("resources")
    .summary("List MCP data/table/memory resources exposed by Yggdryl")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runMcpList } = await import("./mcp-runtime.js");
      await runMcpList(getCtx(), "resources", opts);
    });

  mcp
    .command("prompts")
    .summary("List MCP agent prompt templates exposed by Yggdryl")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runMcpList } = await import("./mcp-runtime.js");
      await runMcpList(getCtx(), "prompts", opts);
    });

  mcp
    .command("call")
    .summary("Invoke a Yggdryl MCP tool directly")
    .argument("<tool>", "MCP tool name")
    .option("--args <json>", "JSON object arguments", "{}")
    .option("--json", "Output machine-readable JSON")
    .action(async (tool, opts) => {
      const { runMcpCall } = await import("./mcp-runtime.js");
      await runMcpCall(getCtx(), tool, opts);
    });

  mcp
    .command("config")
    .summary("Generate ready-to-paste MCP client configuration snippet")
    .addOption(
      new Option("--client <client>", "Target MCP client")
        .choices(["claude", "cursor", "cline", "codex"])
        .default("claude"),
    )
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runMcpConfig } = await import("./mcp-runtime.js");
      await runMcpConfig(getCtx(), opts);
    });
}
