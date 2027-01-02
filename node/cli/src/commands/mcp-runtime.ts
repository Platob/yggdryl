import { spawn } from "node:child_process";
import type { CliContext } from "../lib/context.js";
import { renderTable } from "../lib/format.js";
import { isRecord, pickArr, pickStr } from "../lib/normalize.js";
import { DEFAULT_DAEMON_ENDPOINT } from "../lib/version.js";

export async function runMcpServe(
  ctx: CliContext,
  opts: { addr?: string; stdio?: boolean; json?: boolean },
): Promise<void> {
  if (opts.stdio) {
    const bin = ctx.daemon.resolveBinary();
    await new Promise<void>((resolve, reject) => {
      const child = spawn(bin, ["mcp-stdio"], {
        env: ctx.env,
        stdio: "inherit",
      });
      child.on("error", reject);
      child.on("exit", (code) => {
        if (code && code !== 0) reject(new Error(`yggdryl-daemon mcp-stdio exited with code ${code}`));
        else resolve();
      });
    });
    return;
  }

  const started = await ctx.daemon.startDaemon({
    addr: opts.addr,
    foreground: false,
  });

  if (opts.json) {
    ctx.out.json(started);
    return;
  }

  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Yggdryl MCP HTTP endpoint ready at ${ctx.out.c.cyan(started.mcpEndpoint)}`,
  );
}

export async function runMcpList(
  ctx: CliContext,
  kind: "tools" | "resources" | "prompts",
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    `mcp.${kind}`,
    {},
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const items = Array.isArray(result)
    ? (result as Record<string, unknown>[])
    : pickArr<Record<string, unknown>>(result, kind, "items");

  ctx.out.section(`Yggdryl MCP ${kind[0]!.toUpperCase()}${kind.slice(1)} (${items.length})`);
  const rows = items.map((item) => ({
    name: pickStr(item, "name", "uri", "id") ?? "—",
    description: pickStr(item, "description", "summary", "mimeType") ?? "",
  }));

  ctx.out.println(
    renderTable(
      [
        { key: "name", header: kind === "resources" ? "RESOURCE URI" : "NAME" },
        { key: "description", header: "DESCRIPTION" },
      ],
      rows,
      { color: ctx.out.c, indent: "  " },
    ),
  );
}

export async function runMcpCall(
  ctx: CliContext,
  tool: string,
  opts: { args?: string; json?: boolean },
): Promise<void> {
  let parsedArgs: Record<string, unknown> = {};
  if (opts.args && opts.args.trim()) {
    const raw = JSON.parse(opts.args) as unknown;
    if (!isRecord(raw)) {
      throw new Error("--args must be a JSON object.");
    }
    parsedArgs = raw;
  }

  const result = await ctx.transport.call<Record<string, unknown>>(
    "mcp.call",
    { tool, name: tool, arguments: parsedArgs },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const content = pickStr(result, "text", "output", "content");
  if (content) {
    ctx.out.println(content);
  } else {
    ctx.out.json(result);
  }
}

export async function runMcpConfig(
  ctx: CliContext,
  opts: { client?: "claude" | "cursor" | "cline" | "codex"; json?: boolean },
): Promise<void> {
  const health = await ctx.transport.health();
  const base = (health?.endpoint ?? ctx.env["YGGDRYL_DAEMON_URL"] ?? DEFAULT_DAEMON_ENDPOINT).replace(/\/$/, "");
  const mcpUrl = `${base}/mcp`;
  const client = opts.client ?? "claude";

  const snippet =
    client === "codex"
      ? {
          mcp_servers: {
            yggdryl: {
              url: mcpUrl,
              stdio: { command: "yggdryl", args: ["mcp", "serve", "--stdio"] },
            },
          },
        }
      : {
          mcpServers: {
            yggdryl: {
              type: "http",
              url: mcpUrl,
              stdioFallback: {
                command: "yggdryl",
                args: ["mcp", "serve", "--stdio"],
              },
            },
          },
        };

  ctx.out.json(snippet);
}
