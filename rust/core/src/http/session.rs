//! Domain-Owned `BaseHttpSession` Trait, Unified `HttpSession` Enum, Pooled `NativeHttpSession`,
//! Cross-Target `MockHttpSession`, RFC 6265 `CookieJar`, Cross-Origin Redirect Security,
//! and Global Shared Session (`global_http_session()`).

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use arrow_array::RecordBatch;
use async_trait::async_trait;
use bytes::Bytes;
#[cfg(not(target_arch = "wasm32"))]
use futures_util::TryStreamExt;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::aws::AwsService;
use crate::compression::BaseCompressor;
use crate::error::{Error, Result};
use crate::http::arrow_stream::{
    ARROW_IPC_FILE_CONTENT_TYPE, ARROW_IPC_STREAM_CONTENT_TYPE, decode_byte_stream_to_arrow_stream,
    encode_batches_to_arrow_stream_bytes, stream_response_to_arrow_batches,
};
use crate::http::headers::{Headers, HttpHeaders, header_keys, parse_http_date_ns};
use crate::http::proxy::HttpProxyConfig;
use crate::http::retry::{AdaptiveRetryPolicy, HostHealthSnapshot, HostHealthTracker};
use crate::http::types::{
    HttpAuth, HttpMethod, HttpMetrics, HttpRequest, HttpResponse, HttpStatus, HttpStreamResponse,
    IntoHttpTarget, NdjsonStream, SseStream,
};
use crate::iceberg::monotonic_now_ns;
use crate::media::MediaType;
use crate::memory::RecordBatchStream;
use crate::uri::{BaseURI, ByteStream, HttpUri, StreamBatchConfig, stream_from_bytes};

// =============================================================================
// Best-Effort RFC 6265 Session Cookie Jar (64-bit Nanosecond Expirations)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredCookie {
    name: String,
    value: String,
    domain: String,
    host_only: bool,
    path: String,
    secure: bool,
    expires_at_ns: Option<i64>,
}

impl StoredCookie {
    fn is_expired_at(&self, now_ns: i64) -> bool {
        self.expires_at_ns.map(|exp| now_ns >= exp).unwrap_or(false)
    }

    fn matches_uri(&self, uri: &HttpUri, now_ns: i64) -> bool {
        if self.is_expired_at(now_ns) {
            return false;
        }
        if self.secure && !uri.is_tls() {
            return false;
        }
        let Some(host) = uri.host() else {
            return false;
        };
        let host_lower = host.to_ascii_lowercase();
        let domain_ok = if self.host_only {
            host_lower == self.domain
        } else {
            host_lower == self.domain
                || (host_lower.ends_with(&self.domain)
                    && host_lower
                        .as_bytes()
                        .get(host_lower.len() - self.domain.len() - 1)
                        == Some(&b'.'))
        };
        if !domain_ok {
            return false;
        }
        let req_path = uri.path();
        if self.path == "/" {
            return true;
        }
        req_path == self.path
            || (req_path.starts_with(&self.path)
                && (self.path.ends_with('/')
                    || req_path.as_bytes().get(self.path.len()) == Some(&b'/')))
    }
}

/// Thread-safe best-effort RFC 6265 HTTP `CookieJar` using 64-bit nanosecond expiration timestamps.
#[derive(Clone, Default)]
pub struct CookieJar {
    cookies: Arc<RwLock<Vec<StoredCookie>>>,
}

impl fmt::Debug for CookieJar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.cookies.read().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("CookieJar")
            .field("cookie_count", &count)
            .finish()
    }
}

impl CookieJar {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of active cookies currently stored.
    pub fn len(&self) -> usize {
        let now_ns = monotonic_now_ns();
        self.cookies
            .read()
            .map(|g| g.iter().filter(|c| !c.is_expired_at(now_ns)).count())
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.cookies.write() {
            guard.clear();
        }
    }

    /// Extracts and stores all `Set-Cookie` headers received from `uri`.
    pub fn store_from_headers(&self, uri: &HttpUri, headers: &HttpHeaders, now_ns: i64) {
        let set_cookies = headers.get_all("set-cookie");
        if set_cookies.is_empty() {
            return;
        }
        let Some(req_host) = uri.host().map(str::to_ascii_lowercase) else {
            return;
        };
        let default_path = default_cookie_path(uri.path());

        let Ok(mut guard) = self.cookies.write() else {
            return;
        };
        guard.retain(|c| !c.is_expired_at(now_ns));

        for raw_sc in set_cookies {
            let mut segments = raw_sc.split(';');
            let Some(first) = segments.next() else {
                continue;
            };
            let Some((raw_name, raw_val)) = first.split_once('=') else {
                continue;
            };
            let name = raw_name.trim().to_string();
            if name.is_empty() {
                continue;
            }
            let value = raw_val.trim().to_string();

            let mut domain = req_host.clone();
            let mut host_only = true;
            let mut path = default_path.clone();
            let mut secure = false;
            let mut expires_at_ns: Option<i64> = None;
            let mut delete_now = false;

            for attr in segments {
                let attr = attr.trim();
                if attr.eq_ignore_ascii_case("secure") {
                    secure = true;
                    continue;
                }
                if let Some((ak, av)) = attr.split_once('=') {
                    let ak_lower = ak.trim().to_ascii_lowercase();
                    let av_clean = av.trim().trim_matches('"');
                    match ak_lower.as_str() {
                        "domain" => {
                            let d = av_clean.trim_start_matches('.').to_ascii_lowercase();
                            if !d.is_empty()
                                && (req_host == d || req_host.ends_with(&format!(".{d}")))
                            {
                                domain = d;
                                host_only = false;
                            }
                        }
                        "path" if av_clean.starts_with('/') => {
                            path = av_clean.to_string();
                        }
                        "max-age" => {
                            if let Ok(secs) = av_clean.parse::<i64>() {
                                if secs <= 0 {
                                    delete_now = true;
                                } else {
                                    expires_at_ns = Some(
                                        now_ns.saturating_add(secs.saturating_mul(1_000_000_000)),
                                    );
                                }
                            }
                        }
                        "expires" if expires_at_ns.is_none() => {
                            if let Some(ts) = parse_http_date_ns(av_clean) {
                                if ts <= now_ns {
                                    delete_now = true;
                                } else {
                                    expires_at_ns = Some(ts);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }

            guard.retain(|c| !(c.name == name && c.domain == domain && c.path == path));
            if !delete_now {
                guard.push(StoredCookie {
                    name,
                    value,
                    domain,
                    host_only,
                    path,
                    secure,
                    expires_at_ns,
                });
            }
        }
    }

    /// Formats the `Cookie: k1=v1; k2=v2` request header matching `uri`, if any cookies apply.
    pub fn cookie_header_for(&self, uri: &HttpUri, now_ns: i64) -> Option<String> {
        let guard = self.cookies.read().ok()?;
        let mut matched: Vec<&StoredCookie> =
            guard.iter().filter(|c| c.matches_uri(uri, now_ns)).collect();
        if matched.is_empty() {
            return None;
        }
        // RFC 6265: longer paths precede shorter paths
        matched.sort_by_key(|a| std::cmp::Reverse(a.path.len()));
        let pairs: Vec<String> = matched
            .into_iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect();
        Some(pairs.join("; "))
    }
}

fn default_cookie_path(uri_path: &str) -> String {
    if !uri_path.starts_with('/') || uri_path == "/" {
        return "/".to_string();
    }
    match uri_path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => uri_path[..idx].to_string(),
    }
}

// =============================================================================
// `HttpSessionConfig`
// =============================================================================

/// Comprehensive configuration governing connection pooling, timeouts, redirects, cookies,
/// `Accept-Encoding` compression negotiation, AIMD concurrency, and adaptive retries.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct HttpSessionConfig {
    pub user_agent: String,
    pub default_headers: HttpHeaders,
    pub connect_timeout_ns: i64,
    pub request_timeout_ns: i64,
    /// Dynamically bound per-origin timeouts using `HostHealthTracker` EWMA TTFB telemetry.
    pub adaptive_timeout: bool,
    pub pool_idle_timeout_ns: i64,
    pub pool_max_idle_per_host: usize,
    pub tcp_keepalive_ns: Option<i64>,
    pub tcp_nodelay: bool,
    pub follow_redirects: bool,
    pub max_redirects: usize,
    pub cookies_enabled: bool,
    /// Automatically advertise `Accept-Encoding` (`zstd, gzip, deflate, lz4`) on non-Range requests.
    pub auto_accept_encoding: bool,
    /// Transparently decompress `Content-Encoding` responses.
    pub auto_decompress: bool,
    pub stream_batch_config: StreamBatchConfig,
    pub retry_policy: AdaptiveRetryPolicy,
    pub circuit_failure_threshold: u32,
    pub circuit_cooldown_ns: i64,
    pub aimd_initial_concurrency: usize,
    pub aimd_min_concurrency: usize,
    pub aimd_max_concurrency: usize,
    /// HTTP/HTTPS proxy routing and `NO_PROXY` bypass configuration (defaults to `HttpProxyConfig::from_env()`).
    #[serde(default = "HttpProxyConfig::from_env")]
    pub proxy: HttpProxyConfig,
}

impl Default for HttpSessionConfig {
    fn default() -> Self {
        Self {
            user_agent: format!("yggdryl-http/{}", env!("CARGO_PKG_VERSION")),
            default_headers: HttpHeaders::new(),
            connect_timeout_ns: 10_000_000_000, // 10 s
            request_timeout_ns: 60_000_000_000, // 60 s
            adaptive_timeout: true,
            pool_idle_timeout_ns: 90_000_000_000, // 90 s
            pool_max_idle_per_host: 32,
            tcp_keepalive_ns: Some(60_000_000_000),
            tcp_nodelay: true,
            follow_redirects: true,
            max_redirects: 10,
            cookies_enabled: true,
            auto_accept_encoding: true,
            auto_decompress: true,
            stream_batch_config: StreamBatchConfig::default(),
            retry_policy: AdaptiveRetryPolicy::default(),
            circuit_failure_threshold: 6,
            circuit_cooldown_ns: 5_000_000_000, // 5 s
            aimd_initial_concurrency: 16,
            aimd_min_concurrency: 2,
            aimd_max_concurrency: 64,
            proxy: HttpProxyConfig::from_env(),
        }
    }
}

impl HttpSessionConfig {
    pub fn with_user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = ua.into();
        self
    }

    pub fn with_default_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.default_headers.insert(name, value);
        self
    }

    pub fn with_retry_policy(mut self, policy: AdaptiveRetryPolicy) -> Self {
        self.retry_policy = policy;
        self
    }

    pub fn with_request_timeout_ns(mut self, timeout_ns: i64) -> Self {
        self.request_timeout_ns = timeout_ns.max(1_000_000);
        self
    }

    pub fn with_follow_redirects(mut self, follow: bool, max_redirects: usize) -> Self {
        self.follow_redirects = follow;
        self.max_redirects = max_redirects;
        self
    }

    pub fn with_cookies(mut self, enabled: bool) -> Self {
        self.cookies_enabled = enabled;
        self
    }

    pub fn with_circuit_breaker(mut self, threshold: u32, cooldown_ns: i64) -> Self {
        self.circuit_failure_threshold = threshold.max(2);
        self.circuit_cooldown_ns = cooldown_ns.max(1_000_000);
        self
    }

    pub fn with_proxy(mut self, proxy: HttpProxyConfig) -> Self {
        self.proxy = proxy;
        self
    }
}

// =============================================================================
// Domain-Owned `BaseHttpSession` Trait
// =============================================================================

/// Domain-owned async contract for pooled, auto-adaptive HTTP sessions (`NativeHttpSession`,
/// `MockHttpSession`, and custom host-bridged transports).
#[async_trait]
pub trait BaseHttpSession: Send + Sync {
    /// Active session configuration.
    fn config(&self) -> &HttpSessionConfig;

    /// Session cookie jar.
    fn cookie_jar(&self) -> &CookieJar;

    /// Per-origin EWMA latency, AIMD concurrency, and circuit-breaker tracker.
    fn health_tracker(&self) -> &HostHealthTracker;

    /// Executes `request` with connection pooling, adaptive retries, redirects, cookies,
    /// `MediaType` headers, and optional transparent `CompressionCodec` decompression.
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse>;

    /// Executes `request` and returns a live streaming [`HttpStreamResponse`] (`ByteStream`,
    /// `SseStream`, or `NdjsonStream`) with connection retries & redirect handling on initial connect.
    async fn send_stream(&self, request: HttpRequest) -> Result<HttpStreamResponse>;

    /// Returns the point-in-time adaptive health snapshot for `origin` (e.g. `"https://huggingface.co"`).
    fn host_health(&self, origin: &str) -> Option<HostHealthSnapshot> {
        self.health_tracker().snapshot(origin)
    }

    /// Returns adaptive health snapshots for all contacted origins.
    fn all_host_health(&self) -> Vec<HostHealthSnapshot> {
        self.health_tracker().all_snapshots()
    }
}

// =============================================================================
// Internal Shared Request Preparation, Signing, Redirect & Retry Engine
// =============================================================================

struct PreparedWireAttempt {
    method: HttpMethod,
    uri: HttpUri,
    headers: HttpHeaders,
    payload: Bytes,
    timeout_ns: i64,
}

struct RawWireHead {
    status: HttpStatus,
    headers: HttpHeaders,
    ttfb_ns: i64,
}

#[async_trait]
trait WireTransport: Send + Sync {
    async fn execute_buffered(&self, req: PreparedWireAttempt) -> Result<(RawWireHead, Bytes)>;
    async fn execute_stream(&self, req: PreparedWireAttempt) -> Result<(RawWireHead, ByteStream)>;
}

fn default_accept_encoding_value() -> &'static str {
    #[cfg(not(target_arch = "wasm32"))]
    {
        "zstd, gzip, deflate"
    }
    #[cfg(target_arch = "wasm32")]
    {
        "gzip, deflate"
    }
}

fn encode_basic_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn resolve_redirect_uri(current: &HttpUri, location: &str) -> Result<HttpUri> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err(Error::Network("empty HTTP redirect Location header".to_string()));
    }
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return HttpUri::parse(loc);
    }
    if loc.starts_with("//") {
        return HttpUri::parse(&format!("{}:{loc}", current.scheme()));
    }
    if loc.starts_with('/') {
        return HttpUri::parse(&format!("{}{loc}", current.origin()));
    }
    let base_dir = current
        .parent()
        .map(|p| p.to_string())
        .unwrap_or_else(|| format!("{}/", current.origin()));
    let sep = if base_dir.ends_with('/') { "" } else { "/" };
    HttpUri::parse(&format!("{base_dir}{sep}{loc}"))
}

#[allow(clippy::too_many_arguments)]
async fn prepare_attempt(
    cfg: &HttpSessionConfig,
    cookies: &CookieJar,
    health: &HostHealthTracker,
    method: &HttpMethod,
    uri: &HttpUri,
    base_headers: &HttpHeaders,
    auth: &Option<HttpAuth>,
    wire_payload: &Bytes,
    explicit_timeout_ns: Option<i64>,
) -> Result<PreparedWireAttempt> {
    let now_ns = monotonic_now_ns();
    let mut headers = base_headers.clone();
    headers.merge_defaults(&cfg.default_headers);
    if !cfg.user_agent.is_empty() {
        headers.insert_if_missing("user-agent", cfg.user_agent.clone());
    }

    // Best-effort Accept-Encoding: omit when byte `Range` is requested so partial offsets remain exact!
    if cfg.auto_accept_encoding && !headers.contains("accept-encoding") && !headers.contains("range") {
        headers.insert("accept-encoding", default_accept_encoding_value());
    }

    // Inject matching session cookies if enabled
    if cfg.cookies_enabled && !headers.contains("cookie") {
        if let Some(cookie_hdr) = cookies.cookie_header_for(uri, now_ns) {
            headers.insert("cookie", cookie_hdr);
        }
    }

    // Apply authentication (`Bearer`, `Basic`, custom `Header`, or dynamic `AwsSigV4`)
    if let Some(auth_mode) = auth {
        match auth_mode {
            HttpAuth::Bearer(token) => {
                headers.insert_if_missing("authorization", format!("Bearer {token}"));
            }
            HttpAuth::Basic { username, password } => {
                let b64 = encode_basic_base64(format!("{username}:{password}").as_bytes());
                headers.insert_if_missing("authorization", format!("Basic {b64}"));
            }
            HttpAuth::Header { name, value } => {
                headers.insert_if_missing(name.clone(), value.clone());
            }
            HttpAuth::AwsSigV4 { service, region } => {
                apply_aws_sigv4_headers(uri, method, wire_payload, service.as_ref(), region.as_deref(), &mut headers).await?;
            }
        }
    }

    let origin = uri.origin();
    let timeout_ns = match explicit_timeout_ns {
        Some(t) => t,
        None if cfg.adaptive_timeout => health
            .snapshot(&origin)
            .map(|s| s.recommended_timeout_ns.max(cfg.request_timeout_ns))
            .unwrap_or(cfg.request_timeout_ns),
        None => cfg.request_timeout_ns,
    };

    Ok(PreparedWireAttempt {
        method: method.clone(),
        uri: uri.clone(),
        headers,
        payload: wire_payload.clone(),
        timeout_ns,
    })
}

#[cfg(not(target_arch = "wasm32"))]
async fn apply_aws_sigv4_headers(
    uri: &HttpUri,
    method: &HttpMethod,
    payload: &Bytes,
    service_opt: Option<&AwsService>,
    region_opt: Option<&str>,
    headers: &mut HttpHeaders,
) -> Result<()> {
    let ctx = crate::aws::global_aws_context();
    let host = uri.host().unwrap_or("");
    let svc = service_opt
        .cloned()
        .unwrap_or_else(|| detect_service_from_host(host));

    // Include key canonical headers (`content-type`, `range`) in SigV4 signature when present
    let mut extra_owned: Vec<(String, String)> = Vec::new();
    for signed_cand in ["content-type", "range", "content-encoding", "if-match", "if-none-match"] {
        if let Some(v) = headers.get(signed_cand) {
            extra_owned.push((signed_cand.to_string(), v.to_string()));
        }
    }
    let extra_refs: Vec<(&str, &str)> = extra_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    if let Ok(Some(signed_map)) = ctx
        .sign_uri_headers(&svc, method.as_str(), uri, region_opt, payload, &extra_refs)
        .await
    {
        for (k, v) in signed_map.iter() {
            if let Ok(vs) = v.to_str() {
                headers.insert(k.as_str(), vs);
            }
        }
    }
    Ok(())
}

#[cfg(target_arch = "wasm32")]
async fn apply_aws_sigv4_headers(
    uri: &HttpUri,
    method: &HttpMethod,
    payload: &Bytes,
    service_opt: Option<&AwsService>,
    region_opt: Option<&str>,
    headers: &mut HttpHeaders,
) -> Result<()> {
    let cfg = crate::aws::AwsConfig::default();
    if let Some(mut signer) = crate::aws::AwsSigV4::from_config(&cfg) {
        if let Some(reg) = region_opt {
            if let (Some(ak), Some(sk)) = (cfg.access_key_id.clone(), cfg.secret_access_key.clone()) {
                signer = crate::aws::AwsSigV4::new(ak, sk, cfg.session_token.clone(), reg);
            }
        }
        let svc = service_opt
            .map(AwsService::signing_name)
            .unwrap_or("s3");
        let signed = signer.sign_uri(svc, method.as_str(), uri, payload, chrono::Utc::now(), &[])?;
        for (k, v) in signed {
            if k != "host" {
                headers.insert(k, v);
            }
        }
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn detect_service_from_host(host: &str) -> AwsService {
    let lower = host.to_ascii_lowercase();
    if lower.starts_with("s3tables.") || lower.contains(".s3tables.") {
        AwsService::S3Tables
    } else if lower.contains("bedrock") {
        AwsService::Bedrock
    } else if lower.contains("sagemaker") {
        AwsService::SageMaker
    } else if lower.starts_with("sts.") || lower.contains(".sts.") {
        AwsService::Sts
    } else {
        AwsService::S3
    }
}

async fn execute_with_session_engine<T: WireTransport>(
    transport: &T,
    cfg: &HttpSessionConfig,
    cookies: &CookieJar,
    health: &HostHealthTracker,
    mut request: HttpRequest,
) -> Result<HttpResponse> {
    let started_at_ns = monotonic_now_ns();

    // 1. Infer Content-Type via Yggdryl `MediaType` before materializing body!
    if let Some(inferred_media) = request.inferred_media_type() {
        if !request.headers.contains("content-type") {
            request
                .headers
                .insert("content-type", inferred_media.to_content_type_header());
        }
    }

    // 2. Materialize body to replayable `Bytes` & apply optional outgoing compression
    let raw_payload = request.body.materialize_bytes().await?;
    let (mut cur_payload, applied_ce) = request.encode_wire_payload(raw_payload)?;
    if let Some(ce_tok) = applied_ce {
        request.headers.insert("content-encoding", ce_tok);
    }

    let is_idempotent = request.is_effectively_idempotent();
    let follow_redirects = request.follow_redirects.unwrap_or(cfg.follow_redirects);
    let auto_decompress = request.auto_decompress.unwrap_or(cfg.auto_decompress);

    let mut cur_method = request.method.clone();
    let mut cur_uri = request.uri.clone();
    let mut cur_headers = request.headers.clone();
    let mut cur_auth = request.auth.clone();
    let mut total_attempts = 0usize;
    let mut redirects = 0usize;

    loop {
        let mut attempt_for_hop = 0usize;
        let (head, wire_body) = loop {
            attempt_for_hop += 1;
            total_attempts += 1;

            let origin = cur_uri.origin();
            let _permit = health.acquire_origin_permit(&origin).await?;
            let prepared = prepare_attempt(
                cfg,
                cookies,
                health,
                &cur_method,
                &cur_uri,
                &cur_headers,
                &cur_auth,
                &cur_payload,
                request.timeout_ns,
            )
            .await?;

            let hop_start_ns = monotonic_now_ns();
            match transport.execute_buffered(prepared).await {
                Ok((head, body)) => {
                    let hop_elapsed_ns = (monotonic_now_ns() - hop_start_ns).max(1);
                    let now_ns = monotonic_now_ns();

                    if cfg.cookies_enabled {
                        cookies.store_from_headers(&cur_uri, &head.headers, now_ns);
                    }

                    let cloud_transient = cfg
                        .retry_policy
                        .is_transient_cloud_body(head.status.as_u16(), &body);
                    let effective_health_status = if cloud_transient && head.status.is_success() {
                        Some(503)
                    } else {
                        Some(head.status.as_u16())
                    };
                    health.record_outcome(
                        &origin,
                        effective_health_status,
                        head.ttfb_ns,
                        hop_elapsed_ns,
                        body.len(),
                    );

                    if let Some(delay_ns) = cfg.retry_policy.next_backoff_ns(
                        attempt_for_hop,
                        is_idempotent,
                        Some(head.status.as_u16()),
                        Some(&head.headers),
                        Some(&body),
                        now_ns,
                    ) {
                        if delay_ns > 0 {
                            tokio::time::sleep(Duration::from_nanos(delay_ns as u64)).await;
                        }
                        continue;
                    }

                    break (head, body);
                }
                Err(err) => {
                    let hop_elapsed_ns = (monotonic_now_ns() - hop_start_ns).max(1);
                    let now_ns = monotonic_now_ns();
                    health.record_outcome(&origin, None, hop_elapsed_ns, hop_elapsed_ns, 0);

                    if let Some(delay_ns) = cfg.retry_policy.next_backoff_ns(
                        attempt_for_hop,
                        is_idempotent,
                        None,
                        None,
                        None,
                        now_ns,
                    ) {
                        if delay_ns > 0 {
                            tokio::time::sleep(Duration::from_nanos(delay_ns as u64)).await;
                        }
                        continue;
                    }
                    return Err(err);
                }
            }
        };

        // 3. Handle 3xx Redirects with RFC 9110 verb rewriting & Cross-Origin Credential Stripping!
        if follow_redirects
            && matches!(head.status.as_u16(), 301 | 302 | 303 | 307 | 308)
            && head.headers.location().is_some()
        {
            if redirects >= cfg.max_redirects {
                return Err(Error::Network(format!(
                    "exceeded max HTTP redirects ({}) at {}",
                    cfg.max_redirects, cur_uri
                )));
            }
            let loc = head.headers.location().unwrap_or("");
            let next_uri = resolve_redirect_uri(&cur_uri, loc)?;
            let cross_origin = cur_uri.origin() != next_uri.origin();

            if cross_origin {
                cur_headers.strip_sensitive_for_cross_origin();
                cur_auth = None;
            } else {
                // Remove stale SigV4 per-path authorization headers so next hop signs freshly if needed
                cur_headers.remove("authorization");
                cur_headers.remove("x-amz-date");
                cur_headers.remove("x-amz-content-sha256");
            }

            let code = head.status.as_u16();
            if code == 303 || ((code == 301 || code == 302) && cur_method == HttpMethod::Post) {
                cur_method = HttpMethod::Get;
                cur_payload = Bytes::new();
                cur_headers.remove("content-type");
                cur_headers.remove("content-length");
                cur_headers.remove("content-encoding");
            }

            cur_uri = next_uri;
            redirects += 1;
            continue;
        }

        // 4. Transparent response decompression (skipped on HEAD or empty payloads)
        let mut final_body = wire_body;
        let mut decompressed_codec = None;
        if auto_decompress && cur_method != HttpMethod::Head && !final_body.is_empty() {
            if let Some(codec) = head.headers.content_encoding_codec() {
                if let Ok(decoded) = codec.decompress(&final_body) {
                    final_body = Bytes::from(decoded);
                    decompressed_codec = Some(codec);
                }
            }
        }

        let elapsed_ns = (monotonic_now_ns() - started_at_ns).max(1);
        let metrics = HttpMetrics {
            attempts: total_attempts,
            redirects,
            started_at_ns,
            ttfb_ns: head.ttfb_ns,
            elapsed_ns,
            bytes_sent: cur_payload.len(),
            bytes_received: final_body.len(),
            decompressed_codec,
        };

        return Ok(HttpResponse {
            status: head.status,
            headers: head.headers,
            final_uri: cur_uri,
            body: final_body,
            metrics,
        });
    }
}

async fn execute_stream_with_session_engine<T: WireTransport>(
    transport: &T,
    cfg: &HttpSessionConfig,
    cookies: &CookieJar,
    health: &HostHealthTracker,
    mut request: HttpRequest,
) -> Result<HttpStreamResponse> {
    let started_at_ns = monotonic_now_ns();

    if let Some(inferred_media) = request.inferred_media_type() {
        if !request.headers.contains("content-type") {
            request
                .headers
                .insert("content-type", inferred_media.to_content_type_header());
        }
    }

    let raw_payload = request.body.materialize_bytes().await?;
    let (mut cur_payload, applied_ce) = request.encode_wire_payload(raw_payload)?;
    if let Some(ce_tok) = applied_ce {
        request.headers.insert("content-encoding", ce_tok);
    }

    let is_idempotent = request.is_effectively_idempotent();
    let follow_redirects = request.follow_redirects.unwrap_or(cfg.follow_redirects);
    let auto_decompress = request.auto_decompress.unwrap_or(cfg.auto_decompress);

    let mut cur_method = request.method.clone();
    let mut cur_uri = request.uri.clone();
    let mut cur_headers = request.headers.clone();
    let mut cur_auth = request.auth.clone();
    let mut total_attempts = 0usize;
    let mut redirects = 0usize;

    loop {
        let mut attempt_for_hop = 0usize;
        let (head, raw_stream) = loop {
            attempt_for_hop += 1;
            total_attempts += 1;

            let origin = cur_uri.origin();
            let _permit = health.acquire_origin_permit(&origin).await?;
            let mut prepared = prepare_attempt(
                cfg,
                cookies,
                health,
                &cur_method,
                &cur_uri,
                &cur_headers,
                &cur_auth,
                &cur_payload,
                request.timeout_ns,
            )
            .await?;

            // For live streaming, prefer `gzip, deflate` over buffered-only codecs so `gzip_decode_stream` streams incrementally!
            if cfg.auto_accept_encoding
                && !cur_headers.contains("accept-encoding")
                && !cur_headers.contains("range")
            {
                prepared.headers.insert("accept-encoding", "gzip, deflate");
            }

            let hop_start_ns = monotonic_now_ns();
            match transport.execute_stream(prepared).await {
                Ok((head, stream)) => {
                    let now_ns = monotonic_now_ns();
                    if cfg.cookies_enabled {
                        cookies.store_from_headers(&cur_uri, &head.headers, now_ns);
                    }
                    health.record_outcome(
                        &origin,
                        Some(head.status.as_u16()),
                        head.ttfb_ns,
                        head.ttfb_ns,
                        0,
                    );

                    if let Some(delay_ns) = cfg.retry_policy.next_backoff_ns(
                        attempt_for_hop,
                        is_idempotent,
                        Some(head.status.as_u16()),
                        Some(&head.headers),
                        None,
                        now_ns,
                    ) {
                        if delay_ns > 0 {
                            tokio::time::sleep(Duration::from_nanos(delay_ns as u64)).await;
                        }
                        continue;
                    }
                    break (head, stream);
                }
                Err(err) => {
                    let hop_elapsed_ns = (monotonic_now_ns() - hop_start_ns).max(1);
                    let now_ns = monotonic_now_ns();
                    health.record_outcome(&origin, None, hop_elapsed_ns, hop_elapsed_ns, 0);

                    if let Some(delay_ns) = cfg.retry_policy.next_backoff_ns(
                        attempt_for_hop,
                        is_idempotent,
                        None,
                        None,
                        None,
                        now_ns,
                    ) {
                        if delay_ns > 0 {
                            tokio::time::sleep(Duration::from_nanos(delay_ns as u64)).await;
                        }
                        continue;
                    }
                    return Err(err);
                }
            }
        };

        if follow_redirects
            && matches!(head.status.as_u16(), 301 | 302 | 303 | 307 | 308)
            && head.headers.location().is_some()
        {
            if redirects >= cfg.max_redirects {
                return Err(Error::Network(format!(
                    "exceeded max HTTP redirects ({}) streaming {}",
                    cfg.max_redirects, cur_uri
                )));
            }
            let loc = head.headers.location().unwrap_or("");
            let next_uri = resolve_redirect_uri(&cur_uri, loc)?;
            if cur_uri.origin() != next_uri.origin() {
                cur_headers.strip_sensitive_for_cross_origin();
                cur_auth = None;
            } else {
                cur_headers.remove("authorization");
                cur_headers.remove("x-amz-date");
                cur_headers.remove("x-amz-content-sha256");
            }
            let code = head.status.as_u16();
            if code == 303 || ((code == 301 || code == 302) && cur_method == HttpMethod::Post) {
                cur_method = HttpMethod::Get;
                cur_payload = Bytes::new();
                cur_headers.remove("content-type");
                cur_headers.remove("content-length");
                cur_headers.remove("content-encoding");
            }
            cur_uri = next_uri;
            redirects += 1;
            continue;
        }

        let elapsed_ns = (monotonic_now_ns() - started_at_ns).max(1);
        let metrics = HttpMetrics {
            attempts: total_attempts,
            redirects,
            started_at_ns,
            ttfb_ns: head.ttfb_ns,
            elapsed_ns,
            bytes_sent: cur_payload.len(),
            bytes_received: 0,
            decompressed_codec: None,
        };

        return Ok(HttpStreamResponse::new(
            head.status,
            head.headers,
            cur_uri,
            metrics,
            raw_stream,
            &cfg.stream_batch_config,
            auto_decompress,
        ));
    }
}

// =============================================================================
// Native Pooled HTTP Session (`#[cfg(not(target_arch = "wasm32"))]`)
// =============================================================================

/// Pooled native HTTP/HTTPS session powered by `reqwest` + `rustls` with Yggdryl's auto-adaptive
/// retry engine, per-origin circuit breaker, AIMD concurrency control, and `CookieJar`.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone)]
pub struct NativeHttpSession {
    config: HttpSessionConfig,
    client: reqwest::Client,
    cookies: CookieJar,
    health: HostHealthTracker,
}

#[cfg(not(target_arch = "wasm32"))]
impl fmt::Debug for NativeHttpSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeHttpSession")
            .field("user_agent", &self.config.user_agent)
            .field("cookies", &self.cookies)
            .finish()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl NativeHttpSession {
    /// Builds a new pooled `NativeHttpSession` from `config`.
    pub fn new(config: HttpSessionConfig) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            // Redirects are handled by Yggdryl's session loop for cross-origin auth safety & CookieJar updates
            .redirect(reqwest::redirect::Policy::none())
            // Proxy routing is governed deterministically by `config.proxy` (`HttpProxyConfig`)
            .no_proxy()
            .connect_timeout(Duration::from_nanos(config.connect_timeout_ns.max(1_000_000) as u64))
            .pool_idle_timeout(Duration::from_nanos(config.pool_idle_timeout_ns.max(1_000_000) as u64))
            .pool_max_idle_per_host(config.pool_max_idle_per_host)
            .tcp_nodelay(config.tcp_nodelay);

        if let Some(ka_ns) = config.tcp_keepalive_ns {
            builder = builder.tcp_keepalive(Duration::from_nanos(ka_ns.max(1_000_000) as u64));
        }

        if config.proxy.has_any_proxy() {
            if let Some(raw_http) = config
                .proxy
                .http_proxy
                .as_deref()
                .or(config.proxy.all_proxy.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let (clean_url, creds) = config.proxy.resolve_proxy_endpoint_and_auth(raw_http);
                let p_cfg = config.proxy.clone();
                let mut http_proxy =
                    reqwest::Proxy::custom(move |url: &reqwest::Url| -> Option<String> {
                        let scheme = url.scheme();
                        if !matches!(scheme, "http" | "ws") {
                            return None;
                        }
                        let host = url.host_str().unwrap_or("");
                        let port = url.port_or_known_default();
                        p_cfg
                            .proxy_for_scheme(scheme, host, port)
                            .map(|_| clean_url.clone())
                    });
                if let Some((user, pass)) = creds {
                    http_proxy = http_proxy.basic_auth(&user, &pass);
                }
                builder = builder.proxy(http_proxy);
            }

            if let Some(raw_https) = config
                .proxy
                .https_proxy
                .as_deref()
                .or(config.proxy.all_proxy.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let (clean_url, creds) = config.proxy.resolve_proxy_endpoint_and_auth(raw_https);
                let p_cfg = config.proxy.clone();
                let mut https_proxy =
                    reqwest::Proxy::custom(move |url: &reqwest::Url| -> Option<String> {
                        let scheme = url.scheme();
                        if matches!(scheme, "http" | "ws") {
                            return None;
                        }
                        let host = url.host_str().unwrap_or("");
                        let port = url.port_or_known_default();
                        p_cfg
                            .proxy_for_scheme(scheme, host, port)
                            .map(|_| clean_url.clone())
                    });
                if let Some((user, pass)) = creds {
                    https_proxy = https_proxy.basic_auth(&user, &pass);
                }
                builder = builder.proxy(https_proxy);
            }
        }

        let client = builder
            .build()
            .map_err(|e| Error::Network(format!("failed initializing NativeHttpSession pool: {e}")))?;

        let health = HostHealthTracker::new(
            config.circuit_failure_threshold,
            config.circuit_cooldown_ns,
            config.aimd_initial_concurrency,
            config.aimd_min_concurrency,
            config.aimd_max_concurrency,
        );

        Ok(Self {
            config,
            client,
            cookies: CookieJar::new(),
            health,
        })
    }

    /// Underlying pooled `reqwest::Client` reference.
    pub fn raw_client(&self) -> &reqwest::Client {
        &self.client
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[async_trait]
impl WireTransport for NativeHttpSession {
    async fn execute_buffered(&self, req: PreparedWireAttempt) -> Result<(RawWireHead, Bytes)> {
        let method = req.method.to_reqwest()?;
        let mut header_map = req.headers.to_reqwest_header_map();
        // Let reqwest compute exact Host header from target URL authority
        header_map.remove(reqwest::header::HOST);

        let t0 = monotonic_now_ns();
        let resp = self
            .client
            .request(method, req.uri.to_string())
            .headers(header_map)
            .timeout(Duration::from_nanos(req.timeout_ns.max(1_000_000) as u64))
            .body(req.payload)
            .send()
            .await
            .map_err(|e| Error::Network(format!("HTTP transport error for {}: {e}", req.uri)))?;
        let ttfb_ns = (monotonic_now_ns() - t0).max(1);

        let status = HttpStatus(resp.status().as_u16());
        let headers = HttpHeaders::from_reqwest_header_map(resp.headers());
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| Error::Network(format!("HTTP body read error for {}: {e}", req.uri)))?;

        Ok((
            RawWireHead {
                status,
                headers,
                ttfb_ns,
            },
            bytes,
        ))
    }

    async fn execute_stream(&self, req: PreparedWireAttempt) -> Result<(RawWireHead, ByteStream)> {
        let method = req.method.to_reqwest()?;
        let mut header_map = req.headers.to_reqwest_header_map();
        header_map.remove(reqwest::header::HOST);

        let t0 = monotonic_now_ns();
        let resp = self
            .client
            .request(method, req.uri.to_string())
            .headers(header_map)
            .timeout(Duration::from_nanos(req.timeout_ns.max(1_000_000) as u64))
            .body(req.payload)
            .send()
            .await
            .map_err(|e| Error::Network(format!("HTTP stream connect error for {}: {e}", req.uri)))?;
        let ttfb_ns = (monotonic_now_ns() - t0).max(1);

        let status = HttpStatus(resp.status().as_u16());
        let headers = HttpHeaders::from_reqwest_header_map(resp.headers());
        let uri_label = req.uri.to_string();
        let byte_stream: ByteStream = Box::pin(
            resp.bytes_stream()
                .map_err(move |e| Error::Network(format!("HTTP stream chunk error for {uri_label}: {e}"))),
        );

        Ok((
            RawWireHead {
                status,
                headers,
                ttfb_ns,
            },
            byte_stream,
        ))
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[async_trait]
impl BaseHttpSession for NativeHttpSession {
    fn config(&self) -> &HttpSessionConfig {
        &self.config
    }

    fn cookie_jar(&self) -> &CookieJar {
        &self.cookies
    }

    fn health_tracker(&self) -> &HostHealthTracker {
        &self.health
    }

    async fn send(&self, request: HttpRequest) -> Result<HttpResponse> {
        execute_with_session_engine(self, &self.config, &self.cookies, &self.health, request).await
    }

    async fn send_stream(&self, request: HttpRequest) -> Result<HttpStreamResponse> {
        execute_stream_with_session_engine(self, &self.config, &self.cookies, &self.health, request)
            .await
    }
}

// =============================================================================
// Universal Cross-Target `MockHttpSession` (Native + `wasm32-wasip1`)
// =============================================================================

/// Materialized incoming wire request inspected by a [`MockHttpSession`] handler.
#[derive(Debug, Clone)]
pub struct MockIncomingRequest {
    pub method: HttpMethod,
    pub uri: HttpUri,
    pub headers: HttpHeaders,
    pub body: Bytes,
    pub timeout_ns: i64,
}

/// Canned wire response returned by a [`MockHttpSession`] queue or handler closure.
#[derive(Debug, Clone)]
pub struct MockWireResponse {
    pub status: HttpStatus,
    pub headers: HttpHeaders,
    pub body: Bytes,
}

impl MockWireResponse {
    pub fn new(status: u16, body: impl Into<Bytes>) -> Self {
        Self {
            status: HttpStatus(status),
            headers: HttpHeaders::new(),
            body: body.into(),
        }
    }

    pub fn json<T: Serialize>(status: u16, value: &T) -> Result<Self> {
        let vec = serde_json::to_vec(value)
            .map_err(|e| Error::Config(format!("failed serializing mock JSON response: {e}")))?;
        let mut resp = Self::new(status, Bytes::from(vec));
        resp.headers.insert("content-type", "application/json");
        Ok(resp)
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.append(name, value);
        self
    }
}

type MockHandlerFn =
    Arc<dyn Fn(&MockIncomingRequest) -> Result<MockWireResponse> + Send + Sync + 'static>;

/// Deterministic cross-target (`native` + `wasm32-wasip1`) HTTP session exercising the full
/// `CookieJar`, redirect-following, cross-origin auth-stripping, `MediaType`, `CompressionCodec`,
/// `AdaptiveRetryPolicy`, and `HostHealthTracker` stack in memory!
#[derive(Clone)]
pub struct MockHttpSession {
    config: HttpSessionConfig,
    cookies: CookieJar,
    health: HostHealthTracker,
    queue: Arc<RwLock<VecDeque<Result<MockWireResponse>>>>,
    handler: Option<MockHandlerFn>,
    recorded: Arc<RwLock<Vec<MockIncomingRequest>>>,
}

impl fmt::Debug for MockHttpSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let recorded_len = self.recorded.read().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("MockHttpSession")
            .field("recorded_requests", &recorded_len)
            .finish()
    }
}

impl Default for MockHttpSession {
    fn default() -> Self {
        Self::new(HttpSessionConfig::default())
    }
}

impl MockHttpSession {
    pub fn new(config: HttpSessionConfig) -> Self {
        let health = HostHealthTracker::new(
            config.circuit_failure_threshold,
            config.circuit_cooldown_ns,
            config.aimd_initial_concurrency,
            config.aimd_min_concurrency,
            config.aimd_max_concurrency,
        );
        Self {
            config,
            cookies: CookieJar::new(),
            health,
            queue: Arc::new(RwLock::new(VecDeque::new())),
            handler: None,
            recorded: Arc::new(RwLock::new(Vec::new())),
        }
    }

    /// Creates a `MockHttpSession` backed by a dynamic router closure.
    pub fn with_handler<F>(config: HttpSessionConfig, handler: F) -> Self
    where
        F: Fn(&MockIncomingRequest) -> Result<MockWireResponse> + Send + Sync + 'static,
    {
        let mut s = Self::new(config);
        s.handler = Some(Arc::new(handler));
        s
    }

    /// Enqueues a single canned wire response (or simulated transport `Err`).
    pub fn enqueue(&self, response: Result<MockWireResponse>) {
        if let Ok(mut q) = self.queue.write() {
            q.push_back(response);
        }
    }

    /// Returns all wire attempts dispatched through this mock session in chronological order.
    pub fn recorded_requests(&self) -> Vec<MockIncomingRequest> {
        self.recorded.read().map(|g| g.clone()).unwrap_or_default()
    }

    fn dispatch(&self, req: PreparedWireAttempt) -> Result<MockWireResponse> {
        let incoming = MockIncomingRequest {
            method: req.method,
            uri: req.uri,
            headers: req.headers,
            body: req.payload,
            timeout_ns: req.timeout_ns,
        };
        if let Ok(mut rec) = self.recorded.write() {
            rec.push(incoming.clone());
        }
        if let Ok(mut q) = self.queue.write() {
            if let Some(next) = q.pop_front() {
                return next;
            }
        }
        if let Some(ref h) = self.handler {
            return h(&incoming);
        }
        Err(Error::Unsupported(format!(
            "no HTTP transport or MockHttpSession handler configured for {}",
            incoming.uri
        )))
    }
}

#[async_trait]
impl WireTransport for MockHttpSession {
    async fn execute_buffered(&self, req: PreparedWireAttempt) -> Result<(RawWireHead, Bytes)> {
        let resp = self.dispatch(req)?;
        Ok((
            RawWireHead {
                status: resp.status,
                headers: resp.headers,
                ttfb_ns: 250_000, // 0.25 ms synthetic TTFB
            },
            resp.body,
        ))
    }

    async fn execute_stream(&self, req: PreparedWireAttempt) -> Result<(RawWireHead, ByteStream)> {
        let resp = self.dispatch(req)?;
        let stream = stream_from_bytes(resp.body.to_vec(), &self.config.stream_batch_config);
        Ok((
            RawWireHead {
                status: resp.status,
                headers: resp.headers,
                ttfb_ns: 250_000,
            },
            stream,
        ))
    }
}

#[async_trait]
impl BaseHttpSession for MockHttpSession {
    fn config(&self) -> &HttpSessionConfig {
        &self.config
    }

    fn cookie_jar(&self) -> &CookieJar {
        &self.cookies
    }

    fn health_tracker(&self) -> &HostHealthTracker {
        &self.health
    }

    async fn send(&self, request: HttpRequest) -> Result<HttpResponse> {
        execute_with_session_engine(self, &self.config, &self.cookies, &self.health, request).await
    }

    async fn send_stream(&self, request: HttpRequest) -> Result<HttpStreamResponse> {
        execute_stream_with_session_engine(self, &self.config, &self.cookies, &self.health, request)
            .await
    }
}

// =============================================================================
// Unified Domain `HttpSession` Enum & Global Singleton
// =============================================================================

/// Unified polymorphic HTTP session enum owning native pooled connections, deterministic mocks,
/// and custom pluggable bridge implementations (`BaseHttpSession`).
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
pub enum HttpSession {
    #[cfg(not(target_arch = "wasm32"))]
    Native(NativeHttpSession),
    Mock(MockHttpSession),
    Custom(Arc<dyn BaseHttpSession>),
}

impl fmt::Debug for HttpSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Native(n) => n.fmt(f),
            Self::Mock(m) => m.fmt(f),
            Self::Custom(_) => f.write_str("HttpSession::Custom(<dyn BaseHttpSession>)"),
        }
    }
}

impl HttpSession {
    /// Creates a production `HttpSession` from `config` (`Native` on native OS targets, `Mock` fallback on `wasm32`).
    pub fn new(config: HttpSessionConfig) -> Result<Self> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Ok(Self::Native(NativeHttpSession::new(config)?))
        }
        #[cfg(target_arch = "wasm32")]
        {
            Ok(Self::Mock(MockHttpSession::new(config)))
        }
    }

    /// Creates a deterministic `MockHttpSession` wrapped in `HttpSession`.
    pub fn mock(config: HttpSessionConfig) -> Self {
        Self::Mock(MockHttpSession::new(config))
    }

    /// Convenience HTTP `GET` accepting any [`IntoHttpTarget`] (`&str`, `HttpUri`, `Arl`, `Arn`, `URL`, `URI`).
    pub async fn get(&self, target: impl IntoHttpTarget) -> Result<HttpResponse> {
        self.send(HttpRequest::get(target)?).await
    }

    /// Convenience HTTP `HEAD` accepting any [`IntoHttpTarget`].
    pub async fn head(&self, target: impl IntoHttpTarget) -> Result<HttpResponse> {
        self.send(HttpRequest::head(target)?).await
    }

    /// Convenience HTTP `DELETE` accepting any [`IntoHttpTarget`].
    pub async fn delete(&self, target: impl IntoHttpTarget) -> Result<HttpResponse> {
        self.send(HttpRequest::delete(target)?).await
    }

    /// Convenience HTTP `POST` with binary payload and optional [`MediaType`].
    pub async fn post_bytes(
        &self,
        target: impl IntoHttpTarget,
        body: impl Into<Bytes>,
        media_type: Option<&MediaType>,
    ) -> Result<HttpResponse> {
        let mut req = HttpRequest::post(target)?.with_bytes(body);
        if let Some(m) = media_type {
            req = req.with_media_type(m);
        }
        self.send(req).await
    }

    /// Convenience HTTP `PUT` with binary payload and optional [`MediaType`].
    pub async fn put_bytes(
        &self,
        target: impl IntoHttpTarget,
        body: impl Into<Bytes>,
        media_type: Option<&MediaType>,
    ) -> Result<HttpResponse> {
        let mut req = HttpRequest::put(target)?.with_bytes(body);
        if let Some(m) = media_type {
            req = req.with_media_type(m);
        }
        self.send(req).await
    }

    /// Convenience HTTP `PATCH` with binary payload and optional [`MediaType`].
    pub async fn patch_bytes(
        &self,
        target: impl IntoHttpTarget,
        body: impl Into<Bytes>,
        media_type: Option<&MediaType>,
    ) -> Result<HttpResponse> {
        let mut req = HttpRequest::patch(target)?.with_bytes(body);
        if let Some(m) = media_type {
            req = req.with_media_type(m);
        }
        self.send(req).await
    }

    /// Performs an HTTP `GET`, verifies `2xx` status, and deserializes JSON into `T`.
    pub async fn get_json<T: DeserializeOwned>(&self, target: impl IntoHttpTarget) -> Result<T> {
        let resp = self
            .send(
                HttpRequest::get(target)?
                    .with_header("accept", "application/json"),
            )
            .await?
            .ensure_success()?;
        resp.json::<T>()
    }

    /// Performs an HTTP `POST` with JSON body `B`, verifies `2xx` status, and deserializes JSON into `T`.
    pub async fn post_json<B: Serialize, T: DeserializeOwned>(
        &self,
        target: impl IntoHttpTarget,
        payload: &B,
    ) -> Result<T> {
        let req = HttpRequest::post(target)?
            .with_header("accept", "application/json")
            .with_json(payload)?;
        let resp = self.send(req).await?.ensure_success()?;
        resp.json::<T>()
    }

    /// Downloads a specific inclusive byte range `[start, end_inclusive]` (`Range: bytes=...`).
    pub async fn download_range(
        &self,
        target: impl IntoHttpTarget,
        start: u64,
        end_inclusive: Option<u64>,
    ) -> Result<HttpResponse> {
        let req = HttpRequest::get(target)?.with_range(start, end_inclusive);
        self.send(req).await?.ensure_success()
    }

    /// Opens a live streaming `GET` [`ByteStream`] (`2xx` verified).
    pub async fn stream_bytes(&self, target: impl IntoHttpTarget) -> Result<ByteStream> {
        let stream_resp = self
            .send_stream(HttpRequest::get(target)?)
            .await?
            .ensure_success()
            .await?;
        Ok(stream_resp.into_byte_stream())
    }

    /// Opens a live Server-Sent Events (`text/event-stream`) [`SseStream`] (`2xx` verified).
    pub async fn stream_sse(&self, target: impl IntoHttpTarget) -> Result<SseStream> {
        let req = HttpRequest::get(target)?
            .with_header("accept", "text/event-stream")
            .with_header("cache-control", "no-cache");
        let stream_resp = self.send_stream(req).await?.ensure_success().await?;
        Ok(stream_resp.into_sse_stream())
    }

    /// Opens a live newline-delimited JSON (`application/x-ndjson`) [`NdjsonStream`] (`2xx` verified).
    pub async fn stream_ndjson(&self, target: impl IntoHttpTarget) -> Result<NdjsonStream> {
        let req = HttpRequest::get(target)?.with_header("accept", "application/x-ndjson");
        let stream_resp = self.send_stream(req).await?.ensure_success().await?;
        Ok(stream_resp.into_ndjson_stream())
    }

    /// Encodes `batches` + `< 65 KB` `meta` into an Apache Arrow IPC stream
    /// (`application/vnd.apache.arrow.stream`) and posts them to `target`.
    pub async fn post_arrow_batches(
        &self,
        target: impl IntoHttpTarget,
        batches: &[RecordBatch],
        meta: Option<&Headers>,
    ) -> Result<HttpResponse> {
        let payload = encode_batches_to_arrow_stream_bytes(batches, meta)?;
        let mut req = HttpRequest::post(target)?
            .with_header(header_keys::CONTENT_TYPE, ARROW_IPC_STREAM_CONTENT_TYPE)
            .with_header(
                "accept",
                format!("{ARROW_IPC_STREAM_CONTENT_TYPE}, {ARROW_IPC_FILE_CONTENT_TYPE}, application/json"),
            )
            .with_bytes(payload);
        if let Some(m) = meta {
            for (k, v) in m.to_http_wire_headers() {
                if !matches!(
                    k.as_str(),
                    "content-type" | "content-length" | "content-encoding" | "host"
                ) {
                    req = req.with_header(k, v);
                }
            }
        }
        self.send(req).await
    }

    /// Fetches an Apache Arrow IPC stream (or `ARROW1` file) from `target` via HTTP `GET`,
    /// returning merged `< 65 KB` [`Headers`] (`HttpResponse` + `Schema::metadata()`) and decoded batches.
    pub async fn fetch_arrow_batches(
        &self,
        target: impl IntoHttpTarget,
    ) -> Result<(Headers, Vec<RecordBatch>)> {
        let req = HttpRequest::get(target)?.with_header(
            "accept",
            format!("{ARROW_IPC_STREAM_CONTENT_TYPE}, {ARROW_IPC_FILE_CONTENT_TYPE}"),
        );
        let resp = self.send(req).await?;
        stream_response_to_arrow_batches(resp).await
    }

    /// Opens an incremental live [`RecordBatchStream`] from an HTTP Arrow IPC endpoint (`2xx` verified).
    pub async fn stream_arrow_batches(
        &self,
        target: impl IntoHttpTarget,
    ) -> Result<RecordBatchStream> {
        let req = HttpRequest::get(target)?.with_header(
            "accept",
            format!("{ARROW_IPC_STREAM_CONTENT_TYPE}, {ARROW_IPC_FILE_CONTENT_TYPE}"),
        );
        let stream_resp = self.send_stream(req).await?.ensure_success().await?;
        Ok(decode_byte_stream_to_arrow_stream(
            stream_resp.into_byte_stream(),
        ))
    }
}

impl Default for HttpSession {
    fn default() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            match NativeHttpSession::new(HttpSessionConfig::default()) {
                Ok(n) => Self::Native(n),
                Err(_) => Self::Mock(MockHttpSession::default()),
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            Self::Mock(MockHttpSession::default())
        }
    }
}

#[async_trait]
impl BaseHttpSession for HttpSession {
    fn config(&self) -> &HttpSessionConfig {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Native(n) => n.config(),
            Self::Mock(m) => m.config(),
            Self::Custom(c) => c.config(),
        }
    }

    fn cookie_jar(&self) -> &CookieJar {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Native(n) => n.cookie_jar(),
            Self::Mock(m) => m.cookie_jar(),
            Self::Custom(c) => c.cookie_jar(),
        }
    }

    fn health_tracker(&self) -> &HostHealthTracker {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Native(n) => n.health_tracker(),
            Self::Mock(m) => m.health_tracker(),
            Self::Custom(c) => c.health_tracker(),
        }
    }

    async fn send(&self, request: HttpRequest) -> Result<HttpResponse> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Native(n) => n.send(request).await,
            Self::Mock(m) => m.send(request).await,
            Self::Custom(c) => c.send(request).await,
        }
    }

    async fn send_stream(&self, request: HttpRequest) -> Result<HttpStreamResponse> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Native(n) => n.send_stream(request).await,
            Self::Mock(m) => m.send_stream(request).await,
            Self::Custom(c) => c.send_stream(request).await,
        }
    }
}

static GLOBAL_HTTP_SESSION: OnceLock<HttpSession> = OnceLock::new();

/// Returns the process-wide pooled, auto-adaptive [`HttpSession`] shared across `HttpUri`, AWS, and Hub transports.
pub fn global_http_session() -> &'static HttpSession {
    GLOBAL_HTTP_SESSION.get_or_init(HttpSession::default)
}
