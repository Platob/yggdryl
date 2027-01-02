import type { Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export function registerInferenceCommands(program: Command, getCtx: () => CliContext): void {
  program
    .command("hardware")
    .summary("Inspect CPU, GPU/NPU accelerators, TFLOPS, 3-tier stores & transfer links")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runHardwareCommand } = await import("./inference-runtime.js");
      await runHardwareCommand(getCtx(), opts);
    });

  const devices = program
    .command("devices")
    .summary("List or select compute devices for the 3-tier inference engine");

  devices
    .command("list", { isDefault: true })
    .summary("List discovered CPU, GPU, and NPU compute devices")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runDevicesListCommand } = await import("./inference-runtime.js");
      await runDevicesListCommand(getCtx(), opts);
    });

  devices
    .command("set")
    .summary("Select active compute devices (`auto` or device numbers/IDs)")
    .argument("<selection...>", "Device IDs, indices, or `auto`")
    .option("--json", "Output machine-readable JSON")
    .action(async (selection, opts) => {
      const { runDevicesSetCommand } = await import("./inference-runtime.js");
      await runDevicesSetCommand(getCtx(), selection, opts);
    });

  const memory = program
    .command("memory")
    .summary("Show, set, or reset RAM and VRAM inference memory limits");

  memory
    .command("show", { isDefault: true })
    .summary("Show active RAM & VRAM inference memory budgets and reservations")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runMemoryShowCommand } = await import("./inference-runtime.js");
      await runMemoryShowCommand(getCtx(), opts);
    });

  memory
    .command("set")
    .summary("Configure RAM/VRAM inference caps or reserve margins (e.g. `16G`, `24GiB`, `512MiB`, `auto`)")
    .option("--ram-max <size>", "Maximum host DRAM available for inference")
    .option("--ram-reserve <size>", "Host DRAM reserved for OS & applications")
    .option("--vram-max <size>", "Maximum accelerator VRAM available for inference")
    .option("--vram-reserve <size>", "Accelerator VRAM reserved for display & system")
    .option("--device <id>", "Target specific device ID for VRAM budget")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runMemorySetCommand } = await import("./inference-runtime.js");
      await runMemorySetCommand(getCtx(), opts);
    });

  memory
    .command("reset")
    .summary("Reset RAM & VRAM inference limits back to automatic hardware defaults")
    .option("--device <id>", "Optional device ID to reset")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runMemoryResetCommand } = await import("./inference-runtime.js");
      await runMemoryResetCommand(getCtx(), opts);
    });
}
