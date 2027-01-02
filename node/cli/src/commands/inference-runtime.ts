import type { CliContext } from "../lib/context.js";
import {
  formatBandwidth,
  formatBytes,
  parseByteSize,
  renderMeterBar,
  renderTable,
} from "../lib/format.js";
import { asRecord, pickArr, pickBool, pickNum, pickStr } from "../lib/normalize.js";

export async function runHardwareCommand(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "hardware.show",
    {},
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  const { c } = out;

  out.section("Yggdryl 3-Tier Hardware Profile");
  const topo = asRecord(result["topology"] ?? result);
  const prof = asRecord(result["profile"] ?? topo["profile"] ?? result);
  const cpu =
    pickStr(result, "cpu", "cpuBrand", "cpu_brand", "cpuModel") ??
    pickStr(prof, "cpu_brand", "cpuBrand") ??
    "Host CPU";
  const pCores = pickNum(result, "cpuCores", "cpu_cores", "cores") ?? pickNum(prof, "physical_cores", "physicalCores");
  const lCores = pickNum(prof, "logical_cores", "logicalCores");
  const accel =
    pickStr(result, "accelerator", "gpu", "acceleratorName", "gpu_name") ??
    pickStr(prof, "accelerator") ??
    "None (CPU)";
  const tier =
    pickStr(result, "computeTier", "compute_tier", "tier") ??
    pickStr(prof, "tier") ??
    "standard";
  const tflops =
    pickNum(result, "tflops", "fp16Tflops", "fp16_tflops", "compute_tflops") ??
    pickNum(topo, "compute_tflops");
  const unified =
    pickBool(result, "unifiedMemory", "unified_memory", "is_unified_memory") ??
    pickBool(topo, "is_unified_memory", "unifiedMemory") ??
    false;

  const coreSuffix =
    pCores !== undefined
      ? lCores !== undefined && lCores !== pCores
        ? ` (${pCores} physical / ${lCores} logical cores)`
        : ` (${pCores} cores)`
      : "";
  out.kv("CPU", `${cpu}${coreSuffix}`);
  out.kv("Accelerator", accel);
  out.kv("Compute tier", c.cyan(tier));
  if (tflops !== undefined) out.kv("Compute TFLOPS", `${tflops.toFixed(1)} TFLOPS`);
  out.kv("Unified memory", unified ? c.magenta("Yes (Zero-Copy Unified Pool)") : "No (Discrete Tiers)");

  const storesRaw = pickArr<Record<string, unknown>>(result, "stores", "tiers", "memoryStores");
  const stores = storesRaw.length > 0 ? storesRaw : pickArr<Record<string, unknown>>(topo, "stores");
  if (stores.length > 0) {
    out.println();
    out.section("3-Tier Memory Stores");
    const rows = stores.map((s) => {
      const sample = asRecord(s["sample"] ?? s);
      const total =
        pickNum(s, "totalBytes", "total_bytes", "capacityBytes", "capacity_bytes") ??
        pickNum(sample, "total_bytes", "totalBytes") ??
        0;
      const avail =
        pickNum(s, "availableBytes", "available_bytes", "freeBytes", "free_bytes") ??
        pickNum(sample, "available_bytes", "availableBytes") ??
        total;
      const bw =
        pickNum(s, "bandwidthBps", "bandwidth_bps", "bandwidth_bytes_per_sec", "bandwidth") ??
        pickNum(sample, "bandwidth_bytes_per_sec", "bandwidthBps");
      const used = Math.max(0, total - avail);
      return {
        tier: pickStr(s, "tier", "kind", "type") ?? "Tier",
        name: pickStr(s, "name", "id", "label") ?? "store",
        total: formatBytes(total),
        available: formatBytes(avail),
        bandwidth: formatBandwidth(bw),
        usage: renderMeterBar(used, total, 16, c),
      };
    });
    out.println(
      renderTable(
        [
          { key: "tier", header: "TIER" },
          { key: "name", header: "STORE" },
          { key: "total", header: "CAPACITY", align: "right" },
          { key: "available", header: "AVAILABLE", align: "right" },
          { key: "bandwidth", header: "BANDWIDTH", align: "right" },
          { key: "usage", header: "USAGE" },
        ],
        rows,
        { color: c, indent: "  " },
      ),
    );
  }

  const linksRaw = pickArr<Record<string, unknown>>(result, "links", "transferLinks", "transfer_links");
  const links = linksRaw.length > 0 ? linksRaw : pickArr<Record<string, unknown>>(topo, "links");
  if (links.length > 0) {
    out.println();
    out.section("Inter-Tier Transfer Links");
    const linkRows = links.map((l) => {
      const latUs =
        pickNum(l, "latencyUs", "latency_us") ??
        (pickNum(l, "latency_ns", "latencyNs") !== undefined
          ? Math.round((pickNum(l, "latency_ns", "latencyNs") ?? 0) / 1000)
          : undefined);
      const zeroCopy = pickBool(l, "zero_copy_shared", "zeroCopyShared");
      return {
        from: pickStr(l, "from", "from_store_id", "fromStoreId", "source") ?? "—",
        to: pickStr(l, "to", "to_store_id", "toStoreId", "target") ?? "—",
        protocol: pickStr(l, "interconnect", "protocol", "bus") ?? (zeroCopy ? "zero-copy unified" : "DMA/NVMe"),
        bandwidth: formatBandwidth(pickNum(l, "bandwidthBps", "bandwidth_bps", "bandwidth_bytes_per_sec", "bandwidth")),
        latency: latUs !== undefined ? `${latUs} µs` : "—",
      };
    });
    out.println(
      renderTable(
        [
          { key: "from", header: "SOURCE" },
          { key: "to", header: "TARGET" },
          { key: "protocol", header: "INTERCONNECT" },
          { key: "bandwidth", header: "BANDWIDTH", align: "right" },
          { key: "latency", header: "LATENCY", align: "right" },
        ],
        linkRows,
        { color: c, indent: "  " },
      ),
    );
  }
}

export async function runDevicesListCommand(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "devices.list",
    {},
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  const { c } = out;
  const mode = pickStr(result, "selectionMode", "selection_mode", "mode") ?? "auto";
  const devices = Array.isArray(result)
    ? (result as Record<string, unknown>[])
    : pickArr<Record<string, unknown>>(result, "devices", "items");

  out.section(`Compute Devices (selection: ${mode})`);
  if (devices.length === 0) {
    out.println("  No devices reported.");
    return;
  }

  const rows = devices.map((d, idx) => {
    const memBytes = pickNum(
      d,
      "memoryBytes",
      "memory_bytes",
      "vramBytes",
      "vram_bytes",
      "effective_available_bytes",
      "total_bytes",
    );
    const totalBytes = pickNum(d, "total_bytes", "totalBytes");
    const pCores = pickNum(d, "physical_cores", "physicalCores");
    const lCores = pickNum(d, "logical_cores", "logicalCores");
    const memStr =
      memBytes !== undefined
        ? totalBytes !== undefined && totalBytes !== memBytes
          ? `${formatBytes(memBytes)} / ${formatBytes(totalBytes)}`
          : formatBytes(memBytes)
        : pCores !== undefined
          ? `${pCores}P / ${lCores ?? pCores}L cores`
          : "—";
    return {
      index: String(pickNum(d, "index") ?? idx),
      id: pickStr(d, "id", "deviceId", "device_id") ?? `dev-${idx}`,
      name: pickStr(d, "name", "model") ?? "Compute Device",
      backend: pickStr(d, "backend", "kind", "type") ?? "cpu",
      memory: memStr,
      active: pickBool(d, "selected", "active", "enabled") !== false ? c.green("● active") : c.dim("○ disabled"),
    };
  });

  out.println(
    renderTable(
      [
        { key: "index", header: "#", align: "right" },
        { key: "id", header: "ID" },
        { key: "name", header: "DEVICE" },
        { key: "backend", header: "BACKEND" },
        { key: "memory", header: "MEMORY", align: "right" },
        { key: "active", header: "STATUS" },
      ],
      rows,
      { color: c, indent: "  " },
    ),
  );
}

export async function runDevicesSetCommand(
  ctx: CliContext,
  selection: string[],
  opts: { json?: boolean },
): Promise<void> {
  const normalized =
    selection.length === 1 && selection[0]?.toLowerCase() === "auto"
      ? { mode: "auto", selection: ["auto"] }
      : { mode: "explicit", selection };

  const result = await ctx.transport.call<Record<string, unknown>>(
    "devices.set",
    normalized,
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Updated active compute device selection: ${ctx.out.c.cyan(selection.join(", "))}`,
  );
}

function renderMemoryLimitsOutput(ctx: CliContext, result: Record<string, unknown>): void {
  const { out } = ctx;
  const { c } = out;

  out.section("Inference RAM & VRAM Limits");
  const limits = asRecord(result["limits"] ?? result);
  const ram = asRecord(result["ram"] ?? result["hostDram"] ?? limits);
  const vram = asRecord(result["vram"] ?? result["acceleratorVram"] ?? limits);

  const ramMax = pickNum(ram, "maxBytes", "max_bytes", "ramMaxBytes", "ram_max_bytes");
  const ramReserve = pickNum(ram, "reserveBytes", "reserve_bytes", "ramReserveBytes", "ram_reserve_bytes");
  const ramTotal = pickNum(ram, "totalBytes", "total_bytes", "ramTotalBytes", "ram_total_bytes");

  const vramMax = pickNum(vram, "maxBytes", "max_bytes", "vramMaxBytes", "vram_max_bytes");
  const vramReserve = pickNum(vram, "reserveBytes", "reserve_bytes", "vramReserveBytes", "vram_reserve_bytes");
  const vramTotal = pickNum(vram, "totalBytes", "total_bytes", "vramTotalBytes", "vram_total_bytes");

  out.kv(
    "Host DRAM max",
    ramMax !== undefined ? `${c.cyan(formatBytes(ramMax))}${ramTotal ? ` (of ${formatBytes(ramTotal)})` : ""}` : c.dim("auto"),
  );
  out.kv("Host DRAM reserve", ramReserve !== undefined ? formatBytes(ramReserve) : c.dim("auto"));
  out.kv(
    "Accelerator VRAM max",
    vramMax !== undefined ? `${c.cyan(formatBytes(vramMax))}${vramTotal ? ` (of ${formatBytes(vramTotal)})` : ""}` : c.dim("auto"),
  );
  out.kv("Accelerator VRAM rsv", vramReserve !== undefined ? formatBytes(vramReserve) : c.dim("auto"));

  const perDevice = pickArr<Record<string, unknown>>(result, "devices", "perDevice", "per_device");
  if (perDevice.length > 0) {
    out.println();
    const rows = perDevice.map((d) => ({
      device: pickStr(d, "device", "id", "name") ?? "device",
      max: formatBytes(pickNum(d, "maxBytes", "max_bytes", "vramMaxBytes")),
      reserve: formatBytes(pickNum(d, "reserveBytes", "reserve_bytes", "vramReserveBytes")),
      effective: formatBytes(pickNum(d, "effectiveBytes", "effective_bytes", "usableBytes")),
    }));
    out.println(
      renderTable(
        [
          { key: "device", header: "DEVICE" },
          { key: "max", header: "MAX LIMIT", align: "right" },
          { key: "reserve", header: "RESERVED", align: "right" },
          { key: "effective", header: "USABLE BUDGET", align: "right" },
        ],
        rows,
        { color: c, indent: "  " },
      ),
    );
  }
}

export async function runMemoryShowCommand(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "memory.limits.show",
    {},
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  renderMemoryLimitsOutput(ctx, result);
}

export async function runMemorySetCommand(
  ctx: CliContext,
  opts: {
    ramMax?: string;
    ramReserve?: string;
    vramMax?: string;
    vramReserve?: string;
    device?: string;
    json?: boolean;
  },
): Promise<void> {
  if (!opts.ramMax && !opts.ramReserve && !opts.vramMax && !opts.vramReserve) {
    throw new Error(
      "Specify at least one limit flag: `--ram-max`, `--ram-reserve`, `--vram-max`, or `--vram-reserve`.",
    );
  }

  const params: Record<string, unknown> = {};
  if (opts.device) params["device"] = opts.device;
  if (opts.ramMax !== undefined) {
    const parsed = parseByteSize(opts.ramMax);
    params["ramMaxBytes"] = parsed === "auto" ? null : parsed;
    params["ram_max_bytes"] = parsed === "auto" ? null : parsed;
  }
  if (opts.ramReserve !== undefined) {
    const parsed = parseByteSize(opts.ramReserve);
    params["ramReserveBytes"] = parsed === "auto" ? null : parsed;
    params["ram_reserve_bytes"] = parsed === "auto" ? null : parsed;
  }
  if (opts.vramMax !== undefined) {
    const parsed = parseByteSize(opts.vramMax);
    params["vramMaxBytes"] = parsed === "auto" ? null : parsed;
    params["vram_max_bytes"] = parsed === "auto" ? null : parsed;
  }
  if (opts.vramReserve !== undefined) {
    const parsed = parseByteSize(opts.vramReserve);
    params["vramReserveBytes"] = parsed === "auto" ? null : parsed;
    params["vram_reserve_bytes"] = parsed === "auto" ? null : parsed;
  }

  const result = await ctx.transport.call<Record<string, unknown>>(
    "memory.limits.set",
    params,
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  ctx.out.println(`${ctx.out.c.boldGreen("✓")} Updated inference memory limits.`);
  renderMemoryLimitsOutput(ctx, result);
}

export async function runMemoryResetCommand(
  ctx: CliContext,
  opts: { device?: string; json?: boolean },
): Promise<void> {
  const params: Record<string, unknown> = {};
  if (opts.device) params["device"] = opts.device;

  const result = await ctx.transport.call<Record<string, unknown>>(
    "memory.limits.reset",
    params,
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  ctx.out.println(`${ctx.out.c.boldGreen("✓")} Reset inference memory limits to automatic hardware defaults.`);
  renderMemoryLimitsOutput(ctx, result);
}
