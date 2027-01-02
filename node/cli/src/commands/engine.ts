import { Option, type Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export function registerEngineCommand(program: Command, getCtx: () => CliContext): void {
  const engine = program
    .command("engine")
    .summary("Inspect & control the Yggdryl 3-Tier Engine, MemoryLedger, flex & optimization goals");

  engine
    .command("status", { isDefault: true })
    .summary("Show active inference backends, EMA latency/tok/s, prefix KV cache & speculative stats")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runEngineStatus } = await import("./engine-runtime.js");
      await runEngineStatus(getCtx(), opts);
    });

  engine
    .command("ledger")
    .summary("Inspect per-store MemoryLedger Committed vs Cache claims ranked by seconds_saved_per_byte")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runEngineLedger } = await import("./engine-runtime.js");
      await runEngineLedger(getCtx(), opts);
    });

  engine
    .command("admit")
    .summary("Evaluate admission & 3-tier placement claim for a request workload")
    .argument("<model>", "Model ID")
    .option("--prompt-tokens <n>", "Estimated prompt token count", (v) => Number.parseInt(v, 10), 2048)
    .option("--max-tokens <n>", "Maximum generation tokens", (v) => Number.parseInt(v, 10), 1024)
    .option("--json", "Output machine-readable JSON")
    .action(async (model, opts) => {
      const { runEngineAdmit } = await import("./engine-runtime.js");
      await runEngineAdmit(getCtx(), model, opts);
    });

  engine
    .command("flex")
    .summary("Reclaim idle KV & cache claims across MemoryLedger stores back to committed floor")
    .argument("[model]", "Optional model ID filter")
    .option("--json", "Output machine-readable JSON")
    .action(async (model, opts) => {
      const { runEngineFlex } = await import("./engine-runtime.js");
      await runEngineFlex(getCtx(), model, opts);
    });

  engine
    .command("goal")
    .summary("Show or set the adaptive scheduler OptimizationGoal")
    .addArgument(
      program
        .createArgument("[goal]", "Optimization goal (`balanced`, `low_latency`, `low_cost`, `max_quality`)")
        .choices(["balanced", "low_latency", "low_cost", "max_quality"]),
    )
    .option("--json", "Output machine-readable JSON")
    .action(async (goal, opts) => {
      const { runEngineGoal } = await import("./engine-runtime.js");
      await runEngineGoal(getCtx(), goal, opts);
    });

  const attachImproveOptions = (cmd: Command) =>
    cmd
      .option("--source <model>", "Source model ID")
      .option("--target <id>", "Output compressed/distilled model ID")
      .addOption(
        new Option("--preset <preset>", "Optimization preset")
          .choices(["project", "shrink", "ultra", "custom"])
          .default("project"),
      )
      .addOption(
        new Option("--bits <bits>", "Quantization bit-width").choices(["4", "8"]).argParser((v) => Number.parseInt(v, 10)),
      )
      .option("--prune <threshold>", "Weight magnitude / expert pruning threshold", Number.parseFloat)
      .option("--json", "Output machine-readable JSON")
      .action(async (opts) => {
        const { runEngineImprove } = await import("./engine-runtime.js");
        await runEngineImprove(getCtx(), opts as Record<string, unknown>);
      });

  attachImproveOptions(
    engine
      .command("improve")
      .summary("Quantize, prune, or specialize a model from accumulated AI memory & traces"),
  );

  const attachBenchmarkOptions = (cmd: Command) =>
    cmd
      .option("--models <ids...>", "Model IDs to benchmark")
      .option("--prompt <text>", "Benchmark prompt text")
      .option("--max-tokens <n>", "Tokens to generate per run", (v) => Number.parseInt(v, 10), 128)
      .option("--json", "Output machine-readable JSON")
      .action(async (opts) => {
        const { runEngineBenchmark } = await import("./engine-runtime.js");
        await runEngineBenchmark(getCtx(), opts);
      });

  attachBenchmarkOptions(
    engine
      .command("benchmark")
      .summary("Benchmark prefill TTFT, decode tok/s & 3-tier transfer efficiency across models"),
  );

  // Top-level convenience aliases: `yggdryl finetune`, `yggdryl improve`, `yggdryl benchmark`
  attachImproveOptions(
    program
      .command("finetune")
      .alias("improve")
      .summary("Specialize, quantize, or distill a local model (shortcut for `yggdryl engine improve`)"),
  );

  attachBenchmarkOptions(
    program
      .command("benchmark")
      .summary("Benchmark prefill TTFT & decode tok/s across models (shortcut for `yggdryl engine benchmark`)"),
  );
}
