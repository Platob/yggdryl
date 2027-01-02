# Unified URI / URL / URN, Auto-Adaptive HTTP, AWS S3 / S3 Tables & Hugging Face Cloud

Every file path, in-memory buffer, HTTP/SSE stream, cloud object, AWS resource ARN, managed S3 Table, model repository, Iceberg table, and UUIDv7 agent in Yggdryl routes through a single cohesive stack: **`uri::{Scheme, BaseURI, URI, BaseURL, URL, BaseURN, URN}`**, **`http::{BaseHttpSession, HttpSession}`**, and **`aws::{AwsConfig, AwsContext, AwsCredentialManager, Ari, Arn, Arl, S3TablesClient}`**.

---

## 1. Unified Locator Hierarchy (`uri` & `aws`)

| Type | Trait | Supported Schemes & Examples |
| :--- | :--- | :--- |
| **`URI`** | `BaseURI` | Universal super-enum wrapping `Lrl`, `Mrl`, `Arl` (`s3://`, `s3tables://`), `HttpUri` (`http://`, `https://`, `hf://`), `IcebergUri`, `URL`, and `URN` |
| **`URL`** | `BaseURL` | Network & storage locators (`https://...`, `s3://bucket/prefix/part-0.parquet`, `s3tables://lake-tb/analytics/orders`, `hf://Qwen/Qwen3-8B-GGUF/model.gguf`) |
| **`URN`** | `BaseURN` | Namespace-specific identifiers (`urn:uuid:...`, `arn:aws:s3:::yggdryl-lakehouse/events.parquet`, `arn:aws:s3tables:eu-west-1:123456789012:bucket/lake-tb`) |
| **`Arn` / `Ari` / `Arl`** | `BaseURN` / `BaseURI` | Structured AWS Resource Names, Identifiers, and Locators across `s3`, `s3tables`, `bedrock`, `sagemaker`, and `sts` |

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
yggdryl data ls s3://yggdryl-lakehouse/events/ --recursive
```

---

## 3. Auto-Adaptive HTTP Session Engine (`yggdryl::http`)

`rust/core/src/http/` provides Yggdryl's domain-owned **`BaseHttpSession`** trait and unified **`HttpSession`** enum (`NativeHttpSession`, `MockHttpSession`, `Custom`):
- **RFC 9110 Case-Insensitive Multi-Value `HttpHeaders`**: Native `MediaType` `Content-Type` inference, `CompressionCodec` `Content-Encoding` negotiation (automatically omitted on `Range` requests to preserve exact byte offsets), `Content-Range`, `RateLimitInfo`, 64-bit nanosecond `Retry-After` (delta-seconds & HTTP-dates), and secret-redacting `Debug`.
- **Per-Origin `HostHealthTracker`**: Tracks EWMA TTFB (`ewma_ttfb_ns`), EWMA throughput, adaptive timeouts, **AIMD concurrency limits** (scaling down on `429`/`503` backpressure and recovering on `2xx`), and a 3-state circuit breaker (`Closed`, `Open`, `HalfOpen`).
- **Best-Effort Retries & Cross-Origin Redirect Security**: Retries transient statuses (`408`, `425`, `429`, `500`, `502`, `503`, `504`) plus cloud `200 OK` XML transient payloads (`SlowDown`, `InternalError`), manages RFC 6265 `CookieJar` sessions, and automatically strips `Authorization` / `Cookie` / `X-Amz-Security-Token` headers when following cross-origin redirects (such as Hugging Face Hub -> CDN/S3 presigned URLs).
- **Real-Time Streaming**: First-class `ByteStream`, WHATWG `SseEvent` (`text/event-stream`), and `NdjsonStream` (`application/x-ndjson`) parsers with streaming Gzip decompression.

---

## 4. Optimized AWS S3 & Amazon S3 Tables (`s3` + `s3tables`)

Yggdryl shares a single **`global_aws_context()`** (`AwsContext` + `AwsCredentialManager` with 64-bit nanosecond TTL caching) across general-purpose S3 buckets, **Amazon S3 Tables (`s3tables`)**, Bedrock, SageMaker, and STS:
- **High-Throughput S3 Read/Writes (`aws::s3`)**:
  - Automatic upgrade to **Concurrent S3 Multipart Upload** (`CreateMultipartUpload` -> parallel `UploadPart` workers -> `CompleteMultipartUpload`, with automatic `AbortMultipartUpload` cleanup on failure).
  - Concurrent multi-connection **`Range` GET** downloads protected by `If-Match: <ETag>`.
  - Automatic **`x-amz-bucket-region`** discovery & SigV4 region re-signing cache, region-aware `CreateBucket` `LocationConstraint`, and batch `POST /?delete` (`DeleteObjects` with `x-amz-checksum-sha256`).
- **Amazon S3 Tables (`aws::s3tables::S3TablesClient`)**:
  - Full SigV4 `"s3tables"` support for Table Buckets, Namespaces, managed `ICEBERG` tables, atomic CAS `metadata-location` updates, and the `/iceberg` REST catalog endpoint.

```bash
# Inspect active AWS region, credential source, and supported scopes (s3, s3tables, bedrock, sagemaker, sts)
yggdryl aws status

# Run full live AWS S3 + S3 Tables validation (Single-PUT, Range GET, Concurrent Multipart Upload, Parquet MergeBy, S3 Tables)
yggdryl aws validate --bucket my-yggdryl-bucket --table-bucket my-yggdryl-tables

# List Amazon S3 Table Buckets
yggdryl aws s3tables --action list-buckets
```
