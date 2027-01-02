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
  opts: { profile?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "aws.status",
    {
      ...(opts.profile ? { profile: opts.profile } : {}),
    },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const { out } = ctx;
  const rawSource = result["credential_source"];
  let sourceLabel =
    pickStr(result, "provider", "source", "providerStage", "credential_source") ?? "auto";
  if (rawSource && typeof rawSource === "object") {
    const entries = Object.entries(rawSource as Record<string, unknown>);
    if (entries.length > 0 && entries[0]) {
      sourceLabel = `${entries[0][0]} (${String(entries[0][1])})`;
    }
  }
  const resolved =
    pickBool(result, "hasCredentials", "has_credentials", "authenticated", "ready") ??
    Boolean(rawSource);
  out.section("Yggdryl Centralized AwsContext");
  out.kv("Region", pickStr(result, "region") ?? "us-east-1");
  out.kv("Credentials", resolved ? out.c.boldGreen("Resolved") : out.c.yellow("Not configured"));
  out.kv("Provider stage", sourceLabel);
  out.kv("Scopes", "s3 (Multipart + Range + Parquet/Iceberg v3), s3tables, bedrock, sagemaker, sts");
  const expiresNs = result["expiresAtNs"] ?? result["expires_at_ns"];
  if (expiresNs) out.kv("Cache TTL expires", formatTimestampNs(expiresNs as number | string));
}

export async function runAwsValidate(
  ctx: CliContext,
  opts: {
    bucket: string;
    prefix?: string;
    tableBucket?: string;
    profile?: string;
    region?: string;
    cleanup?: boolean;
    json?: boolean;
  },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "aws.validate",
    {
      s3_bucket: opts.bucket,
      s3_prefix: opts.prefix ?? "yggdryl-validation",
      ...(opts.tableBucket ? { s3_table_bucket: opts.tableBucket } : {}),
      ...(opts.profile ? { profile: opts.profile } : {}),
      ...(opts.region ? { region: opts.region } : {}),
      cleanup: opts.cleanup !== false,
    },
    ctx.rpcOptions(),
  );
  if (opts.json) {
    ctx.out.json(result);
    return;
  }
  const { out } = ctx;
  out.section("Yggdryl Live AWS S3 & Amazon S3 Tables Validation");
  const identity = result["caller_identity"] as Record<string, unknown> | undefined;
  if (identity) {
    out.kv("STS Caller ARN", String(identity["arn"] ?? "verified"));
    out.kv("AWS Account ID", String(identity["account_id"] ?? "—"));
  }
  out.kv("S3 Bucket", String(result["s3_bucket"] ?? opts.bucket));
  out.kv("Byte-Range Read", result["byte_range_verified"] ? out.c.boldGreen("Verified") : "Failed");
  out.kv(
    "Multipart Upload + SHA-256",
    result["multipart_sha256_verified"] ? out.c.boldGreen("Verified") : "Failed",
  );
  out.kv(
    "Parquet MergeBy Rows",
    `${String(result["parquet_merge_by_surviving_rows"] ?? 0)} rows verified on S3`,
  );
  out.kv(
    "S3 Tables (s3tables)",
    result["s3tables_validated"]
      ? out.c.boldGreen(
          `Verified (${String(result["s3tables_existing_bucket_count"] ?? 0)} table buckets visible)`,
        )
      : "Skipped",
  );
  if (result["s3tables_created_table_arn"]) {
    out.kv("S3 Table ARN", String(result["s3tables_created_table_arn"]));
  }
}

export async function runAwsS3Tables(
  ctx: CliContext,
  opts: {
    action?: string;
    tableBucket?: string;
    namespace?: string;
    profile?: string;
    region?: string;
    json?: boolean;
  },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "aws.s3tables",
    {
      action: opts.action ?? "list-buckets",
      ...(opts.tableBucket ? { table_bucket: opts.tableBucket } : {}),
      ...(opts.namespace ? { namespace: opts.namespace } : {}),
      ...(opts.profile ? { profile: opts.profile } : {}),
      ...(opts.region ? { region: opts.region } : {}),
    },
    ctx.rpcOptions(),
  );
  ctx.out.json(result);
}
