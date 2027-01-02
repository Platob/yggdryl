# Unified URI / URN, `< 65 KB` Headers, AWS IAM / SSO / Bedrock, 0-HEAD S3 & Cloud

Every file path, in-memory buffer, HTTP Arrow IPC stream, cloud object, AWS resource ARN, managed S3 Table, model repository, Iceberg table, and UUIDv7 agent in Yggdryl routes through a single cohesive stack: **`uri::{Scheme, BaseURI, URI, BaseURL, URL, BaseURN, URN, Headers}`**, **`http::{BaseHttpSession, HttpSession}`**, and **`aws::{AwsConfig, AwsContext, AwsCredentialManager, Ari, Arn, Arl, IamClient, SsoClient, BedrockClient, S3TablesClient}`**.

---

## 1. Unified Locator Hierarchy, Authority/Query Properties & `< 65 KB` `Headers`

| Type | Trait | Supported Schemes & Inline Authority / Query Property Examples |
| :--- | :--- | :--- |
| **`URI`** | `BaseURI` | Universal super-enum wrapping `Lrl`, `Mrl`, `Arl` (`s3://`, `s3tables://`), `HttpUri` (`http://`, `https://`, `hf://`), `IcebergUri`, `URL`, and `URN` |
| **`URL`** | `BaseURL` | Network & storage locators with inline profile/region/sheet completion (`s3://analytics-prod@yggdryl-lake/events.parquet?region=eu-central-2`, `./finance.xlsx#Q1_Sales`) |
| **`URN`** | `BaseURN` | Namespace-specific identifiers (`urn:uuid:...`, `arn:aws:s3:::yggdryl-lakehouse/events.parquet`, `arn:aws:s3tables:eu-west-1:123456789012:bucket/lake-tb`) |
| **`Arn` / `Ari` / `Arl`** | `BaseURN` / `BaseURI` | Structured AWS Resource Names, Identifiers, and Locators across `s3`, `s3tables`, `iam`, `sso`, `bedrock`, `sagemaker`, and `sts` |

### URI Authority & Query Property Completion

Any `BaseURI` locator can carry per-URI overrides directly in its authority, query string, or fragment—eliminating global environment mutation when joining across multiple AWS accounts or regions:
- `s3://prod-profile@yggdryl-eu-lake/orders/2027.parquet?region=eu-central-2` — binds AWS profile `prod-profile` and region `eu-central-2` specifically for that URI.
- `https://data.internal.example/stream/metrics.arrow?proxy=http://proxy.corp:8080` — streams Arrow IPC batches through an explicit HTTP proxy.
- `file:///warehouse/report.xlsx#Revenue` or `./bundle.zip#tables/sales.jsonl.gz` — addresses an inner Excel worksheet or compressed ZIP archive entry directly.

### Generalized `< 65 KB` `Headers` & `MediaType<MimeType, MimeType>`

Every `BaseURI` exposes a generalized, compacted **`Headers`** map strictly bounded under **`< 65 KB` (`65,535` bytes)** alongside chained `MediaType` detection and streaming `xxh3_64` / `xxh3_128` digests:
- For **HTTP / S3 / HF** locators: captures RFC 9110 response headers (`content-type`, `etag`, `x-amz-bucket-region`, `content-encoding`, `last-modified`, `x-amz-meta-*`).
- For **local / `mem://` / archive** locators: exposes normalized filesystem/object attributes, byte length, modification nanosecond timestamps, and compacted `< 65 KB` Arrow/Parquet header metadata.

```bash
# Inspect generalized <65 KB Headers, MediaType, size & xxh3_64 on any URI
yggdryl fs stat "s3://prod-profile@yggdryl-lakehouse/events/part-0001.parquet.zst?region=eu-central-2"
yggdryl fs hash "arn:aws:s3:::yggdryl-lakehouse/events/part-0001.parquet.zst"
yggdryl uri "arn:aws:s3:::yggdryl-lakehouse/events/2027/part-0001.parquet.zst"
```

<!-- YGGDRYL_LIVE_URI_TRACE -->

---

## 2. Auto-Adaptive HTTP Engine, Proxies & HTTP Arrow IPC Streams (`yggdryl::http`)

`rust/core/src/http/` implements Yggdryl's **`BaseHttpSession`** trait and **`HttpSession`** enum:
- **Enterprise HTTP/HTTPS Proxy Routing**: Respects `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY`, and inline URI `?proxy=` parameters with automatic `CONNECT` tunneling and secret-redacted diagnostics.
- **Zero-Copy HTTP Arrow IPC Streaming**: Endpoints serving `application/vnd.apache.arrow.stream` or `.arrow` / `.ipc` files stream directly into `BaseTable` and DuckDB `yggdryl_scan('https://...')` as live Arrow 60 `RecordBatch`es without intermediate disk buffering.
- **Per-Origin `HostHealthTracker` & AIMD Backpressure**: Tracks EWMA TTFB (`ewma_ttfb_ns`), adaptive timeouts, AIMD concurrency scaling on `429`/`503`, 3-state circuit breaking (`Closed`, `Open`, `HalfOpen`), and cross-origin redirect header stripping (`Authorization`, `Cookie`, `X-Amz-Security-Token`).

---

## 3. AWS IAM CRUD & Interactive `ensure-permissions` Policy Diffing

`yggdryl aws iam` provides built-in SigV4 IAM management and interactive least-privilege policy provisioning without requiring the external Python `aws` CLI:

```bash
# Inspect active STS caller identity & principal type
yggdryl aws iam whoami

# Manage IAM users, roles, and inline/managed policies
yggdryl aws iam users list
yggdryl aws iam users create data-bot
yggdryl aws iam roles list
yggdryl aws iam policies list --user data-bot

# Preview exact least-privilege S3 + S3 Tables + Bedrock + SageMaker IAM policy diff
# Prompts interactively [y/N] in TTY before applying (or pass --yes / --dry-run):
yggdryl aws iam ensure-permissions --extra-buckets yggdryl-lake,yggdryl-spill
```

> [!IMPORTANT]
> **Safety-First Interactive Confirmation**: `yggdryl aws iam ensure-permissions` always runs a non-mutating `apply: false` preview first, renders the exact added IAM actions and JSON policy diff, and prompts **`Apply this IAM policy update now? [y/N]:`** in interactive terminals unless `--yes` is explicitly passed.

---

## 4. AWS IAM Identity Center (SSO) OIDC PKCE Loopback Login

`yggdryl aws sso` implements native RFC 7636 **OAuth 2.0 PKCE with a local `127.0.0.1` loopback HTTP redirect listener** (plus RFC 8628 `--device-code` fallback for headless SSH sessions) and caches tokens with **64-bit nanosecond expiration timestamps (`expiration_ns`)**:

```bash
# Launch browser & authenticate via OIDC PKCE loopback HTTP redirect
yggdryl aws sso login \
  --start-url https://my-org.awsapps.com/start \
  --sso-region us-east-1 \
  --account-id 123456789012 \
  --role-name DataPlatformAdmin

# Headless SSH / container login using device authorization code without launching a browser
yggdryl aws sso login --start-url https://my-org.awsapps.com/start --device-code --no-browser

# Inspect token TTL expiration, accessible accounts, permission sets & STS assume-role
yggdryl aws sso status
yggdryl aws sso accounts
yggdryl aws sso roles --account-id 123456789012
yggdryl aws sso assume-role --role-arn arn:aws:iam::123456789012:role/YggdrylLakehouseRole
```

---

## 5. Optimistic 0-HEAD S3, 3-Tier S3 Remote Spilling & `< 65 KB` S3 Tables

Yggdryl shares a single **`global_aws_context()`** (`AwsContext` + `AwsCredentialManager` with 64-bit nanosecond TTL caching) across general-purpose S3, Amazon S3 Tables, Bedrock, and SageMaker:
- **Optimistic 0-HEAD S3 Reads & Writes**: Issues `GET` (with suffix/byte-range footer reads for Parquet) and `PUT` / Concurrent Multipart Uploads directly without preflight `HEAD` existence round-trips, cutting S3 request latency and API costs in half while handling `NoSuchKey` (`404`) optimistically.
- **3-Tier DRAM -> Local `mmap` -> Remote `s3://` Spilling**: When analytical joins or large `dram://` tables exceed configured Host DRAM and local NVMe scratch budgets, Yggdryl transparently spills encrypted/Zstd-compressed Arrow IPC segments to a configured `s3://` spill prefix and cleans them up via batch `DeleteObjects`.
- **Amazon S3 Tables (`s3tables`) with `< 65 KB` Arrow Schemas**: Full SigV4 `"s3tables"` support for Table Buckets, Namespaces, managed `ICEBERG` v3 tables, `< 65 KB` compacted schema registration, and atomic CAS `metadata-location` commits.

```bash
yggdryl aws status
yggdryl aws validate --bucket my-yggdryl-bucket --table-bucket my-yggdryl-tables
yggdryl aws s3tables --action list-buckets
```

---

## 6. Live AWS Bedrock & SageMaker Model Discovery

When AWS credentials or an active `yggdryl aws sso` session are present, Yggdryl dynamically discovers **Amazon Bedrock foundation models**, **cross-region inference profiles**, and **live Amazon SageMaker real-time endpoints**, surfacing them seamlessly alongside local 3-tier GGUF/Safetensors models:

```bash
# List live Bedrock foundation models, inference profiles & active SageMaker endpoints
yggdryl aws bedrock models
yggdryl aws bedrock profiles
yggdryl aws bedrock sagemaker-endpoints

# Run a 1-line live connectivity & latency smoke test (defaults to cheapest Bedrock model)
yggdryl aws bedrock test --prompt "Confirm Yggdryl SigV4 Bedrock streaming."

# View unified local 3-tier + live AWS Bedrock/SageMaker models in the model registry
yggdryl models list --provider all
yggdryl models list --provider aws
```
