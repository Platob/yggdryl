import { Option, type Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";
import { IO_MODES, TABLE_STYLES } from "./data.js";

export function registerSqlCommand(program: Command, getCtx: () => CliContext): void {
  program
    .command("sql")
    .summary("Execute DuckDB 2.0 & pushed-down Arrow Expression SQL across bound dataset URIs")
    .argument("<query>", "SQL query string")
    .option("-b, --bind <name=uri...>", "Bind table alias(es) to local/S3/Iceberg/DRAM URIs (e.g. `events=s3://b/e.parquet`)")
    .option("-o, --out <uri>", "Materialize query output directly into target dataset URI")
    .addOption(
      new Option("-m, --mode <mode>", "Write mode when `--out` is provided")
        .choices([...IO_MODES])
        .default("overwrite"),
    )
    .option("--by <selector>", "Key columns or `BySelector` when writing `--out`")
    .option("--order-by <col>", "Ordering column(s) for deduplication/merge")
    .addOption(new Option("--keep <which>", "Conflict tie-breaker").choices(["first", "last"]))
    .option("-l, --limit <n>", "Maximum rows returned", (v) => Number.parseInt(v, 10))
    .addOption(
      new Option("--style <style>", "Result rendering style")
        .choices([...TABLE_STYLES])
        .default("box"),
    )
    .option("--json", "Output machine-readable JSON")
    .action(async (query, opts) => {
      const { runSqlCommand } = await import("./sql-runtime.js");
      await runSqlCommand(getCtx(), query, opts);
    });
}
