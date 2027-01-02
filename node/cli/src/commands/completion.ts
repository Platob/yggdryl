import type { Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export const COMPLETION_SHELLS = ["bash", "zsh", "fish", "powershell"] as const;
export type CompletionShell = (typeof COMPLETION_SHELLS)[number];

export function registerCompletionCommand(program: Command, getCtx: () => CliContext): void {
  program
    .command("completion")
    .summary("Generate shell completion scripts (`bash`, `zsh`, `fish`, `powershell`)")
    .addArgument(
      program
        .createArgument("[shell]", "Target shell (`bash`, `zsh`, `fish`, `powershell`)")
        .choices([...COMPLETION_SHELLS])
        .default("bash"),
    )
    .action(async (shell) => {
      const { runCompletionCommand } = await import("./completion-runtime.js");
      await runCompletionCommand(getCtx(), (shell ?? "bash") as CompletionShell);
    });
}
