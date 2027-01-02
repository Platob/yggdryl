import { mkdir, readFile, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import type { CliContext } from "../lib/context.js";
import { renderTable } from "../lib/format.js";
import { asRecord, isRecord, pickStr } from "../lib/normalize.js";
import { DEFAULT_DAEMON_ENDPOINT } from "../lib/version.js";
import { type HarnessId, SUPPORTED_HARNESSES } from "./connections.js";

export interface HarnessConnectionStatus {
  harness: HarnessId;
  label: string;
  configPath: string;
  connected: boolean;
  openaiEndpoint: string | null;
  mcpEndpoint: string | null;
  model: string | null;
}

const HARNESS_LABELS: Record<HarnessId, string> = {
  "claude-code": "Claude Code",
  cursor: "Cursor",
  opencode: "OpenCode",
  codex: "OpenAI Codex CLI",
  cline: "Cline",
  continue: "Continue.dev",
  "mcp-json": "Portable MCP JSON",
};

export function resolveHarnessHome(env: NodeJS.ProcessEnv): string {
  const override = env["YGGDRYL_HARNESS_HOME"]?.trim();
  if (override) {
    return path.resolve(override);
  }
  return os.homedir();
}

export function resolveHarnessConfigPath(harness: HarnessId, homeDir: string): string {
  switch (harness) {
    case "claude-code":
      return path.join(homeDir, ".claude.json");
    case "cursor":
      return path.join(homeDir, ".cursor", "mcp.json");
    case "opencode":
      return path.join(homeDir, ".config", "opencode", "opencode.json");
    case "codex":
      return path.join(homeDir, ".codex", "config.json");
    case "cline":
      return path.join(homeDir, ".cline", "mcp_settings.json");
    case "continue":
      return path.join(homeDir, ".continue", "config.json");
    case "mcp-json":
      return path.join(homeDir, ".config", "yggdryl", "mcp.json");
  }
}

async function readJsonFileOrEmpty(filePath: string): Promise<Record<string, unknown>> {
  try {
    const raw = await readFile(filePath, "utf8");
    const parsed = JSON.parse(raw) as unknown;
    return isRecord(parsed) ? { ...parsed } : {};
  } catch {
    return {};
  }
}

async function writeJsonFilePretty(filePath: string, data: Record<string, unknown>): Promise<void> {
  await mkdir(path.dirname(filePath), { recursive: true });
  await writeFile(filePath, `${JSON.stringify(data, null, 2)}\n`, "utf8");
}

async function detectLiveBaseAndModel(
  ctx: CliContext,
  overrideEndpoint?: string,
  overrideModel?: string,
): Promise<{ baseEndpoint: string; openaiEndpoint: string; mcpEndpoint: string; model: string }> {
  let baseEndpoint = overrideEndpoint?.trim();
  let detectedModel = overrideModel?.trim();

  if (!baseEndpoint) {
    const health = await ctx.transport.health();
    if (health?.endpoint) {
      baseEndpoint = health.endpoint;
      if (!detectedModel && typeof health.activeModel === "string") {
        detectedModel = health.activeModel;
      }
    }
  }

  if (!detectedModel) {
    try {
      const status = await ctx.transport.call<Record<string, unknown>>("system.status", {}, ctx.rpcOptions());
      const active = status["activeModel"] ?? status["active_model"];
      if (typeof active === "string" && active) {
        detectedModel = active;
      } else if (isRecord(active)) {
        detectedModel = pickStr(active, "id", "modelId", "model_id", "name");
      }
      if (!baseEndpoint) {
        const svc = asRecord(status["service"] ?? status["daemon"]);
        baseEndpoint = pickStr(svc, "endpoint") ?? pickStr(status, "endpoint");
      }
    } catch {
      // Offline connection setup is completely valid; fall back to defaults
    }
  }

  const cleanBase = (baseEndpoint || ctx.env["YGGDRYL_DAEMON_URL"] || DEFAULT_DAEMON_ENDPOINT).replace(/\/$/, "");
  return {
    baseEndpoint: cleanBase,
    openaiEndpoint: `${cleanBase}/v1`,
    mcpEndpoint: `${cleanBase}/mcp`,
    model: detectedModel || "yggdryl-default",
  };
}

export async function inspectHarnessStatus(
  harness: HarnessId,
  homeDir: string,
): Promise<HarnessConnectionStatus> {
  const configPath = resolveHarnessConfigPath(harness, homeDir);
  const doc = await readJsonFileOrEmpty(configPath);

  let connected = false;
  let openaiEndpoint: string | null = null;
  let mcpEndpoint: string | null = null;
  let model: string | null = null;

  if (harness === "opencode") {
    const providers = asRecord(doc["provider"]);
    const ygg = asRecord(providers["yggdryl"]);
    const mcp = asRecord(asRecord(doc["mcp"])["yggdryl"]);
    if (Object.keys(ygg).length > 0 || Object.keys(mcp).length > 0) {
      connected = true;
      openaiEndpoint = pickStr(asRecord(ygg["options"]), "baseURL", "baseUrl") ?? null;
      mcpEndpoint = pickStr(mcp, "url") ?? null;
      const modelsObj = asRecord(ygg["models"]);
      const firstModelKey = Object.keys(modelsObj)[0];
      model = pickStr(ygg, "defaultModel") ?? firstModelKey ?? null;
    }
  } else if (harness === "codex") {
    const providers = asRecord(doc["model_providers"]);
    const ygg = asRecord(providers["yggdryl"]);
    const mcp = asRecord(asRecord(doc["mcp_servers"])["yggdryl"]);
    if (Object.keys(ygg).length > 0 || Object.keys(mcp).length > 0) {
      connected = true;
      openaiEndpoint = pickStr(ygg, "base_url", "baseUrl") ?? null;
      mcpEndpoint = pickStr(mcp, "url") ?? null;
      model = pickStr(ygg, "model") ?? null;
    }
  } else if (harness === "continue") {
    const models = Array.isArray(doc["models"]) ? (doc["models"] as Record<string, unknown>[]) : [];
    const yggModel = models.find((m) => m["yggdrylManaged"] === true || m["provider"] === "yggdryl");
    const mcp = asRecord(asRecord(doc["mcpServers"])["yggdryl"]);
    if (yggModel || Object.keys(mcp).length > 0) {
      connected = true;
      openaiEndpoint = pickStr(yggModel, "apiBase") ?? null;
      mcpEndpoint = pickStr(mcp, "url") ?? null;
      model = pickStr(yggModel, "model") ?? null;
    }
  } else {
    // claude-code, cursor, cline, mcp-json all store mcpServers.yggdryl
    const mcpServers = asRecord(doc["mcpServers"]);
    const ygg = asRecord(mcpServers["yggdryl"]);
    const provider = asRecord(asRecord(doc["providers"])["yggdryl"]);
    if (Object.keys(ygg).length > 0 || Object.keys(provider).length > 0) {
      connected = true;
      mcpEndpoint = pickStr(ygg, "url") ?? null;
      openaiEndpoint =
        pickStr(ygg, "openaiBaseUrl", "openaiEndpoint") ??
        pickStr(provider, "baseUrl") ??
        null;
      model =
        pickStr(ygg, "model", "defaultModel") ??
        pickStr(provider, "model") ??
        null;
    }
  }

  return {
    harness,
    label: HARNESS_LABELS[harness],
    configPath,
    connected,
    openaiEndpoint,
    mcpEndpoint,
    model,
  };
}

async function applyHarnessConnection(
  harness: HarnessId,
  homeDir: string,
  settings: { openaiEndpoint: string; mcpEndpoint: string; model: string },
): Promise<HarnessConnectionStatus> {
  const configPath = resolveHarnessConfigPath(harness, homeDir);
  const doc = await readJsonFileOrEmpty(configPath);

  if (harness === "opencode") {
    const provider = { ...asRecord(doc["provider"]) };
    provider["yggdryl"] = {
      npm: "@ai-sdk/openai-compatible",
      name: "Yggdryl Local 3-Tier Engine",
      defaultModel: settings.model,
      options: {
        baseURL: settings.openaiEndpoint,
        apiKey: "yggdryl-local",
      },
      models: {
        [settings.model]: { name: settings.model },
      },
    };
    const mcp = { ...asRecord(doc["mcp"]) };
    mcp["yggdryl"] = {
      type: "remote",
      url: settings.mcpEndpoint,
      enabled: true,
    };
    doc["provider"] = provider;
    doc["mcp"] = mcp;
  } else if (harness === "codex") {
    const providers = { ...asRecord(doc["model_providers"]) };
    providers["yggdryl"] = {
      name: "Yggdryl",
      base_url: settings.openaiEndpoint,
      wire_api: "chat",
      model: settings.model,
    };
    const mcpServers = { ...asRecord(doc["mcp_servers"]) };
    mcpServers["yggdryl"] = {
      url: settings.mcpEndpoint,
    };
    doc["model_providers"] = providers;
    doc["mcp_servers"] = mcpServers;
  } else if (harness === "continue") {
    const existingModels = Array.isArray(doc["models"])
      ? (doc["models"] as Record<string, unknown>[]).filter((m) => m["yggdrylManaged"] !== true)
      : [];
    existingModels.push({
      title: `Yggdryl (${settings.model})`,
      provider: "openai",
      model: settings.model,
      apiBase: settings.openaiEndpoint,
      apiKey: "yggdryl-local",
      yggdrylManaged: true,
    });
    const mcpServers = { ...asRecord(doc["mcpServers"]) };
    mcpServers["yggdryl"] = {
      url: settings.mcpEndpoint,
    };
    doc["models"] = existingModels;
    doc["mcpServers"] = mcpServers;
  } else {
    const mcpServers = { ...asRecord(doc["mcpServers"]) };
    mcpServers["yggdryl"] = {
      type: "http",
      url: settings.mcpEndpoint,
      openaiBaseUrl: settings.openaiEndpoint,
      model: settings.model,
      stdioFallback: {
        command: "yggdryl",
        args: ["mcp", "serve", "--stdio"],
      },
    };
    doc["mcpServers"] = mcpServers;

    const providers = { ...asRecord(doc["providers"]) };
    providers["yggdryl"] = {
      name: "Yggdryl",
      baseUrl: settings.openaiEndpoint,
      apiKey: "yggdryl-local",
      model: settings.model,
    };
    doc["providers"] = providers;
  }

  await writeJsonFilePretty(configPath, doc);
  return await inspectHarnessStatus(harness, homeDir);
}

async function removeHarnessConnection(
  harness: HarnessId,
  homeDir: string,
): Promise<HarnessConnectionStatus> {
  const configPath = resolveHarnessConfigPath(harness, homeDir);
  const doc = await readJsonFileOrEmpty(configPath);
  if (Object.keys(doc).length === 0) {
    return await inspectHarnessStatus(harness, homeDir);
  }

  if (harness === "opencode") {
    const provider = { ...asRecord(doc["provider"]) };
    delete provider["yggdryl"];
    doc["provider"] = provider;
    const mcp = { ...asRecord(doc["mcp"]) };
    delete mcp["yggdryl"];
    doc["mcp"] = mcp;
  } else if (harness === "codex") {
    const providers = { ...asRecord(doc["model_providers"]) };
    delete providers["yggdryl"];
    doc["model_providers"] = providers;
    const mcp = { ...asRecord(doc["mcp_servers"]) };
    delete mcp["yggdryl"];
    doc["mcp_servers"] = mcp;
  } else if (harness === "continue") {
    if (Array.isArray(doc["models"])) {
      doc["models"] = (doc["models"] as Record<string, unknown>[]).filter(
        (m) => m["yggdrylManaged"] !== true,
      );
    }
    const mcp = { ...asRecord(doc["mcpServers"]) };
    delete mcp["yggdryl"];
    doc["mcpServers"] = mcp;
  } else {
    const mcp = { ...asRecord(doc["mcpServers"]) };
    delete mcp["yggdryl"];
    doc["mcpServers"] = mcp;
    if (isRecord(doc["providers"])) {
      const providers = { ...asRecord(doc["providers"]) };
      delete providers["yggdryl"];
      doc["providers"] = providers;
    }
  }

  await writeJsonFilePretty(configPath, doc);
  return await inspectHarnessStatus(harness, homeDir);
}

export async function runConnectionsList(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const homeDir = resolveHarnessHome(ctx.env);
  const statuses = await Promise.all(
    SUPPORTED_HARNESSES.map((h) => inspectHarnessStatus(h, homeDir)),
  );

  if (opts.json) {
    ctx.out.json({ homeDir, connections: statuses });
    return;
  }

  const { out } = ctx;
  const { c } = out;
  out.section("Yggdryl Coding Agent Harness Connections");
  const rows = statuses.map((s) => ({
    harness: s.harness,
    label: s.label,
    status: s.connected ? c.boldGreen("● connected") : c.dim("○ not connected"),
    model: s.model ?? "—",
    openai: s.openaiEndpoint ?? "—",
    mcp: s.mcpEndpoint ?? "—",
    configPath: s.configPath,
  }));

  out.println(
    renderTable(
      [
        { key: "harness", header: "HARNESS" },
        { key: "label", header: "AGENT CLIENT" },
        { key: "status", header: "STATUS" },
        { key: "model", header: "MODEL" },
        { key: "openai", header: "OPENAI (/v1)" },
        { key: "mcp", header: "MCP (/mcp)" },
      ],
      rows,
      { color: c, indent: "  " },
    ),
  );
}

export async function runConnectionsConnect(
  ctx: CliContext,
  harness: HarnessId,
  opts: { setModel?: string; endpoint?: string; json?: boolean },
): Promise<void> {
  const homeDir = resolveHarnessHome(ctx.env);
  const detected = await detectLiveBaseAndModel(ctx, opts.endpoint, opts.setModel);
  const updated = await applyHarnessConnection(harness, homeDir, {
    openaiEndpoint: detected.openaiEndpoint,
    mcpEndpoint: detected.mcpEndpoint,
    model: detected.model,
  });

  if (opts.json) {
    ctx.out.json(updated);
    return;
  }

  const { out } = ctx;
  out.println(
    `${out.c.boldGreen("✓")} Connected ${out.c.bold(updated.label)} (${harness}) to Yggdryl!`,
  );
  out.kv("Config file", updated.configPath);
  out.kv("OpenAI (/v1)", out.c.cyan(updated.openaiEndpoint ?? detected.openaiEndpoint));
  out.kv("MCP (/mcp)", out.c.cyan(updated.mcpEndpoint ?? detected.mcpEndpoint));
  out.kv("Default model", updated.model ?? detected.model);
}

export async function runConnectionsSync(
  ctx: CliContext,
  harness: HarnessId | undefined,
  opts: { json?: boolean },
): Promise<void> {
  const homeDir = resolveHarnessHome(ctx.env);
  const detected = await detectLiveBaseAndModel(ctx);

  const targets: HarnessId[] = [];
  if (harness) {
    targets.push(harness);
  } else {
    for (const h of SUPPORTED_HARNESSES) {
      const st = await inspectHarnessStatus(h, homeDir);
      if (st.connected) {
        targets.push(h);
      }
    }
  }

  const synced: HarnessConnectionStatus[] = [];
  for (const h of targets) {
    const existing = await inspectHarnessStatus(h, homeDir);
    const updated = await applyHarnessConnection(h, homeDir, {
      openaiEndpoint: detected.openaiEndpoint,
      mcpEndpoint: detected.mcpEndpoint,
      model: detected.model === "yggdryl-default" && existing.model ? existing.model : detected.model,
    });
    synced.push(updated);
  }

  if (opts.json) {
    ctx.out.json({ syncedCount: synced.length, synced });
    return;
  }

  if (synced.length === 0) {
    ctx.out.println(
      ctx.out.c.yellow("No connected harnesses found to sync. Run `yggdryl connections connect <harness>` first."),
    );
    return;
  }

  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Synced ${synced.length} harness connection(s) (${synced.map((s) => s.harness).join(", ")}) -> ${ctx.out.c.cyan(detected.openaiEndpoint)} (model: ${detected.model}).`,
  );
}

export async function runConnectionsRemove(
  ctx: CliContext,
  harness: HarnessId,
  opts: { json?: boolean },
): Promise<void> {
  const homeDir = resolveHarnessHome(ctx.env);
  const updated = await removeHarnessConnection(harness, homeDir);

  if (opts.json) {
    ctx.out.json(updated);
    return;
  }

  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Disconnected ${ctx.out.c.bold(HARNESS_LABELS[harness])} (${harness}) from Yggdryl.`,
  );
}
