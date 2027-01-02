import { Option, type Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";
import { IO_MODES, TABLE_STYLES } from "./data.js";

export const TABLE_FORMATS = [
  "parquet",
  "arrow",
  "iceberg",
  "dram",
  "avro",
  "excel",
  "jsonl",
  "json",
  "csv",
  "tsv",
] as const;

function parseCsvList(val: string): string[] {
  return val
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
}

export function registerTableCommand(program: Command, getCtx: () => CliContext): void {
  const table = program
    .command("table")
    .summary(
      "Universal 10-Format BaseTable I/O (Parquet, Arrow IPC, Iceberg v3, DRAM, Avro, Excel .xlsx, JSONL, JSON, CSV, TSV)",
    );

  table
    .command("read")
    .alias("head")
    .summary("Read & filter structured tables across all 10 formats (including Excel `.xlsx` `--sheet`)")
    .argument("<uri>", "Table URI or path (supports `#SheetName` or `?sheet=SheetName` for `.xlsx`)")
    .option(
      "-f, --format <fmt>",
      `Explicit format (${TABLE_FORMATS.map((f) => `\`${f}\``).join(", ")})`,
    )
    .option("--sheet <name>", "Worksheet name or index for Excel `.xlsx` / `.xlsm` workbooks")
    .option("-w, --where <expr>", "SQL predicate filter pushed down to zone-maps & evaluator")
    .option("-s, --select <cols>", "Comma-separated projected columns", parseCsvList)
    .option("-l, --limit <n>", "Max rows to return", (v) => Number.parseInt(v, 10))
    .option("--offset <n>", "Row offset", (v) => Number.parseInt(v, 10))
    .option("--by <selector>", "Key columns or `BySelector` expression (comma-separated)")
    .option("--order-by <col>", "Ordering column(s) for window/dedup selection")
    .addOption(new Option("--keep <which>", "Row retention on duplicate `--by` keys").choices(["first", "last"]))
    .option("--deduplicate", "Deduplicate rows across key or full row")
    .addOption(
      new Option("--style <style>", "Table display style")
        .choices([...TABLE_STYLES])
        .default("box"),
    )
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runTableRead } = await import("./table-runtime.js");
      await runTableRead(getCtx(), uri, opts);
    });

  table
    .command("write")
    .summary("Write JSON/JSONL rows into any of the 10 table formats across all 6 WriteModes + BySelector")
    .argument("<uri>", "Target table URI or path")
    .option("-i, --input <json-or-file>", "Inline JSON array, `@file.json`, file path, or `-` for stdin")
    .option("-f, --format <fmt>", "Explicit target table format (`parquet`, `arrow`, `iceberg`, `excel`, ...)")
    .option("--sheet <name>", "Target worksheet name when writing Excel `.xlsx`")
    .addOption(
      new Option("-m, --mode <mode>", "Write disposition mode")
        .choices([...IO_MODES])
        .default("append"),
    )
    .option("--by <selector>", "Key columns or `BySelector` predicate for `overwrite-range`, `append-by`, `merge-by`")
    .option("--order-by <col>", "Ordering column(s) when resolving key conflicts")
    .addOption(new Option("--keep <which>", "Conflict tie-breaker (`first` or `last`)").choices(["first", "last"]))
    .option("--compression <codec>", "Compression codec (`zstd`, `snappy`, `gzip`, `lz4`, `none`)")
    .option("--partition-by <cols>", "Comma-separated partition columns", parseCsvList)
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runTableWrite } = await import("./table-runtime.js");
      await runTableWrite(getCtx(), uri, opts);
    });

  table
    .command("convert")
    .summary("Stream-convert & upsert between any two of Yggdryl's 10 table formats (including `.xlsx` sheets)")
    .argument("<source-uri>", "Source table URI")
    .argument("<target-uri>", "Target table URI")
    .option("--source-format <fmt>", "Explicit source format")
    .option("--target-format <fmt>", "Explicit target format")
    .option("--sheet <name>", "Excel worksheet name (applied to `.xlsx` source or target)")
    .option("--source-sheet <name>", "Explicit source Excel worksheet name")
    .option("--target-sheet <name>", "Explicit target Excel worksheet name")
    .addOption(
      new Option("-m, --mode <mode>", "Target write mode")
        .choices([...IO_MODES])
        .default("overwrite"),
    )
    .option("--by <selector>", "Key columns or `BySelector` predicate")
    .option("--order-by <col>", "Ordering column(s) for deduplication/merge")
    .addOption(new Option("--keep <which>", "Conflict tie-breaker").choices(["first", "last"]))
    .option("-w, --where <expr>", "Filter predicate applied while reading source")
    .option("-s, --select <cols>", "Comma-separated projected columns", parseCsvList)
    .option("-l, --limit <n>", "Maximum rows to transfer", (v) => Number.parseInt(v, 10))
    .option("--compression <codec>", "Target compression codec")
    .option("--partition-by <cols>", "Target partition columns", parseCsvList)
    .option("--json", "Output machine-readable JSON")
    .action(async (sourceUri, targetUri, opts) => {
      const { runTableConvert } = await import("./table-runtime.js");
      await runTableConvert(getCtx(), sourceUri, targetUri, opts);
    });

  table
    .command("schema")
    .summary("Inspect Arrow schema, types, nullability & compacted <65 KB metadata for any table URI")
    .argument("<uri>", "Table URI")
    .option("-f, --format <fmt>", "Explicit format")
    .option("--sheet <name>", "Worksheet name for Excel `.xlsx` / `.xlsm`")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runTableSchema } = await import("./table-runtime.js");
      await runTableSchema(getCtx(), uri, opts);
    });

  table
    .command("stats")
    .summary("Inspect row counts, byte sizes, null counts & min/max zone-map statistics")
    .argument("<uri>", "Table URI")
    .option("-f, --format <fmt>", "Explicit format")
    .option("--sheet <name>", "Worksheet name for Excel `.xlsx` / `.xlsm`")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runTableStats } = await import("./table-runtime.js");
      await runTableStats(getCtx(), uri, opts);
    });

  table
    .command("compact")
    .summary("Compact multi-part table segments or small files into optimal row-group chunks")
    .argument("<uri>", "Table directory or Iceberg/Parquet URI")
    .option("-f, --format <fmt>", "Explicit table format")
    .option("--chunk-rows <n>", "Target rows per compacted chunk/file", (v) => Number.parseInt(v, 10))
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runTableCompact } = await import("./table-runtime.js");
      await runTableCompact(getCtx(), uri, opts);
    });
}
