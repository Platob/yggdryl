//! Core HTTP Request, Response, Streaming (`ByteStream`, `SseEvent`, NDJSON), Authentication,
//! Metrics (64-bit nanosecond), and `URI`/`MediaType`/`CompressionCodec` Integration Types.

use std::collections::VecDeque;
use std::fmt;
use std::pin::Pin;
use std::str::FromStr;

use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::aws::{Arl, Arn, AwsConfig, AwsService};
use crate::compression::{
    BaseCompressor, CompressionCodec, CompressionLevel, CompressionOptions, gzip_decode_stream,
    maybe_decompress_bytes,
};
use crate::error::{Error, Result};
use crate::http::headers::HttpHeaders;
use crate::media::{MediaType, MimeType};
use crate::uri::{
    BaseURI, ByteStream, HttpUri, StreamBatchConfig, URI, URL, collect_stream,
    percent_encode_segment, rebatch_stream, stream_from_bytes,
};

type DefaultMediaType = MediaType<MimeType, MimeType>;

/// Standard & custom HTTP request methods.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    #[default]
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
    Options,
    Custom(String),
}

impl HttpMethod {
    /// Canonical uppercase HTTP verb token.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Options => "OPTIONS",
            Self::Custom(s) => s.as_str(),
        }
    }

    /// True if RFC 9110 classifies this method as idempotent (`GET`, `HEAD`, `PUT`, `DELETE`, `OPTIONS`).
    pub fn is_idempotent(&self) -> bool {
        matches!(
            self,
            Self::Get | Self::Head | Self::Put | Self::Delete | Self::Options
        )
    }

    /// True if RFC 9110 classifies this method as read-only safe (`GET`, `HEAD`, `OPTIONS`).
    pub fn is_safe(&self) -> bool {
        matches!(self, Self::Get | Self::Head | Self::Options)
    }

    /// Converts into `reqwest::Method` on native builds.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn to_reqwest(&self) -> Result<reqwest::Method> {
        reqwest::Method::from_bytes(self.as_str().as_bytes())
            .map_err(|e| Error::Config(format!("invalid HTTP method '{}': {e}", self.as_str())))
    }
}

impl fmt::Display for HttpMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HttpMethod {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let upper = s.trim().to_ascii_uppercase();
        if upper.is_empty() {
            return Err(Error::Config("HTTP method cannot be empty".to_string()));
        }
        Ok(match upper.as_str() {
            "GET" => Self::Get,
            "HEAD" => Self::Head,
            "POST" => Self::Post,
            "PUT" => Self::Put,
            "PATCH" => Self::Patch,
            "DELETE" => Self::Delete,
            "OPTIONS" => Self::Options,
            _ => Self::Custom(upper),
        })
    }
}

/// Strongly-typed HTTP status code (`100..=599`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HttpStatus(pub u16);

impl HttpStatus {
    pub const OK: Self = Self(200);
    pub const CREATED: Self = Self(201);
    pub const ACCEPTED: Self = Self(202);
    pub const NO_CONTENT: Self = Self(204);
    pub const PARTIAL_CONTENT: Self = Self(206);
    pub const MOVED_PERMANENTLY: Self = Self(301);
    pub const FOUND: Self = Self(302);
    pub const SEE_OTHER: Self = Self(303);
    pub const NOT_MODIFIED: Self = Self(304);
    pub const TEMPORARY_REDIRECT: Self = Self(307);
    pub const PERMANENT_REDIRECT: Self = Self(308);
    pub const BAD_REQUEST: Self = Self(400);
    pub const UNAUTHORIZED: Self = Self(401);
    pub const FORBIDDEN: Self = Self(403);
    pub const NOT_FOUND: Self = Self(404);
    pub const REQUEST_TIMEOUT: Self = Self(408);
    pub const CONFLICT: Self = Self(409);
    pub const PRECONDITION_FAILED: Self = Self(412);
    pub const RANGE_NOT_SATISFIABLE: Self = Self(416);
    pub const TOO_MANY_REQUESTS: Self = Self(429);
    pub const INTERNAL_SERVER_ERROR: Self = Self(500);
    pub const BAD_GATEWAY: Self = Self(502);
    pub const SERVICE_UNAVAILABLE: Self = Self(503);
    pub const GATEWAY_TIMEOUT: Self = Self(504);

    #[inline]
    pub const fn as_u16(self) -> u16 {
        self.0
    }

    #[inline]
    pub const fn is_informational(self) -> bool {
        self.0 >= 100 && self.0 < 200
    }

    #[inline]
    pub const fn is_success(self) -> bool {
        self.0 >= 200 && self.0 < 300
    }

    #[inline]
    pub const fn is_redirection(self) -> bool {
        self.0 >= 300 && self.0 < 400
    }

    #[inline]
    pub const fn is_client_error(self) -> bool {
        self.0 >= 400 && self.0 < 500
    }

    #[inline]
    pub const fn is_server_error(self) -> bool {
        self.0 >= 500 && self.0 < 600
    }

    pub const fn canonical_reason(self) -> &'static str {
        match self.0 {
            200 => "OK",
            201 => "Created",
            202 => "Accepted",
            204 => "No Content",
            206 => "Partial Content",
            301 => "Moved Permanently",
            302 => "Found",
            303 => "See Other",
            304 => "Not Modified",
            307 => "Temporary Redirect",
            308 => "Permanent Redirect",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            408 => "Request Timeout",
            409 => "Conflict",
            412 => "Precondition Failed",
            416 => "Range Not Satisfiable",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            502 => "Bad Gateway",
            503 => "Service Unavailable",
            504 => "Gateway Timeout",
            _ => "HTTP Status",
        }
    }
}

impl fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.0, self.canonical_reason())
    }
}

impl From<u16> for HttpStatus {
    fn from(code: u16) -> Self {
        Self(code)
    }
}

/// First-class HTTP authentication schemes supported by `HttpRequest` and `HttpSession`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpAuth {
    /// `Authorization: Bearer <token>`
    Bearer(String),
    /// `Authorization: Basic <base64(username:password)>`
    Basic { username: String, password: String },
    /// Custom API key header (e.g. `X-Api-Key: ...`)
    Header { name: String, value: String },
    /// AWS Signature Version 4 signed dynamically via `AwsContext` / `AwsSigV4`.
    AwsSigV4 {
        service: Option<AwsService>,
        region: Option<String>,
    },
}

impl fmt::Debug for HttpAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bearer(_) => f.write_str("HttpAuth::Bearer(<REDACTED>)"),
            Self::Basic { username, .. } => {
                write!(f, "HttpAuth::Basic {{ username: {username:?}, password: <REDACTED> }}")
            }
            Self::Header { name, .. } => {
                write!(f, "HttpAuth::Header {{ name: {name:?}, value: <REDACTED> }}")
            }
            Self::AwsSigV4 { service, region } => f
                .debug_struct("HttpAuth::AwsSigV4")
                .field("service", service)
                .field("region", region)
                .finish(),
        }
    }
}

/// Resolved callable HTTP target extracted from any project locator (`&str`, `HttpUri`, `Arl`, `Arn`, `URL`, `URI`).
#[derive(Debug, Clone)]
pub struct ResolvedHttpTarget {
    pub uri: HttpUri,
    pub aws_service: Option<AwsService>,
    pub aws_region: Option<String>,
}

/// Conversion trait allowing `HttpRequest` & `HttpSession` methods to accept any Yggdryl URI/URL/ARN or string.
pub trait IntoHttpTarget {
    fn into_http_target(self) -> Result<ResolvedHttpTarget>;
}

fn active_aws_config() -> AwsConfig {
    #[cfg(not(target_arch = "wasm32"))]
    {
        crate::aws::global_aws_context().config()
    }
    #[cfg(target_arch = "wasm32")]
    {
        AwsConfig::default()
    }
}

impl IntoHttpTarget for HttpUri {
    fn into_http_target(self) -> Result<ResolvedHttpTarget> {
        if self.is_hf() {
            let resolved_str = self.to_http_url()?;
            let uri = HttpUri::parse(&resolved_str)?;
            return Ok(ResolvedHttpTarget {
                uri,
                aws_service: None,
                aws_region: None,
            });
        }
        if self.is_websocket() {
            return Err(Error::Config(format!(
                "WebSocket URI '{self}' cannot be executed as a unary HTTP request"
            )));
        }
        Ok(ResolvedHttpTarget {
            uri: self,
            aws_service: None,
            aws_region: None,
        })
    }
}

impl IntoHttpTarget for &HttpUri {
    fn into_http_target(self) -> Result<ResolvedHttpTarget> {
        self.clone().into_http_target()
    }
}

impl IntoHttpTarget for Arl {
    fn into_http_target(self) -> Result<ResolvedHttpTarget> {
        let cfg = active_aws_config();
        let http_arl = self.resolve_http(&cfg)?;
        let svc = AwsService::from_name(http_arl.service());
        let reg = http_arl
            .region()
            .map(ToString::to_string)
            .or_else(|| Some(cfg.region.clone()));
        let uri = http_arl.to_http_uri()?;
        Ok(ResolvedHttpTarget {
            uri,
            aws_service: Some(svc),
            aws_region: reg,
        })
    }
}

impl IntoHttpTarget for &Arl {
    fn into_http_target(self) -> Result<ResolvedHttpTarget> {
        self.clone().into_http_target()
    }
}

impl IntoHttpTarget for Arn {
    fn into_http_target(self) -> Result<ResolvedHttpTarget> {
        let cfg = active_aws_config();
        let svc = AwsService::from_name(self.service());
        let ep = cfg.endpoint_for(&svc);
        let arl = self.to_arl(&cfg.region, ep)?;
        arl.into_http_target()
    }
}

impl IntoHttpTarget for &Arn {
    fn into_http_target(self) -> Result<ResolvedHttpTarget> {
        self.clone().into_http_target()
    }
}

impl IntoHttpTarget for URL {
    fn into_http_target(self) -> Result<ResolvedHttpTarget> {
        match self {
            URL::Http(h) => h.into_http_target(),
            URL::Arl(a) => a.into_http_target(),
            other => Err(Error::Unsupported(format!(
                "URL '{}' (scheme '{}') does not use HTTP transport",
                other,
                other.scheme()
            ))),
        }
    }
}

impl IntoHttpTarget for &URL {
    fn into_http_target(self) -> Result<ResolvedHttpTarget> {
        self.clone().into_http_target()
    }
}

impl IntoHttpTarget for URI {
    fn into_http_target(self) -> Result<ResolvedHttpTarget> {
        match self {
            URI::Url(u) => u.into_http_target(),
            URI::Urn(crate::uri::URN::Arn(arn)) => arn.into_http_target(),
            other => Err(Error::Unsupported(format!(
                "URI '{}' (scheme '{}') does not use HTTP transport",
                other,
                other.scheme()
            ))),
        }
    }
}

impl IntoHttpTarget for &URI {
    fn into_http_target(self) -> Result<ResolvedHttpTarget> {
        self.clone().into_http_target()
    }
}

impl IntoHttpTarget for &str {
    fn into_http_target(self) -> Result<ResolvedHttpTarget> {
        let trimmed = self.trim();
        let parsed_uri = URI::parse(trimmed)?;
        parsed_uri.into_http_target()
    }
}

impl IntoHttpTarget for String {
    fn into_http_target(self) -> Result<ResolvedHttpTarget> {
        self.as_str().into_http_target()
    }
}

impl IntoHttpTarget for &String {
    fn into_http_target(self) -> Result<ResolvedHttpTarget> {
        self.as_str().into_http_target()
    }
}

/// Polymorphic HTTP request payload supporting zero-copy `Bytes`, UTF-8 text, JSON, URL-encoded forms, and `ByteStream`.
#[derive(Default)]
pub enum HttpBody {
    #[default]
    Empty,
    Bytes(Bytes),
    Text(String),
    Json(serde_json::Value),
    Form(Vec<(String, String)>),
    Stream(ByteStream),
}

impl fmt::Debug for HttpBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("HttpBody::Empty"),
            Self::Bytes(b) => write!(f, "HttpBody::Bytes({} bytes)", b.len()),
            Self::Text(s) => write!(f, "HttpBody::Text({} bytes)", s.len()),
            Self::Json(v) => write!(f, "HttpBody::Json({v})"),
            Self::Form(pairs) => write!(f, "HttpBody::Form({} fields)", pairs.len()),
            Self::Stream(_) => f.write_str("HttpBody::Stream(<ByteStream>)"),
        }
    }
}

impl HttpBody {
    /// True if this body is known to be empty.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Bytes(b) => b.is_empty(),
            Self::Text(s) => s.is_empty(),
            Self::Json(_) => false,
            Self::Form(f) => f.is_empty(),
            Self::Stream(_) => false,
        }
    }

    /// True if this body can be cloned cheaply without consuming an async stream.
    pub fn is_replayable(&self) -> bool {
        !matches!(self, Self::Stream(_))
    }

    /// Clones buffered variants (`Empty`, `Bytes`, `Text`, `Json`, `Form`), returning `None` for live `Stream`.
    pub fn try_clone(&self) -> Option<Self> {
        match self {
            Self::Empty => Some(Self::Empty),
            Self::Bytes(b) => Some(Self::Bytes(b.clone())),
            Self::Text(s) => Some(Self::Text(s.clone())),
            Self::Json(v) => Some(Self::Json(v.clone())),
            Self::Form(pairs) => Some(Self::Form(pairs.clone())),
            Self::Stream(_) => None,
        }
    }

    /// Infers the natural [`DefaultMediaType`] for this body variant, if typed.
    pub fn default_media_type(&self) -> Option<DefaultMediaType> {
        match self {
            Self::Empty | Self::Bytes(_) | Self::Stream(_) => None,
            Self::Text(_) => Some(MediaType::new(MimeType::TextPlain).with_charset("utf-8")),
            Self::Json(_) => Some(MediaType::new(MimeType::ApplicationJson)),
            Self::Form(_) => Some(
                MediaType::new(MimeType::Custom(
                    "application/x-www-form-urlencoded".to_string(),
                ))
                .with_charset("utf-8"),
            ),
        }
    }

    /// Encodes buffered variants to `Bytes` (or collects `Stream` into `Bytes` so it becomes replayable
    /// for SigV4 payload hashing and adaptive retries).
    pub async fn materialize_bytes(&mut self) -> Result<Bytes> {
        match self {
            Self::Empty => Ok(Bytes::new()),
            Self::Bytes(b) => Ok(b.clone()),
            Self::Text(s) => Ok(Bytes::copy_from_slice(s.as_bytes())),
            Self::Json(v) => {
                let vec = serde_json::to_vec(v)
                    .map_err(|e| Error::Config(format!("failed serializing HTTP JSON body: {e}")))?;
                Ok(Bytes::from(vec))
            }
            Self::Form(pairs) => {
                let encoded = pairs
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "{}={}",
                            percent_encode_segment(k),
                            percent_encode_segment(v)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("&");
                Ok(Bytes::from(encoded.into_bytes()))
            }
            Self::Stream(_) => {
                let taken = std::mem::replace(self, Self::Empty);
                if let Self::Stream(st) = taken {
                    let raw = collect_stream(st, None).await?;
                    let b = Bytes::from(raw);
                    *self = Self::Bytes(b.clone());
                    Ok(b)
                } else {
                    Ok(Bytes::new())
                }
            }
        }
    }
}

/// Complete HTTP request builder integrated with `HttpUri`, `MediaType`, `CompressionCodec`, and `AwsSigV4`.
#[derive(Debug)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub uri: HttpUri,
    pub headers: HttpHeaders,
    pub body: HttpBody,
    pub auth: Option<HttpAuth>,
    /// Optional per-request timeout override in 64-bit nanoseconds.
    pub timeout_ns: Option<i64>,
    /// Optional explicit idempotency override (`None` = infer from `method.is_idempotent()` or `Idempotency-Key` header).
    pub idempotent_override: Option<bool>,
    /// Optional per-request redirect toggle (`None` = inherit session policy).
    pub follow_redirects: Option<bool>,
    /// Optional per-request transparent response decompression toggle (`None` = inherit session policy).
    pub auto_decompress: Option<bool>,
    /// Optional outgoing request body compression codec (`None` = uncompressed).
    pub request_compression: Option<CompressionCodec>,
}

impl HttpRequest {
    /// Constructs a new `HttpRequest` from any [`IntoHttpTarget`] (`&str`, `HttpUri`, `Arl`, `Arn`, `URL`, `URI`).
    pub fn new(method: HttpMethod, target: impl IntoHttpTarget) -> Result<Self> {
        let resolved = target.into_http_target()?;
        let auth = resolved.aws_service.map(|svc| HttpAuth::AwsSigV4 {
            service: Some(svc),
            region: resolved.aws_region,
        });
        Ok(Self {
            method,
            uri: resolved.uri,
            headers: HttpHeaders::new(),
            body: HttpBody::Empty,
            auth,
            timeout_ns: None,
            idempotent_override: None,
            follow_redirects: None,
            auto_decompress: None,
            request_compression: None,
        })
    }

    pub fn get(target: impl IntoHttpTarget) -> Result<Self> {
        Self::new(HttpMethod::Get, target)
    }

    pub fn head(target: impl IntoHttpTarget) -> Result<Self> {
        Self::new(HttpMethod::Head, target)
    }

    pub fn post(target: impl IntoHttpTarget) -> Result<Self> {
        Self::new(HttpMethod::Post, target)
    }

    pub fn put(target: impl IntoHttpTarget) -> Result<Self> {
        Self::new(HttpMethod::Put, target)
    }

    pub fn patch(target: impl IntoHttpTarget) -> Result<Self> {
        Self::new(HttpMethod::Patch, target)
    }

    pub fn delete(target: impl IntoHttpTarget) -> Result<Self> {
        Self::new(HttpMethod::Delete, target)
    }

    /// Sets (replaces) a request header case-insensitively.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name, value);
        self
    }

    /// Appends an additional value to a multi-value request header.
    pub fn append_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.append(name, value);
        self
    }

    /// Merges multiple headers into this request.
    pub fn with_headers(mut self, headers: HttpHeaders) -> Self {
        for (k, v) in headers.iter() {
            self.headers.append(k, v);
        }
        self
    }

    /// Sets `Content-Type` (and `Content-Encoding` if compressed) from a Yggdryl [`DefaultMediaType`].
    pub fn with_media_type(mut self, media: &DefaultMediaType) -> Self {
        self.headers.set_media_type(media);
        self
    }

    /// Sets `Accept` header from a slice of [`MimeType`]s.
    pub fn with_accept_mimes(mut self, mimes: &[MimeType]) -> Self {
        self.headers.set_accept_mimes(mimes);
        self
    }

    /// Appends a URL query parameter `(key, value)` to the target `HttpUri`.
    pub fn with_query_param(mut self, key: &str, value: &str) -> Result<Self> {
        self.uri = self.uri.with_query_param(key, value)?;
        Ok(self)
    }

    /// Sets `Range: bytes=<start>-<end_inclusive>` (or `bytes=<start>-` when `end_inclusive` is `None`).
    pub fn with_range(mut self, start: u64, end_inclusive: Option<u64>) -> Self {
        let val = match end_inclusive {
            Some(end) => format!("bytes={start}-{end}"),
            None => format!("bytes={start}-"),
        };
        self.headers.insert("range", val);
        self
    }

    /// Attaches an [`HttpAuth`] credential strategy.
    pub fn with_auth(mut self, auth: HttpAuth) -> Self {
        self.auth = Some(auth);
        self
    }

    /// Sets `Authorization: Bearer <token>`.
    pub fn with_bearer_token(self, token: impl Into<String>) -> Self {
        self.with_auth(HttpAuth::Bearer(token.into()))
    }

    /// Sets HTTP Basic authentication (`username`, `password`).
    pub fn with_basic_auth(
        self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.with_auth(HttpAuth::Basic {
            username: username.into(),
            password: password.into(),
        })
    }

    /// Enables dynamic AWS SigV4 request signing via `AwsContext`.
    pub fn with_aws_sigv4(self, service: Option<AwsService>, region: Option<String>) -> Self {
        self.with_auth(HttpAuth::AwsSigV4 { service, region })
    }

    /// Sets the request body.
    pub fn with_body(mut self, body: HttpBody) -> Self {
        self.body = body;
        self
    }

    /// Sets a raw binary `Bytes` request body.
    pub fn with_bytes(mut self, bytes: impl Into<Bytes>) -> Self {
        self.body = HttpBody::Bytes(bytes.into());
        self
    }

    /// Sets a UTF-8 `text/plain` request body.
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.body = HttpBody::Text(text.into());
        self
    }

    /// Serializes `value` as JSON and sets the body to `HttpBody::Json`.
    pub fn with_json<T: Serialize>(mut self, value: &T) -> Result<Self> {
        let val = serde_json::to_value(value)
            .map_err(|e| Error::Config(format!("failed converting payload to JSON: {e}")))?;
        self.body = HttpBody::Json(val);
        Ok(self)
    }

    /// Sets an `application/x-www-form-urlencoded` body.
    pub fn with_form<I, K, V>(mut self, pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.body = HttpBody::Form(
            pairs
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        );
        self
    }

    /// Sets a streaming `ByteStream` request body.
    pub fn with_stream(mut self, stream: ByteStream) -> Self {
        self.body = HttpBody::Stream(stream);
        self
    }

    /// Compresses the outgoing request payload using `codec` and sets `Content-Encoding`.
    pub fn with_request_compression(mut self, codec: CompressionCodec) -> Self {
        self.request_compression = Some(codec);
        self
    }

    /// Sets a per-request timeout in 64-bit nanoseconds.
    pub fn with_timeout_ns(mut self, timeout_ns: i64) -> Self {
        self.timeout_ns = Some(timeout_ns.max(1_000_000));
        self
    }

    /// Overrides idempotency classification for retry decisions.
    pub fn with_idempotent(mut self, idempotent: bool) -> Self {
        self.idempotent_override = Some(idempotent);
        self
    }

    /// Overrides whether `3xx` redirects are followed automatically.
    pub fn with_follow_redirects(mut self, follow: bool) -> Self {
        self.follow_redirects = Some(follow);
        self
    }

    /// Overrides whether `Content-Encoding` responses are transparently decompressed.
    pub fn with_auto_decompress(mut self, decompress: bool) -> Self {
        self.auto_decompress = Some(decompress);
        self
    }

    /// Effective idempotency flag combining explicit override, `Idempotency-Key` header, and RFC 9110 verb rules.
    pub fn is_effectively_idempotent(&self) -> bool {
        if let Some(explicit) = self.idempotent_override {
            return explicit;
        }
        self.method.is_idempotent()
            || self.headers.contains("idempotency-key")
            || self.headers.contains("x-amz-sdk-invocation-id")
    }

    /// Infers the best-effort [`DefaultMediaType`] for this outgoing request from headers, body variant, and target URI path!
    pub fn inferred_media_type(&self) -> Option<DefaultMediaType> {
        if self.headers.contains("content-type") {
            return Some(self.headers.media_type());
        }
        if let Some(m) = self.body.default_media_type() {
            return Some(m);
        }
        if !self.body.is_empty() {
            let from_uri = MediaType::from_uri(&self.uri);
            if from_uri.encoding != MimeType::ApplicationOctetStream
                || !from_uri.compressions.is_empty()
            {
                return Some(from_uri);
            }
            if let HttpBody::Bytes(ref b) = self.body {
                let sniffed = MediaType::sniff(b, Some(&self.uri));
                return Some(sniffed);
            }
        }
        None
    }

    /// Applies outgoing `CompressionCodec` to `raw_bytes` if requested, returning `(wire_bytes, applied_encoding_header)`.
    pub(crate) fn encode_wire_payload(&self, raw_bytes: Bytes) -> Result<(Bytes, Option<&'static str>)> {
        let Some(req_codec) = self.request_compression else {
            return Ok((raw_bytes, None));
        };
        if raw_bytes.is_empty() || matches!(req_codec, CompressionCodec::None) {
            return Ok((raw_bytes, None));
        }
        let effective_codec = match req_codec {
            CompressionCodec::Auto => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    if raw_bytes.len() >= 1024 {
                        CompressionCodec::Zstd
                    } else {
                        CompressionCodec::Gzip
                    }
                }
                #[cfg(target_arch = "wasm32")]
                {
                    CompressionCodec::Gzip
                }
            }
            other => other,
        };
        let opts = CompressionOptions {
            codec: effective_codec,
            level: CompressionLevel::Default,
            ..Default::default()
        };
        let compressed = effective_codec.compress(&raw_bytes, &opts)?;
        let token = match effective_codec {
            CompressionCodec::Gzip => "gzip",
            CompressionCodec::Deflate => "deflate",
            CompressionCodec::Zstd => "zstd",
            CompressionCodec::Lz4 => "x-lz4",
            CompressionCodec::Auto | CompressionCodec::None => return Ok((raw_bytes, None)),
        };
        Ok((Bytes::from(compressed), Some(token)))
    }
}

/// 64-bit nanosecond execution telemetry attached to every [`HttpResponse`] and [`HttpStreamResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HttpMetrics {
    /// Total execution attempts (`1` = succeeded on first attempt).
    pub attempts: usize,
    /// Number of `3xx` redirects followed.
    pub redirects: usize,
    /// UTC 64-bit nanosecond timestamp when the operation started.
    pub started_at_ns: i64,
    /// Time-To-First-Byte (response headers received) for the winning attempt in nanoseconds.
    pub ttfb_ns: i64,
    /// Total end-to-end duration (including retries, redirects & body transfer) in nanoseconds.
    pub elapsed_ns: i64,
    /// Total wire request payload bytes transmitted on the winning attempt.
    pub bytes_sent: usize,
    /// Total response payload bytes received.
    pub bytes_received: usize,
    /// Codec transparently decoded from `Content-Encoding`, if any.
    pub decompressed_codec: Option<CompressionCodec>,
}

/// Parsed WHATWG / W3C Server-Sent Event (`text/event-stream`) frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SseEvent {
    /// Event type (`"message"` when omitted on the wire).
    pub event: String,
    /// Multi-line concatenated `data` payload.
    pub data: String,
    /// Last seen `id:` field, if provided.
    pub id: Option<String>,
    /// Optional client reconnection hint (`retry:` in milliseconds).
    pub retry_ms: Option<u64>,
}

/// Boxed async stream of parsed [`SseEvent`] frames.
pub type SseStream = Pin<Box<dyn Stream<Item = Result<SseEvent>> + Send>>;

/// Boxed async stream of parsed NDJSON / JSONL [`serde_json::Value`] records.
pub type NdjsonStream = Pin<Box<dyn Stream<Item = Result<serde_json::Value>> + Send>>;

/// Incrementally parses any [`ByteStream`] into an [`SseStream`] (`text/event-stream`),
/// handling arbitrary network chunk boundaries, `\r\n` / `\n`, comments (`:`), and multi-line `data:`.
pub fn parse_sse_stream(byte_stream: ByteStream) -> SseStream {
    struct SseParserState {
        stream: ByteStream,
        buf: Vec<u8>,
        ready: VecDeque<SseEvent>,
        cur_event: Option<String>,
        cur_data: Vec<String>,
        cur_id: Option<String>,
        cur_retry: Option<u64>,
        eof: bool,
    }

    impl SseParserState {
        fn process_line(&mut self, raw_line: &str) {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if line.is_empty() {
                // Blank line dispatches accumulated event if `data` (or explicit fields) were seen
                if !self.cur_data.is_empty() || self.cur_event.is_some() {
                    let ev = SseEvent {
                        event: self
                            .cur_event
                            .take()
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "message".to_string()),
                        data: self.cur_data.join("\n"),
                        id: self.cur_id.clone(),
                        retry_ms: self.cur_retry.take(),
                    };
                    self.cur_data.clear();
                    self.ready.push_back(ev);
                }
                return;
            }
            if line.starts_with(':') {
                // SSE comment / heartbeat
                return;
            }
            let (field, raw_val) = match line.split_once(':') {
                Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
                None => (line, ""),
            };
            match field {
                "event" => self.cur_event = Some(raw_val.to_string()),
                "data" => self.cur_data.push(raw_val.to_string()),
                "id" if !raw_val.contains('\0') => self.cur_id = Some(raw_val.to_string()),
                "retry" => {
                    if let Ok(ms) = raw_val.trim().parse::<u64>() {
                        self.cur_retry = Some(ms);
                    }
                }
                _ => {}
            }
        }

        fn drain_complete_lines(&mut self) {
            while let Some(nl_pos) = self.buf.iter().position(|b| *b == b'\n') {
                let line_bytes: Vec<u8> = self.buf.drain(..=nl_pos).collect();
                let s = String::from_utf8_lossy(&line_bytes[..line_bytes.len() - 1]);
                self.process_line(&s);
            }
        }
    }

    let init = SseParserState {
        stream: byte_stream,
        buf: Vec::new(),
        ready: VecDeque::new(),
        cur_event: None,
        cur_data: Vec::new(),
        cur_id: None,
        cur_retry: None,
        eof: false,
    };

    Box::pin(stream::unfold(init, |mut st| async move {
        loop {
            if let Some(ev) = st.ready.pop_front() {
                return Some((Ok(ev), st));
            }
            if st.eof {
                return None;
            }
            match st.stream.next().await {
                Some(Ok(chunk)) => {
                    st.buf.extend_from_slice(&chunk);
                    st.drain_complete_lines();
                }
                Some(Err(e)) => {
                    st.eof = true;
                    return Some((Err(e), st));
                }
                None => {
                    st.eof = true;
                    if !st.buf.is_empty() {
                        let tail = String::from_utf8_lossy(&st.buf).to_string();
                        st.buf.clear();
                        st.process_line(&tail);
                    }
                    // Flush trailing unterminated event block on EOF
                    st.process_line("");
                }
            }
        }
    }))
}

/// Incrementally parses any [`ByteStream`] into an [`NdjsonStream`] (`application/x-ndjson`),
/// skipping blank lines and parsing one JSON value per newline-delimited record.
pub fn parse_ndjson_stream(byte_stream: ByteStream) -> NdjsonStream {
    struct NdjsonState {
        stream: ByteStream,
        buf: Vec<u8>,
        ready: VecDeque<Result<serde_json::Value>>,
        eof: bool,
    }

    impl NdjsonState {
        fn parse_line_bytes(&mut self, raw: &[u8]) {
            let trimmed = String::from_utf8_lossy(raw);
            let clean = trimmed.trim();
            if clean.is_empty() {
                return;
            }
            let parsed = serde_json::from_str::<serde_json::Value>(clean)
                .map_err(|e| Error::Network(format!("invalid NDJSON stream record: {e}")));
            self.ready.push_back(parsed);
        }
    }

    let init = NdjsonState {
        stream: byte_stream,
        buf: Vec::new(),
        ready: VecDeque::new(),
        eof: false,
    };

    Box::pin(stream::unfold(init, |mut st| async move {
        loop {
            if let Some(item) = st.ready.pop_front() {
                return Some((item, st));
            }
            if st.eof {
                return None;
            }
            match st.stream.next().await {
                Some(Ok(chunk)) => {
                    st.buf.extend_from_slice(&chunk);
                    while let Some(pos) = st.buf.iter().position(|b| *b == b'\n') {
                        let line: Vec<u8> = st.buf.drain(..=pos).collect();
                        st.parse_line_bytes(&line[..line.len() - 1]);
                    }
                }
                Some(Err(e)) => {
                    st.eof = true;
                    return Some((Err(e), st));
                }
                None => {
                    st.eof = true;
                    if !st.buf.is_empty() {
                        let tail = std::mem::take(&mut st.buf);
                        st.parse_line_bytes(&tail);
                    }
                }
            }
        }
    }))
}

/// Complete buffered HTTP response integrated with `HttpHeaders`, `HttpUri`, `MediaType`, and `HttpMetrics`.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: HttpStatus,
    pub headers: HttpHeaders,
    pub final_uri: HttpUri,
    pub body: Bytes,
    pub metrics: HttpMetrics,
}

impl HttpResponse {
    /// Returns `true` if `status` is `2xx`.
    pub fn is_success(&self) -> bool {
        self.status.is_success()
    }

    /// Returns `Ok(self)` if `2xx`, otherwise returns a detailed `Error::Network` (or `NotFound` Io error on `404` when requested).
    pub fn ensure_success(self) -> Result<Self> {
        if self.status.is_success() {
            Ok(self)
        } else {
            let preview = String::from_utf8_lossy(&self.body[..self.body.len().min(512)]);
            Err(Error::Network(format!(
                "HTTP {} for {}: {}",
                self.status,
                self.final_uri,
                preview.trim()
            )))
        }
    }

    /// Raw body slice (`&[u8]`). If `auto_decompress` was active on the session, this is already decompressed.
    pub fn body_bytes(&self) -> &[u8] {
        &self.body
    }

    /// Resolves the [`DefaultMediaType`] combining response headers and magic-byte payload sniffing!
    pub fn media_type(&self) -> DefaultMediaType {
        let mut from_hdr = self.headers.media_type();
        if (from_hdr.encoding == MimeType::ApplicationOctetStream || !self.headers.contains("content-type"))
            && !self.body.is_empty()
        {
            let sniffed = MediaType::sniff(&self.body, Some(&self.final_uri));
            if from_hdr.encoding == MimeType::ApplicationOctetStream {
                from_hdr.encoding = sniffed.encoding;
            }
            for c in sniffed.compressions {
                if !from_hdr.compressions.contains(&c) {
                    from_hdr.compressions.push(c);
                }
            }
        }
        from_hdr
    }

    /// Ensures the body is decompressed (decoding `Content-Encoding` or magic-byte Gzip/Zstd/LZ4 if not yet decoded).
    pub fn decompressed_bytes(&self) -> Result<Bytes> {
        if self.metrics.decompressed_codec.is_some() || self.body.is_empty() {
            return Ok(self.body.clone());
        }
        if let Some(codec) = self.headers.content_encoding_codec() {
            let decoded = codec.decompress(&self.body)?;
            return Ok(Bytes::from(decoded));
        }
        let maybe = maybe_decompress_bytes(&self.body)?;
        Ok(Bytes::from(maybe.into_owned()))
    }

    /// Decodes the response body as UTF-8 text (honoring `Content-Type` `charset` and sanitizing
    /// Windows-1252 / Latin-1 bytes cleanly to UTF-8 via `crate::media::charset`).
    pub fn text(&self) -> Result<String> {
        let decoded_bytes = if self.metrics.decompressed_codec.is_none()
            && self.headers.content_encoding_codec().is_some()
        {
            self.decompressed_bytes()?
        } else {
            self.body.clone()
        };
        let charset = self.headers.media_type().charset;
        Ok(
            crate::media::charset::decode_text_utf8_or_cp1252(&decoded_bytes, charset.as_deref())
                .into_owned(),
        )
    }

    /// Deserializes the response body from JSON into `T`.
    pub fn json<T: DeserializeOwned>(&self) -> Result<T> {
        let bytes = if self.metrics.decompressed_codec.is_none()
            && self.headers.content_encoding_codec().is_some()
        {
            self.decompressed_bytes()?
        } else {
            self.body.clone()
        };
        serde_json::from_slice::<T>(&bytes).map_err(|e| {
            Error::Network(format!(
                "failed deserializing JSON response from {}: {e}",
                self.final_uri
            ))
        })
    }

    /// Converts this buffered response body into a chunked [`ByteStream`] respecting `batch_config`.
    pub fn into_byte_stream(self, batch_config: &StreamBatchConfig) -> ByteStream {
        stream_from_bytes(self.body.to_vec(), batch_config)
    }

    /// Parses this response as a Server-Sent Events (`text/event-stream`) stream.
    pub fn into_sse_stream(self) -> SseStream {
        parse_sse_stream(stream_from_bytes(
            self.body.to_vec(),
            &StreamBatchConfig::default(),
        ))
    }

    /// Parses this response as a newline-delimited JSON (`application/x-ndjson`) stream.
    pub fn into_ndjson_stream(self) -> NdjsonStream {
        parse_ndjson_stream(stream_from_bytes(
            self.body.to_vec(),
            &StreamBatchConfig::default(),
        ))
    }
}

/// Live streaming HTTP response yielding chunks directly from the network socket as a [`ByteStream`].
pub struct HttpStreamResponse {
    pub status: HttpStatus,
    pub headers: HttpHeaders,
    pub final_uri: HttpUri,
    pub metrics: HttpMetrics,
    stream: ByteStream,
}

impl fmt::Debug for HttpStreamResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpStreamResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .field("final_uri", &self.final_uri)
            .field("metrics", &self.metrics)
            .finish()
    }
}

impl HttpStreamResponse {
    /// Wraps a raw [`ByteStream`] alongside HTTP status, headers, final URI, and TTFB metrics.
    pub fn new(
        status: HttpStatus,
        headers: HttpHeaders,
        final_uri: HttpUri,
        metrics: HttpMetrics,
        raw_stream: ByteStream,
        batch_config: &StreamBatchConfig,
        auto_decompress: bool,
    ) -> Self {
        let mut metrics = metrics;
        let sanitized_batch = batch_config.sanitized();
        let stream = if auto_decompress
            && matches!(headers.content_encoding_codec(), Some(CompressionCodec::Gzip))
        {
            metrics.decompressed_codec = Some(CompressionCodec::Gzip);
            gzip_decode_stream(raw_stream, sanitized_batch.batch_bytes)
        } else {
            rebatch_stream(raw_stream, &sanitized_batch)
        };
        Self {
            status,
            headers,
            final_uri,
            metrics,
            stream,
        }
    }

    /// Returns `Ok(self)` if `2xx`, otherwise drains up to 512 bytes of error text and returns `Err(Error::Network)`.
    pub async fn ensure_success(mut self) -> Result<Self> {
        if self.status.is_success() {
            return Ok(self);
        }
        let mut err_buf = Vec::new();
        while let Some(Ok(chunk)) = self.stream.next().await {
            let take = chunk.len().min(512usize.saturating_sub(err_buf.len()));
            err_buf.extend_from_slice(&chunk[..take]);
            if err_buf.len() >= 512 {
                break;
            }
        }
        let preview = String::from_utf8_lossy(&err_buf);
        Err(Error::Network(format!(
            "HTTP {} streaming {}: {}",
            self.status,
            self.final_uri,
            preview.trim()
        )))
    }

    /// Resolves the [`DefaultMediaType`] from response `Content-Type` and `Content-Encoding` headers.
    pub fn media_type(&self) -> DefaultMediaType {
        self.headers.media_type()
    }

    /// Unwraps the underlying [`ByteStream`].
    pub fn into_byte_stream(self) -> ByteStream {
        self.stream
    }

    /// Transforms the live network byte stream into a real-time [`SseStream`] (`text/event-stream`).
    pub fn into_sse_stream(self) -> SseStream {
        parse_sse_stream(self.stream)
    }

    /// Transforms the live network byte stream into a real-time [`NdjsonStream`] (`application/x-ndjson`).
    pub fn into_ndjson_stream(self) -> NdjsonStream {
        parse_ndjson_stream(self.stream)
    }

    /// Collects the entire streaming body into a buffered [`HttpResponse`].
    pub async fn collect_response(mut self) -> Result<HttpResponse> {
        let raw = collect_stream(self.stream, None).await?;
        let mut body = Bytes::from(raw);
        // If non-gzip codec (e.g. Zstd / LZ4 / Deflate) wasn't stream-decoded yet, decode if needed
        if self.metrics.decompressed_codec.is_none() {
            if let Some(codec) = self.headers.content_encoding_codec() {
                if let Ok(decoded) = codec.decompress(&body) {
                    body = Bytes::from(decoded);
                    self.metrics.decompressed_codec = Some(codec);
                }
            }
        }
        self.metrics.bytes_received = body.len();
        Ok(HttpResponse {
            status: self.status,
            headers: self.headers,
            final_uri: self.final_uri,
            body,
            metrics: self.metrics,
        })
    }
}
