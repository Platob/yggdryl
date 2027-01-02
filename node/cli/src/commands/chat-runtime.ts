import type { CliContext } from "../lib/context.js";
import { formatTokPerSec } from "../lib/format.js";
import { isRecord, pickNum, pickStr } from "../lib/normalize.js";

export interface AskOptions {
  agent?: string;
  model?: string;
  maxTokens?: number;
  temperature?: number;
  stream?: boolean;
  json?: boolean;
}

export async function runAskCommand(
  ctx: CliContext,
  prompt: string,
  opts: AskOptions,
): Promise<void> {
  if (opts.json || opts.stream === false) {
    const result = await ctx.transport.call<Record<string, unknown>>(
      "agents.chat",
      {
        prompt,
        agent: opts.agent,
        model: opts.model,
        maxTokens: opts.maxTokens,
        max_tokens: opts.maxTokens,
        temperature: opts.temperature,
      },
      ctx.rpcOptions(),
    );

    if (opts.json) {
      ctx.out.json(result);
      return;
    }

    const reply = pickStr(result, "response", "content", "reply", "text", "output") ?? "";
    ctx.out.println(reply);
    return;
  }

  let wroteAny = false;
  let endedWithNewline = false;
  let finalStats: Record<string, unknown> | undefined;

  await ctx.transport.streamChat(
    {
      prompt,
      agent: opts.agent,
      model: opts.model,
      maxTokens: opts.maxTokens,
      temperature: opts.temperature,
    },
    (evt) => {
      if (evt.type === "delta" || evt.type === "token") {
        const chunk = evt.delta ?? evt.content ?? evt.text ?? "";
        if (chunk) {
          wroteAny = true;
          endedWithNewline = chunk.endsWith("\n");
          ctx.out.write(chunk);
        }
      } else if (evt.type === "done") {
        if (isRecord(evt.stats)) {
          finalStats = evt.stats;
        }
      }
    },
    ctx.rpcOptions(),
  );

  if (wroteAny && !endedWithNewline) {
    ctx.out.println();
  }

  if (finalStats) {
    const tps = pickNum(finalStats, "tokPerSec", "tok_per_sec");
    const tokens = pickNum(finalStats, "outputTokens", "output_tokens", "tokens");
    if (tps !== undefined || tokens !== undefined) {
      ctx.out.println(
        ctx.out.c.dim(
          `[${tokens !== undefined ? `${tokens} tokens` : ""}${tokens !== undefined && tps !== undefined ? " · " : ""}${tps !== undefined ? formatTokPerSec(tps) : ""}]`,
        ),
      );
    }
  }
}
