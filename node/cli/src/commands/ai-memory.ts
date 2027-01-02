import type { Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

function parseCsvList(val: string): string[] {
  return val
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
}

export function registerAiMemoryCommand(program: Command, getCtx: () => CliContext): void {
  const aiMem = program
    .command("ai-memory")
    .summary("Manage the 34-column nanosecond Arrow + Apache Iceberg v3 AI memory store");

  aiMem
    .command("stats", { isDefault: true })
    .summary("Show ArrowMemoryStore record counts, categories, embeddings & Iceberg v3 snapshot stats")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAiMemoryStats } = await import("./ai-memory-runtime.js");
      await runAiMemoryStats(getCtx(), opts);
    });

  aiMem
    .command("remember")
    .summary("Persist a semantic/episodic memory record with 64-bit nanosecond UTC timestamp")
    .argument("<text...>", "Memory text content")
    .option("-c, --category <cat>", "Memory category (`semantic`, `episodic`, `procedural`, `fact`)", "semantic")
    .option("-i, --importance <f>", "Importance weight (0.0 - 1.0)", Number.parseFloat, 0.75)
    .option("-t, --tags <csv>", "Comma-separated tags", parseCsvList)
    .option("--json", "Output machine-readable JSON")
    .action(async (textParts, opts) => {
      const { runAiMemoryRemember } = await import("./ai-memory-runtime.js");
      await runAiMemoryRemember(getCtx(), textParts.join(" "), opts);
    });

  aiMem
    .command("recall")
    .summary("Query and rank relevant memories from ArrowMemoryStore")
    .argument("[query]", "Optional search query")
    .option("-c, --category <cat>", "Filter by category")
    .option("-l, --limit <n>", "Max records", (v) => Number.parseInt(v, 10), 15)
    .option("--json", "Output machine-readable JSON")
    .action(async (query, opts) => {
      const { runAiMemoryRecall } = await import("./ai-memory-runtime.js");
      await runAiMemoryRecall(getCtx(), query, opts);
    });

  aiMem
    .command("audit")
    .summary("Inspect chronological nanosecond audit trail of memory mutations")
    .option("-l, --limit <n>", "Max records", (v) => Number.parseInt(v, 10), 25)
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAiMemoryListSub } = await import("./ai-memory-runtime.js");
      await runAiMemoryListSub(getCtx(), "audit", opts);
    });

  aiMem
    .command("training")
    .summary("List curated training & specialization pairs harvested from high-score turns")
    .option("-l, --limit <n>", "Max records", (v) => Number.parseInt(v, 10), 25)
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAiMemoryListSub } = await import("./ai-memory-runtime.js");
      await runAiMemoryListSub(getCtx(), "training", opts);
    });

  aiMem
    .command("branches")
    .summary("List Iceberg v3 branches backing the AI memory store")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAiMemoryBranches } = await import("./ai-memory-runtime.js");
      await runAiMemoryBranches(getCtx(), opts);
    });

  aiMem
    .command("compact")
    .summary("Compact ArrowMemoryStore Iceberg v3 segments & deletion vectors")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAiMemoryCompact } = await import("./ai-memory-runtime.js");
      await runAiMemoryCompact(getCtx(), opts);
    });

  const dram = program
    .command("dram")
    .summary("Inspect or garbage-collect Yggdryl DramPool (RAM + OS mmap DiskDram auto-spill)");

  dram
    .command("status", { isDefault: true })
    .summary("Show DramPool in-memory slabs, OS mmap spill usage & table allocations")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runDramStatus } = await import("./ai-memory-runtime.js");
      await runDramStatus(getCtx(), opts);
    });

  dram
    .command("gc")
    .summary("Evict unreferenced DramPool buffers and release OS mmap DiskDram spill files")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runDramGc } = await import("./ai-memory-runtime.js");
      await runDramGc(getCtx(), opts);
    });
}
