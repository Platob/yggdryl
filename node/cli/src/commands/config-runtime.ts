import type { CliContext } from "../lib/context.js";
import { isRecord } from "../lib/normalize.js";

function parseSmartScalar(raw: string): unknown {
  if (raw === "true") return true;
  if (raw === "false") return false;
  if (raw === "null") return null;
  if (/^-?[0-9]+(?:\.[0-9]+)?$/.test(raw)) {
    const n = Number(raw);
    if (Number.isFinite(n)) return n;
  }
  if ((raw.startsWith("{") && raw.endsWith("}")) || (raw.startsWith("[") && raw.endsWith("]"))) {
    try {
      return JSON.parse(raw);
    } catch {
      return raw;
    }
  }
  return raw;
}

function flattenEntries(obj: Record<string, unknown>, prefix = ""): Array<[string, string]> {
  const entries: Array<[string, string]> = [];
  for (const [k, v] of Object.entries(obj)) {
    const full = prefix ? `${prefix}.${k}` : k;
    if (isRecord(v)) {
      entries.push(...flattenEntries(v, full));
    } else {
      entries.push([full, typeof v === "string" ? v : JSON.stringify(v)]);
    }
  }
  return entries;
}

export async function runConfigShow(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "config.show",
    {},
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  ctx.out.section("Yggdryl Runtime Configuration");
  for (const [k, v] of flattenEntries(result)) {
    ctx.out.kv(k, v, 30);
  }
}

export async function runConfigSet(
  ctx: CliContext,
  key: string,
  value: string,
  opts: { json?: boolean },
): Promise<void> {
  const parsedValue = parseSmartScalar(value);
  const result = await ctx.transport.call<Record<string, unknown>>(
    "config.set",
    { key, value: parsedValue },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Updated config ${ctx.out.c.bold(key)} = ${ctx.out.c.cyan(String(value))}`,
  );
}

export async function runConfigSimple(
  ctx: CliContext,
  method: "config.save" | "config.reset",
  message: string,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(method, {}, ctx.rpcOptions());
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  ctx.out.println(`${ctx.out.c.boldGreen("✓")} ${message}.`);
}
