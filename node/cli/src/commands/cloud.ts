import type { Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export function registerCloudCommands(program: Command, getCtx: () => CliContext): void {
  const hf = program
    .command("hf")
    .summary("Manage HuggingFace Hub authentication & endpoint settings");

  hf.command("status", { isDefault: true })
    .summary("Show HuggingFace Hub token, cache directory & endpoint status")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runHfStatus } = await import("./cloud-runtime.js");
      await runHfStatus(getCtx(), opts);
    });

  hf.command("login")
    .summary("Configure HuggingFace Hub token or custom mirror endpoint")
    .option("--token <tok>", "HuggingFace access token (`hf_...`)")
    .option("--endpoint <url>", "Custom HuggingFace Hub base URL")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runHfConfigure } = await import("./cloud-runtime.js");
      await runHfConfigure(getCtx(), "login", opts);
    });

  hf.command("logout")
    .summary("Clear stored HuggingFace Hub token")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runHfConfigure } = await import("./cloud-runtime.js");
      await runHfConfigure(getCtx(), "logout", opts);
    });

  const aws = program
    .command("aws")
    .summary("Inspect centralized nanosecond-TTL-cached AwsContext (S3, Bedrock, SageMaker, Glue)");

  aws
    .command("status", { isDefault: true })
    .summary("Show resolved AWS region, 6-stage credential provider chain & TTL status")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsStatus } = await import("./cloud-runtime.js");
      await runAwsStatus(getCtx(), opts);
    });
}
