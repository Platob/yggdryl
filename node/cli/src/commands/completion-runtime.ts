import type { CliContext } from "../lib/context.js";
import type { CompletionShell } from "./completion.js";
import { DOC_TOPICS } from "./docs.js";
import { SUPPORTED_HARNESSES } from "./connections.js";

const SUBCOMMAND_TREE: Record<string, readonly string[]> = {
  status: ["--json"],
  serve: ["--addr", "--port", "--network", "--background", "--stop", "--json"],
  hardware: ["--json"],
  devices: ["list", "set", "--json"],
  memory: ["show", "set", "reset", "--ram-max", "--ram-reserve", "--vram-max", "--vram-reserve", "--device", "--json"],
  doctor: ["--json"],
  models: [
    "list",
    "recommend",
    "search",
    "show",
    "plan",
    "inspect",
    "pull",
    "register",
    "load",
    "stop",
    "rm",
    "hide",
    "unhide",
    "drafter",
    "context",
    "sampling",
    "folders",
    "families",
  ],
  pull: ["--drafter", "--context", "--force", "--json"],
  engine: ["status", "ledger", "admit", "flex", "goal", "improve", "benchmark"],
  finetune: ["--source", "--target", "--preset", "--bits", "--prune", "--json"],
  improve: ["--source", "--target", "--preset", "--bits", "--prune", "--json"],
  benchmark: ["--models", "--prompt", "--max-tokens", "--json"],
  ask: ["--agent", "--model", "--max-tokens", "--temperature", "--no-stream", "--json"],
  chat: ["--agent", "--model", "--section"],
  tui: ["--agent", "--model", "--section"],
  agents: [
    "list",
    "show",
    "inspect",
    "tree",
    "use",
    "new",
    "fork",
    "rm",
    "gc",
    "mode",
    "tune",
    "child",
    "route",
    "delegate",
    "optimize",
    "history",
    "undo",
    "clear",
    "consolidate",
    "reflections",
    "moe",
  ],
  fs: [
    "ls",
    "glob",
    "cat",
    "read",
    "put",
    "write",
    "cp",
    "mv",
    "rm",
    "stat",
    "headers",
    "hash",
    "compress",
    "decompress",
    "zip",
  ],
  table: [
    "read",
    "head",
    "write",
    "convert",
    "schema",
    "stats",
    "compact",
  ],
  data: [
    "read",
    "write",
    "convert",
    "schema",
    "stats",
    "ls",
    "glob",
    "compress",
    "decompress",
    "zip",
  ],
  sql: [
    "--bind",
    "--out",
    "--mode",
    "--by",
    "--order-by",
    "--keep",
    "--limit",
    "--style",
    "--install-duckdb-ext",
    "--json",
  ],
  iceberg: [
    "query",
    "schema",
    "stats",
    "properties",
    "partition-spec",
    "branches",
    "snapshots",
    "explain",
    "compact",
    "expire",
    "delete-where",
    "create-branch",
    "create-tag",
    "set-property",
    "update-partition-spec",
  ],
  uri: ["--json"],
  "ai-memory": ["stats", "remember", "recall", "audit", "training", "branches", "compact"],
  dram: ["status", "gc"],
  connections: ["list", "add", "connect", "sync", "remove", ...SUPPORTED_HARNESSES],
  hf: ["status", "login", "logout"],
  aws: ["status", "validate", "s3tables", "iam", "sso", "bedrock"],
  mcp: ["serve", "tools", "resources", "prompts", "call", "config"],
  config: ["show", "set", "save", "reset"],
  docs: ["show", "build", "serve", ...DOC_TOPICS, "--json"],
  completion: ["bash", "zsh", "fish", "powershell"],
};

const TOP_LEVEL_COMMANDS = Object.keys(SUBCOMMAND_TREE);
const GLOBAL_FLAGS = ["--help", "--version", "--no-color", "--auto-serve"];

export function generateCompletionScript(shell: CompletionShell): string {
  const topWords = [...TOP_LEVEL_COMMANDS, ...GLOBAL_FLAGS].join(" ");

  if (shell === "bash") {
    const cases = Object.entries(SUBCOMMAND_TREE)
      .map(
        ([cmd, subs]) =>
          `    ${cmd})\n      COMPREPLY=( $(compgen -W "${subs.join(" ")} --help --json" -- "$cur") )\n      return 0\n      ;;`,
      )
      .join("\n");

    return `# bash completion for yggdryl
_yggdryl_completions() {
  local cur prev cmd
  COMPREPLY=()
  cur="\${COMP_WORDS[COMP_CWORD]}"
  prev="\${COMP_WORDS[COMP_CWORD-1]}"
  cmd="\${COMP_WORDS[1]}"

  if [[ \${COMP_CWORD} -eq 1 ]]; then
    COMPREPLY=( $(compgen -W "${topWords}" -- "$cur") )
    return 0
  fi

  case "$cmd" in
${cases}
  esac
}
complete -F _yggdryl_completions yggdryl
`;
  }

  if (shell === "zsh") {
    const subCases = Object.entries(SUBCOMMAND_TREE)
      .map(([cmd, subs]) => `    ${cmd}) _values 'subcommand' ${subs.map((s) => `'${s}'`).join(" ")} '--json' '--help' ;;`)
      .join("\n");

    return `#compdef yggdryl
_yggdryl() {
  local -a commands
  commands=(
${TOP_LEVEL_COMMANDS.map((c) => `    '${c}:Yggdryl ${c} command'`).join("\n")}
  )

  if (( CURRENT == 2 )); then
    _describe -t commands 'yggdryl command' commands
    return
  fi

  case "\${words[2]}" in
${subCases}
  esac
}
compdef _yggdryl yggdryl
`;
  }

  if (shell === "fish") {
    const lines: string[] = [
      "# fish completion for yggdryl",
      "complete -c yggdryl -f",
      ...TOP_LEVEL_COMMANDS.map(
        (cmd) => `complete -c yggdryl -n "__fish_use_subcommand" -a "${cmd}" -d "Yggdryl ${cmd}"`,
      ),
    ];
    for (const [cmd, subs] of Object.entries(SUBCOMMAND_TREE)) {
      for (const sub of subs) {
        if (!sub.startsWith("--")) {
          lines.push(
            `complete -c yggdryl -n "__fish_seen_subcommand_from ${cmd}" -a "${sub}"`,
          );
        }
      }
    }
    return `${lines.join("\n")}\n`;
  }

  // PowerShell completion
  const psMapEntries = Object.entries(SUBCOMMAND_TREE)
    .map(([cmd, subs]) => `    '${cmd}' = @(${subs.map((s) => `'${s}'`).join(", ")})`)
    .join("\n");

  return `# PowerShell completion for yggdryl
Register-ArgumentCompleter -Native -CommandName yggdryl -ScriptBlock {
  param($wordToComplete, $commandAst, $cursorPosition)
  $topCommands = @(${[...TOP_LEVEL_COMMANDS, ...GLOBAL_FLAGS].map((c) => `'${c}'`).join(", ")})
  $subMap = @{
${psMapEntries}
  }

  $elements = $commandAst.CommandElements
  if ($elements.Count -le 2 -and ($wordToComplete -ne '' -or $elements.Count -eq 1)) {
    $topCommands | Where-Object { $_ -like "$wordToComplete*" } | ForEach-Object {
      [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_)
    }
    return
  }

  $cmd = $elements[1].Extent.Text
  if ($subMap.ContainsKey($cmd)) {
    $subMap[$cmd] | Where-Object { $_ -like "$wordToComplete*" } | ForEach-Object {
      [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_)
    }
  }
}
`;
}

export async function runCompletionCommand(
  ctx: CliContext,
  shell: CompletionShell,
): Promise<void> {
  ctx.out.write(generateCompletionScript(shell));
}
