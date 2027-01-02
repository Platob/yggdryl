import type { Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export const SUPPORTED_HARNESSES = [
  "claude-code",
  "cursor",
  "opencode",
  "codex",
  "cline",
  "continue",
  "mcp-json",
] as const;

export type HarnessId = (typeof SUPPORTED_HARNESSES)[number];

export function registerConnectionsCommand(program: Command, getCtx: () => CliContext): void {
  const connections = program
    .command("connections")
    .alias("connect")
    .summary("Connect coding agent harnesses (Claude Code, Cursor, OpenCode, Codex, Cline, Continue) to Yggdryl");

  connections
    .command("list", { isDefault: true })
    .alias("ls")
    .summary("List coding agent harnesses on this computer and their Yggdryl connection status")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runConnectionsList } = await import("./connections-runtime.js");
      await runConnectionsList(getCtx(), opts);
    });

  connections
    .command("connect")
    .alias("add")
    .summary("Connect a coding agent harness to Yggdryl's local OpenAI (/v1) & MCP (/mcp) endpoints")
    .addArgument(
      program
        .createArgument("<harness>", `Target harness (${SUPPORTED_HARNESSES.join(", ")})`)
        .choices([...SUPPORTED_HARNESSES]),
    )
    .option("--set-model <id>", "Default Yggdryl model ID exposed to the harness")
    .option("--endpoint <url>", "Custom Yggdryl daemon base URL (default: http://127.0.0.1:41117)")
    .option("--json", "Output machine-readable JSON")
    .action(async (harness, opts) => {
      const { runConnectionsConnect } = await import("./connections-runtime.js");
      await runConnectionsConnect(getCtx(), harness as HarnessId, opts);
    });

  connections
    .command("sync")
    .summary("Sync active Yggdryl model & endpoint into connected coding agent harnesses")
    .addArgument(
      program
        .createArgument("[harness]", "Optional specific harness to sync")
        .choices([...SUPPORTED_HARNESSES]),
    )
    .option("--json", "Output machine-readable JSON")
    .action(async (harness, opts) => {
      const { runConnectionsSync } = await import("./connections-runtime.js");
      await runConnectionsSync(getCtx(), harness as HarnessId | undefined, opts);
    });

  connections
    .command("remove")
    .alias("disconnect")
    .summary("Remove Yggdryl provider & MCP entries from a harness configuration")
    .addArgument(
      program
        .createArgument("<harness>", "Harness to disconnect")
        .choices([...SUPPORTED_HARNESSES]),
    )
    .option("--json", "Output machine-readable JSON")
    .action(async (harness, opts) => {
      const { runConnectionsRemove } = await import("./connections-runtime.js");
      await runConnectionsRemove(getCtx(), harness as HarnessId, opts);
    });
}
