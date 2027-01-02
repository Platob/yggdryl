import type { CliContext } from "../lib/context.js";
import {
  formatBytes,
  formatTokPerSec,
  renderLedgerBar,
  renderTable,
} from "../lib/format.js";
import { asRecord, pickArr, pickBool, pickNum, pickStr } from "../lib/normalize.js";

export async function runEngineStatus(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "engine.status",
    {},
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  const { c } = out;

  out.section("Yggdryl 3-Tier Adaptive Engine");
  const goal = pickStr(result, "goal", "optimizationGoal", "optimization_goal") ?? "balanced";
  const backends = pickArr<unknown>(result, "backends", "activeBackends", "active_backends");
  const emaLatency = pickNum(result, "emaLatencyMs", "ema_latency_ms", "ttftMs", "ttft_ms");
  const emaTps = pickNum(result, "emaTokPerSec", "ema_tok_per_sec", "tokPerSec", "tok_per_sec");
  const kvHits = pickNum(result, "prefixCacheHitRate", "prefix_cache_hit_rate", "kvCacheHitRate");
  const specAcc = pickNum(result, "speculativeAcceptRate", "speculative_accept_rate");

  out.kv("Optimization goal", c.cyan(goal));
  if (backends.length > 0) {
    out.kv(
      "Backends",
      backends.map((b) => (typeof b === "string" ? b : pickStr(b, "name", "id") ?? "backend")).join(", "),
    );
  }
  out.kv("EMA throughput", formatTokPerSec(emaTps));
  if (emaLatency !== undefined) out.kv("EMA prefill / TTFT", `${emaLatency.toFixed(1)} ms`);
  if (kvHits !== undefined) {
    const pct = kvHits <= 1 ? kvHits * 100 : kvHits;
    out.kv("Prefix KV hit rate", `${pct.toFixed(1)}%`);
  }
  if (specAcc !== undefined) {
    const pct = specAcc <= 1 ? specAcc * 100 : specAcc;
    out.kv("Speculative accept", `${pct.toFixed(1)}%`);
  }
}

export async function runEngineLedger(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "engine.ledger",
    {},
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  const { c } = out;
  const stores = pickArr<Record<string, unknown>>(result, "stores", "tiers");
  const claims = pickArr<Record<string, unknown>>(result, "entries", "claims", "items");

  out.section("Yggdryl MemoryLedger (Committed vs Reclaimable Cache)");
  if (stores.length === 0) {
    out.println("  No active ledger stores reported.");
  } else {
    for (const s of stores) {
      const name = pickStr(s, "name", "store", "tier", "id") ?? "Store";
      const committed = pickNum(s, "committedBytes", "committed_bytes", "committed") ?? 0;
      const cache = pickNum(s, "cacheBytes", "cache_bytes", "reclaimableBytes", "cache") ?? 0;
      const cap = pickNum(s, "capacityBytes", "capacity_bytes", "totalBytes", "capacity") ?? 0;
      out.kv(name, renderLedgerBar(committed, cache, cap, 24, c));
    }
  }

  if (claims.length > 0) {
    out.println();
    out.section("Ranked Cache & Residency Claims (by seconds_saved_per_byte)");
    const rows = claims.map((entry) => {
      const sspb = pickNum(entry, "secondsSavedPerByte", "seconds_saved_per_byte", "utility");
      return {
        owner: pickStr(entry, "owner", "model", "id", "key") ?? "claim",
        kind: pickStr(entry, "kind", "class", "type") ?? "cache",
        tier: pickStr(entry, "tier", "store") ?? "DRAM",
        bytes: formatBytes(pickNum(entry, "bytes", "sizeBytes", "size_bytes")),
        utility: sspb !== undefined ? sspb.toExponential(2) : "committed",
      };
    });
    out.println(
      renderTable(
        [
          { key: "owner", header: "CLAIM / OWNER" },
          { key: "kind", header: "CLASS" },
          { key: "tier", header: "STORE" },
          { key: "bytes", header: "SIZE", align: "right" },
          { key: "utility", header: "SEC_SAVED/BYTE", align: "right" },
        ],
        rows,
        { color: c, indent: "  " },
      ),
    );
  }
}

export async function runEngineAdmit(
  ctx: CliContext,
  model: string,
  opts: { promptTokens?: number; maxTokens?: number; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "engine.admit",
    {
      model,
      promptTokens: opts.promptTokens,
      prompt_tokens: opts.promptTokens,
      maxTokens: opts.maxTokens,
      max_tokens: opts.maxTokens,
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const admitted = pickBool(result, "admitted", "ok", "fits") ?? true;
  const mode = pickStr(result, "placementMode", "placement_mode", "mode") ?? "3-tier";
  const reqBytes = pickNum(result, "requiredBytes", "required_bytes", "kvBytes");
  const evicted = pickNum(result, "evictedCacheBytes", "evicted_cache_bytes") ?? 0;

  const { out } = ctx;
  out.section(`Engine Admission Verdict: ${model}`);
  out.kv("Admitted", admitted ? out.c.boldGreen("YES") : out.c.red("NO"));
  out.kv("Placement mode", out.c.cyan(mode));
  if (reqBytes !== undefined) out.kv("Workload claim", formatBytes(reqBytes));
  if (evicted > 0) out.kv("Cache reclaimed", formatBytes(evicted));
}

export async function runEngineFlex(
  ctx: CliContext,
  model: string | undefined,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "engine.flex",
    model ? { model } : {},
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const reclaimed = pickNum(result, "reclaimedBytes", "reclaimed_bytes", "freedBytes", "freed_bytes") ?? 0;
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Flexed MemoryLedger${model ? ` for ${ctx.out.c.bold(model)}` : ""}: reclaimed ${ctx.out.c.cyan(formatBytes(reclaimed))} of idle KV & cache claims.`,
  );
}

export async function runEngineGoal(
  ctx: CliContext,
  goal: string | undefined,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "engine.goal",
    goal ? { goal } : {},
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const active = pickStr(result, "goal", "optimizationGoal", "optimization_goal") ?? goal ?? "balanced";
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Active Engine OptimizationGoal: ${ctx.out.c.cyan(active)}`,
  );
}

export async function runEngineImprove(
  ctx: CliContext,
  opts: Record<string, unknown>,
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "engine.improve",
    {
      source: opts["source"],
      target: opts["target"],
      preset: opts["preset"],
      bits: opts["bits"],
      prune: opts["prune"],
    },
    ctx.rpcOptions(),
  );

  if (opts["json"]) {
    ctx.out.json(result);
    return;
  }

  const target = pickStr(result, "target", "outputModel", "output_model", "id") ?? String(opts["target"] ?? "specialized-model");
  const ratio = pickNum(result, "compressionRatio", "compression_ratio");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Completed Yggdryl model specialization -> ${ctx.out.c.bold(target)}${ratio ? ` (${ratio.toFixed(2)}x compression)` : ""}.`,
  );
}

export async function runEngineBenchmark(
  ctx: CliContext,
  opts: { models?: string[]; prompt?: string; maxTokens?: number; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "engine.benchmark",
    {
      models: opts.models,
      prompt: opts.prompt,
      maxTokens: opts.maxTokens,
      max_tokens: opts.maxTokens,
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const runs = Array.isArray(result)
    ? (result as Record<string, unknown>[])
    : pickArr<Record<string, unknown>>(result, "results", "runs", "benchmarks");

  ctx.out.section("Yggdryl 3-Tier Engine Benchmark");
  if (runs.length === 0) {
    const single = asRecord(result);
    ctx.out.kv("Model", pickStr(single, "model", "id") ?? "active");
    ctx.out.kv("Decode speed", formatTokPerSec(pickNum(single, "tokPerSec", "tok_per_sec", "decodeTokPerSec")));
    return;
  }

  const rows = runs.map((r) => ({
    model: pickStr(r, "model", "id", "modelId") ?? "model",
    placement: pickStr(r, "placement", "placementMode", "mode") ?? "3-tier",
    ttft:
      pickNum(r, "ttftMs", "ttft_ms") !== undefined
        ? `${pickNum(r, "ttftMs", "ttft_ms")!.toFixed(1)} ms`
        : "—",
    prefill: formatTokPerSec(pickNum(r, "prefillTokPerSec", "prefill_tok_per_sec")),
    decode: formatTokPerSec(pickNum(r, "decodeTokPerSec", "decode_tok_per_sec", "tokPerSec", "tok_per_sec")),
  }));

  ctx.out.println(
    renderTable(
      [
        { key: "model", header: "MODEL" },
        { key: "placement", header: "PLACEMENT" },
        { key: "ttft", header: "TTFT", align: "right" },
        { key: "prefill", header: "PREFILL", align: "right" },
        { key: "decode", header: "DECODE", align: "right" },
      ],
      rows,
      { color: ctx.out.c, indent: "  " },
    ),
  );
}
