import type { CliContext } from "../lib/context.js";
import {
  formatBytes,
  formatContextTokens,
  formatContextUsage,
  formatParamsMillions,
  formatTokPerSec,
  parseContextTokens,
  renderPlacementBar,
  renderTable,
} from "../lib/format.js";
import { asRecord, isRecord, pickArr, pickBool, pickNum, pickStr } from "../lib/normalize.js";
import { DaemonRpcError } from "../server/types.js";

function formatPlacementModeLabel(rawMode: unknown, remoteLabel?: string): string {
  if (typeof rawMode === "string" && rawMode.trim().length > 0) {
    return rawMode;
  }
  if (isRecord(rawMode)) {
    const kind = pickStr(rawMode, "kind", "type");
    switch (kind) {
      case "whole_in_device":
        return "VRAM";
      case "device_plus_host_ram":
        return "VRAM+DRAM";
      case "streamed_from_ram":
        return "Host DRAM";
      case "streamed_from_ssd":
        return "3-Tier SSD";
      case "unfit":
        return remoteLabel ?? "unfit";
      default:
        if (kind) return kind;
    }
  }
  return remoteLabel ?? "3-tier";
}

function renderModelRows(ctx: CliContext, title: string, items: Record<string, unknown>[], includeRank = false): void {
  const { out } = ctx;
  const { c } = out;
  out.section(title);
  if (items.length === 0) {
    out.println("  No matching models found.");
    return;
  }

  const rows = items.map((m, idx) => {
    const spec = asRecord(m["spec"] ?? m["model"] ?? m);
    const plan = asRecord(m["plan"] ?? m["placement"] ?? m);
    const geom = asRecord(m["geometry"] ?? spec["geometry"] ?? m);
    const caps = asRecord(spec["capabilities"]);
    const loc = asRecord(spec["location"]);
    const locKind = pickStr(loc, "kind");
    const providerStr = (pickStr(m, "provider") ?? pickStr(spec, "provider") ?? "").toLowerCase();
    const isSageMaker = locKind === "aws_sagemaker" || providerStr === "sagemaker";
    const isBedrock = locKind === "aws_bedrock" || providerStr === "bedrock" || providerStr === "aws";
    const isRemote = isSageMaker || isBedrock;
    const remoteLabel = isSageMaker ? "AWS SageMaker" : isBedrock ? "AWS Bedrock" : undefined;

    const activeCtx =
      pickNum(m, "activeContext", "active_context", "context", "contextTokens", "negotiatedContext") ??
      pickNum(plan, "served_context_tokens", "negotiatedContext");
    const maxCtx =
      pickNum(m, "maxContext", "max_context", "maxContextTokens", "nativeContext") ??
      pickNum(plan, "native_context_tokens", "nativeContext") ??
      pickNum(caps, "context_length", "contextLength");
    const loaded = pickBool(m, "loaded", "active", "isLoaded", "is_loaded");
    const statusRaw = pickStr(m, "status", "state") ?? (loaded ? "loaded" : isRemote ? "cloud" : "ready");
    const status =
      loaded || statusRaw === "loaded" || statusRaw === "active"
        ? c.boldGreen(`● ${statusRaw}`)
        : statusRaw;

    const rawIq =
      pickNum(m, "intelligenceIndex", "intelligence_index", "iq", "score") ??
      pickNum(plan, "intelligence_index", "intelligenceIndex") ??
      pickNum(geom, "intelligence_index", "intelligenceIndex");
    const iqStr =
      rawIq !== undefined ? (Number.isInteger(rawIq) ? String(rawIq) : rawIq.toFixed(1)) : "—";

    const rawMode =
      m["placement"] ??
      m["placementMode"] ??
      m["placement_mode"] ??
      plan["mode"] ??
      m["mode"];
    const tps =
      pickNum(m, "tokPerSec", "tok_per_sec", "estimatedTokPerSec", "speed") ??
      pickNum(plan, "estimated_decode_tok_per_sec", "tokPerSec", "tok_per_sec");
    const kvRaw =
      pickStr(m, "kvPrecision", "kv_precision", "kvDtype", "kv_dtype") ??
      pickStr(plan, "kv_precision", "kvPrecision") ??
      "FP16";

    return {
      rank: String(pickNum(m, "rank") ?? idx + 1),
      id:
        pickStr(m, "id", "modelId", "model_id", "name") ??
        pickStr(spec, "id", "name") ??
        pickStr(plan, "model_id") ??
        "unknown",
      family: pickStr(m, "family", "arch", "architecture") ?? pickStr(spec, "family") ?? "—",
      quant: pickStr(m, "quant", "precision", "quantization") ?? pickStr(spec, "precision") ?? "—",
      params:
        pickStr(m, "paramsLabel", "params_label") ??
        formatParamsMillions(
          pickNum(m, "paramsMillions", "params_millions", "params") ??
            pickNum(spec, "params_millions", "paramsMillions"),
        ),
      placement: formatPlacementModeLabel(rawMode, remoteLabel),
      speed: isRemote && !tps ? "cloud" : formatTokPerSec(tps),
      context: isRemote && !activeCtx ? formatContextTokens(maxCtx ?? 0) : formatContextUsage(activeCtx, maxCtx),
      kv: kvRaw.toUpperCase(),
      iq: iqStr,
      status,
    };
  });

  const cols = [
    ...(includeRank
      ? [
          { key: "rank", header: "#", align: "right" as const },
          { key: "iq", header: "IQ", align: "right" as const },
        ]
      : []),
    { key: "id", header: "MODEL ID" },
    { key: "family", header: "FAMILY" },
    { key: "quant", header: "QUANT" },
    { key: "params", header: "PARAMS", align: "right" as const },
    { key: "placement", header: "PLACEMENT" },
    { key: "speed", header: "EST. SPEED", align: "right" as const },
    { key: "context", header: "CONTEXT", align: "right" as const },
    { key: "kv", header: "KV" },
    { key: "status", header: "STATUS" },
  ];

  out.println(renderTable(cols, rows, { color: c, indent: "  " }));
}

export async function runModelsList(
  ctx: CliContext,
  opts: {
    all?: boolean;
    hidden?: boolean;
    provider?: string;
    sort?: string;
    family?: string;
    json?: boolean;
  },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "models.list",
    {
      all: Boolean(opts.all),
      hidden: Boolean(opts.hidden),
      ...(opts.provider ? { provider: opts.provider } : {}),
      sort: opts.sort,
      family: opts.family,
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const items = Array.isArray(result)
    ? (result as Record<string, unknown>[])
    : pickArr<Record<string, unknown>>(result, "models", "items");
  const providerSuffix = opts.provider ? ` [provider: ${opts.provider}]` : "";
  renderModelRows(ctx, `Managed Models (${items.length})${providerSuffix}`, items, false);
}

export async function runModelsRecommend(
  ctx: CliContext,
  opts: { limit?: number; minSpeed?: number; family?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "models.recommend",
    {
      limit: opts.limit,
      minSpeed: opts.minSpeed,
      min_speed: opts.minSpeed,
      family: opts.family,
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const items = Array.isArray(result)
    ? (result as Record<string, unknown>[])
    : pickArr<Record<string, unknown>>(result, "recommendations", "models", "items");
  renderModelRows(
    ctx,
    `Recommended Models for This Machine (>= ${opts.minSpeed ?? 10} tok/s usable tier)`,
    items,
    true,
  );
}

export async function runModelsSearch(
  ctx: CliContext,
  query: string,
  opts: { limit?: number; sort?: string; fits?: boolean; minSpeed?: number; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "models.search",
    {
      query,
      limit: opts.limit,
      sort: opts.sort,
      fits: Boolean(opts.fits),
      minSpeed: opts.minSpeed,
      min_speed: opts.minSpeed,
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const items = Array.isArray(result)
    ? (result as Record<string, unknown>[])
    : pickArr<Record<string, unknown>>(result, "results", "models", "items");
  renderModelRows(ctx, `Model Search Results for "${query}" (${items.length})`, items, false);
}

export async function runModelsShow(
  ctx: CliContext,
  model: string,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "models.show",
    { model, id: model },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  const { c } = out;
  const spec = asRecord(result["model"] ?? result["spec"] ?? result);
  const plan = asRecord(result["placement"] ?? result["plan"] ?? result);
  const geom = asRecord(result["geometry"] ?? spec["geometry"] ?? {});
  const caps = asRecord(spec["capabilities"]);
  const loc = asRecord(spec["location"]);
  const locKind = pickStr(loc, "kind");
  const remoteLabel =
    locKind === "aws_sagemaker"
      ? "AWS SageMaker"
      : locKind === "aws_bedrock"
        ? "AWS Bedrock"
        : undefined;

  const id =
    pickStr(result, "id", "modelId", "model_id", "name") ??
    pickStr(spec, "id", "name") ??
    pickStr(plan, "model_id") ??
    model;
  const displayName = pickStr(spec, "display_name", "displayName");
  const family =
    pickStr(result, "family", "architecture", "arch") ??
    pickStr(spec, "family") ??
    "transformer";
  const quant =
    pickStr(result, "quant", "precision", "quantization") ??
    pickStr(spec, "precision") ??
    "—";
  const params =
    pickStr(result, "paramsLabel", "params_label") ??
    formatParamsMillions(
      pickNum(result, "paramsMillions", "params_millions", "params") ??
        pickNum(spec, "params_millions", "paramsMillions"),
    );
  const sizeBytes = pickNum(result, "sizeBytes", "size_bytes", "weightsBytes", "weights_bytes", "total_weight_bytes");
  const mode = formatPlacementModeLabel(
    plan["mode"] ?? plan["placementMode"] ?? plan["placement_mode"] ?? result["placementMode"] ?? result["mode"],
    remoteLabel,
  );
  const tps =
    pickNum(plan, "tokPerSec", "tok_per_sec", "estimatedTokPerSec", "estimated_decode_tok_per_sec") ??
    pickNum(result, "tokPerSec", "tok_per_sec");
  const prefillTps = pickNum(plan, "estimated_prefill_tok_per_sec", "prefillTokPerSec");

  out.section(`Model & 3-Tier Placement Plan: ${id}`);
  if (displayName) out.kv("Display name", displayName);
  out.kv("Family / Arch", `${family} (${params} · ${quant}${sizeBytes ? ` · ${formatBytes(sizeBytes)}` : ""})`);
  out.kv("Placement mode", c.cyan(mode));
  out.kv(
    "Estimated speed",
    `${c.boldGreen(formatTokPerSec(tps))}${prefillTps ? c.dim(` decode · ${prefillTps.toFixed(0)} tok/s prefill`) : ""}`,
  );

  const vramBytes = pickNum(plan, "vramBytes", "vram_bytes") ?? 0;
  const dramBytes = pickNum(plan, "dramBytes", "dram_bytes", "ramBytes", "ram_bytes", "host_ram_bytes") ?? 0;
  const nvmeBytes =
    pickNum(plan, "nvmeBytes", "nvme_bytes", "ssdBytes", "ssd_bytes", "ssd_streamed_bytes", "diskBytes") ?? 0;
  if (vramBytes + dramBytes + nvmeBytes > 0) {
    out.kv("3-Tier residency", renderPlacementBar(vramBytes, dramBytes, nvmeBytes, 24, c));
  }

  const totalLayers = pickNum(plan, "totalLayers", "total_layers", "layers") ?? pickNum(geom, "num_layers");
  const vramLayers = pickNum(plan, "vramLayers", "vram_layers", "gpuLayers", "device_layers");
  const dramLayers = pickNum(plan, "dramLayers", "dram_layers", "cpuLayers", "host_ram_layers");
  const nvmeLayers = pickNum(plan, "nvmeLayers", "nvme_layers", "ssdLayers", "ssd_layers");
  if (totalLayers !== undefined || vramLayers !== undefined || dramLayers !== undefined) {
    out.kv(
      "Layer split",
      `VRAM ${vramLayers ?? 0} · DRAM ${dramLayers ?? 0} · SSD ${nvmeLayers ?? 0}${totalLayers ? ` (total ${totalLayers})` : ""}`,
    );
  }

  const moePct = pickNum(
    plan,
    "residentMoeExpertsPct",
    "resident_moe_experts_pct",
    "moeResidentPct",
    "resident_experts_pct",
  );
  if (moePct !== undefined && (pickBool(geom, "is_moe", "isMoe") !== false || moePct < 100)) {
    out.kv("Resident MoE experts", `${moePct.toFixed(1)}% hot in fast tiers`);
  }

  const activeCtx =
    pickNum(plan, "negotiatedContext", "negotiated_context", "activeContext", "served_context_tokens") ??
    pickNum(result, "activeContext", "context", "contextTokens");
  const maxCtx =
    pickNum(plan, "native_context_tokens", "nativeContext") ??
    pickNum(result, "maxContext", "max_context", "maxContextTokens") ??
    pickNum(caps, "context_length", "contextLength");
  const kvPrec = (
    pickStr(plan, "kvPrecision", "kv_precision") ??
    pickStr(result, "kvPrecision", "kv_precision") ??
    "FP16"
  ).toUpperCase();
  const specMethod =
    pickStr(plan, "speculativeMethod", "speculative_method", "drafter") ??
    pickStr(result, "drafter", "speculativeMethod") ??
    "none";

  out.kv("Context & KV cache", `${formatContextUsage(activeCtx, maxCtx)} @ ${c.cyan(kvPrec)}`);
  out.kv("Speculative decode", specMethod);

  const header =
    result["header"] ??
    result["fileHeader"] ??
    result["file_header"] ??
    result["gguf_header"] ??
    result["safetensors_header"];
  if (isRecord(header) && Object.keys(header).length > 0) {
    out.println();
    out.section("Tensor Container Header");
    const format =
      pickStr(header, "format", "container") ??
      (result["safetensors_header"] ? "Safetensors" : "GGUF");
    const tensorCount = pickNum(header, "tensorCount", "tensor_count", "tensors");
    const metadataKeys = pickNum(header, "metadataCount", "metadata_count", "metadata_kv_count");
    out.kv("Container format", format);
    if (tensorCount !== undefined) out.kv("Tensor count", String(tensorCount));
    if (metadataKeys !== undefined) out.kv("Metadata entries", String(metadataKeys));
    for (const [k, v] of Object.entries(header)) {
      if (
        [
          "format",
          "container",
          "tensorCount",
          "tensor_count",
          "tensors",
          "metadataCount",
          "metadata_count",
          "metadata_kv_count",
        ].includes(k)
      ) {
        continue;
      }
      if (typeof v === "string" || typeof v === "number" || typeof v === "boolean") {
        out.kv(k, String(v));
      }
    }
  }
}

export async function runModelsPull(
  ctx: CliContext,
  model: string,
  opts: { drafter?: string; context?: string; force?: boolean; json?: boolean },
): Promise<void> {
  const parsedContext = opts.context ? parseContextTokens(opts.context) : undefined;
  const result = await ctx.transport.call<Record<string, unknown>>(
    "models.pull",
    {
      model,
      drafter: opts.drafter,
      context: parsedContext === "auto" ? "auto" : parsedContext,
      force: Boolean(opts.force),
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const id = pickStr(result, "id", "modelId", "model_id", "model") ?? model;
  const uri = pickStr(result, "uri", "path", "localUri", "local_uri");
  const bytes = pickNum(result, "sizeBytes", "size_bytes", "bytes");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Pulled model ${ctx.out.c.bold(id)}${bytes ? ` (${formatBytes(bytes)})` : ""}${uri ? ` -> ${ctx.out.c.dim(uri)}` : ""}`,
  );
}

export async function runModelsRegister(
  ctx: CliContext,
  id: string,
  sourceUri: string,
  opts: {
    name?: string;
    family?: string;
    precision?: string;
    params?: number;
    context?: string;
    json?: boolean;
  },
): Promise<void> {
  const parsedContext = opts.context ? parseContextTokens(opts.context) : undefined;
  const result = await ctx.transport.call<Record<string, unknown>>(
    "models.register",
    {
      id,
      sourceUri,
      source_uri: sourceUri,
      name: opts.name,
      family: opts.family,
      precision: opts.precision,
      paramsMillions: opts.params,
      params_millions: opts.params,
      context: parsedContext === "auto" ? undefined : parsedContext,
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Registered model ${ctx.out.c.bold(id)} from ${ctx.out.c.cyan(sourceUri)}.`,
  );
}

export async function runModelsLoad(
  ctx: CliContext,
  modelId: string,
  opts: { context?: string; json?: boolean },
): Promise<void> {
  const parsedContext = opts.context ? parseContextTokens(opts.context) : undefined;
  const result = await ctx.transport.call<Record<string, unknown>>(
    "models.load",
    {
      model: modelId,
      id: modelId,
      context: parsedContext === "auto" ? "auto" : parsedContext,
    },
    ctx.rpcOptions({ autoServe: true }),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const mode = pickStr(result, "placementMode", "placement_mode", "mode") ?? "3-tier";
  const tps = pickNum(result, "tokPerSec", "tok_per_sec");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Loaded ${ctx.out.c.bold(modelId)} into Yggdryl 3-Tier Engine (${mode}${tps ? ` · ${formatTokPerSec(tps)}` : ""}).`,
  );
}

export async function runModelsStop(
  ctx: CliContext,
  modelId: string | undefined,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "models.stop",
    modelId ? { model: modelId, id: modelId } : {},
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const stopped = pickStr(result, "model", "id", "stopped") ?? modelId ?? "active model";
  ctx.out.println(`${ctx.out.c.boldGreen("✓")} Unloaded ${ctx.out.c.bold(stopped)} and reclaimed committed ledger bytes.`);
}

export async function runModelsRemove(
  ctx: CliContext,
  modelId: string,
  opts: { json?: boolean },
): Promise<void> {
  let result: Record<string, unknown>;
  try {
    result = await ctx.transport.call<Record<string, unknown>>(
      "models.rm",
      { model: modelId, id: modelId },
      ctx.rpcOptions(),
    );
  } catch (err) {
    if (err instanceof DaemonRpcError && err.code === -32601) {
      result = await ctx.transport.call<Record<string, unknown>>(
        "models.remove",
        { model: modelId, id: modelId },
        ctx.rpcOptions(),
      );
    } else {
      throw err;
    }
  }

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  ctx.out.println(`${ctx.out.c.boldGreen("✓")} Removed model ${ctx.out.c.bold(modelId)}.`);
}

export async function runModelsVisibility(
  ctx: CliContext,
  modelId: string,
  hidden: boolean,
  opts: { json?: boolean },
): Promise<void> {
  const method = hidden ? "models.hide" : "models.unhide";
  const result = await ctx.transport.call<Record<string, unknown>>(
    method,
    { model: modelId, id: modelId },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Model ${ctx.out.c.bold(modelId)} is now ${hidden ? "hidden" : "visible"}.`,
  );
}

export async function runModelsDrafter(
  ctx: CliContext,
  modelId: string,
  drafter: string,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "models.drafter",
    { model: modelId, id: modelId, drafter },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Configured speculative drafter for ${ctx.out.c.bold(modelId)} -> ${ctx.out.c.cyan(drafter)}.`,
  );
}

export async function runModelsContext(
  ctx: CliContext,
  modelId: string,
  contextSpec: string | undefined,
  opts: { json?: boolean },
): Promise<void> {
  const parsed = contextSpec !== undefined ? parseContextTokens(contextSpec) : undefined;
  const result = await ctx.transport.call<Record<string, unknown>>(
    "models.context",
    {
      model: modelId,
      id: modelId,
      ...(parsed !== undefined ? { context: parsed } : {}),
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const active = pickNum(result, "context", "activeContext", "active_context", "negotiatedContext");
  const max = pickNum(result, "maxContext", "max_context");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Context window for ${ctx.out.c.bold(modelId)}: ${ctx.out.c.cyan(
      active ? formatContextUsage(active, max) : (contextSpec ? (parsed === "auto" ? "auto" : formatContextTokens(parsed)) : "auto"),
    )}`,
  );
}

export async function runModelsSampling(
  ctx: CliContext,
  modelId: string,
  opts: {
    temperature?: number;
    topP?: number;
    topK?: number;
    repetitionPenalty?: number;
    maxTokens?: number;
    reset?: boolean;
    json?: boolean;
  },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "models.sampling",
    {
      model: modelId,
      id: modelId,
      temperature: opts.temperature,
      topP: opts.topP,
      top_p: opts.topP,
      topK: opts.topK,
      top_k: opts.topK,
      repetitionPenalty: opts.repetitionPenalty,
      repetition_penalty: opts.repetitionPenalty,
      maxTokens: opts.maxTokens,
      max_tokens: opts.maxTokens,
      reset: Boolean(opts.reset),
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  out.section(`Sampling Configuration: ${modelId}`);
  const sampling = asRecord(result["sampling"] ?? result);
  out.kv("Temperature", String(pickNum(sampling, "temperature") ?? opts.temperature ?? "default"));
  out.kv("Top-P", String(pickNum(sampling, "topP", "top_p") ?? opts.topP ?? "default"));
  out.kv("Top-K", String(pickNum(sampling, "topK", "top_k") ?? opts.topK ?? "default"));
  out.kv(
    "Repetition penalty",
    String(pickNum(sampling, "repetitionPenalty", "repetition_penalty") ?? opts.repetitionPenalty ?? "default"),
  );
  out.kv("Max tokens", String(pickNum(sampling, "maxTokens", "max_tokens") ?? opts.maxTokens ?? "default"));
}

export async function runModelsFolders(
  ctx: CliContext,
  action: "list" | "add" | "remove",
  folderPath: string | undefined,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "models.folders",
    { action, ...(folderPath ? { path: folderPath } : {}) },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  const folders = Array.isArray(result)
    ? (result as unknown[])
    : pickArr<unknown>(result, "folders", "paths", "items");

  if (action !== "list" && folderPath) {
    out.println(
      `${out.c.boldGreen("✓")} ${action === "add" ? "Added" : "Removed"} watched model folder: ${out.c.cyan(folderPath)}`,
    );
  }

  out.section("Watched Model Folders");
  if (folders.length === 0) {
    out.println("  (no custom folders configured)");
    return;
  }
  for (const item of folders) {
    const p = typeof item === "string" ? item : pickStr(item, "path", "uri") ?? JSON.stringify(item);
    out.println(`  • ${p}`);
  }
}

export async function runModelsFamilies(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "models.families",
    {},
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const families = Array.isArray(result)
    ? (result as unknown[])
    : pickArr<unknown>(result, "families", "items");

  ctx.out.section(`Supported Model Architecture Families (${families.length})`);
  const rows = families.map((f) => {
    if (typeof f === "string") {
      return { family: f, attention: "GQA/MHA", moe: "supported" };
    }
    return {
      family: pickStr(f, "name", "family", "id") ?? "unknown",
      attention: pickStr(f, "attention", "kvLayout", "kv_layout") ?? "GQA",
      moe: pickBool(f, "moe", "supportsMoe") ? "MoE + Dense" : (pickStr(f, "topology", "kind") ?? "Dense"),
    };
  });
  ctx.out.println(
    renderTable(
      [
        { key: "family", header: "FAMILY" },
        { key: "attention", header: "ATTENTION / KV" },
        { key: "moe", header: "TOPOLOGY" },
      ],
      rows,
      { color: ctx.out.c, indent: "  " },
    ),
  );
}
