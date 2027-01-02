import type { CliContext } from "../lib/context.js";
import { formatTimestampNs, parseContextTokens, renderTable } from "../lib/format.js";
import { isRecord, pickArr, pickBool, pickNum, pickStr } from "../lib/normalize.js";
import type { Colorizer } from "../lib/output.js";

export async function runAgentsList(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.list",
    {},
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const items = Array.isArray(result)
    ? (result as Record<string, unknown>[])
    : pickArr<Record<string, unknown>>(result, "agents", "items");

  const { out } = ctx;
  const { c } = out;
  out.section(`Managed UUIDv7 Agents (${items.length})`);
  if (items.length === 0) {
    out.println("  No agents found.");
    return;
  }

  const rows = items.map((a) => {
    const active = pickBool(a, "active", "isActive", "is_active");
    return {
      id: pickStr(a, "id", "agentId", "agent_id", "uuid") ?? "—",
      name: active
        ? `${c.boldGreen("●")} ${c.bold(pickStr(a, "name", "role") ?? "agent")}`
        : (pickStr(a, "name", "role") ?? "agent"),
      model: pickStr(a, "model", "modelId", "model_id") ?? "auto",
      mode: pickStr(a, "mode", "kind") ?? "autonomous",
      children: String(
        pickNum(a, "childrenCount", "children_count", "child_count", "childCount") ??
          pickArr(a, "children").length,
      ),
      uri: pickStr(a, "uri") ?? "—",
    };
  });

  out.println(
    renderTable(
      [
        { key: "name", header: "AGENT" },
        { key: "id", header: "UUIDv7" },
        { key: "model", header: "MODEL" },
        { key: "mode", header: "MODE" },
        { key: "children", header: "CHILDREN", align: "right" },
        { key: "uri", header: "URI" },
      ],
      rows,
      { color: c, indent: "  " },
    ),
  );
}

export async function runAgentsInspect(
  ctx: CliContext,
  agent: string | undefined,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.inspect",
    agent ? { agent, id: agent } : {},
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  const ctxObj = isRecord(result["context"]) ? result["context"] : result;
  const profObj = isRecord(result["profile"]) ? result["profile"] : result;
  const name = pickStr(result, "name", "role") ?? pickStr(ctxObj, "name") ?? agent ?? "default";
  const id = pickStr(result, "id", "agentId", "agent_id", "uuid") ?? pickStr(ctxObj, "uuid", "id") ?? "—";
  out.section(`Agent Inspector: ${name}`);
  out.kv("UUIDv7", id);
  out.kv("URI", pickStr(result, "uri") ?? pickStr(ctxObj, "uri") ?? `agent://${name}`);
  out.kv("Model binding", pickStr(result, "model", "modelId", "model_id") ?? pickStr(ctxObj, "model_id", "modelId") ?? "auto");
  out.kv("Execution mode", out.c.cyan(pickStr(result, "mode") ?? pickStr(ctxObj, "mode") ?? "autonomous"));
  const specialty = pickStr(result, "specialty", "domain") ?? pickStr(profObj, "topic", "domain");
  if (specialty) out.kv("Specialty", specialty);
  const sys = pickStr(result, "system", "systemPrompt", "system_prompt") ?? pickStr(ctxObj, "system_prompt", "systemPrompt");
  if (sys) out.kv("System prompt", sys);
  const created = result["createdAtNs"] ?? result["created_at_ns"];
  if (created !== undefined) out.kv("Created (UTC)", formatTimestampNs(created as string | number));

  const children = pickArr<Record<string, unknown>>(result, "children", "specialists");
  if (children.length > 0) {
    out.println();
    out.section(`Nested @A2A Children (${children.length})`);
    for (const ch of children) {
      out.println(
        `  • ${out.c.bold(pickStr(ch, "name") ?? "child")} ${out.c.dim(`[${pickStr(ch, "id", "uuid") ?? "uuid"}]`)} — ${pickStr(ch, "specialty", "topic", "domain") ?? "general"} (${pickStr(ch, "model", "model_id") ?? "auto"})`,
      );
    }
  }
}

function renderAsciiAgentTree(
  node: Record<string, unknown>,
  c: Colorizer,
  prefix = "  ",
  isLast = true,
  isRoot = true,
): string[] {
  const name = pickStr(node, "name", "role") ?? "agent";
  const id = pickStr(node, "id", "agentId", "agent_id", "uuid");
  const model = pickStr(node, "model", "modelId", "model_id");
  const specialty = pickStr(node, "specialty", "domain");

  const connector = isRoot ? "" : isLast ? "└── " : "├── ";
  const badge = [
    id ? c.dim(`[${id.slice(0, 13)}]`) : "",
    specialty ? c.cyan(`@${specialty}`) : "",
    model ? c.dim(`(${model})`) : "",
  ]
    .filter(Boolean)
    .join(" ");

  const lines: string[] = [`${prefix}${connector}${c.bold(name)}${badge ? ` ${badge}` : ""}`];
  const children = pickArr<Record<string, unknown>>(node, "children", "specialists", "nodes");
  const childPrefix = isRoot ? prefix : `${prefix}${isLast ? "    " : "│   "}`;

  children.forEach((child, idx) => {
    lines.push(...renderAsciiAgentTree(child, c, childPrefix, idx === children.length - 1, false));
  });

  return lines;
}

export async function runAgentsTree(
  ctx: CliContext,
  agent: string | undefined,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.tree",
    agent ? { agent, id: agent } : {},
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  ctx.out.section("Recursive @A2A Specialist Agent Hierarchy");
  const preRenderedLines = pickArr<string>(result, "lines");
  if (preRenderedLines.length > 0 && typeof preRenderedLines[0] === "string") {
    for (const line of preRenderedLines) {
      ctx.out.println(`  ${line}`);
    }
    return;
  }
  const treeRoot = isRecord(result["root"]) ? result["root"] : result;
  for (const line of renderAsciiAgentTree(treeRoot, ctx.out.c)) {
    ctx.out.println(line);
  }
}

export async function runAgentsUse(
  ctx: CliContext,
  agent: string,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.use",
    { agent, id: agent },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const active = pickStr(result, "name", "id", "agent") ?? agent;
  ctx.out.println(`${ctx.out.c.boldGreen("✓")} Active UUIDv7 agent switched to ${ctx.out.c.bold(active)}.`);
}

export async function runAgentsCreate(
  ctx: CliContext,
  name: string,
  opts: { model?: string; system?: string; template?: boolean; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.create",
    {
      name,
      model: opts.model,
      system: opts.system,
      template: Boolean(opts.template),
    },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const id = pickStr(result, "id", "agentId", "agent_id", "uuid");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Created UUIDv7 agent ${ctx.out.c.bold(name)}${id ? ` ${ctx.out.c.dim(`[${id}]`)}` : ""}.`,
  );
}

export async function runAgentsFork(
  ctx: CliContext,
  name: string,
  opts: { from?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.fork",
    { name, from: opts.from, source: opts.from },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const id = pickStr(result, "id", "agentId", "agent_id", "uuid");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Forked agent ${ctx.out.c.bold(name)}${id ? ` ${ctx.out.c.dim(`[${id}]`)}` : ""}${opts.from ? ` from ${opts.from}` : ""}.`,
  );
}

export async function runAgentsDelete(
  ctx: CliContext,
  agent: string,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.delete",
    { agent, id: agent },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  ctx.out.println(`${ctx.out.c.boldGreen("✓")} Deleted agent ${ctx.out.c.bold(agent)}.`);
}

export async function runAgentsGc(
  ctx: CliContext,
  opts: { ttl?: number; maxCustom?: number; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.gc",
    {
      ttlSecs: opts.ttl,
      ttl_secs: opts.ttl,
      maxCustom: opts.maxCustom,
      max_custom: opts.maxCustom,
    },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const removed = pickNum(result, "removed", "deletedCount", "deleted_count") ?? 0;
  ctx.out.println(`${ctx.out.c.boldGreen("✓")} Agent GC complete: reclaimed ${removed} expired agent(s).`);
}

export async function runAgentsMode(
  ctx: CliContext,
  mode: string | undefined,
  opts: { agent?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.mode",
    {
      ...(mode ? { mode } : {}),
      ...(opts.agent ? { agent: opts.agent } : {}),
    },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const activeMode = pickStr(result, "mode") ?? mode ?? "autonomous";
  ctx.out.println(`${ctx.out.c.boldGreen("✓")} Agent execution mode: ${ctx.out.c.cyan(activeMode)}`);
}

export async function runAgentsTune(
  ctx: CliContext,
  opts: {
    agent?: string;
    system?: string;
    temperature?: number;
    topP?: number;
    maxTokens?: number;
    context?: string;
    json?: boolean;
  },
): Promise<void> {
  const parsedContext = opts.context ? parseContextTokens(opts.context) : undefined;
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.tune",
    {
      agent: opts.agent,
      system: opts.system,
      temperature: opts.temperature,
      topP: opts.topP,
      top_p: opts.topP,
      maxTokens: opts.maxTokens,
      max_tokens: opts.maxTokens,
      context: parsedContext,
    },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Updated configuration for agent ${ctx.out.c.bold(opts.agent ?? "active")}.`,
  );
}

export async function runAgentsChild(
  ctx: CliContext,
  action: "list" | "add" | "remove" | "show",
  opts: {
    agent?: string;
    name?: string;
    model?: string;
    specialty?: string;
    keywords?: string;
    system?: string;
    json?: boolean;
  },
): Promise<void> {
  const kwList = opts.keywords
    ? opts.keywords
        .split(",")
        .map((k) => k.trim())
        .filter(Boolean)
    : undefined;
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.child",
    {
      action,
      agent: opts.agent,
      name: opts.name,
      child: opts.name,
      model: opts.model,
      specialty: opts.specialty,
      keywords: kwList,
      system: opts.system,
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  if (action === "add") {
    out.println(
      `${out.c.boldGreen("✓")} Attached @A2A child specialist ${out.c.bold(opts.name ?? "specialist")}${opts.specialty ? ` (@${opts.specialty})` : ""}.`,
    );
    return;
  }
  if (action === "remove") {
    out.println(`${out.c.boldGreen("✓")} Detached @A2A child specialist ${out.c.bold(opts.name ?? "child")}.`);
    return;
  }
  if (action === "show") {
    const summary = isRecord(result["summary"]) ? result["summary"] : result;
    const childCtx = isRecord(result["context"]) ? result["context"] : summary;
    out.section(`@A2A Child Specialist: ${pickStr(summary, "name") ?? pickStr(childCtx, "name") ?? opts.name ?? "child"}`);
    out.kv("UUIDv7", pickStr(summary, "id", "uuid") ?? pickStr(childCtx, "uuid", "id") ?? "—");
    out.kv("Specialty", pickStr(summary, "specialty", "domain", "topic") ?? "general");
    out.kv("Model", pickStr(summary, "model", "model_id") ?? pickStr(childCtx, "model_id") ?? "auto");
    return;
  }

  const children = Array.isArray(result)
    ? (result as Record<string, unknown>[])
    : pickArr<Record<string, unknown>>(result, "children", "items");
  out.section(`@A2A Child Specialists (${children.length})`);
  if (children.length === 0) {
    out.println("  (no child specialists attached)");
    return;
  }
  const rows = children.map((ch) => ({
    name: pickStr(ch, "name") ?? "child",
    id: pickStr(ch, "id", "uuid") ?? "—",
    specialty: pickStr(ch, "specialty", "domain", "topic") ?? "general",
    model: pickStr(ch, "model", "model_id") ?? "auto",
  }));
  out.println(
    renderTable(
      [
        { key: "name", header: "SPECIALIST" },
        { key: "id", header: "UUIDv7" },
        { key: "specialty", header: "SPECIALTY" },
        { key: "model", header: "MODEL" },
      ],
      rows,
      { color: out.c, indent: "  " },
    ),
  );
}

export async function runAgentsRoute(
  ctx: CliContext,
  prompt: string,
  opts: { agent?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.route",
    { prompt, agent: opts.agent },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const target =
    pickStr(result, "target", "target_name", "selectedAgent", "selected_agent", "specialist") ??
    "root";
  const pathNames = pickArr<string>(result, "path_names");
  const domain = pickStr(result, "domain");
  const confidence = pickNum(result, "confidence", "score");
  const reason = pickStr(result, "reason", "rationale");
  ctx.out.section("@A2A MoeRouter Decision");
  ctx.out.kv("Selected specialist", ctx.out.c.boldCyan(target));
  if (pathNames.length > 0) ctx.out.kv("Hierarchy path", pathNames.join(" -> "));
  if (domain) ctx.out.kv("Domain", domain);
  if (confidence !== undefined) ctx.out.kv("Confidence", `${(confidence <= 1 ? confidence * 100 : confidence).toFixed(1)}%`);
  if (reason) ctx.out.kv("Rationale", reason);
}

export async function runAgentsDelegate(
  ctx: CliContext,
  prompt: string,
  opts: { to?: string; agent?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.delegate",
    { prompt, to: opts.to, agent: opts.agent },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const responder = pickStr(result, "agent", "specialist", "responder", "to") ?? opts.to ?? "specialist";
  const output = pickStr(result, "response", "content", "output", "reply") ?? "";
  ctx.out.section(`@A2A Delegated Response (${responder})`);
  ctx.out.println(output);
}

export async function runAgentsOptimize(
  ctx: CliContext,
  opts: { agent?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.optimize",
    { agent: opts.agent },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const summary = pickStr(result, "summary", "message", "status") ?? "Prompt & routing weights updated from SelfCritic traces.";
  ctx.out.println(`${ctx.out.c.boldGreen("✓")} Agent SelfImprover complete: ${summary}`);
}

export async function runAgentsHistory(
  ctx: CliContext,
  opts: { agent?: string; limit?: number; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.history",
    { agent: opts.agent, limit: opts.limit },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const turns = Array.isArray(result)
    ? (result as Record<string, unknown>[])
    : pickArr<Record<string, unknown>>(result, "history", "turns", "messages", "items");
  ctx.out.section(`Agent Conversation History (${turns.length} turns)`);
  for (const t of turns) {
    const role = pickStr(t, "role") ?? "assistant";
    const content = pickStr(t, "content", "text") ?? "";
    const ts = t["timestampNs"] ?? t["timestamp_ns"];
    const tag = role === "user" ? ctx.out.c.cyan("[user]") : ctx.out.c.green(`[${role}]`);
    ctx.out.println(`  ${tag}${ts ? ` ${ctx.out.c.dim(formatTimestampNs(ts as number | string))}` : ""} ${content}`);
  }
}

export async function runAgentsSimpleAction(
  ctx: CliContext,
  method: string,
  successText: string,
  opts: { agent?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    method,
    opts.agent ? { agent: opts.agent } : {},
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  ctx.out.println(`${ctx.out.c.boldGreen("✓")} ${successText}.`);
}

export async function runAgentsConsolidate(
  ctx: CliContext,
  opts: { agent?: string; target?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.consolidate",
    { agent: opts.agent, target: opts.target },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const count = pickNum(result, "consolidatedRecords", "consolidated_records", "count");
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Consolidated episodic memory${count !== undefined ? ` (${count} records)` : ""}${opts.target ? ` -> ${opts.target}` : ""}.`,
  );
}

export async function runAgentsReflections(
  ctx: CliContext,
  opts: { limit?: number; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.reflections",
    { limit: opts.limit },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const items = Array.isArray(result)
    ? (result as Record<string, unknown>[])
    : pickArr<Record<string, unknown>>(result, "reflections", "items");
  ctx.out.section(`SelfCritic Reflections (${items.length})`);
  for (const r of items) {
    const score = pickNum(r, "score", "qualityScore", "quality_score");
    const critique = pickStr(r, "critique", "reflection", "content", "summary") ?? "";
    ctx.out.println(`  • ${score !== undefined ? ctx.out.c.cyan(`[score ${score.toFixed(2)}] `) : ""}${critique}`);
  }
}

export async function runAgentsMoe(
  ctx: CliContext,
  prompt: string,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "agents.moe",
    prompt ? { prompt } : {},
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const response = pickStr(result, "response", "content", "output");
  if (response) {
    ctx.out.section("@A2A Mixture-of-Experts Synthesis");
    ctx.out.println(response);
    return;
  }
  const experts = pickArr<Record<string, unknown>>(result, "experts", "specialists");
  ctx.out.section(`@A2A Mixture-of-Experts Topology (${experts.length} specialists)`);
  for (const ex of experts) {
    ctx.out.println(
      `  • ${ctx.out.c.bold(pickStr(ex, "name", "id") ?? "expert")} — ${pickStr(ex, "specialty") ?? "general"} (${pickStr(ex, "model") ?? "auto"})`,
    );
  }
}
