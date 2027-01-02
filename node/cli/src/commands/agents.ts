import type { Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export function registerAgentsCommand(program: Command, getCtx: () => CliContext): void {
  const agents = program
    .command("agents")
    .alias("agent")
    .summary("Manage recursive UUIDv7 agents, @A2A specialist hierarchy, routing & self-improvement");

  agents
    .command("list", { isDefault: true })
    .alias("ls")
    .summary("List active and saved UUIDv7 agents")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAgentsList } = await import("./agents-runtime.js");
      await runAgentsList(getCtx(), opts);
    });

  agents
    .command("show")
    .alias("inspect")
    .summary("Inspect an agent's UUIDv7 identity, model binding, system prompt & @A2A children")
    .argument("[agent]", "Agent ID or name (defaults to active agent)")
    .option("--json", "Output machine-readable JSON")
    .action(async (agent, opts) => {
      const { runAgentsInspect } = await import("./agents-runtime.js");
      await runAgentsInspect(getCtx(), agent, opts);
    });

  agents
    .command("tree")
    .summary("Render ASCII tree of recursive nested @A2A specialist agents")
    .argument("[agent]", "Root agent ID or name")
    .option("--json", "Output machine-readable JSON")
    .action(async (agent, opts) => {
      const { runAgentsTree } = await import("./agents-runtime.js");
      await runAgentsTree(getCtx(), agent, opts);
    });

  agents
    .command("use")
    .summary("Switch active session UUIDv7 agent")
    .argument("<agent>", "Agent ID or name")
    .option("--json", "Output machine-readable JSON")
    .action(async (agent, opts) => {
      const { runAgentsUse } = await import("./agents-runtime.js");
      await runAgentsUse(getCtx(), agent, opts);
    });

  agents
    .command("new")
    .alias("create")
    .summary("Create a new managed UUIDv7 agent")
    .argument("<name>", "Agent name")
    .option("-m, --model <id>", "Bind specific model ID")
    .option("-s, --system <prompt>", "System prompt")
    .option("--template", "Create as reusable agent template")
    .option("--json", "Output machine-readable JSON")
    .action(async (name, opts) => {
      const { runAgentsCreate } = await import("./agents-runtime.js");
      await runAgentsCreate(getCtx(), name, opts);
    });

  agents
    .command("fork")
    .summary("Fork an existing agent into a new UUIDv7 branch")
    .argument("<name>", "New forked agent name")
    .option("--from <source>", "Source agent ID or name (defaults to active agent)")
    .option("--json", "Output machine-readable JSON")
    .action(async (name, opts) => {
      const { runAgentsFork } = await import("./agents-runtime.js");
      await runAgentsFork(getCtx(), name, opts);
    });

  agents
    .command("rm")
    .alias("delete")
    .summary("Delete a custom agent")
    .argument("<agent>", "Agent ID or name")
    .option("-y, --yes", "Skip confirmation prompt")
    .option("--json", "Output machine-readable JSON")
    .action(async (agent, opts) => {
      const { runAgentsDelete } = await import("./agents-runtime.js");
      await runAgentsDelete(getCtx(), agent, opts);
    });

  agents
    .command("gc")
    .summary("Garbage-collect expired ephemeral agents")
    .option("--ttl <secs>", "Max idle TTL in seconds", (v) => Number.parseInt(v, 10))
    .option("--max-custom <n>", "Maximum custom agents to retain", (v) => Number.parseInt(v, 10))
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAgentsGc } = await import("./agents-runtime.js");
      await runAgentsGc(getCtx(), opts);
    });

  agents
    .command("mode")
    .summary("Show or set agent execution mode (`autonomous` or `guided`)")
    .addArgument(
      program
        .createArgument("[mode]", "Execution mode")
        .choices(["autonomous", "guided"]),
    )
    .option("-a, --agent <id>", "Target agent ID or name")
    .option("--json", "Output machine-readable JSON")
    .action(async (mode, opts) => {
      const { runAgentsMode } = await import("./agents-runtime.js");
      await runAgentsMode(getCtx(), mode, opts);
    });

  agents
    .command("tune")
    .summary("Tune an agent's system prompt, sampling parameters & context window")
    .argument("[agent]", "Optional target agent ID or name")
    .option("-a, --agent <id>", "Target agent ID or name")
    .option("--system <prompt>", "Updated system prompt")
    .option("--temperature <f>", "Sampling temperature", Number.parseFloat)
    .option("--top-p <f>", "Nucleus sampling top-p", Number.parseFloat)
    .option("--max-tokens <n>", "Maximum generation tokens", (v) => Number.parseInt(v, 10))
    .option("--context <size>", "Context window (`64K`, `256k`, `auto`)")
    .option("--json", "Output machine-readable JSON")
    .action(async (agentArg, opts) => {
      const { runAgentsTune } = await import("./agents-runtime.js");
      await runAgentsTune(getCtx(), { ...opts, agent: opts.agent ?? agentArg });
    });

  const child = agents
    .command("child")
    .summary("Manage nested @A2A specialist child agents");

  child
    .command("list", { isDefault: true })
    .summary("List specialist child agents attached to a parent agent")
    .option("-a, --agent <id>", "Parent agent ID or name")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAgentsChild } = await import("./agents-runtime.js");
      await runAgentsChild(getCtx(), "list", opts);
    });

  child
    .command("add")
    .summary("Attach a nested @A2A specialist child agent")
    .argument("[child-name]", "Optional child agent name")
    .option("-a, --agent <id>", "Parent agent ID or name")
    .option("--name <name>", "Child specialist name")
    .option("-m, --model <id>", "Specialist model ID")
    .option("--specialty <specialty>", "Routing specialty domain")
    .option("--keywords <csv>", "Comma-separated routing trigger keywords")
    .option("--system <prompt>", "Specialist system instructions")
    .option("--json", "Output machine-readable JSON")
    .action(async (childName, opts) => {
      const { runAgentsChild } = await import("./agents-runtime.js");
      await runAgentsChild(getCtx(), "add", { ...opts, name: opts.name ?? childName });
    });

  child
    .command("remove")
    .alias("rm")
    .summary("Detach a nested @A2A child agent")
    .argument("[child-name]", "Child agent ID or name")
    .option("-a, --agent <id>", "Parent agent ID or name")
    .option("--name <name>", "Child agent ID or name")
    .option("--json", "Output machine-readable JSON")
    .action(async (childName, opts) => {
      const { runAgentsChild } = await import("./agents-runtime.js");
      await runAgentsChild(getCtx(), "remove", { ...opts, name: opts.name ?? childName });
    });

  child
    .command("show")
    .summary("Inspect a nested @A2A child specialist")
    .argument("[child-name]", "Child agent ID or name")
    .option("-a, --agent <id>", "Parent agent ID or name")
    .option("--name <name>", "Child agent ID or name")
    .option("--json", "Output machine-readable JSON")
    .action(async (childName, opts) => {
      const { runAgentsChild } = await import("./agents-runtime.js");
      await runAgentsChild(getCtx(), "show", { ...opts, name: opts.name ?? childName });
    });

  agents
    .command("route")
    .summary("Preview @A2A MoeRouter specialist routing decision for a prompt")
    .argument("<prompt...>", "Task prompt to route")
    .option("-a, --agent <id>", "Parent router agent")
    .option("--json", "Output machine-readable JSON")
    .action(async (promptParts, opts) => {
      const { runAgentsRoute } = await import("./agents-runtime.js");
      await runAgentsRoute(getCtx(), promptParts.join(" "), opts);
    });

  agents
    .command("delegate")
    .summary("Delegate a task across @A2A specialist child agent(s)")
    .argument("<prompt...>", "Task prompt to delegate")
    .option("--to <child>", "Specific child specialist ID or name")
    .option("-a, --agent <id>", "Parent coordinating agent")
    .option("--json", "Output machine-readable JSON")
    .action(async (promptParts, opts) => {
      const { runAgentsDelegate } = await import("./agents-runtime.js");
      await runAgentsDelegate(getCtx(), promptParts.join(" "), opts);
    });

  agents
    .command("optimize")
    .summary("Run SelfImprover & SelfCritic prompt/routing optimization for an agent")
    .option("-a, --agent <id>", "Target agent ID or name")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAgentsOptimize } = await import("./agents-runtime.js");
      await runAgentsOptimize(getCtx(), opts);
    });

  agents
    .command("history")
    .summary("Inspect conversation & @A2A execution turn history")
    .option("-a, --agent <id>", "Target agent ID or name")
    .option("-l, --limit <n>", "Max turns", (v) => Number.parseInt(v, 10), 20)
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAgentsHistory } = await import("./agents-runtime.js");
      await runAgentsHistory(getCtx(), opts);
    });

  agents
    .command("undo")
    .summary("Roll back the last conversation turn for an agent")
    .option("-a, --agent <id>", "Target agent ID or name")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAgentsSimpleAction } = await import("./agents-runtime.js");
      await runAgentsSimpleAction(getCtx(), "agents.undo", "Undid last agent turn", opts);
    });

  agents
    .command("clear")
    .summary("Clear conversation context buffer for an agent")
    .option("-a, --agent <id>", "Target agent ID or name")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAgentsSimpleAction } = await import("./agents-runtime.js");
      await runAgentsSimpleAction(getCtx(), "agents.clear", "Cleared agent conversation history", opts);
    });

  agents
    .command("consolidate")
    .summary("Consolidate episodic turns & reflections into persistent knowledge / target model")
    .option("-a, --agent <id>", "Target agent ID or name")
    .option("--target <model-id>", "Target model ID for distilled consolidation")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAgentsConsolidate } = await import("./agents-runtime.js");
      await runAgentsConsolidate(getCtx(), opts);
    });

  agents
    .command("reflections")
    .summary("List SelfCritic reflections & quality critiques")
    .option("-l, --limit <n>", "Maximum reflections", (v) => Number.parseInt(v, 10), 20)
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAgentsReflections } = await import("./agents-runtime.js");
      await runAgentsReflections(getCtx(), opts);
    });

  agents
    .command("moe")
    .summary("Inspect or invoke multi-agent Mixture-of-Experts (@A2A MoeRouter)")
    .argument("[prompt...]", "Optional prompt to execute across MoE specialists")
    .option("--json", "Output machine-readable JSON")
    .action(async (promptParts, opts) => {
      const { runAgentsMoe } = await import("./agents-runtime.js");
      await runAgentsMoe(getCtx(), promptParts.join(" "), opts);
    });
}
