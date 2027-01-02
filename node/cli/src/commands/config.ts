import type { Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export function registerConfigCommand(program: Command, getCtx: () => CliContext): void {
  const config = program
    .command("config")
    .summary("Inspect, update, persist, or reset Yggdryl runtime configuration");

  config
    .command("show", { isDefault: true })
    .summary("Display effective Yggdryl configuration")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runConfigShow } = await import("./config-runtime.js");
      await runConfigShow(getCtx(), opts);
    });

  config
    .command("set")
    .summary("Set a configuration key-value pair")
    .argument("<key>", "Dotted configuration key")
    .argument("<value>", "New value")
    .option("--json", "Output machine-readable JSON")
    .action(async (key, value, opts) => {
      const { runConfigSet } = await import("./config-runtime.js");
      await runConfigSet(getCtx(), key, value, opts);
    });

  config
    .command("save")
    .summary("Persist in-memory configuration changes to disk")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runConfigSimple } = await import("./config-runtime.js");
      await runConfigSimple(getCtx(), "config.save", "Saved Yggdryl configuration to disk", opts);
    });

  config
    .command("reset")
    .summary("Reset Yggdryl configuration back to defaults")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runConfigSimple } = await import("./config-runtime.js");
      await runConfigSimple(getCtx(), "config.reset", "Reset Yggdryl configuration to defaults", opts);
    });
}
