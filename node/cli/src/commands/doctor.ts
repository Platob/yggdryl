import type { Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export function registerDoctorCommand(program: Command, getCtx: () => CliContext): void {
  program
    .command("doctor")
    .summary("Run multi-point Yggdryl runtime, hardware, storage & catalog diagnostics")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runDoctorCommand } = await import("./doctor-runtime.js");
      await runDoctorCommand(getCtx(), opts);
    });
}
