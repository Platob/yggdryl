import {
  Command,
  CommanderError,
  type CommandUnknownOpts,
  Help,
} from "@commander-js/extra-typings";
import { CliContext } from "./lib/context.js";
import { visibleWidth } from "./lib/output.js";
import { YGGDRYL_VERSION } from "./lib/version.js";
import { registerStatusCommand } from "./commands/status.js";
import { registerServeCommand } from "./commands/serve.js";
import { registerSiteCommand } from "./commands/site.js";
import { registerInferenceCommands } from "./commands/inference.js";
import { registerDoctorCommand } from "./commands/doctor.js";
import { registerModelsCommand } from "./commands/models.js";
import { registerEngineCommand } from "./commands/engine.js";
import { registerAgentsCommand } from "./commands/agents.js";
import { registerChatCommands } from "./commands/chat.js";
import { registerDataCommand } from "./commands/data.js";
import { registerFsCommand } from "./commands/fs.js";
import { registerTableCommand } from "./commands/table.js";
import { registerSqlCommand } from "./commands/sql.js";
import { registerIcebergCommand } from "./commands/iceberg.js";
import { registerUriCommand } from "./commands/uri.js";
import { registerAiMemoryCommand } from "./commands/ai-memory.js";
import { registerConnectionsCommand } from "./commands/connections.js";
import { registerCloudCommands } from "./commands/cloud.js";
import { registerMcpCommand } from "./commands/mcp.js";
import { registerConfigCommand } from "./commands/config.js";
import { registerDocsCommand } from "./commands/docs.js";
import { registerCompletionCommand } from "./commands/completion.js";

const COMMAND_SECTIONS: ReadonlyArray<{ title: string; commands: readonly string[] }> = [
  {
    title: "Service, Web Site, Status, Hardware & Memory Ledger",
    commands: ["status", "serve", "site", "hardware", "devices", "memory", "doctor"],
  },
  {
    title: "Managed Models & 3-Tier Engine",
    commands: ["models", "pull", "engine", "finetune", "benchmark"],
  },
  {
    title: "Managed UUIDv7 Agents, @A2A Hierarchy & Streaming Chat",
    commands: ["ask", "chat", "tui", "agents"],
  },
  {
    title: "Universal Data I/O, DuckDB 2.0 SQL, Apache Iceberg v3 & URI",
    commands: ["fs", "table", "data", "sql", "iceberg", "uri"],
  },
  {
    title: "AI Memory, DRAM Pool, Connections, Cloud & Ecosystem",
    commands: ["ai-memory", "dram", "connections", "hf", "aws", "mcp", "config", "docs", "completion"],
  },
];

function formatRootGroupedHelp(cmd: CommandUnknownOpts, helper: Help, ctx: CliContext): string {
  const { c } = ctx.out;
  const lines: string[] = [];

  lines.push(
    `${c.boldCyan("Yggdryl")} ${c.dim(`v${YGGDRYL_VERSION}`)} — ${cmd.description()}`,
  );
  lines.push("");
  lines.push(`${c.bold("Usage:")} ${helper.commandUsage(cmd)}`);
  lines.push("");

  const visibleCmds = helper.visibleCommands(cmd);
  const cmdMap = new Map<string, CommandUnknownOpts>();
  for (const sub of visibleCmds) {
    cmdMap.set(sub.name(), sub);
  }

  const padWidth = Math.max(22, helper.padWidth(cmd, helper) + 2);
  const assigned = new Set<string>();

  for (const section of COMMAND_SECTIONS) {
    const sectionItems: CommandUnknownOpts[] = [];
    for (const name of section.commands) {
      const found = cmdMap.get(name);
      if (found) {
        sectionItems.push(found);
        assigned.add(name);
      }
    }
    if (sectionItems.length === 0) continue;

    lines.push(c.bold(`${section.title}:`));
    for (const sub of sectionItems) {
      const term = helper.subcommandTerm(sub);
      const desc = helper.subcommandDescription(sub);
      const pad = " ".repeat(Math.max(2, padWidth - visibleWidth(term)));
      lines.push(`  ${c.cyan(term)}${pad}${desc}`);
    }
    lines.push("");
  }

  const remaining = visibleCmds.filter((s) => !assigned.has(s.name()) && s.name() !== "help");
  if (remaining.length > 0) {
    lines.push(c.bold("Additional Commands:"));
    for (const sub of remaining) {
      const term = helper.subcommandTerm(sub);
      const desc = helper.subcommandDescription(sub);
      const pad = " ".repeat(Math.max(2, padWidth - visibleWidth(term)));
      lines.push(`  ${c.cyan(term)}${pad}${desc}`);
    }
    lines.push("");
  }

  const visibleOpts = helper.visibleOptions(cmd);
  if (visibleOpts.length > 0) {
    lines.push(c.bold("Global Options:"));
    for (const opt of visibleOpts) {
      const term = helper.optionTerm(opt);
      const desc = helper.optionDescription(opt);
      const pad = " ".repeat(Math.max(2, padWidth - visibleWidth(term)));
      lines.push(`  ${c.green(term)}${pad}${desc}`);
    }
    lines.push("");
  }

  lines.push(
    c.dim(
      "Run `yggdryl` in an interactive terminal for the TUI, `yggdryl site` for the Web Workbench, or `yggdryl docs`.",
    ),
  );
  return `${lines.join("\n")}\n`;
}

export function createProgram(existingCtx?: CliContext): Command {
  const ctx = existingCtx ?? new CliContext();
  const getCtx = () => ctx;

  const program = new Command()
    .name("yggdryl")
    .description(
      "Unified Local-First 3-Tier Inference Engine, Managed UUIDv7 Agents & Arrow/DuckDB/Iceberg Data Runtime",
    )
    .version(YGGDRYL_VERSION, "-v, --version", "Display Yggdryl CLI version")
    .enablePositionalOptions()
    .showSuggestionAfterError(true)
    .option("--no-color", "Disable ANSI color formatting")
    .option("--auto-serve", "Automatically start background Yggdryl daemon if not running");

  program.configureOutput({
    writeOut: (str) => ctx.stdout.write(str),
    writeErr: (str) => ctx.stderr.write(str),
    outputError: (str, write) => write(ctx.out.c.red(str)),
  });

  program.configureHelp({
    formatHelp(cmd, helper) {
      if (cmd === program) {
        return formatRootGroupedHelp(cmd, helper, ctx);
      }
      return Help.prototype.formatHelp.call(helper, cmd, helper);
    },
  });

  program.hook("preAction", (thisCommand) => {
    const globals = thisCommand.optsWithGlobals() as {
      color?: boolean;
      autoServe?: boolean;
    };
    ctx.applyGlobalFlags(globals);
  });

  // Section 1: Service, Web Site, Status, Hardware & Memory Ledger
  registerStatusCommand(program, getCtx);
  registerServeCommand(program, getCtx);
  registerSiteCommand(program, getCtx);
  registerInferenceCommands(program, getCtx);
  registerDoctorCommand(program, getCtx);

  // Section 2: Managed Models & 3-Tier Engine
  registerModelsCommand(program, getCtx);
  registerEngineCommand(program, getCtx);

  // Section 3: Managed UUIDv7 Agents, @A2A Hierarchy & Streaming Chat
  registerChatCommands(program, getCtx);
  registerAgentsCommand(program, getCtx);

  // Section 4: Universal Filesystem, 10-Format Table Read/Write, DuckDB 2.0 SQL, Apache Iceberg v3 & URI
  registerFsCommand(program, getCtx);
  registerTableCommand(program, getCtx);
  registerDataCommand(program, getCtx);
  registerSqlCommand(program, getCtx);
  registerIcebergCommand(program, getCtx);
  registerUriCommand(program, getCtx);

  // Section 5: AI Memory, DRAM Pool, Connections, Cloud, MCP, Config, Docs & Completions
  registerAiMemoryCommand(program, getCtx);
  registerConnectionsCommand(program, getCtx);
  registerCloudCommands(program, getCtx);
  registerMcpCommand(program, getCtx);
  registerConfigCommand(program, getCtx);
  registerDocsCommand(program, getCtx);
  registerCompletionCommand(program, getCtx);

  return program;
}

function applyExitOverrideRecursive(cmd: CommandUnknownOpts): void {
  cmd.exitOverride();
  for (const sub of cmd.commands) {
    applyExitOverrideRecursive(sub);
  }
}

export async function runCli(
  argv: readonly string[] = process.argv,
  existingCtx?: CliContext,
): Promise<number> {
  const ctx = existingCtx ?? new CliContext();
  const program = createProgram(ctx);
  applyExitOverrideRecursive(program);

  // Detect zero-command invocation (e.g. `yggdryl` or `yggdryl --no-color`)
  const rawUserArgs = argv.slice(2);
  const nonGlobalArgs = rawUserArgs.filter(
    (a) => a !== "--no-color" && a !== "--auto-serve",
  );
  if (nonGlobalArgs.length === 0) {
    if (rawUserArgs.includes("--no-color")) {
      ctx.applyGlobalFlags({ color: false });
    }
    if (rawUserArgs.includes("--auto-serve")) {
      ctx.applyGlobalFlags({ autoServe: true });
    }
    if (ctx.isTTY) {
      const { runWorkbenchTui } = await import("./tui/workbench.js");
      await runWorkbenchTui(ctx, { section: 1 });
    } else {
      program.outputHelp();
    }
    return 0;
  }

  try {
    await program.parseAsync(argv);
    return 0;
  } catch (err) {
    if (err instanceof CommanderError) {
      if (
        err.code === "commander.helpDisplayed" ||
        err.code === "commander.help" ||
        err.code === "commander.version"
      ) {
        return 0;
      }
      return err.exitCode || 1;
    }
    const msg = err instanceof Error ? err.message : String(err);
    ctx.out.errorln(`Error: ${msg}`);
    return 1;
  }
}
