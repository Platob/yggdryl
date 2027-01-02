import type { Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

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
    .summary("Inspect & validate nanosecond-TTL AwsContext, optimized S3 storage & Amazon S3 Tables (s3tables)");

  aws
    .command("status", { isDefault: true })
    .summary("Show resolved AWS region, 6-stage credential provider chain & TTL status")
    .option("-p, --profile <aws_profile>", "Optional shared AWS profile override (e.g. yggdryl-key)")
    .option("--json", "Output machine-readable JSON")
    .action(async (opts) => {
      const { runAwsStatus } = await import("./cloud-runtime.js");
      await runAwsStatus(getCtx(), opts);
    });

  aws
    .command("validate")
    .summary("Validate real AWS S3 (Single-PUT, Range GET, Concurrent Multipart Upload, Parquet MergeBy, Batch Delete) & S3 Tables")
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
}
