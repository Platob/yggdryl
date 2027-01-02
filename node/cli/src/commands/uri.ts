import type { Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export function registerUriCommand(program: Command, getCtx: () => CliContext): void {
  program
    .command("uri")
    .summary("Inspect any Yggdryl URI/URL/URN/ARN (`Scheme`, `MediaType`, hashes & parent chain)")
    .argument("<identifier>", "URI, URL, URN, AWS ARN/ARI/ARL, local path, or 'inspect'")
    .argument("[target]", "Target URI when 'inspect' sub-action is specified")
    .option("--json", "Output machine-readable JSON")
    .action(async (identifier, target, opts) => {
      const effective = identifier.toLowerCase() === "inspect" && target ? target : identifier;
      const { runUriInspect } = await import("./uri-runtime.js");
      await runUriInspect(getCtx(), effective, opts);
    });
}
