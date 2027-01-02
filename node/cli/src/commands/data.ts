import { Option, type Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export const IO_MODES = [
  "append",
  "overwrite",
  "overwrite-range",
  "append-by",
  "merge-by",
  "error-if-exists",
] as const;

export const TABLE_STYLES = [
  "box",
  "plain",
  "markdown",
  "csv",
  "tsv",
  "json",
  "jsonl",
  "vertical",
] as const;

function parseCsvList(val: string): string[] {
  return val
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
}

export function registerDataCommand(program: Command, getCtx: () => CliContext): void {
  const data = program
    .command("data")
    .summary(
      "Universal BaseTable & BaseURI I/O alias (`yggdryl table` + `yggdryl fs` across all 10 formats)",
    );

  data
    .command("read")
    .summary("Read & filter structured datasets from local, S3, HTTP, DRAM, Excel, or Iceberg URIs")
    .argument("<uri>", "Dataset URI or path")
    .option(
      "-f, --format <fmt>",
      "Explicit format (`parquet`, `arrow`, `iceberg`, `dram`, `excel`, `json`, `jsonl`, `csv`, `tsv`, `avro`)",
    )
    .option("--sheet <name>", "Worksheet name for Excel `.xlsx` / `.xlsm`")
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
      const { runDataRead } = await import("./data-runtime.js");
      await runDataRead(getCtx(), uri, opts);
    });

  data
    .command("write")
    .summary("Write JSON/JSONL rows to any dataset URI across all 6 generic I/O modes + BySelector")
    .argument("<uri>", "Target dataset URI or path")
    .option("-i, --input <json-or-file>", "Inline JSON array, `@file.json`, file path, or `-` for stdin")
    .option("-f, --format <fmt>", "Explicit target table format")
    .option("--sheet <name>", "Target worksheet name for Excel `.xlsx`")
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
      const { runDataWrite } = await import("./data-runtime.js");
      await runDataWrite(getCtx(), uri, opts);
    });

  data
    .command("convert")
    .summary("Stream-convert & upsert between any two dataset URIs/formats with pushdown & BySelector")
    .argument("<source-uri>", "Source dataset URI")
    .argument("<target-uri>", "Target dataset URI")
    .option("--source-format <fmt>", "Explicit source format")
    .option("--target-format <fmt>", "Explicit target format")
    .option("--sheet <name>", "Excel worksheet name")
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
      const { runDataConvert } = await import("./data-runtime.js");
      await runDataConvert(getCtx(), sourceUri, targetUri, opts);
    });

  data
    .command("schema")
    .summary("Inspect Arrow schema, types, nullability & column metadata for a dataset URI")
    .argument("<uri>", "Dataset URI")
    .option("-f, --format <fmt>", "Explicit format")
    .option("--sheet <name>", "Worksheet name for Excel `.xlsx` / `.xlsm`")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runDataSchema } = await import("./data-runtime.js");
      await runDataSchema(getCtx(), uri, opts);
    });

  data
    .command("stats")
    .summary("Inspect row counts, byte sizes, null counts & min/max zone-map statistics")
    .argument("<uri>", "Dataset URI")
    .option("-f, --format <fmt>", "Explicit format")
    .option("--sheet <name>", "Worksheet name for Excel `.xlsx` / `.xlsm`")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runDataStats } = await import("./data-runtime.js");
      await runDataStats(getCtx(), uri, opts);
    });

  data
    .command("ls")
    .summary("Stream-list entries under any local, S3, HF, or virtual URI")
    .argument("<uri>", "Directory or file URI")
    .option("-r, --recursive", "List recursively")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runDataLs } = await import("./data-runtime.js");
      await runDataLs(getCtx(), uri, opts);
    });

  data
    .command("glob")
    .summary("Match objects/files across local or remote storage using glob patterns")
    .argument("<pattern>", "URI glob pattern (e.g. `s3://bucket/events/**/*.parquet`)")
    .option("--json", "Output machine-readable JSON")
    .action(async (pattern, opts) => {
      const { runDataGlob } = await import("./data-runtime.js");
      await runDataGlob(getCtx(), pattern, opts);
    });

  data
    .command("compress")
    .summary("Stream-compress a source URI to target URI (`gzip`, `zstd`, `lz4`, `auto`)")
    .argument("<source>", "Source URI")
    .argument("<target>", "Target compressed URI")
    .addOption(
      new Option("--codec <codec>", "Compression codec")
        .choices(["gzip", "zstd", "lz4", "auto"])
        .default("auto"),
    )
    .addOption(
      new Option("--level <level>", "Compression level preset")
        .choices(["fast", "balanced", "best"])
        .default("balanced"),
    )
    .option("--json", "Output machine-readable JSON")
    .action(async (source, target, opts) => {
      const { runDataCompress } = await import("./data-runtime.js");
      await runDataCompress(getCtx(), source, target, opts);
    });

  data
    .command("decompress")
    .summary("Stream-decompress an archive/stream URI to target URI")
    .argument("<source>", "Compressed source URI")
    .argument("<target>", "Decompressed target URI")
    .option("--json", "Output machine-readable JSON")
    .action(async (source, target, opts) => {
      const { runDataDecompress } = await import("./data-runtime.js");
      await runDataDecompress(getCtx(), source, target, opts);
    });

  const zip = data
    .command("zip")
    .summary("Inspect, pack, or unpack multi-entry ZIP archives via BaseURI streams");

  zip
    .command("list")
    .summary("List entries inside a ZIP archive")
    .argument("<archive>", "Archive URI or path")
    .option("--json", "Output machine-readable JSON")
    .action(async (archive, opts) => {
      const { runDataZip } = await import("./data-runtime.js");
      await runDataZip(getCtx(), "list", archive, [], undefined, opts);
    });

  zip
    .command("pack")
    .summary("Pack one or more source URIs/paths into a ZIP archive")
    .argument("<archive>", "Target archive URI or path")
    .argument("<sources...>", "Source files or folders")
    .option("--json", "Output machine-readable JSON")
    .action(async (archive, sources, opts) => {
      const { runDataZip } = await import("./data-runtime.js");
      await runDataZip(getCtx(), "pack", archive, sources, undefined, opts);
    });

  zip
    .command("unpack")
    .summary("Unpack a ZIP archive into a target directory URI/path")
    .argument("<archive>", "Source archive URI or path")
    .argument("<target-dir>", "Target extraction directory")
    .option("--json", "Output machine-readable JSON")
    .action(async (archive, targetDir, opts) => {
      const { runDataZip } = await import("./data-runtime.js");
      await runDataZip(getCtx(), "unpack", archive, [], targetDir, opts);
    });
}
