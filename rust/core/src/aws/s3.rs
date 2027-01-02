//! High-Throughput Optimized AWS S3 Storage Engine (`S3TransferConfig`, Concurrent Multipart Upload,
//! Parallel & Byte-Range Reads, `x-amz-bucket-region` Discovery & Automatic SigV4 Re-Signing,
//! Region-Aware `CreateBucket`, Batch `DeleteObjects`, and STS `GetCallerIdentity`).

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use bytes::Bytes;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::aws::error::AwsApiError;
use crate::aws::{Arl, AwsContext, AwsService};
use crate::error::{Error, Result};
use crate::http::{
    AdaptiveRetryPolicy, BaseHttpSession, Headers, HttpMethod, HttpRequest, HttpResponse,
    HttpSession, HttpSessionConfig, RetryJitter,
};
use crate::iceberg::monotonic_now_ns;
use crate::media::MediaType;
use crate::uri::{BaseURI, ByteStream, HttpUri, percent_encode_segment};

/// Minimum part size enforced by production AWS S3 for non-final Multipart Upload parts (`5 MiB`).
pub const AWS_S3_MIN_MULTIPART_BYTES: usize = 5 * 1024 * 1024;

/// Default threshold & part size (`8 MiB`) at which `Arl::write_bytes` upgrades to concurrent Multipart Upload.
pub const DEFAULT_S3_MULTIPART_BYTES: usize = 8 * 1024 * 1024;

/// Tuning parameters for optimized S3 single/multipart uploads and parallel byte-range downloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct S3TransferConfig {
    /// Payloads `>= multipart_threshold_bytes` use concurrent S3 Multipart Upload (default: `8 MiB`).
    pub multipart_threshold_bytes: usize,
    /// Target byte size per uploaded part (default: `8 MiB`; auto-scaled up if total size > 10,000 parts).
    pub multipart_part_bytes: usize,
    /// Maximum concurrent part uploads / range downloads in flight (default: `8`).
    pub max_concurrent_parts: usize,
    /// Objects `>= parallel_read_threshold_bytes` use concurrent `Range` GETs in `s3_read_bytes_optimized` (default: `16 MiB`).
    pub parallel_read_threshold_bytes: u64,
    /// Byte span per concurrent range GET worker (default: `8 MiB`).
    pub parallel_read_chunk_bytes: u64,
    /// Allows part sizes `< 5 MiB` when testing against local mock S3 servers.
    pub allow_small_parts_for_testing: bool,
}

impl Default for S3TransferConfig {
    fn default() -> Self {
        Self {
            multipart_threshold_bytes: DEFAULT_S3_MULTIPART_BYTES,
            multipart_part_bytes: DEFAULT_S3_MULTIPART_BYTES,
            max_concurrent_parts: 8,
            parallel_read_threshold_bytes: 16 * 1024 * 1024,
            parallel_read_chunk_bytes: 8 * 1024 * 1024,
            allow_small_parts_for_testing: false,
        }
    }
}

impl S3TransferConfig {
    /// Computes the effective part size for `total_bytes`, respecting AWS S3's 5 MiB floor and 10,000-part ceiling.
    pub fn effective_part_size(&self, total_bytes: usize) -> usize {
        let floor = if self.allow_small_parts_for_testing {
            64 * 1024
        } else {
            AWS_S3_MIN_MULTIPART_BYTES
        };
        let min_for_10k_cap = total_bytes.div_ceil(9_500);
        self.multipart_part_bytes.max(floor).max(min_for_10k_cap)
    }
}

/// Telemetry returned by [`s3_write_bytes_optimized`] and [`s3_write_stream_optimized`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct S3PutReport {
    pub bucket: String,
    pub key: String,
    pub region: String,
    pub bytes_written: usize,
    pub multipart_used: bool,
    pub parts_uploaded: usize,
    pub etag: Option<String>,
    pub content_type: String,
    pub elapsed_ns: i64,
}

/// Object metadata returned by [`s3_head_object`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct S3ObjectMeta {
    pub bucket: String,
    pub key: String,
    pub content_length: u64,
    pub etag: Option<String>,
    pub content_type: Option<String>,
    pub last_modified_ns: Option<i64>,
    pub bucket_region: Option<String>,
}

/// Verified caller identity returned by [`sts_get_caller_identity`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StsCallerIdentity {
    pub account_id: String,
    pub arn: String,
    pub user_id: String,
    pub region: String,
}

// =============================================================================
// Global Per-Bucket Region Cache & Dedicated Pooled S3 `HttpSession`
// =============================================================================

static S3_BUCKET_REGION_CACHE: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
static S3_HTTP_SESSION: OnceLock<HttpSession> = OnceLock::new();

fn bucket_region_map() -> &'static RwLock<HashMap<String, String>> {
    S3_BUCKET_REGION_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Looks up a previously discovered region for `bucket` (`x-amz-bucket-region`).
pub fn cached_s3_bucket_region(bucket: &str) -> Option<String> {
    bucket_region_map()
        .read()
        .ok()?
        .get(&bucket.to_ascii_lowercase())
        .cloned()
}

/// Caches the authoritative AWS region for `bucket`.
pub fn record_s3_bucket_region(bucket: &str, region: &str) {
    let clean_b = bucket.trim().to_ascii_lowercase();
    let clean_r = region.trim().to_ascii_lowercase();
    if clean_b.is_empty() || clean_r.is_empty() {
        return;
    }
    if let Ok(mut guard) = bucket_region_map().write() {
        guard.insert(clean_b, clean_r);
    }
}

/// Clears the S3 bucket region cache (useful when switching mock test endpoints).
pub fn clear_s3_bucket_region_cache() {
    if let Ok(mut guard) = bucket_region_map().write() {
        guard.clear();
    }
}

/// Dedicated pooled `HttpSession` tuned for AWS S3 / S3 Tables / STS traffic:
/// - Keep-alive connection pooling (`64` idle per host)
/// - `follow_redirects: false` so S3 `301`/`307` region redirects re-sign with SigV4 for the target region!
/// - `auto_accept_encoding: false` & `auto_decompress: false` so S3 object bytes, ranges, and ETags remain bit-exact!
/// - Auto-adaptive retries on `408`/`429`/`500`/`502`/`503 SlowDown`/`504` & S3 `200 OK` XML `InternalError`.
pub fn aws_http_session() -> &'static HttpSession {
    S3_HTTP_SESSION.get_or_init(|| {
        let mut cfg = HttpSessionConfig::default()
            .with_follow_redirects(false, 0)
            .with_cookies(false)
            .with_retry_policy(AdaptiveRetryPolicy {
                max_attempts: 5,
                base_backoff_ns: 60_000_000, // 60 ms
                max_backoff_ns: 8_000_000_000,
                backoff_multiplier: 2.0,
                jitter: RetryJitter::Equal,
                ..Default::default()
            });
        cfg.auto_accept_encoding = false;
        cfg.auto_decompress = false;
        cfg.pool_max_idle_per_host = 64;
        cfg.aimd_initial_concurrency = 32;
        cfg.aimd_max_concurrency = 128;
        HttpSession::new(cfg).unwrap_or_default()
    })
}

/// Executes a SigV4-signed AWS request against `arl` through `aws_http_session()`, automatically
/// handling S3 `x-amz-bucket-region` region mismatches (`301`/`307`/`400 AuthorizationHeaderMalformed`)
/// by caching the discovered region and re-signing with SigV4!
pub async fn execute_aws_arl_request(
    ctx: &AwsContext,
    arl: &Arl,
    method: HttpMethod,
    payload: Bytes,
    extra_headers: &[(&str, &str)],
) -> Result<HttpResponse> {
    let cfg = ctx.config();
    let (clean_arl, _) = arl.extract_aws_overrides();
    let bucket_opt = clean_arl.s3_bucket_and_prefix().map(|(b, _)| b);
    let has_custom_s3_ep = cfg.endpoint_for(&AwsService::S3).is_some();

    let profile_region = if (cfg.region == crate::aws::DEFAULT_AWS_REGION
        || cfg.region == "us-east-1")
        && std::env::var("AWS_REGION").is_err()
        && std::env::var("AWS_DEFAULT_REGION").is_err()
    {
        ctx.resolve_credentials_sync()
            .map(|c| c.region)
            .filter(|r| !r.trim().is_empty())
    } else {
        None
    };

    // Determine initial signing region (prefer cached S3 bucket region when talking to real AWS S3)
    let initial_region = bucket_opt
        .as_deref()
        .filter(|_| !has_custom_s3_ep)
        .and_then(cached_s3_bucket_region)
        .or_else(|| clean_arl.region().map(ToString::to_string))
        .or(profile_region)
        .unwrap_or_else(|| cfg.region.clone());

    let resp = send_signed_once(
        ctx,
        &clean_arl,
        &initial_region,
        method.clone(),
        payload.clone(),
        extra_headers,
    )
    .await?;

    // Opportunistically learn bucket region from any response carrying `x-amz-bucket-region`
    if let (Some(bucket), Some(hdr_reg)) = (bucket_opt.as_deref(), resp.headers.amz_bucket_region())
    {
        if !has_custom_s3_ep {
            record_s3_bucket_region(bucket, hdr_reg);
        }
    }

    // Detect S3 wrong-region redirect (`301`, `307`) or SigV4 region mismatch (`400 AuthorizationHeaderMalformed` / `PermanentRedirect`)
    if !has_custom_s3_ep && matches!(resp.status.as_u16(), 301 | 307 | 400) {
        if let Some(ref bucket) = bucket_opt {
            if let Some(discovered_region) = extract_s3_redirect_region(&resp) {
                if !discovered_region.eq_ignore_ascii_case(&initial_region) {
                    record_s3_bucket_region(bucket, &discovered_region);
                    return send_signed_once(
                        ctx,
                        &clean_arl,
                        &discovered_region,
                        method,
                        payload,
                        extra_headers,
                    )
                    .await;
                }
            }
        }
    }

    Ok(resp)
}

async fn send_signed_once(
    ctx: &AwsContext,
    arl: &Arl,
    region: &str,
    method: HttpMethod,
    payload: Bytes,
    extra_headers: &[(&str, &str)],
) -> Result<HttpResponse> {
    let mut cfg = ctx.config();
    cfg.region = region.to_string();

    let mut http_arl = arl.resolve_http(&cfg)?;
    // If `arl` was already an `https://<bucket>.s3.<old_region>.amazonaws.com/...` virtual-host ARL
    // without custom endpoint, rewrite its host to the target `region` when re-signing!
    if cfg.endpoint_for(&AwsService::S3).is_none() && http_arl.service() == "s3" {
        if let Some((bucket, key)) = arl.s3_bucket_and_prefix() {
            let mut rebuilt =
                Arl::s3_http_with_style(&bucket, &key, region, None, cfg.s3_force_path_style)?;
            rebuilt.set_query(arl.query().to_vec())?;
            if key.ends_with('/') && !rebuilt.path().ends_with('/') {
                let with_slash = format!("{}/", rebuilt.path());
                let _ = rebuilt.set_path(&with_slash);
            }
            http_arl = rebuilt;
        }
    }

    let service = AwsService::from_name(http_arl.service());
    let target_http_uri: HttpUri = http_arl.to_http_uri()?;

    let mut req = HttpRequest::new(method.clone(), target_http_uri.clone())?
        .with_bytes(payload.clone())
        .with_follow_redirects(false)
        .with_auto_decompress(false)
        .with_idempotent(true);

    for (k, v) in extra_headers {
        req = req.with_header(*k, *v);
    }

    if let Ok(Some(signed_map)) = ctx
        .sign_uri_headers(
            &service,
            method.as_str(),
            &http_arl,
            Some(region),
            &payload,
            extra_headers,
        )
        .await
    {
        for (k, v) in signed_map.iter() {
            if k.as_str() != "host" {
                if let Ok(vs) = v.to_str() {
                    req = req.with_header(k.as_str(), vs);
                }
            }
        }
    }

    aws_http_session().send(req).await
}

fn extract_s3_redirect_region(resp: &HttpResponse) -> Option<String> {
    if let Some(reg) = resp.headers.amz_bucket_region() {
        let clean = reg.trim();
        if !clean.is_empty() {
            return Some(clean.to_string());
        }
    }
    let xml = String::from_utf8_lossy(&resp.body);
    if let Some(reg) = extract_xml_tag(&xml, "Region") {
        let clean = reg.trim();
        if !clean.is_empty() {
            return Some(clean.to_string());
        }
    }
    if let Some(ep) = extract_xml_tag(&xml, "Endpoint") {
        // e.g. `my-bucket.s3.eu-west-1.amazonaws.com` or `s3.us-west-2.amazonaws.com`
        let parts: Vec<&str> = ep.split('.').collect();
        if let Some(pos) = parts.iter().position(|p| *p == "s3" || p.starts_with("s3-")) {
            if let Some(cand) = parts.get(pos + 1) {
                if *cand != "amazonaws" {
                    return Some((*cand).to_string());
                }
            }
        }
    }
    None
}

// =============================================================================
// Region-Aware `CreateBucket`, `HeadObject`, `Range` Read & Batch `DeleteObjects`
// =============================================================================

/// Creates an S3 bucket if it does not already exist, automatically handling AWS S3's
/// `us-east-1` empty-body rule vs regional `<LocationConstraint>` XML configuration!
///
/// Returns `Ok(true)` if newly created, or `Ok(false)` if already owned by the caller.
pub async fn s3_create_bucket_if_missing(
    ctx: &AwsContext,
    bucket: &str,
    region_override: Option<&str>,
) -> Result<bool> {
    let cfg = ctx.config();
    let region = region_override
        .filter(|r| !r.trim().is_empty())
        .unwrap_or(&cfg.region)
        .to_string();

    let bucket_arl = Arl::s3(bucket, "/");
    // Fast HEAD probe first
    let head = execute_aws_arl_request(ctx, &bucket_arl, HttpMethod::Head, Bytes::new(), &[]).await?;
    if head.is_success() {
        return Ok(false);
    }

    let xml_body = if region.eq_ignore_ascii_case("us-east-1") {
        Bytes::new()
    } else {
        Bytes::from(format!(
            "<CreateBucketConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><LocationConstraint>{region}</LocationConstraint></CreateBucketConfiguration>"
        ))
    };
    let extra: &[(&str, &str)] = if xml_body.is_empty() {
        &[]
    } else {
        &[("content-type", "application/xml")]
    };

    let resp = send_signed_once(ctx, &bucket_arl, &region, HttpMethod::Put, xml_body, extra).await?;
    if resp.is_success() {
        if cfg.endpoint_for(&AwsService::S3).is_none() {
            record_s3_bucket_region(bucket, &region);
        }
        return Ok(true);
    }
    let body_text = String::from_utf8_lossy(&resp.body);
    if resp.status.as_u16() == 409 && body_text.contains("BucketAlreadyOwnedByYou") {
        if cfg.endpoint_for(&AwsService::S3).is_none() {
            record_s3_bucket_region(bucket, &region);
        }
        return Ok(false);
    }
    Err(Error::Network(format!(
        "S3 CreateBucket HTTP {} for '{}': {}",
        resp.status,
        bucket,
        body_text.trim()
    )))
}

/// Performs an S3 `HEAD` request returning [`S3ObjectMeta`] (`Ok(None)` on `404`).
pub async fn s3_head_object(
    ctx: &AwsContext,
    bucket: &str,
    key: &str,
) -> Result<Option<S3ObjectMeta>> {
    let arl = Arl::s3(bucket, key);
    let resp = execute_aws_arl_request(ctx, &arl, HttpMethod::Head, Bytes::new(), &[]).await?;
    if resp.status.as_u16() == 404 {
        return Ok(None);
    }
    if !resp.is_success() {
        return Err(Error::Network(format!(
            "S3 HeadObject HTTP {} for s3://{bucket}/{key}",
            resp.status
        )));
    }
    Ok(Some(S3ObjectMeta {
        bucket: bucket.to_string(),
        key: key.trim_start_matches('/').to_string(),
        content_length: resp.headers.content_length().unwrap_or(0),
        etag: resp.headers.etag().map(ToString::to_string),
        content_type: resp.headers.content_type().map(ToString::to_string),
        last_modified_ns: resp.headers.last_modified_ns(),
        bucket_region: resp
            .headers
            .amz_bucket_region()
            .map(ToString::to_string)
            .or_else(|| cached_s3_bucket_region(bucket)),
    }))
}

/// Reads an exact byte slice `[offset, offset + length - 1]` from S3 via SigV4-signed `Range` GET.
pub async fn s3_get_range(
    ctx: &AwsContext,
    bucket: &str,
    key: &str,
    offset: u64,
    length: u64,
    if_match_etag: Option<&str>,
) -> Result<Bytes> {
    if length == 0 {
        return Ok(Bytes::new());
    }
    let arl = Arl::s3(bucket, key);
    let range_val = format!("bytes={offset}-{}", offset + length - 1);
    let mut extra = vec![("range", range_val.as_str())];
    if let Some(etag) = if_match_etag {
        extra.push(("if-match", etag));
    }
    let resp = execute_aws_arl_request(ctx, &arl, HttpMethod::Get, Bytes::new(), &extra).await?;
    if resp.status.as_u16() == 404 {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("S3 object not found: s3://{bucket}/{key}"),
        )));
    }
    if !resp.is_success() {
        return Err(Error::Network(format!(
            "S3 GetObject Range ({range_val}) HTTP {} for s3://{bucket}/{key}: {}",
            resp.status,
            String::from_utf8_lossy(&resp.body).trim()
        )));
    }
    Ok(resp.body)
}

/// Optimistic **0-HEAD** S3 object download:
/// - Eliminates the preflight `s3_head_object` round-trip entirely!
/// - Issues a single initial `GET` with `Range: bytes=0-{first_end}` (`first_end = max(parallel_read_threshold_bytes, parallel_read_chunk_bytes) - 1`).
///   - `404` -> returns `Error::Io(io::ErrorKind::NotFound)` in 1 round-trip, 0 HEAD!
///   - `416` with `Content-Range: bytes */0` -> 0-byte empty object in 1 round-trip, 0 HEAD!
///   - `200 OK` -> full object returned in 1 round-trip, 0 HEAD!
///   - `206 Partial Content` -> parses `Content-Range: bytes 0-end/total`. If `total <= resp.body.len()`,
///     the complete object was already fetched in **1 single GET round-trip**! Only when `total > resp.body.len()`
///     does it spawn concurrent `If-Match`-protected `s3_get_range` workers for `[resp.body.len() .. total]`!
pub async fn s3_read_bytes_optimized(
    ctx: &Arc<AwsContext>,
    arl: &Arl,
    transfer_cfg: &S3TransferConfig,
) -> Result<Vec<u8>> {
    let (clean_arl, _) = arl.extract_aws_overrides();
    let Some((bucket, key)) = clean_arl.s3_bucket_and_prefix() else {
        let resp =
            execute_aws_arl_request(ctx, &clean_arl, HttpMethod::Get, Bytes::new(), &[]).await?;
        if !resp.is_success() {
            return Err(AwsApiError::from_http_response(clean_arl.service(), &resp).to_error());
        }
        return Ok(resp.body.to_vec());
    };

    if transfer_cfg.max_concurrent_parts > 1
        && transfer_cfg.parallel_read_threshold_bytes > 0
        && transfer_cfg.parallel_read_chunk_bytes > 0
    {
        let first_span = transfer_cfg
            .parallel_read_threshold_bytes
            .max(transfer_cfg.parallel_read_chunk_bytes);
        let first_end = first_span - 1;
        let range_val = format!("bytes=0-{first_end}");

        let resp = execute_aws_arl_request(
            ctx,
            &clean_arl,
            HttpMethod::Get,
            Bytes::new(),
            &[("range", range_val.as_str())],
        )
        .await?;

        let status = resp.status.as_u16();
        if status == 404 {
            return Err(AwsApiError::from_http_response("s3", &resp).to_error());
        }
        if status == 416 {
            if resp.headers.content_range().and_then(|cr| cr.total) == Some(0) {
                return Ok(Vec::new());
            }
            return Err(AwsApiError::from_http_response("s3", &resp).to_error());
        }
        if status == 200 {
            return Ok(resp.body.to_vec());
        }
        if status == 206 {
            let etag = resp.headers.etag().map(ToString::to_string);
            let total_opt = resp.headers.content_range().and_then(|cr| cr.total);
            let first_bytes = resp.body;
            let got_len = first_bytes.len() as u64;
            let total = total_opt.unwrap_or(got_len);

            if total <= got_len {
                return Ok(first_bytes.to_vec());
            }

            let chunk_sz = transfer_cfg.parallel_read_chunk_bytes.max(64 * 1024);
            let sem = Arc::new(Semaphore::new(transfer_cfg.max_concurrent_parts.max(1)));
            let mut tasks = JoinSet::new();
            let mut idx = 0usize;
            let mut offset = got_len;

            while offset < total {
                let len = (total - offset).min(chunk_sz);
                let permit = sem
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| Error::Network("S3 range semaphore closed".to_string()))?;
                let ctx_c = Arc::clone(ctx);
                let b_c = bucket.clone();
                let k_c = key.clone();
                let etag_c = etag.clone();
                let part_idx = idx;
                let cur_off = offset;
                tasks.spawn(async move {
                    let _p = permit;
                    let bytes =
                        s3_get_range(&ctx_c, &b_c, &k_c, cur_off, len, etag_c.as_deref()).await?;
                    Ok::<(usize, Bytes), Error>((part_idx, bytes))
                });
                offset += len;
                idx += 1;
            }

            let mut segments: Vec<(usize, Bytes)> = Vec::with_capacity(idx);
            while let Some(joined) = tasks.join_next().await {
                let item = joined
                    .map_err(|e| Error::Network(format!("S3 parallel range task failed: {e}")))??;
                segments.push(item);
            }
            segments.sort_by_key(|(i, _)| *i);

            let mut assembled = Vec::with_capacity(total as usize);
            assembled.extend_from_slice(&first_bytes);
            for (_, seg) in segments {
                assembled.extend_from_slice(&seg);
            }
            return Ok(assembled);
        }

        return Err(AwsApiError::from_http_response("s3", &resp).to_error());
    }

    // Fast single-round-trip GET when parallel reads are disabled
    let resp = execute_aws_arl_request(ctx, &clean_arl, HttpMethod::Get, Bytes::new(), &[]).await?;
    if !resp.is_success() {
        return Err(AwsApiError::from_http_response("s3", &resp).to_error());
    }
    Ok(resp.body.to_vec())
}

// =============================================================================
// Optimized Single-PUT & Concurrent S3 Multipart Upload (`Create` / `UploadPart` / `Complete` / `Abort`)
// =============================================================================

/// Writes `data` to S3 with automatic `MediaType` `Content-Type` inference, optimistic `NoSuchBucket`
/// bucket auto-creation on `404`, transparent `x-amz-bucket-region` discovery, and automatic upgrade
/// to concurrent **S3 Multipart Upload** when `data.len() >= transfer_cfg.multipart_threshold_bytes`!
pub async fn s3_write_bytes_optimized(
    ctx: &Arc<AwsContext>,
    arl: &Arl,
    data: &[u8],
    transfer_cfg: &S3TransferConfig,
) -> Result<S3PutReport> {
    s3_write_bytes_with_headers(ctx, arl, data, transfer_cfg, None).await
}

/// Writes `data` to S3 attaching optional `< 2 KB` `x-amz-meta-*` user metadata headers compacted via
/// [`Headers::to_s3_amz_meta_headers`], with optimistic `404 NoSuchBucket` auto-creation & single retry!
pub async fn s3_write_bytes_with_headers(
    ctx: &Arc<AwsContext>,
    arl: &Arl,
    data: &[u8],
    transfer_cfg: &S3TransferConfig,
    meta: Option<&Headers>,
) -> Result<S3PutReport> {
    let t0 = monotonic_now_ns();
    let (clean_arl, _) = arl.extract_aws_overrides();
    let media = MediaType::from_uri(&clean_arl);
    let content_type = media.to_content_type_header();
    let amz_meta_pairs: Vec<(String, String)> =
        meta.map(Headers::to_s3_amz_meta_headers).unwrap_or_default();

    let mut extra_headers: Vec<(&str, &str)> = Vec::with_capacity(1 + amz_meta_pairs.len());
    extra_headers.push(("content-type", content_type.as_str()));
    for (k, v) in &amz_meta_pairs {
        extra_headers.push((k.as_str(), v.as_str()));
    }

    let Some((bucket, key)) = clean_arl.s3_bucket_and_prefix() else {
        let resp = execute_aws_arl_request(
            ctx,
            &clean_arl,
            HttpMethod::Put,
            Bytes::copy_from_slice(data),
            &extra_headers,
        )
        .await?;
        if !resp.is_success() {
            return Err(AwsApiError::from_http_response(clean_arl.service(), &resp).to_error());
        }
        return Ok(S3PutReport {
            bucket: String::new(),
            key: clean_arl.path().to_string(),
            region: ctx.config().region,
            bytes_written: data.len(),
            multipart_used: false,
            parts_uploaded: 1,
            etag: resp.headers.etag().map(ToString::to_string),
            content_type,
            elapsed_ns: (monotonic_now_ns() - t0).max(1),
        });
    };

    if key.is_empty() {
        return Err(Error::Config(format!(
            "cannot write object bytes to bucket root '{clean_arl}' without an object key"
        )));
    }

    // 1. Single-PUT fast path for objects below `multipart_threshold_bytes`
    if data.len() < transfer_cfg.multipart_threshold_bytes {
        let payload = Bytes::copy_from_slice(data);
        let mut resp = execute_aws_arl_request(
            ctx,
            &clean_arl,
            HttpMethod::Put,
            payload.clone(),
            &extra_headers,
        )
        .await?;

        // Optimistic error-driven I/O: on `404 NoSuchBucket`, auto-create bucket and retry PUT once!
        if resp.status.as_u16() == 404 && is_no_such_bucket_response(&resp) {
            let _ = s3_create_bucket_if_missing(ctx, &bucket, clean_arl.region()).await?;
            resp = execute_aws_arl_request(
                ctx,
                &clean_arl,
                HttpMethod::Put,
                payload,
                &extra_headers,
            )
            .await?;
        }

        if !resp.is_success() {
            return Err(AwsApiError::from_http_response("s3", &resp).to_error());
        }
        let region = cached_s3_bucket_region(&bucket).unwrap_or_else(|| ctx.config().region);
        return Ok(S3PutReport {
            bucket,
            key,
            region,
            bytes_written: data.len(),
            multipart_used: false,
            parts_uploaded: 1,
            etag: resp.headers.etag().map(ToString::to_string),
            content_type,
            elapsed_ns: (monotonic_now_ns() - t0).max(1),
        });
    }

    // 2. High-throughput Concurrent S3 Multipart Upload
    let part_size = transfer_cfg.effective_part_size(data.len());
    let upload_id =
        s3_initiate_multipart_upload(ctx, &bucket, &key, &extra_headers, clean_arl.region())
            .await?;

    let shared_bytes = Bytes::copy_from_slice(data);
    let concurrency = transfer_cfg.max_concurrent_parts.max(1);
    let sem = Arc::new(Semaphore::new(concurrency));
    let mut tasks = JoinSet::new();

    let mut offset = 0usize;
    let mut part_number = 1usize;
    while offset < shared_bytes.len() {
        let end = (offset + part_size).min(shared_bytes.len());
        let chunk = shared_bytes.slice(offset..end);
        let pnum = part_number;
        let permit = match sem.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => {
                let _ = s3_abort_multipart_upload(ctx, &bucket, &key, &upload_id).await;
                return Err(Error::Network("S3 multipart semaphore closed".to_string()));
            }
        };
        let ctx_c = Arc::clone(ctx);
        let b_c = bucket.clone();
        let k_c = key.clone();
        let uid_c = upload_id.clone();

        tasks.spawn(async move {
            let _p = permit;
            let etag = s3_upload_part(&ctx_c, &b_c, &k_c, &uid_c, pnum, chunk).await?;
            Ok::<(usize, String), Error>((pnum, etag))
        });

        offset = end;
        part_number += 1;
    }

    let total_parts = part_number - 1;
    let mut completed_parts: Vec<(usize, String)> = Vec::with_capacity(total_parts);
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(Ok(part_pair)) => completed_parts.push(part_pair),
            Ok(Err(err)) => {
                tasks.abort_all();
                let _ = s3_abort_multipart_upload(ctx, &bucket, &key, &upload_id).await;
                return Err(err);
            }
            Err(join_err) => {
                tasks.abort_all();
                let _ = s3_abort_multipart_upload(ctx, &bucket, &key, &upload_id).await;
                return Err(Error::Network(format!(
                    "S3 UploadPart worker panicked: {join_err}"
                )));
            }
        }
    }

    completed_parts.sort_by_key(|(pnum, _)| *pnum);

    match s3_complete_multipart_upload(ctx, &bucket, &key, &upload_id, &completed_parts).await {
        Ok(etag) => {
            let region = cached_s3_bucket_region(&bucket).unwrap_or_else(|| ctx.config().region);
            Ok(S3PutReport {
                bucket,
                key,
                region,
                bytes_written: data.len(),
                multipart_used: true,
                parts_uploaded: total_parts,
                etag,
                content_type,
                elapsed_ns: (monotonic_now_ns() - t0).max(1),
            })
        }
        Err(err) => {
            let _ = s3_abort_multipart_upload(ctx, &bucket, &key, &upload_id).await;
            Err(err)
        }
    }
}

/// Streams an arbitrarily large [`ByteStream`] directly into S3 without holding the full dataset in RAM,
/// using a single `PUT` if the stream finishes below `multipart_threshold_bytes` and concurrent
/// Multipart Upload otherwise!
pub async fn s3_write_stream_optimized(
    ctx: &Arc<AwsContext>,
    arl: &Arl,
    mut stream: ByteStream,
    transfer_cfg: &S3TransferConfig,
) -> Result<S3PutReport> {
    let t0 = monotonic_now_ns();
    let (clean_arl, _) = arl.extract_aws_overrides();
    let media = MediaType::from_uri(&clean_arl);
    let content_type = media.to_content_type_header();
    let Some((bucket, key)) = clean_arl.s3_bucket_and_prefix() else {
        return Err(Error::Config(format!(
            "expected S3 bucket/key ARL, got '{clean_arl}'"
        )));
    };

    let part_size = transfer_cfg.effective_part_size(transfer_cfg.multipart_part_bytes);
    let threshold = transfer_cfg.multipart_threshold_bytes.max(part_size);

    let mut buffer = Vec::with_capacity(part_size.min(8 * 1024 * 1024));
    let mut upload_id_opt: Option<String> = None;
    let mut tasks = JoinSet::new();
    let sem = Arc::new(Semaphore::new(transfer_cfg.max_concurrent_parts.max(1)));
    let mut next_part_num = 1usize;
    let mut total_written = 0usize;

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res?;
        if chunk.is_empty() {
            continue;
        }
        buffer.extend_from_slice(&chunk);

        while (upload_id_opt.is_some() && buffer.len() >= part_size)
            || (upload_id_opt.is_none() && buffer.len() >= threshold)
        {
            if upload_id_opt.is_none() {
                let hdrs = [("content-type", content_type.as_str())];
                upload_id_opt = Some(
                    s3_initiate_multipart_upload(
                        ctx,
                        &bucket,
                        &key,
                        &hdrs,
                        clean_arl.region(),
                    )
                    .await?,
                );
            }
            let uid = upload_id_opt.as_ref().unwrap().clone();
            let part_bytes = Bytes::from(buffer.drain(..part_size).collect::<Vec<u8>>());
            total_written += part_bytes.len();
            let pnum = next_part_num;
            next_part_num += 1;

            let permit = sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| Error::Network("S3 stream semaphore closed".to_string()))?;
            let ctx_c = Arc::clone(ctx);
            let b_c = bucket.clone();
            let k_c = key.clone();
            tasks.spawn(async move {
                let _p = permit;
                let etag = s3_upload_part(&ctx_c, &b_c, &k_c, &uid, pnum, part_bytes).await?;
                Ok::<(usize, String), Error>((pnum, etag))
            });
        }
    }

    // Stream ended before reaching multipart threshold -> single-PUT fast path!
    let Some(upload_id) = upload_id_opt else {
        return s3_write_bytes_optimized(ctx, &clean_arl, &buffer, transfer_cfg).await;
    };

    // Upload trailing final part (allowed to be < 5 MiB by AWS S3!)
    if !buffer.is_empty() {
        let tail = Bytes::from(buffer);
        total_written += tail.len();
        let pnum = next_part_num;
        next_part_num += 1;
        let ctx_c = Arc::clone(ctx);
        let b_c = bucket.clone();
        let k_c = key.clone();
        let uid_c = upload_id.clone();
        tasks.spawn(async move {
            let etag = s3_upload_part(&ctx_c, &b_c, &k_c, &uid_c, pnum, tail).await?;
            Ok::<(usize, String), Error>((pnum, etag))
        });
    }

    let total_parts = next_part_num - 1;
    let mut completed_parts = Vec::with_capacity(total_parts);
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(Ok(pair)) => completed_parts.push(pair),
            Ok(Err(e)) => {
                tasks.abort_all();
                let _ = s3_abort_multipart_upload(ctx, &bucket, &key, &upload_id).await;
                return Err(e);
            }
            Err(je) => {
                tasks.abort_all();
                let _ = s3_abort_multipart_upload(ctx, &bucket, &key, &upload_id).await;
                return Err(Error::Network(format!("S3 stream worker failed: {je}")));
            }
        }
    }
    completed_parts.sort_by_key(|(p, _)| *p);

    match s3_complete_multipart_upload(ctx, &bucket, &key, &upload_id, &completed_parts).await {
        Ok(etag) => {
            let region = cached_s3_bucket_region(&bucket).unwrap_or_else(|| ctx.config().region);
            Ok(S3PutReport {
                bucket,
                key,
                region,
                bytes_written: total_written,
                multipart_used: true,
                parts_uploaded: total_parts,
                etag,
                content_type,
                elapsed_ns: (monotonic_now_ns() - t0).max(1),
            })
        }
        Err(err) => {
            let _ = s3_abort_multipart_upload(ctx, &bucket, &key, &upload_id).await;
            Err(err)
        }
    }
}

fn is_no_such_bucket_response(resp: &HttpResponse) -> bool {
    if resp.status.as_u16() != 404 {
        return false;
    }
    let body_str = String::from_utf8_lossy(&resp.body);
    body_str.trim().is_empty() || body_str.contains("NoSuchBucket")
}

async fn s3_initiate_multipart_upload(
    ctx: &AwsContext,
    bucket: &str,
    key: &str,
    extra_headers: &[(&str, &str)],
    region_override: Option<&str>,
) -> Result<String> {
    // Canonical query `uploads=` (RFC 3986 / AWS SigV4 canonical subresource query string!)
    let arl = Arl::s3(bucket, key).with_query("uploads", "");
    let mut resp =
        execute_aws_arl_request(ctx, &arl, HttpMethod::Post, Bytes::new(), extra_headers).await?;
    if resp.status.as_u16() == 404 && is_no_such_bucket_response(&resp) {
        let _ = s3_create_bucket_if_missing(ctx, bucket, region_override).await?;
        resp =
            execute_aws_arl_request(ctx, &arl, HttpMethod::Post, Bytes::new(), extra_headers).await?;
    }
    if !resp.is_success() {
        return Err(AwsApiError::from_http_response("s3", &resp).to_error());
    }
    let xml = resp.text()?;
    extract_xml_tag(&xml, "UploadId").ok_or_else(|| {
        Error::Network(format!(
            "S3 CreateMultipartUpload missing <UploadId> for s3://{bucket}/{key}: {xml}"
        ))
    })
}

async fn s3_upload_part(
    ctx: &AwsContext,
    bucket: &str,
    key: &str,
    upload_id: &str,
    part_number: usize,
    chunk: Bytes,
) -> Result<String> {
    let arl = Arl::s3(bucket, key)
        .with_query("partNumber", part_number.to_string())
        .with_query("uploadId", upload_id);
    let resp = execute_aws_arl_request(ctx, &arl, HttpMethod::Put, chunk, &[]).await?;
    if !resp.is_success() {
        return Err(Error::Network(format!(
            "S3 UploadPart #{part_number} HTTP {} for s3://{bucket}/{key}: {}",
            resp.status,
            String::from_utf8_lossy(&resp.body).trim()
        )));
    }
    resp.headers
        .etag()
        .map(ToString::to_string)
        .ok_or_else(|| {
            Error::Network(format!(
                "S3 UploadPart #{part_number} missing ETag response header for s3://{bucket}/{key}"
            ))
        })
}

async fn s3_complete_multipart_upload(
    ctx: &AwsContext,
    bucket: &str,
    key: &str,
    upload_id: &str,
    parts: &[(usize, String)],
) -> Result<Option<String>> {
    let mut xml = String::from("<CompleteMultipartUpload>");
    for (pnum, etag) in parts {
        xml.push_str(&format!(
            "<Part><PartNumber>{pnum}</PartNumber><ETag>{}</ETag></Part>",
            escape_xml(etag)
        ));
    }
    xml.push_str("</CompleteMultipartUpload>");

    let arl = Arl::s3(bucket, key).with_query("uploadId", upload_id);
    let resp = execute_aws_arl_request(
        ctx,
        &arl,
        HttpMethod::Post,
        Bytes::from(xml.into_bytes()),
        &[("content-type", "application/xml")],
    )
    .await?;
    let body_xml = resp.text()?;
    if !resp.is_success() || body_xml.contains("<Error>") {
        return Err(Error::Network(format!(
            "S3 CompleteMultipartUpload failed (HTTP {}) for s3://{bucket}/{key}: {}",
            resp.status,
            body_xml.trim()
        )));
    }
    Ok(extract_xml_tag(&body_xml, "ETag")
        .or_else(|| resp.headers.etag().map(ToString::to_string)))
}

async fn s3_abort_multipart_upload(
    ctx: &AwsContext,
    bucket: &str,
    key: &str,
    upload_id: &str,
) -> Result<()> {
    let arl = Arl::s3(bucket, key).with_query("uploadId", upload_id);
    let _ = execute_aws_arl_request(ctx, &arl, HttpMethod::Delete, Bytes::new(), &[]).await;
    Ok(())
}

/// Batch-deletes up to N keys in `bucket` using S3 `POST /?delete` (`DeleteObjects` up to 1,000 keys/call)
/// signed with `x-amz-checksum-sha256`, falling back cleanly to per-key `DELETE` on custom mock endpoints.
pub async fn s3_delete_objects_batch(
    ctx: &AwsContext,
    bucket: &str,
    keys: &[String],
) -> Result<usize> {
    if keys.is_empty() {
        return Ok(0);
    }
    let mut deleted = 0usize;
    for chunk in keys.chunks(1000) {
        let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><Delete><Quiet>false</Quiet>");
        for k in chunk {
            let clean = k.trim_start_matches('/');
            xml.push_str(&format!("<Object><Key>{}</Key></Object>", escape_xml(clean)));
        }
        xml.push_str("</Delete>");
        let xml_bytes = Bytes::from(xml.into_bytes());
        let sha256_b64 = base64_encode(&Sha256::digest(&xml_bytes));

        let del_arl = Arl::s3(bucket, "/").with_query("delete", "");
        let resp = execute_aws_arl_request(
            ctx,
            &del_arl,
            HttpMethod::Post,
            xml_bytes,
            &[
                ("content-type", "application/xml"),
                ("x-amz-checksum-sha256", sha256_b64.as_str()),
            ],
        )
        .await?;

        if resp.is_success() {
            let resp_xml = resp.text()?;
            if resp_xml.contains("<Error>") && !resp_xml.contains("<Deleted>") {
                return Err(Error::Network(format!(
                    "S3 DeleteObjects returned XML error on bucket '{bucket}': {resp_xml}"
                )));
            }
            deleted += chunk.len();
        } else {
            // Fallback to individual DELETE calls if S3-compatible endpoint rejects `POST /?delete`
            for k in chunk {
                let item_arl = Arl::s3(bucket, k);
                let r =
                    execute_aws_arl_request(ctx, &item_arl, HttpMethod::Delete, Bytes::new(), &[])
                        .await?;
                if r.is_success() || r.status.as_u16() == 404 {
                    deleted += 1;
                }
            }
        }
    }
    Ok(deleted)
}

/// Verifies active AWS credentials against real AWS STS (`GetCallerIdentity`).
pub async fn sts_get_caller_identity(ctx: &AwsContext) -> Result<StsCallerIdentity> {
    let cfg = ctx.config();
    let region = if (cfg.region == crate::aws::DEFAULT_AWS_REGION || cfg.region == "us-east-1")
        && std::env::var("AWS_REGION").is_err()
        && std::env::var("AWS_DEFAULT_REGION").is_err()
    {
        ctx.resolve_credentials_sync()
            .map(|c| c.region)
            .filter(|r| !r.trim().is_empty())
            .unwrap_or_else(|| cfg.region.clone())
    } else {
        cfg.region.clone()
    };
    let ep = cfg
        .endpoint_for(&AwsService::Sts)
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("https://sts.{region}.amazonaws.com"));

    let base_uri = HttpUri::parse(&ep)?;
    let arl = Arl::parse(&base_uri.to_string())?
        .with_service("sts")
        .with_region(Some(&region));
    let form_body = Bytes::from_static(b"Action=GetCallerIdentity&Version=2011-06-15");

    let resp = send_signed_once(
        ctx,
        &arl,
        &region,
        HttpMethod::Post,
        form_body,
        &[("content-type", "application/x-www-form-urlencoded")],
    )
    .await?;
    if !resp.is_success() {
        return Err(AwsApiError::from_http_response("sts", &resp).to_error());
    }

    let xml = resp.text()?;
    let account_id = extract_xml_tag(&xml, "Account").unwrap_or_default();
    let arn = extract_xml_tag(&xml, "Arn").unwrap_or_default();
    let user_id = extract_xml_tag(&xml, "UserId").unwrap_or_default();
    let _ = percent_encode_segment(&account_id);

    Ok(StsCallerIdentity {
        account_id,
        arn,
        user_id,
        region,
    })
}

pub(crate) fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)?;
    let after = &xml[start + open.len()..];
    let end = after.find(&close)?;
    Some(
        after[..end]
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

fn escape_xml(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}
