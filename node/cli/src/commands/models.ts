import { Option, type Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export const MODEL_PROVIDERS = ["all", "local", "aws", "bedrock", "sagemaker"] as const;
export type ModelProviderFilter = (typeof MODEL_PROVIDERS)[number];

export function registerModelsCommand(program: Command, getCtx: () => CliContext): void {
  const models = program
    .command("models")
    .alias("model")
    .summary("Discover, plan 3-tier placement, pull, load & tune local and AWS Bedrock/SageMaker models");

  models
    .command("list", { isDefault: true })
    .alias("ls")
    .summary("List local 3-tier & live discovered AWS Bedrock/SageMaker models with placement and tok/s")
    .option("-a, --all", "Include all catalog & unloaded models")
    .option("--hidden", "Include hidden models")
    .addOption(
      new Option(
        "--provider <provider>",
        "Filter by provider (`all`, `local`, `aws`, `bedrock`, `sagemaker`)",
      ).choices([...MODEL_PROVIDERS]),
    )
    .option("--sort <field>", "Sort by `name`, `speed`, or `size`", "speed")
    .option("--family <family>", "Filter by model family")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runModelsList } = await import("./models-runtime.js");
      await runModelsList(getCtx(), opts);
    });

  models
    .command("recommend")
    .summary("Recommend top models >= 10 tok/s for this machine ranked by intelligence index")
    .option("-l, --limit <n>", "Max recommendations to return", (v) => Number.parseInt(v, 10), 10)
    .option("--min-speed <toks>", "Minimum usable tok/s floor", Number.parseFloat, 10)
    .option("--family <family>", "Filter by model family")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runModelsRecommend } = await import("./models-runtime.js");
      await runModelsRecommend(getCtx(), opts);
    });

  models
    .command("search")
    .summary("Search local & HuggingFace catalog models with hardware fit predictions")
    .argument("<query>", "Search query")
    .option("-l, --limit <n>", "Max results", (v) => Number.parseInt(v, 10), 15)
    .option("--sort <by>", "Sort by `intelligence`, `speed`, `size`, or `downloads`")
    .option("--fits", "Only include models fitting within 3-tier hardware budget")
    .option("--min-speed <toks>", "Minimum estimated tok/s", Number.parseFloat)
    .option("--json", "Output machine-readable JSON")
    .action(async (query, opts) => {
      const { runModelsSearch } = await import("./models-runtime.js");
      await runModelsSearch(getCtx(), query, opts);
    });

  const registerShowLike = (name: string, summary: string) => {
    models
      .command(name)
      .summary(summary)
      .argument("<model>", "Model ID or local GGUF/Safetensors file path")
      .option("--json", "Output machine-readable JSON")
      .action(async (model, opts) => {
        const { runModelsShow } = await import("./models-runtime.js");
        await runModelsShow(getCtx(), model, opts);
      });
  };

  registerShowLike(
    "show",
    "Show 3-tier VRAM/DRAM/SSD placement breakdown, MoE experts, KV precision & headers",
  );
  registerShowLike(
    "plan",
    "Compute 3-tier VRAM/DRAM/SSD placement plan & layer split for a model",
  );
  registerShowLike(
    "inspect",
    "Inspect GGUF/Safetensors file headers and 3-tier placement metrics",
  );

  models
    .command("pull")
    .summary("Download and register a model (with optional speculative drafter & context)")
    .argument("<model>", "Model ID, preset, or `hf://` URI")
    .option("--drafter <drafter>", "Attach or pull companion speculative drafter")
    .option("--context <size>", "Negotiated context window (e.g. `64K`, `256k`, `auto`)")
    .option("-f, --force", "Force re-download even if cached")
    .option("--json", "Output machine-readable JSON")
    .action(async (model, opts) => {
      const { runModelsPull } = await import("./models-runtime.js");
      await runModelsPull(getCtx(), model, opts);
    });

  models
    .command("register")
    .summary("Register an external or local model URI into Yggdryl's ModelRegistry")
    .argument("<id>", "Target model ID")
    .argument("<source-uri>", "Source URI (`file://`, `hf://`, `s3://`, local path)")
    .option("--name <display>", "Human-friendly display name")
    .option("--family <family>", "Model architecture family")
    .option("--precision <precision>", "Quantization or tensor precision (e.g. `Q4_K_M`, `BF16`)")
    .option("--params <millions>", "Parameter count in millions", Number.parseFloat)
    .option("--context <tokens>", "Max supported context tokens (e.g. `128K`, `131072`)")
    .option("--json", "Output machine-readable JSON")
    .action(async (id, sourceUri, opts) => {
      const { runModelsRegister } = await import("./models-runtime.js");
      await runModelsRegister(getCtx(), id, sourceUri, opts);
    });

  models
    .command("load")
    .summary("Admit and load a model into the 3-tier Yggdryl Engine")
    .argument("<model-id>", "Model ID to load")
    .option("--context <size>", "Active context window (e.g. `32k`, `64K`, `auto`)")
    .option("--json", "Output machine-readable JSON")
    .action(async (modelId, opts) => {
      const { runModelsLoad } = await import("./models-runtime.js");
      await runModelsLoad(getCtx(), modelId, opts);
    });

  models
    .command("stop")
    .alias("unload")
    .summary("Unload an active model and release committed MemoryLedger claims")
    .argument("[model-id]", "Specific model ID (defaults to active model)")
    .option("--json", "Output machine-readable JSON")
    .action(async (modelId, opts) => {
      const { runModelsStop } = await import("./models-runtime.js");
      await runModelsStop(getCtx(), modelId, opts);
    });

  models
    .command("rm")
    .alias("remove")
    .summary("Remove a model from local registry/cache")
    .argument("<model-id>", "Model ID to remove")
    .option("--json", "Output machine-readable JSON")
    .action(async (modelId, opts) => {
      const { runModelsRemove } = await import("./models-runtime.js");
      await runModelsRemove(getCtx(), modelId, opts);
    });

  models
    .command("hide")
    .summary("Hide a model from default `models list` output")
    .argument("<model-id>", "Model ID")
    .option("--json", "Output machine-readable JSON")
    .action(async (modelId, opts) => {
      const { runModelsVisibility } = await import("./models-runtime.js");
      await runModelsVisibility(getCtx(), modelId, true, opts);
    });

  models
    .command("unhide")
    .summary("Restore a hidden model in `models list` output")
    .argument("<model-id>", "Model ID")
    .option("--json", "Output machine-readable JSON")
    .action(async (modelId, opts) => {
      const { runModelsVisibility } = await import("./models-runtime.js");
      await runModelsVisibility(getCtx(), modelId, false, opts);
    });

  models
    .command("drafter")
    .summary("Configure speculative decoding drafter (`auto`, `none`, `ngram`, or model ID)")
    .argument("<model-id>", "Target primary model ID")
    .argument("<drafter>", "Drafter model ID or `auto` / `none` / `ngram`")
    .option("--json", "Output machine-readable JSON")
    .action(async (modelId, drafter, opts) => {
      const { runModelsDrafter } = await import("./models-runtime.js");
      await runModelsDrafter(getCtx(), modelId, drafter, opts);
    });

  models
    .command("context")
    .summary("Show or update negotiated context window (`32k`, `64K`, `256k`, `1m`, `auto`)")
    .argument("<model-id>", "Model ID")
    .argument("[context]", "Desired context window tokens or `auto`")
    .option("--json", "Output machine-readable JSON")
    .action(async (modelId, contextVal, opts) => {
      const { runModelsContext } = await import("./models-runtime.js");
      await runModelsContext(getCtx(), modelId, contextVal, opts);
    });

  models
    .command("sampling")
    .summary("Configure default sampling parameters for a model")
    .argument("<model-id>", "Model ID")
    .option("--temperature <n>", "Sampling temperature", Number.parseFloat)
    .option("--top-p <n>", "Nucleus sampling top-p", Number.parseFloat)
    .option("--top-k <n>", "Top-k token cutoff", (v) => Number.parseInt(v, 10))
    .option("--repetition-penalty <n>", "Repetition penalty", Number.parseFloat)
    .option("--max-tokens <n>", "Default max output tokens", (v) => Number.parseInt(v, 10))
    .option("--reset", "Reset sampling overrides to model defaults")
    .option("--json", "Output machine-readable JSON")
    .action(async (modelId, opts) => {
      const { runModelsSampling } = await import("./models-runtime.js");
      await runModelsSampling(getCtx(), modelId, opts);
    });

  const folders = models
    .command("folders")
    .summary("Manage watched local GGUF / Safetensors model directories");

  folders
    .command("list", { isDefault: true })
    .summary("List watched local model directories")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runModelsFolders } = await import("./models-runtime.js");
      await runModelsFolders(getCtx(), "list", undefined, opts);
    });

  folders
    .command("add")
    .summary("Add a local directory to scan for GGUF / Safetensors models")
    .argument("<path>", "Directory path")
    .option("--json", "Output machine-readable JSON")
    .action(async (folderPath, opts) => {
      const { runModelsFolders } = await import("./models-runtime.js");
      await runModelsFolders(getCtx(), "add", folderPath, opts);
    });

  folders
    .command("remove")
    .alias("rm")
    .summary("Remove a watched local model directory")
    .argument("<path>", "Directory path")
    .option("--json", "Output machine-readable JSON")
    .action(async (folderPath, opts) => {
      const { runModelsFolders } = await import("./models-runtime.js");
      await runModelsFolders(getCtx(), "remove", folderPath, opts);
    });

  models
    .command("families")
    .summary("List supported model architecture families & tensor layouts")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runModelsFamilies } = await import("./models-runtime.js");
      await runModelsFamilies(getCtx(), opts);
    });

  // Top-level convenience alias: `yggdryl pull <model>`
  program
    .command("pull")
    .summary("Download and register a model (shortcut for `yggdryl models pull`)")
    .argument("<model>", "Model ID, preset, or `hf://` URI")
    .option("--drafter <drafter>", "Attach or pull companion speculative drafter")
    .option("--context <size>", "Negotiated context window (e.g. `64K`, `256k`, `auto`)")
    .option("-f, --force", "Force re-download even if cached")
    .option("--json", "Output machine-readable JSON")
    .action(async (model, opts) => {
      const { runModelsPull } = await import("./models-runtime.js");
      await runModelsPull(getCtx(), model, opts);
    });
}
