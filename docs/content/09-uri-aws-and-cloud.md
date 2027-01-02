# Unified URI / URL / URN, AWS SigV4 & Hugging Face Cloud

Every file path, in-memory buffer, cloud object, AWS resource ARN, model repository, Iceberg table, and UUIDv7 agent in Yggdryl routes through a single centralized locator and credential layer: **`uri::{Scheme, BaseURI, URI, BaseURL, URL, BaseURN, URN}`** and **`aws::{AwsConfig, AwsContext, AwsCredentialManager, Ari, Arn, Arl}`**.

---

## 1. Unified Locator Hierarchy (`uri` & `aws`)

| Type | Trait | Supported Schemes & Examples |
| :--- | :--- | :--- |
| **`URI`** | `BaseURI` | Universal super-enum wrapping `LocalPath`, `Mem`, `S3`, `Http`/`Https`, `Hf`, `Iceberg`, `Dram`, `Agent`, `URL`, and `URN` |
| **`URL`** | `BaseURL` | Network & storage locators (`https://...`, `s3://bucket/prefix/part-0.parquet`, `hf://Qwen/Qwen3-8B-GGUF/model.gguf`) |
| **`URN`** | `BaseURN` | Namespace-specific identifiers (`urn:uuid:...`, `arn:aws:s3:::yggdryl-lakehouse/tables/events/v3`) |
| **`Arn` / `Ari` / `Arl`** | `BaseURN` / `BaseURI` | Structured AWS Resource Names (`arn:partition:service:region:account:resource`), Identifiers, and Locators with bidirectional `s3://` <-> `arn:aws:s3:::` resolution |

### `MediaType<MimeType, MimeType>` & Chained Compression Detection

Inspecting any locator resolves both its **inner semantic format MIME** and its **outer transport/compression chain** automatically:
- `s3://lake/events.jsonl.zst` -> semantic `application/x-ndjson`, compression chain `[Zstd]`
- `./archive.zip#2027/metrics.parquet` -> archive container `application/zip`, inner entry `application/vnd.apache.parquet`

<!-- YGGDRYL_LIVE_URI_TRACE -->

---

## 2. Streamed `ls(recursive)`, `glob(pattern)` & `parents()`

All `BaseURI` operations return lazy asynchronous streams rather than materializing giant directory arrays in memory:
- **`uri.parents()`**: Yields ancestor locators upward toward the volume/bucket root.
- **`uri.ls(recursive)`**: Streams child entries; calling `ls` on a single file yields `[self]` if and only if the file exists (and `[]` if missing), powering optimistic I/O checks in a single operation.
- **`uri.glob("**/*.parquet")`**: Matches wildcards across local filesystems, `mem://` namespaces, and remote `s3://` prefixes.

```bash
yggdryl uri inspect "arn:aws:s3:::yggdryl-lakehouse/events/2027/part-0001.parquet.zst"
yggdryl uri ls ./data --recursive
```

---

## 3. Centralized Nanosecond-TTL `AwsContext` & Pure-Rust SigV4

Yggdryl shares a single **`global_aws_context()`** (`AwsContext` + `AwsCredentialManager`) across S3 object storage, AWS Bedrock LLM inference, Amazon SageMaker endpoints, AWS Glue Data Catalog, and Iceberg REST catalogs:
- **Credential Chain**: Explicit overrides -> Environment (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`) -> Shared profiles (`~/.aws/credentials` & `~/.aws/config`) -> IAM Role / ECS / IMDSv2 token refresh.
- **64-bit Nanosecond TTL Cache**: Credentials cache with `expires_at_ns` (`monotonic_now_ns()`) and proactively refresh prior to expiry without redundant disk or metadata reads.
- **Pure-Rust AWS SigV4**: Signs S3 streaming reads/multipart uploads, Bedrock runtime requests, and Glue/Iceberg REST calls on both native and WebAssembly builds.

```bash
# Inspect active AWS region, credential source, and SigV4 readiness
yggdryl aws status

# Search & inspect Hugging Face Hub GGUF / Safetensors repositories
yggdryl hf search "Qwen3 GGUF" --limit 5
yggdryl hf files Qwen/Qwen2.5-Coder-7B-Instruct-GGUF
```
