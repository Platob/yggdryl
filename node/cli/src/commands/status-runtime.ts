import type { CliContext } from "../lib/context.js";
import {
  formatBytes,
  formatContextUsage,
  formatTokPerSec,
  renderLedgerBar,
} from "../lib/format.js";
import { asRecord, isRecord, pickArr, pickBool, pickNum, pickStr } from "../lib/normalize.js";
import { computeServerReachability, formatReachabilityLines } from "../server/server-reach.js";
import { YGGDRYL_VERSION } from "../lib/version.js";

import { getWasmRuntimeStatus } from "../server/wasm-interop.js";

export async function runStatusCommand(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const health = await ctx.transport.health();
  const wasmStatus = getWasmRuntimeStatus(ctx.env);
  const payload = await ctx.transport.call<Record<string, unknown>>(
    "system.status",
    {},
    ctx.rpcOptions(),
  );

  const merged = {
    ...(health ? { daemonHealth: health } : {}),
    wasmCore: wasmStatus,
    ...payload,
  };

  if (opts.json) {
    ctx.out.json(merged);
    return;
  }

  const { out } = ctx;
  const { c } = out;

  const service = asRecord(payload["service"] ?? payload["daemon"] ?? health ?? {});
  const isLiveDaemon = Boolean(health?.ok) || pickStr(service, "state", "status") === "running";
  const version =
    pickStr(payload, "version") ??
    pickStr(service, "version") ??
    health?.version ??
    YGGDRYL_VERSION;
  const addr =
    pickStr(service, "address", "addr") ??
    pickStr(payload, "address", "addr") ??
    health?.address;
  const endpoint =
    pickStr(service, "endpoint") ??
    pickStr(payload, "endpoint") ??
    health?.endpoint;

  const reach = computeServerReachability({
    address: addr,
    endpoint,
    openaiEndpoint: pickStr(service, "openaiEndpoint", "openai_endpoint") ?? health?.openaiEndpoint,
    mcpEndpoint: pickStr(service, "mcpEndpoint", "mcp_endpoint") ?? health?.mcpEndpoint,
  });

  out.section("Yggdryl service");
  out.kv(
    "Runtime state",
    isLiveDaemon
      ? `${c.boldGreen("● running")} ${c.dim(`(pid ${health?.pid ?? pickNum(service, "pid") ?? "active"})`)}`
      : `${c.yellow("○ standby")} ${c.dim("(in-process Rust WASM + one-shot RPC · start daemon with `yggdryl serve --background`)")}`,
  );
  out.kv(
    "Rust WASM core",
    wasmStatus.loaded
      ? `${c.boldGreen("● loaded")} ${c.dim(`(@yggdryl/wasm ABI v${wasmStatus.abiVersion ?? 1})`)}`
      : c.dim("○ not staged"),
  );
  out.kv("Version", version);
  out.kv("Bind address", reach.address);
  for (const line of formatReachabilityLines(reach, c)) {
    out.println(line);
  }

  out.println();
  out.section("Active Inference & Agent Runtime");
  const activeModel = payload["activeModel"] ?? payload["active_model"] ?? health?.activeModel;
  if (isRecord(activeModel)) {
    const id = pickStr(activeModel, "id", "modelId", "model_id", "name") ?? "unknown";
    const placement = pickStr(activeModel, "placement", "placementMode", "placement_mode", "mode") ?? "3-tier";
    const tps = pickNum(activeModel, "tokPerSec", "tok_per_sec", "estimatedTokPerSec", "speed");
    const ctxActive = pickNum(activeModel, "context", "activeContext", "active_context", "contextTokens");
    const ctxMax = pickNum(activeModel, "maxContext", "max_context", "maxContextTokens");
    out.kv(
      "Active model",
      `${c.bold(id)} ${c.dim(`(${placement} · ${formatTokPerSec(tps)} · ctx ${formatContextUsage(ctxActive, ctxMax)})`)}`,
    );
  } else if (typeof activeModel === "string" && activeModel.length > 0) {
    out.kv("Active model", c.bold(activeModel));
  } else {
    out.kv("Active model", c.dim("none loaded (run `yggdryl models recommend` or `yggdryl models load <id>`)"));
  }

  const activeAgent = payload["activeAgent"] ?? payload["active_agent"] ?? health?.activeAgent;
  if (isRecord(activeAgent)) {
    const agentName = pickStr(activeAgent, "name", "role") ?? "default";
    const agentId = pickStr(activeAgent, "id", "agentId", "agent_id", "uuid");
    const mode = pickStr(activeAgent, "mode") ?? "autonomous";
    out.kv(
      "Active UUIDv7 agent",
      `${c.bold(agentName)}${agentId ? ` ${c.dim(`[${agentId}]`)}` : ""} ${c.cyan(`(${mode})`)}`,
    );
  } else if (typeof activeAgent === "string" && activeAgent.length > 0) {
    out.kv("Active UUIDv7 agent", c.bold(activeAgent));
  } else {
    out.kv("Active UUIDv7 agent", c.dim("default root agent"));
  }

  const topology = asRecord(payload["topology"] ?? payload["hardware"] ?? payload["deviceTopology"]);
  if (Object.keys(topology).length > 0) {
    out.println();
    out.section("3-Tier DeviceTopology");
    const prof = asRecord(topology["profile"] ?? topology);
    const cpu = pickStr(topology, "cpu", "cpuBrand", "cpu_brand", "cpuModel") ?? pickStr(prof, "cpu_brand", "cpuBrand");
    const pCores = pickNum(prof, "physical_cores", "physicalCores");
    const lCores = pickNum(prof, "logical_cores", "logicalCores");
    const accel =
      pickStr(topology, "accelerator", "gpu", "acceleratorName", "gpu_name") ??
      pickStr(prof, "accelerator") ??
      "CPU-only";
    const tier = pickStr(topology, "computeTier", "compute_tier", "tier") ?? pickStr(prof, "tier");
    const tflops = pickNum(topology, "tflops", "fp16Tflops", "fp16_tflops", "compute_tflops");
    const unified = pickBool(topology, "unifiedMemory", "unified_memory", "is_unified_memory");
    if (cpu) {
      out.kv("CPU", `${cpu}${pCores ? ` (${pCores}P/${lCores ?? pCores}L cores)` : ""}`);
    }
    out.kv(
      "Accelerator",
      `${accel}${tier ? ` · tier ${c.cyan(tier)}` : ""}${tflops ? ` · ${tflops.toFixed(1)} TFLOPS` : ""}${unified ? ` · ${c.magenta("Unified Memory")}` : ""}`,
    );
  }

  const ledger = payload["memoryLedger"] ?? payload["memory_ledger"] ?? payload["ledger"];
  const stores = isRecord(ledger)
    ? pickArr<Record<string, unknown>>(ledger, "stores", "tiers")
    : Array.isArray(ledger)
      ? (ledger as Record<string, unknown>[])
      : [];

  if (stores.length > 0) {
    out.println();
    out.section("Yggdryl MemoryLedger");
    for (const store of stores) {
      const label = pickStr(store, "name", "tier", "store", "id") ?? "Store";
      const committed = pickNum(store, "committedBytes", "committed_bytes", "committed") ?? 0;
      const cache = pickNum(store, "cacheBytes", "cache_bytes", "reclaimableBytes", "cache") ?? 0;
      const capacity = pickNum(store, "capacityBytes", "capacity_bytes", "budget_bytes", "totalBytes", "capacity") ?? 0;
      out.kv(label, renderLedgerBar(committed, cache, capacity, 22, c));
    }
  }

  const dramRaw = asRecord(payload["dramPool"] ?? payload["dram_pool"] ?? payload["dram"]);
  const dram = Object.keys(asRecord(dramRaw["stats"])).length > 0 ? asRecord(dramRaw["stats"]) : dramRaw;
  const duckdb = payload["duckdbReady"] ?? payload["duckdb_ready"] ?? payload["duckdb"];
  if (Object.keys(dram).length > 0 || duckdb !== undefined) {
    out.println();
    out.section("Data & Memory Engines");
    if (Object.keys(dram).length > 0) {
      const ramUsed = pickNum(dram, "ramUsedBytes", "ram_used_bytes", "usedBytes");
      const ramCap = pickNum(dram, "ramCapacityBytes", "ram_capacity_bytes", "ram_cap_bytes", "capacityBytes");
      const spilled = pickNum(dram, "diskSpillBytes", "disk_spill_bytes", "disk_used_bytes", "spilledBytes") ?? 0;
      out.kv(
        "DramPool",
        `${formatBytes(ramUsed)} / ${formatBytes(ramCap)} RAM${spilled > 0 ? ` · ${formatBytes(spilled)} mmap spill` : " · ready"}`,
      );
    }
    const duckStr =
      typeof duckdb === "boolean"
        ? duckdb
          ? c.green("ready (DuckDB 2.0 + Arrow + Iceberg v3)")
          : c.yellow("unavailable")
        : isRecord(duckdb)
          ? c.green(`ready (${pickStr(duckdb, "version") ?? "DuckDB 2.0"})`)
          : c.green("ready");
    out.kv("Analytical SQL", duckStr);
  }
}
