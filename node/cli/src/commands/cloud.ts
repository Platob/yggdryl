import { Option, type Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

function parseCsvList(val: string): string[] {
  return val
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
}

export function registerCloudCommands(program: Command, getCtx: () => CliContext): void {
  const hf = program
    .command("hf")
    .summary("Manage HuggingFace Hub authentication & endpoint settings");

  hf.command("status", { isDefault: true })
    .summary("Show HuggingFace Hub token, cache directory & endpoint status")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runHfStatus } = await import("./cloud-runtime.js");
      await runHfStatus(getCtx(), opts);
    });

  hf.command("login")
    .summary("Configure HuggingFace Hub token or custom mirror endpoint")
    .option("--token <tok>", "HuggingFace access token (`hf_...`)")
    .option("--endpoint <url>", "Custom HuggingFace Hub base URL")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runHfConfigure } = await import("./cloud-runtime.js");
      await runHfConfigure(getCtx(), "login", opts);
    });

  hf.command("logout")
    .summary("Clear stored HuggingFace Hub token")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runHfConfigure } = await import("./cloud-runtime.js");
      await runHfConfigure(getCtx(), "logout", opts);
    });

  const aws = program
    .command("aws")
    .summary(
      "Manage centralized AwsContext, IAM CRUD & policy diffing, SSO PKCE login, S3 / S3 Tables, & Bedrock/SageMaker",
    );

  aws
    .command("status", { isDefault: true })
    .summary("Show resolved AWS region, 6-stage credential provider chain & nanosecond TTL status")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override (e.g. yggdryl-key)")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsStatus } = await import("./cloud-runtime.js");
      await runAwsStatus(getCtx(), opts);
    });

  aws
    .command("validate")
    .summary(
      "Validate real AWS S3 (Single-PUT, Range GET, Concurrent Multipart Upload, Parquet MergeBy, Batch Delete) & S3 Tables",
    )
    .requiredOption("-b, --bucket <name>", "Target S3 bucket name for read/write validation")
    .option("--prefix <key_prefix>", "Object key prefix inside the bucket", "yggdryl-validation")
    .option("--table-bucket <name_or_arn>", "Optional Amazon S3 Table Bucket name or ARN to validate s3tables scope")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override (e.g. yggdryl-key)")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--no-cleanup", "Retain validation objects after verification")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsValidate } = await import("./cloud-runtime.js");
      await runAwsValidate(getCtx(), opts);
    });

  aws
    .command("s3tables")
    .summary("Manage Amazon S3 Tables (list-buckets, create-bucket, list-namespaces, list-tables)")
    .option("-a, --action <op>", "Action: list-buckets | create-bucket | list-namespaces | list-tables", "list-buckets")
    .option("--table-bucket <name_or_arn>", "Table Bucket name (for create-bucket) or ARN")
    .option("--namespace <ns>", "Namespace filter or target")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override (e.g. yggdryl-key)")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsS3Tables } = await import("./cloud-runtime.js");
      await runAwsS3Tables(getCtx(), opts);
    });

  // ---------------------------------------------------------------------------
  // yggdryl aws iam
  // ---------------------------------------------------------------------------
  const iam = aws
    .command("iam")
    .summary(
      "AWS IAM identity inspection (`whoami`), users/roles/policies CRUD, and interactive `ensure-permissions` diffing",
    );

  iam
    .command("whoami", { isDefault: true })
    .summary("Inspect active STS caller ARN, account ID, principal type & IAM identity")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsIam } = await import("./cloud-runtime.js");
      await runAwsIam(getCtx(), { action: "whoami", ...opts });
    });

  const iamUsers = iam
    .command("users")
    .summary("List, create, inspect, rename, or delete IAM users");

  iamUsers
    .command("list", { isDefault: true })
    .alias("ls")
    .summary("List IAM users in the active AWS account")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsIam } = await import("./cloud-runtime.js");
      await runAwsIam(getCtx(), { action: "list-users", ...opts });
    });

  iamUsers
    .command("create")
    .summary("Create a new IAM user")
    .argument("<user-name>", "IAM user name to create")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (userName, opts) => {
      const { runAwsIam } = await import("./cloud-runtime.js");
      await runAwsIam(getCtx(), { action: "create-user", userName, ...opts });
    });

  iamUsers
    .command("get")
    .summary("Inspect an IAM user")
    .argument("<user-name>", "IAM user name")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (userName, opts) => {
      const { runAwsIam } = await import("./cloud-runtime.js");
      await runAwsIam(getCtx(), { action: "get-user", userName, ...opts });
    });

  iamUsers
    .command("update")
    .summary("Rename or update an IAM user")
    .argument("<user-name>", "Existing IAM user name")
    .requiredOption("--new-name <new_user_name>", "New IAM user name")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (userName, opts) => {
      const { runAwsIam } = await import("./cloud-runtime.js");
      await runAwsIam(getCtx(), {
        action: "update-user",
        userName,
        newUserName: opts.newName,
        profile: opts.profile,
        region: opts.region,
        json: opts.json,
      });
    });

  iamUsers
    .command("delete")
    .alias("rm")
    .summary("Delete an IAM user")
    .argument("<user-name>", "IAM user name to delete")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (userName, opts) => {
      const { runAwsIam } = await import("./cloud-runtime.js");
      await runAwsIam(getCtx(), { action: "delete-user", userName, ...opts });
    });

  const iamRoles = iam
    .command("roles")
    .summary("List, create, inspect, update trust policy, or delete IAM roles");

  iamRoles
    .command("list", { isDefault: true })
    .alias("ls")
    .summary("List IAM roles in the active AWS account")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsIam } = await import("./cloud-runtime.js");
      await runAwsIam(getCtx(), { action: "list-roles", ...opts });
    });

  iamRoles
    .command("create")
    .summary("Create an IAM role with an assume-role trust policy")
    .argument("<role-name>", "IAM role name")
    .option("--assume-role-policy <json-or-file>", "Inline JSON or `@file.json` trust policy document")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (roleName, opts) => {
      const { runAwsIam } = await import("./cloud-runtime.js");
      await runAwsIam(getCtx(), {
        action: "create-role",
        roleName,
        assumeRolePolicy: opts.assumeRolePolicy,
        profile: opts.profile,
        region: opts.region,
        json: opts.json,
      });
    });

  iamRoles
    .command("get")
    .summary("Inspect an IAM role and its trust policy")
    .argument("<role-name>", "IAM role name")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (roleName, opts) => {
      const { runAwsIam } = await import("./cloud-runtime.js");
      await runAwsIam(getCtx(), { action: "get-role", roleName, ...opts });
    });

  iamRoles
    .command("update")
    .summary("Update an IAM role's assume-role trust policy")
    .argument("<role-name>", "IAM role name")
    .requiredOption("--assume-role-policy <json-or-file>", "Inline JSON or `@file.json` trust policy document")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (roleName, opts) => {
      const { runAwsIam } = await import("./cloud-runtime.js");
      await runAwsIam(getCtx(), {
        action: "update-role",
        roleName,
        assumeRolePolicy: opts.assumeRolePolicy,
        profile: opts.profile,
        region: opts.region,
        json: opts.json,
      });
    });

  iamRoles
    .command("delete")
    .alias("rm")
    .summary("Delete an IAM role")
    .argument("<role-name>", "IAM role name to delete")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (roleName, opts) => {
      const { runAwsIam } = await import("./cloud-runtime.js");
      await runAwsIam(getCtx(), { action: "delete-role", roleName, ...opts });
    });

  const iamPolicies = iam
    .command("policies")
    .summary("List, inspect, attach/inline-put, or delete IAM policies");

  iamPolicies
    .command("list", { isDefault: true })
    .alias("ls")
    .summary("List IAM policies (account-scoped or attached to `--user` / `--role`)")
    .option("--user <user_name>", "Filter policies attached/inline on an IAM user")
    .option("--role <role_name>", "Filter policies attached/inline on an IAM role")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsIam } = await import("./cloud-runtime.js");
      await runAwsIam(getCtx(), {
        action: "list-policies",
        userName: opts.user,
        roleName: opts.role,
        profile: opts.profile,
        region: opts.region,
        json: opts.json,
      });
    });

  iamPolicies
    .command("get")
    .summary("Get an IAM policy document by name or ARN")
    .argument("[policy-name]", "Inline or managed policy name")
    .option("--arn <policy_arn>", "Managed IAM policy ARN")
    .option("--user <user_name>", "IAM user name for inline policy lookup")
    .option("--role <role_name>", "IAM role name for inline policy lookup")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (policyName, opts) => {
      const { runAwsIam } = await import("./cloud-runtime.js");
      await runAwsIam(getCtx(), {
        action: "get-policy",
        policyName,
        policyArn: opts.arn,
        userName: opts.user,
        roleName: opts.role,
        profile: opts.profile,
        region: opts.region,
        json: opts.json,
      });
    });

  iamPolicies
    .command("put")
    .summary("Create or update an IAM policy document")
    .argument("<policy-name>", "Target policy name")
    .requiredOption("--document <json-or-file>", "Inline JSON policy document or `@policy.json`")
    .option("--user <user_name>", "Attach inline policy to IAM user")
    .option("--role <role_name>", "Attach inline policy to IAM role")
    .addOption(
      new Option("--target-type <kind>", "Principal target kind (`user` or `role`)").choices([
        "user",
        "role",
      ]),
    )
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (policyName, opts) => {
      const { runAwsIam } = await import("./cloud-runtime.js");
      await runAwsIam(getCtx(), {
        action: "put-policy",
        policyName,
        policyDocument: opts.document,
        userName: opts.user,
        roleName: opts.role,
        targetType: opts.targetType,
        profile: opts.profile,
        region: opts.region,
        json: opts.json,
      });
    });

  iamPolicies
    .command("delete")
    .alias("rm")
    .summary("Delete an inline or managed IAM policy")
    .argument("[policy-name]", "Inline policy name")
    .option("--arn <policy_arn>", "Managed policy ARN")
    .option("--user <user_name>", "IAM user name for inline policy deletion")
    .option("--role <role_name>", "IAM role name for inline policy deletion")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (policyName, opts) => {
      const { runAwsIam } = await import("./cloud-runtime.js");
      await runAwsIam(getCtx(), {
        action: "delete-policy",
        policyName,
        policyArn: opts.arn,
        userName: opts.user,
        roleName: opts.role,
        profile: opts.profile,
        region: opts.region,
        json: opts.json,
      });
    });

  iam
    .command("ensure-permissions")
    .summary(
      "Preview least-privilege Yggdryl S3/S3Tables/Bedrock/SageMaker IAM policy diff & prompt [y/N] before applying",
    )
    .option("--user <user_name>", "Explicit IAM user target (defaults to active caller principal)")
    .option("--role <role_name>", "Explicit IAM role target")
    .addOption(
      new Option("--target-type <kind>", "Target principal type (`user` or `role`)").choices([
        "user",
        "role",
      ]),
    )
    .option("--policy-name <name>", "Target inline policy name", "YggdrylRuntimePermissions")
    .option("--extra-buckets <names>", "Comma-separated extra S3 bucket names to include", parseCsvList)
    .option("-y, --yes", "Apply IAM policy diff immediately without interactive [y/N] prompt")
    .option("--dry-run", "Preview IAM policy diff only without applying")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsIamEnsurePermissions } = await import("./cloud-runtime.js");
      await runAwsIamEnsurePermissions(getCtx(), opts);
    });

  // ---------------------------------------------------------------------------
  // yggdryl aws sso
  // ---------------------------------------------------------------------------
  const sso = aws
    .command("sso")
    .summary(
      "AWS IAM Identity Center (SSO) OIDC PKCE loopback login, token TTL status, accounts, roles & STS assume-role",
    );

  sso
    .command("status", { isDefault: true })
    .summary("Inspect AWS SSO session authentication state, credential source & nanosecond expiration")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsSsoStatus } = await import("./cloud-runtime.js");
      await runAwsSsoStatus(getCtx(), opts);
    });

  sso
    .command("login")
    .summary("Authenticate with AWS IAM Identity Center (OIDC PKCE loopback HTTP redirect or `--device-code`)")
    .option("--start-url <url>", "AWS SSO portal start URL (e.g. `https://my-org.awsapps.com/start`)")
    .option("--sso-region <region>", "AWS SSO Identity Center OIDC region")
    .option("--account-id <id>", "Target AWS account ID")
    .option("--role-name <role>", "Target AWS SSO permission set / role name")
    .option("--device-code", "Use RFC 8628 device authorization flow instead of PKCE loopback redirect")
    .option("--no-browser", "Do not automatically launch the local browser")
    .option("--callback-port <port>", "Local loopback redirect port on 127.0.0.1", (v) => Number.parseInt(v, 10))
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsSsoLogin } = await import("./cloud-runtime.js");
      await runAwsSsoLogin(getCtx(), opts);
    });

  sso
    .command("accounts")
    .summary("List AWS accounts accessible via the active AWS SSO token")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsSsoAccounts } = await import("./cloud-runtime.js");
      await runAwsSsoAccounts(getCtx(), opts);
    });

  sso
    .command("roles")
    .summary("List permission sets / roles available for an AWS SSO account")
    .option("--account-id <id>", "AWS account ID")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsSsoRoles } = await import("./cloud-runtime.js");
      await runAwsSsoRoles(getCtx(), opts);
    });

  sso
    .command("assume-role")
    .summary("Assume an IAM role ARN via STS and cache nanosecond-TTL session credentials")
    .requiredOption("--role-arn <arn>", "Target IAM Role ARN (`arn:aws:iam::<account>:role/<name>`)")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsSsoAssumeRole } = await import("./cloud-runtime.js");
      await runAwsSsoAssumeRole(getCtx(), opts);
    });

  // ---------------------------------------------------------------------------
  // yggdryl aws bedrock
  // ---------------------------------------------------------------------------
  const bedrock = aws
    .command("bedrock")
    .summary(
      "Discover live Amazon Bedrock foundation models, inference profiles & SageMaker endpoints, and run smoke tests",
    );

  bedrock
    .command("models", { isDefault: true })
    .alias("ls")
    .summary("List live Amazon Bedrock foundation models, inference profiles & SageMaker endpoints")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsBedrock } = await import("./cloud-runtime.js");
      await runAwsBedrock(getCtx(), "models", opts);
    });

  bedrock
    .command("profiles")
    .summary("List Amazon Bedrock cross-region & application inference profiles")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsBedrock } = await import("./cloud-runtime.js");
      await runAwsBedrock(getCtx(), "profiles", opts);
    });

  bedrock
    .command("sagemaker-endpoints")
    .alias("endpoints")
    .summary("List active Amazon SageMaker real-time inference endpoints")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsBedrock } = await import("./cloud-runtime.js");
      await runAwsBedrock(getCtx(), "sagemaker-endpoints", opts);
    });

  bedrock
    .command("test")
    .summary("Invoke a quick Bedrock prompt test (defaults to the cheapest available Bedrock model)")
    .option("-m, --model <id>", "Bedrock model ID or inference profile ARN (defaults to cheapest available)")
    .option("--prompt <text>", "Test prompt text", "Reply with a one-line Yggdryl AWS Bedrock connectivity confirmation.")
    .option("--max-tokens <n>", "Maximum output tokens", (v) => Number.parseInt(v, 10), 64)
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override")
    .option("--region <aws_region>", "Optional AWS region override")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsBedrock } = await import("./cloud-runtime.js");
      await runAwsBedrock(getCtx(), "test", opts);
    });
}
