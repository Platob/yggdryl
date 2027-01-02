import type { Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export function registerChatCommands(program: Command, getCtx: () => CliContext): void {
  program
    .command("ask")
    .summary("Stream a single-turn prompt response from the active Yggdryl agent & 3-tier engine")
    .argument("<prompt...>", "Prompt text")
    .option("-a, --agent <agent>", "Target UUIDv7 agent ID or name")
    .option("-m, --model <model>", "Override model ID")
    .option("--max-tokens <n>", "Maximum output tokens", (v) => Number.parseInt(v, 10))
    .option("--temperature <f>", "Sampling temperature", Number.parseFloat)
    .option("--no-stream", "Wait for full completion instead of token streaming")
    .option("--json", "Output machine-readable JSON")
    .action(async (promptParts, opts) => {
      const { runAskCommand } = await import("./chat-runtime.js");
      await runAskCommand(getCtx(), promptParts.join(" "), opts);
    });

  const attachTuiOptions = (cmd: Command) =>
    cmd
      .option("-a, --agent <agent>", "Initial UUIDv7 agent ID or name")
      .option("-m, --model <model>", "Initial model ID")
      .option("--section <n>", "Initial workbench section (1-6)", (v) => Number.parseInt(v, 10), 1)
      .action(async (opts) => {
        const { runWorkbenchTui } = await import("../tui/workbench.js");
        await runWorkbenchTui(getCtx(), opts);
      });

  attachTuiOptions(
    program
      .command("chat")
      .summary("Launch the interactive streaming Chat & Multi-Section Workbench TUI"),
  );

  attachTuiOptions(
    program
      .command("tui")
      .summary("Launch the 6-section Yggdryl interactive Workbench TUI"),
  );
}
