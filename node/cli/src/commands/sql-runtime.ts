import type { CliContext } from "../lib/context.js";
import type { TableStyle } from "../lib/format.js";
import { pickNum } from "../lib/normalize.js";
import { renderDatasetResultRows } from "./data-runtime.js";

function parseBindings(bindSpecs?: string[]): Record<string, string> {
  const bindings: Record<string, string> = {};
  if (!bindSpecs) return bindings;
  for (const spec of bindSpecs) {
    const eq = spec.indexOf("=");
    if (eq <= 0 || eq === spec.length - 1) {
      throw new Error(`Invalid --bind "${spec}". Expected "<table_name>=<uri>".`);
    }
    const name = spec.slice(0, eq).trim();
    const uri = spec.slice(eq + 1).trim();
    bindings[name] = uri;
  }
  return bindings;
}

export async function runSqlCommand(
  ctx: CliContext,
  query: string,
  opts: {
    bind?: string[];
    out?: string;
    mode?: string;
    by?: string;
    orderBy?: string;
    keep?: "first" | "last";
    limit?: number;
    style?: TableStyle;
    json?: boolean;
  },
): Promise<void> {
  const bindings = parseBindings(opts.bind);
  const result = await ctx.transport.call<Record<string, unknown>>(
    "sql.query",
    {
      query,
      bindings,
      bind: opts.bind,
      out: opts.out,
      outputUri: opts.out,
      output_uri: opts.out,
      mode: opts.mode,
      by: opts.by,
      orderBy: opts.orderBy,
      order_by: opts.orderBy,
      keep: opts.keep,
      limit: opts.limit,
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  if (opts.out && !Array.isArray(result["rows"])) {
    const written = pickNum(result, "rowsWritten", "rows_written", "rowCount", "row_count");
    ctx.out.println(
      `${ctx.out.c.boldGreen("✓")} Executed SQL query -> ${ctx.out.c.cyan(opts.out)}${written !== undefined ? ` (${written} rows, mode: ${opts.mode ?? "overwrite"})` : ""}.`,
    );
    return;
  }

  renderDatasetResultRows(ctx, result, opts.style ?? "box");
}
