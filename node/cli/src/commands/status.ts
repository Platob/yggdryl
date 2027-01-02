import type { Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export function registerStatusCommand(program: Command, getCtx: () => CliContext): void {
  program
    .command("status")
    .summary("Show Yggdryl service, active model/agent, 3-tier topology & MemoryLedger")
    .description(
      "Display Yggdryl service reachability, active model placement, active UUIDv7 agent, 3-tier DeviceTopology, MemoryLedger residency bars, and DramPool/DuckDB readiness.",
    )
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runStatusCommand } = await import("./status-runtime.js");
      await runStatusCommand(getCtx(), opts);
    });
}
