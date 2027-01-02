import type { CliContext } from "../lib/context.js";
import { formatTimestampNs } from "../lib/format.js";
import { pickBool, pickStr } from "../lib/normalize.js";

export async function runHfStatus(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "hf.status",
    {},
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const authenticated = pickBool(result, "authenticated", "loggedIn", "hasToken") ?? false;
  ctx.out.section("HuggingFace Hub Integration");
  ctx.out.kv("Authenticated", authenticated ? ctx.out.c.boldGreen("Yes") : ctx.out.c.yellow("No (anonymous)"));
  ctx.out.kv("Endpoint", pickStr(result, "endpoint", "baseUrl") ?? "https://huggingface.co");
  const cacheDir = pickStr(result, "cacheDir", "cache_dir");
  if (cacheDir) ctx.out.kv("Cache directory", cacheDir);
}

export async function runHfConfigure(
  ctx: CliContext,
  action: "login" | "logout",
  opts: { token?: string; endpoint?: string; json?: boolean },
): Promise<void> {
  const token = action === "login" ? (opts.token ?? ctx.env["HF_TOKEN"]) : undefined;
  const result = await ctx.transport.call<Record<string, unknown>>(
    "hf.configure",
    {
      action,
      ...(token ? { token } : {}),
      ...(opts.endpoint ? { endpoint: opts.endpoint } : {}),
      ...(action === "logout" ? { clearToken: true, clear_token: true } : {}),
    },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  ctx.out.println(
    action === "login"
      ? `${ctx.out.c.boldGreen("✓")} Updated HuggingFace Hub configuration.`
      : `${ctx.out.c.boldGreen("✓")} Cleared stored HuggingFace Hub token.`,
  );
}

export async function runAwsStatus(
  ctx: CliContext,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "aws.status",
    {},
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const { out } = ctx;
  const resolved = pickBool(result, "hasCredentials", "has_credentials", "authenticated") ?? false;
  out.section("Yggdryl Centralized AwsContext");
  out.kv("Region", pickStr(result, "region") ?? "us-east-1");
  out.kv("Credentials", resolved ? out.c.boldGreen("Resolved") : out.c.yellow("Not configured"));
  out.kv("Provider stage", pickStr(result, "provider", "source", "providerStage") ?? "auto");
  const expiresNs = result["expiresAtNs"] ?? result["expires_at_ns"];
  if (expiresNs) out.kv("Cache TTL expires", formatTimestampNs(expiresNs as number | string));
}
