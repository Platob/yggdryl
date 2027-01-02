import { spawn } from "node:child_process";
import { readFile } from "node:fs/promises";
import http from "node:http";
import type { AddressInfo } from "node:net";
import path from "node:path";
import readline from "node:readline";
import { PassThrough } from "node:stream";
import type { CliContext } from "../lib/context.js";
import { formatTimestampNs, renderTable } from "../lib/format.js";
import { isRecord, pickArr, pickBool, pickNum, pickStr } from "../lib/normalize.js";

export function openBrowserUrl(url: string): boolean {
  try {
    if (process.platform === "win32") {
      const child = spawn("cmd", ["/c", "start", "", url], { detached: true, stdio: "ignore" });
      child.unref();
    } else if (process.platform === "darwin") {
      const child = spawn("open", [url], { detached: true, stdio: "ignore" });
      child.unref();
    } else {
      const child = spawn("xdg-open", [url], { detached: true, stdio: "ignore" });
      child.unref();
    }
    return true;
  } catch {
    return false;
  }
}

async function resolveJsonDocumentArg(
  rawSpec: string | undefined,
  cwd: string,
): Promise<string | undefined> {
  if (!rawSpec) return undefined;
  const trimmed = rawSpec.trim();
  if (trimmed.startsWith("@")) {
    const filePath = path.resolve(cwd, trimmed.slice(1));
    return (await readFile(filePath, "utf8")).trim();
  }
  return trimmed;
}

export async function promptInteractiveConfirmation(
  ctx: CliContext,
  question: string,
): Promise<boolean> {
  if (typeof ctx.stdin === "string") {
    const firstLine = ctx.stdin.split(/\r?\n/)[0]?.trim().toLowerCase() ?? "";
    ctx.out.write(question);
    ctx.out.println(firstLine);
    return firstLine === "y" || firstLine === "yes";
  }

  if (!ctx.isTTY || !ctx.stdin) {
    return false;
  }

  const sink = new PassThrough();
  sink.on("data", (chunk: Buffer | string) => {
    ctx.stdout.write(typeof chunk === "string" ? chunk : chunk.toString("utf8"));
  });

  const rl = readline.createInterface({
    input: ctx.stdin,
    output: sink,
    terminal: false,
  });

  return await new Promise<boolean>((resolve) => {
    let answered = false;
    ctx.out.write(question);
    rl.once("line", (line) => {
      answered = true;
      rl.close();
      const norm = line.trim().toLowerCase();
      resolve(norm === "y" || norm === "yes");
    });
    rl.once("close", () => {
      if (!answered) resolve(false);
    });
  });
}

export interface LoopbackOidcCallbackResult {
  code: string;
  state?: string;
}

export interface LoopbackOidcRedirectServerHandle {
  readonly port: number;
  readonly redirectUri: string;
  waitForCallback(): Promise<LoopbackOidcCallbackResult>;
  close(): Promise<void>;
}

/**
 * Ephemeral `127.0.0.1` loopback HTTP redirect listener for OAuth 2.0 / AWS SSO OIDC PKCE flows.
 */
export async function startLoopbackOidcRedirectServer(options: {
  port?: number;
  callbackPath?: string;
  expectedState?: string;
  timeoutMs?: number;
} = {}): Promise<LoopbackOidcRedirectServerHandle> {
  const callbackPath = options.callbackPath ?? "/oauth/callback";
  const timeoutMs = options.timeoutMs ?? 180_000;

  let resolveCallback!: (res: LoopbackOidcCallbackResult) => void;
  let rejectCallback!: (err: Error) => void;
  let settled = false;

  const callbackPromise = new Promise<LoopbackOidcCallbackResult>((res, rej) => {
    resolveCallback = res;
    rejectCallback = rej;
  });

  const server = http.createServer((req, res) => {
    const reqUrl = new URL(req.url ?? "/", "http://127.0.0.1");
    if (
      reqUrl.pathname !== callbackPath &&
      reqUrl.pathname !== "/callback" &&
      reqUrl.pathname !== "/"
    ) {
      res.writeHead(404, { "Content-Type": "text/plain; charset=utf-8" });
      res.end("Not Found");
      return;
    }

    const oauthErr = reqUrl.searchParams.get("error");
    const oauthErrDesc = reqUrl.searchParams.get("error_description");
    const code = reqUrl.searchParams.get("code");
    const state = reqUrl.searchParams.get("state") ?? undefined;

    if (oauthErr) {
      res.writeHead(400, { "Content-Type": "text/html; charset=utf-8" });
      res.end(
        `<!DOCTYPE html><html><body style="background:#0a0f18;color:#f8fafc;font-family:system-ui,sans-serif;padding:40px;text-align:center"><h2>AWS SSO Authorization Declined</h2><p>${oauthErr}${oauthErrDesc ? `: ${oauthErrDesc}` : ""}</p></body></html>`,
      );
      if (!settled) {
        settled = true;
        rejectCallback(
          new Error(`AWS SSO OIDC redirect error: ${oauthErr}${oauthErrDesc ? ` (${oauthErrDesc})` : ""}`),
        );
      }
      return;
    }

    if (options.expectedState && state !== options.expectedState) {
      res.writeHead(400, { "Content-Type": "text/html; charset=utf-8" });
      res.end(
        "<!DOCTYPE html><html><body style=\"background:#0a0f18;color:#fb7185;font-family:system-ui,sans-serif;padding:40px;text-align:center\"><h2>Invalid OAuth State Parameter</h2><p>CSRF state verification failed.</p></body></html>",
      );
      if (!settled) {
        settled = true;
        rejectCallback(new Error("AWS SSO OIDC redirect CSRF state mismatch"));
      }
      return;
    }

    if (!code) {
      res.writeHead(400, { "Content-Type": "text/plain; charset=utf-8" });
      res.end("Missing authorization code parameter.");
      return;
    }

    res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
    res.end(
      "<!DOCTYPE html><html><body style=\"background:#0a0f18;color:#f8fafc;font-family:system-ui,sans-serif;padding:48px;text-align:center\"><h2 style=\"color:#34d399\">&#10003; Yggdryl AWS SSO Authenticated</h2><p style=\"color:#94a3b8\">You may close this browser window and return to your terminal.</p></body></html>",
    );

    if (!settled) {
      settled = true;
      resolveCallback({ code, state });
    }
  });

  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(options.port ?? 0, "127.0.0.1", () => resolve());
  });

  const addr = server.address() as AddressInfo;
  const redirectUri = `http://127.0.0.1:${addr.port}${callbackPath}`;

  const timer = setTimeout(() => {
    if (!settled) {
      settled = true;
      rejectCallback(new Error(`Timed out waiting for AWS SSO OIDC redirect on ${redirectUri}`));
    }
  }, timeoutMs);
  timer.unref?.();

  const close = async (): Promise<void> => {
    clearTimeout(timer);
    await new Promise<void>((resolve) => server.close(() => resolve()));
  };

  return {
    port: addr.port,
    redirectUri,
    async waitForCallback() {
      try {
        return await callbackPromise;
      } finally {
        await close();
      }
    },
    close,
  };
}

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
  out.kv("Scopes", "s3 (0-HEAD + Multipart + Range + Spill), s3tables, iam, sso, bedrock, sagemaker, sts");
  const expiresNs = result["expiresAtNs"] ?? result["expires_at_ns"] ?? result["expiration_ns"];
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

// ---------------------------------------------------------------------------
// AWS IAM Runtime (`aws.iam`)
// ---------------------------------------------------------------------------

export interface AwsIamCallOptions {
  action:
    | "whoami"
    | "list-users"
    | "create-user"
    | "get-user"
    | "update-user"
    | "delete-user"
    | "list-roles"
    | "create-role"
    | "get-role"
    | "update-role"
    | "delete-role"
    | "list-policies"
    | "get-policy"
    | "put-policy"
    | "delete-policy";
  userName?: string;
  newUserName?: string;
  roleName?: string;
  assumeRolePolicy?: string;
  policyName?: string;
  policyArn?: string;
  policyDocument?: string;
  targetType?: "user" | "role";
  profile?: string;
  region?: string;
  json?: boolean;
}

export async function runAwsIam(ctx: CliContext, opts: AwsIamCallOptions): Promise<void> {
  const assumeRolePolicy = await resolveJsonDocumentArg(opts.assumeRolePolicy, ctx.cwd);
  const policyDocument = await resolveJsonDocumentArg(opts.policyDocument, ctx.cwd);

  const result = await ctx.transport.call<Record<string, unknown>>(
    "aws.iam",
    {
      action: opts.action,
      ...(opts.userName ? { user_name: opts.userName } : {}),
      ...(opts.newUserName ? { new_user_name: opts.newUserName } : {}),
      ...(opts.roleName ? { role_name: opts.roleName } : {}),
      ...(assumeRolePolicy ? { assume_role_policy: assumeRolePolicy } : {}),
      ...(opts.policyName ? { policy_name: opts.policyName } : {}),
      ...(opts.policyArn ? { policy_arn: opts.policyArn } : {}),
      ...(policyDocument ? { policy_document: policyDocument } : {}),
      ...(opts.targetType ? { target_type: opts.targetType } : {}),
      ...(opts.profile ? { profile: opts.profile } : {}),
      ...(opts.region ? { region: opts.region } : {}),
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  const { c } = out;

  if (opts.action === "whoami") {
    out.section("AWS STS & IAM Caller Identity");
    out.kv("ARN", c.boldCyan(pickStr(result, "arn", "caller_arn") ?? "—"));
    out.kv("Account ID", pickStr(result, "account_id", "accountId", "account") ?? "—");
    out.kv("User ID", pickStr(result, "user_id", "userId") ?? "—");
    const principal = pickStr(result, "principal_name", "user_name", "role_name", "principal");
    if (principal) out.kv("Principal", principal);
    const targetType = pickStr(result, "target_type", "principal_type");
    if (targetType) out.kv("Principal type", targetType);
    return;
  }

  if (opts.action === "list-users") {
    const users = pickArr<Record<string, unknown>>(result, "users", "items");
    out.section(`AWS IAM Users (${users.length})`);
    if (users.length === 0) {
      out.println("  (no IAM users returned)");
      return;
    }
    out.println(
      renderTable(
        [
          { key: "name", header: "USER NAME" },
          { key: "id", header: "USER ID" },
          { key: "arn", header: "ARN" },
        ],
        users.map((u) => ({
          name: pickStr(u, "user_name", "userName", "name") ?? "—",
          id: pickStr(u, "user_id", "userId", "id") ?? "—",
          arn: pickStr(u, "arn") ?? "—",
        })),
        { color: c, indent: "  " },
      ),
    );
    return;
  }

  if (opts.action === "list-roles") {
    const roles = pickArr<Record<string, unknown>>(result, "roles", "items");
    out.section(`AWS IAM Roles (${roles.length})`);
    if (roles.length === 0) {
      out.println("  (no IAM roles returned)");
      return;
    }
    out.println(
      renderTable(
        [
          { key: "name", header: "ROLE NAME" },
          { key: "id", header: "ROLE ID" },
          { key: "arn", header: "ARN" },
        ],
        roles.map((r) => ({
          name: pickStr(r, "role_name", "roleName", "name") ?? "—",
          id: pickStr(r, "role_id", "roleId", "id") ?? "—",
          arn: pickStr(r, "arn") ?? "—",
        })),
        { color: c, indent: "  " },
      ),
    );
    return;
  }

  if (opts.action === "list-policies") {
    const policies = pickArr<Record<string, unknown>>(result, "policies", "items");
    out.section(`AWS IAM Policies (${policies.length})`);
    if (policies.length === 0) {
      out.println("  (no IAM policies returned)");
      return;
    }
    out.println(
      renderTable(
        [
          { key: "name", header: "POLICY NAME" },
          { key: "kind", header: "KIND" },
          { key: "arn", header: "ARN / SCOPE" },
        ],
        policies.map((p) => ({
          name: pickStr(p, "policy_name", "policyName", "name") ?? "—",
          kind: pickStr(p, "kind", "type") ?? (p["arn"] ? "managed" : "inline"),
          arn: pickStr(p, "arn", "policy_arn", "scope") ?? "inline",
        })),
        { color: c, indent: "  " },
      ),
    );
    return;
  }

  if (opts.action === "get-policy" || opts.action === "get-user" || opts.action === "get-role") {
    ctx.out.json(result);
    return;
  }

  const target =
    opts.newUserName ??
    opts.userName ??
    opts.roleName ??
    opts.policyName ??
    opts.policyArn ??
    opts.action;
  out.println(`${c.boldGreen("✓")} Completed IAM ${c.bold(opts.action)} on ${c.cyan(target)}.`);
}

export async function runAwsIamEnsurePermissions(
  ctx: CliContext,
  opts: {
    user?: string;
    role?: string;
    targetType?: "user" | "role";
    policyName?: string;
    extraBuckets?: string[];
    yes?: boolean;
    dryRun?: boolean;
    profile?: string;
    region?: string;
    json?: boolean;
  },
): Promise<void> {
  const targetType = opts.targetType ?? (opts.role ? "role" : opts.user ? "user" : undefined);
  const baseParams: Record<string, unknown> = {
    action: "ensure-permissions",
    ...(opts.user ? { user_name: opts.user } : {}),
    ...(opts.role ? { role_name: opts.role } : {}),
    ...(targetType ? { target_type: targetType } : {}),
    ...(opts.policyName ? { policy_name: opts.policyName } : {}),
    ...(opts.extraBuckets && opts.extraBuckets.length > 0
      ? { extra_buckets: opts.extraBuckets }
      : {}),
    ...(opts.profile ? { profile: opts.profile } : {}),
    ...(opts.region ? { region: opts.region } : {}),
  };

  // Step 1: Always preview exact IAM policy diff first (`apply: false`)
  const preview = await ctx.transport.call<Record<string, unknown>>(
    "aws.iam",
    { ...baseParams, apply: false },
    ctx.rpcOptions(),
  );

  const alreadyUpToDate =
    pickBool(preview, "up_to_date", "upToDate", "no_changes") === true &&
    pickBool(preview, "needs_apply", "has_changes") !== true;

  if (opts.dryRun) {
    if (opts.json) {
      ctx.out.json(preview);
    } else {
      renderIamPermissionDiffPreview(ctx, preview, opts.policyName);
      ctx.out.println(ctx.out.c.dim("\n  (--dry-run specified; no IAM policy changes applied.)"));
    }
    return;
  }

  if (!opts.json) {
    renderIamPermissionDiffPreview(ctx, preview, opts.policyName);
  }

  if (alreadyUpToDate) {
    if (opts.json) {
      ctx.out.json(preview);
    } else {
      ctx.out.println(
        `${ctx.out.c.boldGreen("✓")} IAM permissions are already up to date — no changes needed.`,
      );
    }
    return;
  }

  // Step 2: Confirm with user in TTY unless `--yes` was passed
  let shouldApply = Boolean(opts.yes);
  if (!shouldApply) {
    if (ctx.isTTY || typeof ctx.stdin === "string") {
      shouldApply = await promptInteractiveConfirmation(
        ctx,
        "\nApply this IAM policy update now? [y/N]: ",
      );
    } else {
      if (opts.json) {
        ctx.out.json({ ...preview, applied: false, reason: "confirmation_required" });
      } else {
        ctx.out.println(
          ctx.out.c.yellow(
            "\n  Non-interactive terminal detected without `--yes`. Re-run with `--yes` to apply this IAM policy.",
          ),
        );
      }
      return;
    }
  }

  if (!shouldApply) {
    if (opts.json) {
      ctx.out.json({ ...preview, applied: false, aborted: true });
    } else {
      ctx.out.println(ctx.out.c.yellow("  Aborted — no IAM policy changes were applied."));
    }
    return;
  }

  // Step 3: Apply confirmed IAM policy
  const applied = await ctx.transport.call<Record<string, unknown>>(
    "aws.iam",
    { ...baseParams, apply: true },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(applied);
    return;
  }

  const policyName =
    pickStr(applied, "policy_name", "policyName") ??
    pickStr(preview, "policy_name", "policyName") ??
    opts.policyName ??
    "YggdrylRuntimePermissions";
  const principal =
    pickStr(applied, "principal", "user_name", "role_name", "target") ??
    pickStr(preview, "principal", "user_name", "role_name", "target") ??
    opts.role ??
    opts.user ??
    "active principal";
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Applied IAM policy ${ctx.out.c.bold(policyName)} to ${ctx.out.c.cyan(principal)}.`,
  );
}

function renderIamPermissionDiffPreview(
  ctx: CliContext,
  preview: Record<string, unknown>,
  fallbackPolicyName?: string,
): void {
  const { out } = ctx;
  const { c } = out;
  out.section("Yggdryl AWS IAM Permission Diff Preview");
  const principal =
    pickStr(preview, "principal", "target_arn", "user_name", "role_name", "caller_arn") ??
    "active caller principal";
  const targetType = pickStr(preview, "target_type", "targetType") ?? "auto";
  const policyName =
    pickStr(preview, "policy_name", "policyName") ??
    fallbackPolicyName ??
    "YggdrylRuntimePermissions";
  out.kv("Target principal", `${c.cyan(principal)} (${targetType})`);
  out.kv("Policy name", c.bold(policyName));

  const missing = pickArr<string>(preview, "missing_actions", "added_actions", "missing_permissions");
  if (missing.length > 0) {
    out.kv("Actions to grant", missing.map((a) => c.green(`+${a}`)).join(", "));
  }

  const diffText = pickStr(preview, "diff", "policy_diff");
  if (diffText) {
    out.println();
    for (const line of diffText.split(/\r?\n/)) {
      if (line.startsWith("+")) out.println(`  ${c.green(line)}`);
      else if (line.startsWith("-")) out.println(`  ${c.red(line)}`);
      else out.println(`  ${line}`);
    }
    return;
  }

  const doc = preview["policy_document"] ?? preview["proposed_policy"];
  if (doc !== undefined) {
    out.println();
    const formatted =
      typeof doc === "string"
        ? doc
        : JSON.stringify(doc, null, 2);
    for (const line of formatted.split(/\r?\n/)) {
      out.println(`  ${c.dim(line)}`);
    }
  }
}

// ---------------------------------------------------------------------------
// AWS SSO Runtime (`aws.sso`)
// ---------------------------------------------------------------------------

export async function runAwsSsoStatus(
  ctx: CliContext,
  opts: { profile?: string; region?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "aws.sso",
    {
      action: "status",
      ...(opts.profile ? { profile: opts.profile } : {}),
      ...(opts.region ? { region: opts.region } : {}),
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  const auth = pickBool(result, "authenticated", "logged_in", "valid") ?? false;
  out.section("AWS IAM Identity Center (SSO) Status");
  out.kv("Authenticated", auth ? out.c.boldGreen("Yes") : out.c.yellow("No (run `yggdryl aws sso login`)"));
  const source = pickStr(result, "credential_source", "source");
  if (source) out.kv("Credential source", source);
  const startUrl = pickStr(result, "start_url", "startUrl");
  if (startUrl) out.kv("Start URL", startUrl);
  const ssoRegion = pickStr(result, "sso_region", "ssoRegion", "region");
  if (ssoRegion) out.kv("SSO Region", ssoRegion);
  const accountId = pickStr(result, "account_id", "accountId");
  if (accountId) out.kv("Account ID", accountId);
  const roleName = pickStr(result, "role_name", "roleName");
  if (roleName) out.kv("Role / Permission Set", roleName);
  const expNs = result["expiration_ns"] ?? result["expires_at_ns"];
  if (expNs !== undefined && expNs !== null) {
    out.kv("Token expires", formatTimestampNs(expNs as number | string));
  }
}

export async function runAwsSsoLogin(
  ctx: CliContext,
  opts: {
    startUrl?: string;
    ssoRegion?: string;
    accountId?: string;
    roleName?: string;
    deviceCode?: boolean;
    browser?: boolean;
    callbackPort?: number;
    profile?: string;
    region?: string;
    json?: boolean;
  },
): Promise<void> {
  const allowBrowser = opts.browser !== false;
  let loopback: LoopbackOidcRedirectServerHandle | null = null;

  try {
    // When an explicit `--callback-port` is requested in PKCE mode, bind the loopback redirect server up front
    if (!opts.deviceCode && opts.callbackPort !== undefined) {
      loopback = await startLoopbackOidcRedirectServer({ port: opts.callbackPort });
    }

    let result = await ctx.transport.call<Record<string, unknown>>(
      "aws.sso",
      {
        action: "login",
        ...(opts.startUrl ? { start_url: opts.startUrl } : {}),
        ...(opts.ssoRegion ? { sso_region: opts.ssoRegion } : {}),
        ...(opts.accountId ? { account_id: opts.accountId } : {}),
        ...(opts.roleName ? { role_name: opts.roleName } : {}),
        ...(opts.deviceCode !== undefined ? { device_code: Boolean(opts.deviceCode) } : {}),
        open_browser: allowBrowser,
        ...(loopback ? { redirect_uri: loopback.redirectUri } : {}),
        ...(opts.profile ? { profile: opts.profile } : {}),
        ...(opts.region ? { region: opts.region } : {}),
      },
      ctx.rpcOptions({ timeoutMs: 180_000 }),
    );

    const authorizeUrl = pickStr(
      result,
      "authorize_url",
      "authorizeUrl",
      "verification_uri_complete",
      "verification_uri",
    );
    const userCode = pickStr(result, "user_code", "userCode");
    const alreadyOpenedByDaemon = pickBool(result, "browser_opened", "browserOpened") === true;

    if (authorizeUrl && !opts.json) {
      ctx.out.section("AWS IAM Identity Center (SSO) Login");
      ctx.out.kv("Authorization URL", ctx.out.c.cyan(authorizeUrl));
      if (userCode) {
        ctx.out.kv("Device User Code", ctx.out.c.bold(userCode));
      }
    }

    if (authorizeUrl && allowBrowser && !alreadyOpenedByDaemon) {
      openBrowserUrl(authorizeUrl);
    }

    // Complete two-step PKCE loopback code exchange if the daemon awaits our loopback callback
    const authenticated = pickBool(result, "authenticated") ?? false;
    if (!authenticated && loopback) {
      const cb = await loopback.waitForCallback();
      loopback = null;
      result = await ctx.transport.call<Record<string, unknown>>(
        "aws.sso",
        {
          action: "login",
          ...(opts.startUrl ? { start_url: opts.startUrl } : {}),
          ...(opts.ssoRegion ? { sso_region: opts.ssoRegion } : {}),
          ...(opts.accountId ? { account_id: opts.accountId } : {}),
          ...(opts.roleName ? { role_name: opts.roleName } : {}),
          authorization_code: cb.code,
          ...(cb.state ? { state: cb.state } : {}),
          open_browser: false,
          ...(opts.profile ? { profile: opts.profile } : {}),
          ...(opts.region ? { region: opts.region } : {}),
        },
        ctx.rpcOptions({ timeoutMs: 60_000 }),
      );
    }

    if (opts.json) {
      ctx.out.json(result);
      return;
    }

    const isAuthed = pickBool(result, "authenticated") ?? true;
    const expNs = result["expiration_ns"] ?? result["expires_at_ns"];
    if (isAuthed) {
      ctx.out.println(
        `${ctx.out.c.boldGreen("✓")} AWS SSO authenticated${expNs ? ` (expires ${formatTimestampNs(expNs as number | string)})` : ""}.`,
      );
    } else if (authorizeUrl) {
      ctx.out.println(
        ctx.out.c.yellow("  Complete the authorization prompt in your browser to finish signing in."),
      );
    }
  } finally {
    if (loopback) {
      await loopback.close().catch(() => {});
    }
  }
}

export async function runAwsSsoAccounts(
  ctx: CliContext,
  opts: { profile?: string; region?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "aws.sso",
    {
      action: "accounts",
      ...(opts.profile ? { profile: opts.profile } : {}),
      ...(opts.region ? { region: opts.region } : {}),
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const accounts = pickArr<Record<string, unknown>>(result, "accounts", "account_list", "items");
  ctx.out.section(`AWS SSO Accounts (${accounts.length})`);
  if (accounts.length === 0) {
    ctx.out.println("  (no AWS SSO accounts found)");
    return;
  }
  ctx.out.println(
    renderTable(
      [
        { key: "id", header: "ACCOUNT ID" },
        { key: "name", header: "ACCOUNT NAME" },
        { key: "email", header: "EMAIL" },
      ],
      accounts.map((a) => ({
        id: pickStr(a, "account_id", "accountId", "id") ?? "—",
        name: pickStr(a, "account_name", "accountName", "name") ?? "—",
        email: pickStr(a, "email_address", "emailAddress", "email") ?? "—",
      })),
      { color: ctx.out.c, indent: "  " },
    ),
  );
}

export async function runAwsSsoRoles(
  ctx: CliContext,
  opts: { accountId?: string; profile?: string; region?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "aws.sso",
    {
      action: "roles",
      ...(opts.accountId ? { account_id: opts.accountId } : {}),
      ...(opts.profile ? { profile: opts.profile } : {}),
      ...(opts.region ? { region: opts.region } : {}),
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const roles = pickArr<Record<string, unknown>>(result, "roles", "role_list", "items");
  ctx.out.section(`AWS SSO Roles${opts.accountId ? ` (${opts.accountId})` : ""} (${roles.length})`);
  if (roles.length === 0) {
    ctx.out.println("  (no AWS SSO roles found)");
    return;
  }
  ctx.out.println(
    renderTable(
      [
        { key: "role", header: "ROLE / PERMISSION SET" },
        { key: "account", header: "ACCOUNT ID" },
      ],
      roles.map((r) => ({
        role: pickStr(r, "role_name", "roleName", "name") ?? "—",
        account: pickStr(r, "account_id", "accountId") ?? opts.accountId ?? "—",
      })),
      { color: ctx.out.c, indent: "  " },
    ),
  );
}

export async function runAwsSsoAssumeRole(
  ctx: CliContext,
  opts: { roleArn: string; profile?: string; region?: string; json?: boolean },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "aws.sso",
    {
      action: "assume-role",
      role_arn: opts.roleArn,
      ...(opts.profile ? { profile: opts.profile } : {}),
      ...(opts.region ? { region: opts.region } : {}),
    },
    ctx.rpcOptions(),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const expNs = result["expiration_ns"] ?? result["expires_at_ns"];
  ctx.out.println(
    `${ctx.out.c.boldGreen("✓")} Assumed role ${ctx.out.c.cyan(opts.roleArn)}${expNs ? ` (TTL expires ${formatTimestampNs(expNs as number | string)})` : ""}.`,
  );
}

// ---------------------------------------------------------------------------
// AWS Bedrock & SageMaker Runtime (`aws.bedrock`)
// ---------------------------------------------------------------------------

export async function runAwsBedrock(
  ctx: CliContext,
  action: "models" | "profiles" | "sagemaker-endpoints" | "test",
  opts: {
    model?: string;
    prompt?: string;
    maxTokens?: number;
    profile?: string;
    region?: string;
    json?: boolean;
  },
): Promise<void> {
  const result = await ctx.transport.call<Record<string, unknown>>(
    "aws.bedrock",
    {
      action,
      ...(opts.model ? { model_id: opts.model } : {}),
      ...(action === "test" && opts.prompt ? { prompt: opts.prompt } : {}),
      ...(action === "test" && opts.maxTokens !== undefined ? { max_tokens: opts.maxTokens } : {}),
      ...(opts.profile ? { profile: opts.profile } : {}),
      ...(opts.region ? { region: opts.region } : {}),
    },
    ctx.rpcOptions({ timeoutMs: 90_000 }),
  );

  if (opts.json) {
    ctx.out.json(result);
    return;
  }

  const { out } = ctx;
  const { c } = out;

  if (action === "test") {
    const modelId = pickStr(result, "model_id", "modelId", "model") ?? opts.model ?? "cheapest-bedrock";
    const output =
      pickStr(result, "output", "response", "text", "content") ??
      (isRecord(result["message"]) ? pickStr(result["message"], "content") : undefined) ??
      JSON.stringify(result);
    const latencyMs = pickNum(result, "latency_ms", "latencyMs", "elapsed_ms");
    out.section(`AWS Bedrock Live Invocation: ${modelId}`);
    if (latencyMs !== undefined) out.kv("Latency", `${latencyMs.toFixed(1)} ms`);
    const inTok = pickNum(result, "input_tokens", "inputTokens");
    const outTok = pickNum(result, "output_tokens", "outputTokens");
    if (inTok !== undefined || outTok !== undefined) {
      out.kv("Token usage", `${inTok ?? 0} prompt -> ${outTok ?? 0} output`);
    }
    out.println();
    out.println(`  ${c.boldGreen("Response:")} ${output}`);
    return;
  }

  const models = pickArr<Record<string, unknown>>(result, "models", "foundation_models", "items");
  const profiles = pickArr<Record<string, unknown>>(result, "profiles", "inference_profiles");
  const endpoints = pickArr<Record<string, unknown>>(
    result,
    "endpoints",
    "sagemaker_endpoints",
  );

  if (action === "models" || models.length > 0) {
    out.section(`Amazon Bedrock Foundation Models (${models.length})`);
    if (models.length === 0) {
      out.println("  (no Bedrock foundation models returned)");
    } else {
      out.println(
        renderTable(
          [
            { key: "id", header: "MODEL ID" },
            { key: "provider", header: "PROVIDER" },
            { key: "name", header: "MODEL NAME" },
            { key: "streaming", header: "STREAMING" },
          ],
          models.map((m) => ({
            id: pickStr(m, "model_id", "modelId", "id") ?? "—",
            provider: pickStr(m, "provider_name", "providerName", "provider") ?? "AWS Bedrock",
            name: pickStr(m, "model_name", "modelName", "display_name", "name") ?? "—",
            streaming:
              pickBool(m, "response_streaming_supported", "streaming") !== false ? "YES" : "NO",
          })),
          { color: c, indent: "  " },
        ),
      );
    }
  }

  if (action === "profiles" || profiles.length > 0) {
    out.section(`Amazon Bedrock Inference Profiles (${profiles.length})`);
    if (profiles.length === 0) {
      out.println("  (no Bedrock inference profiles returned)");
    } else {
      out.println(
        renderTable(
          [
            { key: "id", header: "PROFILE ID" },
            { key: "name", header: "NAME" },
            { key: "type", header: "TYPE" },
            { key: "status", header: "STATUS" },
          ],
          profiles.map((p) => ({
            id: pickStr(p, "inference_profile_id", "profile_id", "id") ?? "—",
            name: pickStr(p, "inference_profile_name", "name") ?? "—",
            type: pickStr(p, "type") ?? "SYSTEM_DEFINED",
            status: pickStr(p, "status") ?? "ACTIVE",
          })),
          { color: c, indent: "  " },
        ),
      );
    }
  }

  if (action === "sagemaker-endpoints" || endpoints.length > 0) {
    out.section(`Amazon SageMaker Endpoints (${endpoints.length})`);
    if (endpoints.length === 0) {
      out.println("  (no active SageMaker endpoints returned)");
    } else {
      out.println(
        renderTable(
          [
            { key: "name", header: "ENDPOINT NAME" },
            { key: "status", header: "STATUS" },
            { key: "arn", header: "ARN" },
          ],
          endpoints.map((ep) => ({
            name: pickStr(ep, "endpoint_name", "endpointName", "name") ?? "—",
            status: pickStr(ep, "endpoint_status", "endpointStatus", "status") ?? "InService",
            arn: pickStr(ep, "endpoint_arn", "endpointArn", "arn") ?? "—",
          })),
          { color: c, indent: "  " },
        ),
      );
    }
  }
}
