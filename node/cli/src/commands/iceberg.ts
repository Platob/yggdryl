import { Option, type Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";
import { TABLE_STYLES } from "./data.js";

function parseCsvList(val: string): string[] {
  return val
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
}

export function registerIcebergCommand(program: Command, getCtx: () => CliContext): void {
  const iceberg = program
    .command("iceberg")
    .summary("Apache Iceberg v3 (`format-version: 3`) time-travel, branches, DV deletes & zone-map pushdown");

  iceberg
    .command("query")
    .summary("Stream-query an Apache Iceberg v3 table with zone-map pruning & branch/snapshot time-travel")
    .argument("<uri>", "Iceberg table URI")
    .option("-w, --where <sql>", "Pushed-down SQL filter predicate")
    .option("-s, --select <cols>", "Comma-separated projected columns", parseCsvList)
    .option("-l, --limit <n>", "Maximum rows", (v) => Number.parseInt(v, 10))
    .option("--branch <name>", "Target branch or tag name")
    .option("--snapshot <id>", "Time-travel snapshot ID")
    .option("--as-of-ns <ns>", "Time-travel 64-bit UTC nanosecond timestamp")
    .addOption(
      new Option("--style <style>", "Table display style")
        .choices([...TABLE_STYLES])
        .default("box"),
    )
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runIcebergQuery } = await import("./iceberg-runtime.js");
      await runIcebergQuery(getCtx(), uri, opts);
    });

  for (const sub of [
    { name: "schema", summary: "Inspect Iceberg v3 schema, field IDs & timestamptz_ns/variant columns" },
    { name: "stats", summary: "Show Iceberg v3 manifest, data file & column zone-map statistics" },
    { name: "properties", summary: "Show Iceberg v3 table properties" },
    { name: "partition-spec", summary: "Inspect Iceberg v3 partition transforms & spec evolution" },
    { name: "branches", summary: "List Iceberg v3 branches and tags" },
    { name: "snapshots", summary: "List Iceberg v3 snapshot lineage and nanosecond timestamps" },
    { name: "explain", summary: "Explain zone-map PruningVerdict across manifests and data files" },
  ] as const) {
    iceberg
      .command(sub.name)
      .summary(sub.summary)
      .argument("<uri>", "Iceberg table URI")
      .option("-w, --where <sql>", "Optional SQL predicate for pruning/stats")
      .option("--branch <name>", "Branch or tag reference")
      .option("--json", "Output machine-readable JSON")
      .action(async (uri, opts) => {
        const { runIcebergInspectSubcommand } = await import("./iceberg-runtime.js");
        await runIcebergInspectSubcommand(getCtx(), sub.name, uri, opts);
      });
  }

  iceberg
    .command("compact")
    .summary("Compact small data files & apply v3 DeletionVectors")
    .argument("<uri>", "Iceberg table URI")
    .option("--branch <name>", "Target branch")
    .option("--target-size <size>", "Target file size (e.g. `128MiB`)")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runIcebergCompact } = await import("./iceberg-runtime.js");
      await runIcebergCompact(getCtx(), uri, opts);
    });

  iceberg
    .command("expire")
    .summary("Expire historical Iceberg snapshots & orphan metadata")
    .argument("<uri>", "Iceberg table URI")
    .option("--older-than-ns <ns>", "Expire snapshots older than UTC nanosecond timestamp")
    .option("--retain-last <n>", "Minimum recent snapshots to retain", (v) => Number.parseInt(v, 10), 3)
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runIcebergExpire } = await import("./iceberg-runtime.js");
      await runIcebergExpire(getCtx(), uri, opts);
    });

  iceberg
    .command("delete-where")
    .summary("Write Iceberg v3 DeletionVectors matching a SQL predicate")
    .argument("<uri>", "Iceberg table URI")
    .requiredOption("-w, --where <sql>", "SQL delete predicate")
    .option("--branch <name>", "Target branch")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runIcebergDeleteWhere } = await import("./iceberg-runtime.js");
      await runIcebergDeleteWhere(getCtx(), uri, opts);
    });

  iceberg
    .command("create-branch")
    .summary("Create a named Iceberg v3 branch")
    .argument("<uri>", "Iceberg table URI")
    .argument("<name>", "Branch name")
    .option("--snapshot <id>", "Source snapshot ID")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, name, opts) => {
      const { runIcebergRef } = await import("./iceberg-runtime.js");
      await runIcebergRef(getCtx(), "create-branch", uri, name, opts);
    });

  iceberg
    .command("create-tag")
    .summary("Create an immutable Iceberg v3 snapshot tag")
    .argument("<uri>", "Iceberg table URI")
    .argument("<name>", "Tag name")
    .option("--snapshot <id>", "Source snapshot ID")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, name, opts) => {
      const { runIcebergRef } = await import("./iceberg-runtime.js");
      await runIcebergRef(getCtx(), "create-tag", uri, name, opts);
    });

  iceberg
    .command("set-property")
    .summary("Set or update an Iceberg v3 table property")
    .argument("<uri>", "Iceberg table URI")
    .argument("<key>", "Property key")
    .argument("<value>", "Property value")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, key, value, opts) => {
      const { runIcebergSetProperty } = await import("./iceberg-runtime.js");
      await runIcebergSetProperty(getCtx(), uri, key, value, opts);
    });

  iceberg
    .command("update-partition-spec")
    .summary("Evolve Iceberg v3 partition specification transforms")
    .argument("<uri>", "Iceberg table URI")
    .argument("<spec...>", "Partition transform expressions (e.g. `hour(ts_ns)` `bucket(16,user_id)`)")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, spec, opts) => {
      const { runIcebergUpdatePartitionSpec } = await import("./iceberg-runtime.js");
      await runIcebergUpdatePartitionSpec(getCtx(), uri, spec, opts);
    });
}
