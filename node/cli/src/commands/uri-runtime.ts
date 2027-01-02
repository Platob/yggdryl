import type { CliContext } from "../lib/context.js";
import { pickArr, pickStr } from "../lib/normalize.js";

export async function runUriInspect(
  ctx: CliContext,
  identifier: string,
  opts: { json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "uri.inspect",
    { uri: identifier, identifier },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  out.section(`BaseURI / Locator Analysis: ${identifier}`);
  out.kv("Normalized URI", pickStr(result, "normalized", "uri", "canonical") ?? identifier);
  out.kv("Kind", out.c.cyan(pickStr(result, "kind", "classification", "type") ?? "URI"));
  out.kv("Scheme", pickStr(result, "scheme") ?? "file");
  const mediaType = pickStr(result, "mediaType", "media_type", "format");
  const mimeType = pickStr(result, "mimeType", "mime_type", "mime");
  if (mediaType || mimeType) {
    out.kv("Media / MIME", [mediaType, mimeType].filter(Boolean).join(" · "));
  }
  const sha256 = pickStr(result, "sha256", "hashSha256", "hash_sha256");
  const hashU64 = pickStr(result, "hashU64", "hash_u64", "u64Hash");
  if (sha256) out.kv("SHA-256", out.c.dim(sha256));
  if (hashU64) out.kv("u64 Hash", out.c.dim(hashU64));

  const parents = pickArr<string>(result, "parents", "parentChain", "parent_chain");
  if (parents.length > 0) {
    out.kv("Parent chain", parents.join(" -> "));
  }
}
