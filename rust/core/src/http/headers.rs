//! RFC 9110 Case-Insensitive Multi-Value `HttpHeaders` with `MediaType`, `CompressionCodec`,
//! `Content-Range`, `Retry-After` (64-bit nanosecond), `RateLimitInfo`, and secret-redacting `Debug`.

use std::collections::BTreeMap;
use std::fmt;

use chrono::DateTime;
use serde::{Deserialize, Serialize};

use crate::compression::CompressionCodec;
use crate::media::{MediaType, MimeType};

type DefaultMediaType = MediaType<MimeType, MimeType>;

/// Parsed HTTP `Content-Range: bytes <start>-<end>/<total|*>` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentRange {
    /// Zero-based inclusive start byte offset (None for unsatisfied `bytes */1234`).
    pub start: Option<u64>,
    /// Zero-based inclusive end byte offset.
    pub end: Option<u64>,
    /// Complete resource length in bytes, if known (`None` when `*`).
    pub total: Option<u64>,
}

impl ContentRange {
    /// Parses an RFC 9110 `Content-Range` value such as `"bytes 0-1023/4096"` or `"bytes */4096"`.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let rest = trimmed
            .strip_prefix("bytes ")
            .or_else(|| trimmed.strip_prefix("BYTES "))
            .or_else(|| trimmed.strip_prefix("bytes="))?
            .trim();
        let (range_part, total_part) = rest.split_once('/')?;
        let total = if total_part.trim() == "*" {
            None
        } else {
            Some(total_part.trim().parse::<u64>().ok()?)
        };
        if range_part.trim() == "*" {
            return Some(Self {
                start: None,
                end: None,
                total,
            });
        }
        let (s, e) = range_part.trim().split_once('-')?;
        let start = s.trim().parse::<u64>().ok()?;
        let end = e.trim().parse::<u64>().ok()?;
        if start > end {
            return None;
        }
        Some(Self {
            start: Some(start),
            end: Some(end),
            total,
        })
    }

    /// Number of bytes covered by `[start, end]`, if bounded.
    pub fn span_len(&self) -> Option<u64> {
        match (self.start, self.end) {
            (Some(s), Some(e)) if e >= s => Some(e - s + 1),
            _ => None,
        }
    }
}

/// Best-effort parsed rate-limit telemetry extracted from `x-ratelimit-*` or IETF `ratelimit-*` headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RateLimitInfo {
    /// Request quota limit for the window, if advertised.
    pub limit: Option<u64>,
    /// Remaining requests in the current window, if advertised.
    pub remaining: Option<u64>,
    /// UTC 64-bit nanosecond timestamp when the quota resets, if advertised.
    pub reset_at_ns: Option<i64>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct HeaderEntry {
    original_name: String,
    lower_name: String,
    value: String,
}

/// RFC 9110 case-insensitive, order-preserving, multi-value HTTP header collection.
///
/// Automatically redacts sensitive credentials (`Authorization`, `Cookie`, `Set-Cookie`,
/// `X-Amz-Security-Token`, `X-Api-Key`, `Proxy-Authorization`) in `fmt::Debug`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpHeaders {
    entries: Vec<HeaderEntry>,
}

impl HttpHeaders {
    /// Creates an empty `HttpHeaders` map.
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Builds `HttpHeaders` from an iterator of `(name, value)` pairs (appending duplicates).
    pub fn from_pairs<I, K, V>(iter: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut h = Self::new();
        for (k, v) in iter {
            h.append(k, v);
        }
        h
    }

    /// Number of header fields (including multi-value occurrences).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True if no headers are present.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Sets `name` to a single `value`, replacing any existing values matching `name` case-insensitively.
    pub fn insert(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let original_name = sanitize_header_token(name.into());
        let lower_name = original_name.to_ascii_lowercase();
        let clean_val = sanitize_header_value(value.into());
        if lower_name.is_empty() {
            return;
        }
        let mut replaced = false;
        self.entries.retain_mut(|entry| {
            if entry.lower_name == lower_name {
                if !replaced {
                    entry.original_name = original_name.clone();
                    entry.value = clean_val.clone();
                    replaced = true;
                    true
                } else {
                    false
                }
            } else {
                true
            }
        });
        if !replaced {
            self.entries.push(HeaderEntry {
                original_name,
                lower_name,
                value: clean_val,
            });
        }
    }

    /// Appends an additional `value` for `name` without removing existing values (e.g. `Set-Cookie`, `Accept`).
    pub fn append(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let original_name = sanitize_header_token(name.into());
        let lower_name = original_name.to_ascii_lowercase();
        let clean_val = sanitize_header_value(value.into());
        if lower_name.is_empty() {
            return;
        }
        self.entries.push(HeaderEntry {
            original_name,
            lower_name,
            value: clean_val,
        });
    }

    /// Inserts `(name, value)` only if `name` is not already present.
    pub fn insert_if_missing(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let name_str = name.into();
        if !self.contains(&name_str) {
            self.insert(name_str, value);
        }
    }

    /// Merges default headers from `defaults` for any header keys not already set on `self`.
    pub fn merge_defaults(&mut self, defaults: &HttpHeaders) {
        for (k, v) in defaults.iter() {
            if !self.contains(k) {
                self.insert(k, v);
            }
        }
    }

    /// Returns `true` if `name` exists (case-insensitively).
    pub fn contains(&self, name: &str) -> bool {
        let lower = name.trim().to_ascii_lowercase();
        self.entries.iter().any(|e| e.lower_name == lower)
    }

    /// Returns the first value associated with `name` (case-insensitively).
    pub fn get(&self, name: &str) -> Option<&str> {
        let lower = name.trim().to_ascii_lowercase();
        self.entries
            .iter()
            .find(|e| e.lower_name == lower)
            .map(|e| e.value.as_str())
    }

    /// Returns all values associated with `name` in wire order (case-insensitively).
    pub fn get_all(&self, name: &str) -> Vec<&str> {
        let lower = name.trim().to_ascii_lowercase();
        self.entries
            .iter()
            .filter(|e| e.lower_name == lower)
            .map(|e| e.value.as_str())
            .collect()
    }

    /// Removes all occurrences of `name` (case-insensitively), returning `true` if any were removed.
    pub fn remove(&mut self, name: &str) -> bool {
        let lower = name.trim().to_ascii_lowercase();
        let prev = self.entries.len();
        self.entries.retain(|e| e.lower_name != lower);
        self.entries.len() < prev
    }

    /// Strips sensitive authentication & cookie headers when following a cross-origin redirect.
    pub fn strip_sensitive_for_cross_origin(&mut self) {
        self.remove("authorization");
        self.remove("proxy-authorization");
        self.remove("cookie");
        self.remove("x-amz-security-token");
        self.remove("x-api-key");
    }

    /// Iterates over `(original_name, value)` pairs in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries
            .iter()
            .map(|e| (e.original_name.as_str(), e.value.as_str()))
    }

    /// Iterates over `(lowercase_name, value)` pairs.
    pub fn iter_lower(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries
            .iter()
            .map(|e| (e.lower_name.as_str(), e.value.as_str()))
    }

    /// Exports headers into a lowercase-keyed `BTreeMap` (joining multi-values with `", "`).
    pub fn to_lowercase_map(&self) -> BTreeMap<String, String> {
        let mut map: BTreeMap<String, String> = BTreeMap::new();
        for e in &self.entries {
            if let Some(existing) = map.get_mut(&e.lower_name) {
                existing.push_str(", ");
                existing.push_str(&e.value);
            } else {
                map.insert(e.lower_name.clone(), e.value.clone());
            }
        }
        map
    }

    // -------------------------------------------------------------------------
    // Generic Project Integrations (`MediaType`, `CompressionCodec`, Timestamps)
    // -------------------------------------------------------------------------

    /// Raw `Content-Type` header value, if present.
    pub fn content_type(&self) -> Option<&str> {
        self.get("content-type")
    }

    /// Raw `Content-Encoding` header value, if present.
    pub fn content_encoding(&self) -> Option<&str> {
        self.get("content-encoding")
    }

    /// Parses `Content-Type` + `Content-Encoding` directly into Yggdryl's [`DefaultMediaType`]
    /// (`MediaType<MimeType, MimeType>`).
    pub fn media_type(&self) -> DefaultMediaType {
        match self.content_type() {
            Some(ct) => MediaType::from_headers(ct, self.content_encoding()),
            None => {
                let mut m = MediaType::new(MimeType::ApplicationOctetStream);
                if let Some(codec) = self.content_encoding_codec() {
                    let cm = MimeType::from(codec);
                    if cm.is_compression() {
                        m.compressions.push(cm);
                    }
                }
                m
            }
        }
    }

    /// Sets `Content-Type` (and `Content-Encoding` if compressed) from a [`DefaultMediaType`].
    pub fn set_media_type(&mut self, media: &DefaultMediaType) {
        self.insert("content-type", media.to_content_type_header());
        if let Some(ce) = media.to_content_encoding_header() {
            self.insert("content-encoding", ce);
        }
    }

    /// Sets `Accept` header from a slice of [`MimeType`]s.
    pub fn set_accept_mimes(&mut self, mimes: &[MimeType]) {
        if mimes.is_empty() {
            return;
        }
        let joined = mimes
            .iter()
            .map(MimeType::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        self.insert("accept", joined);
    }

    /// Resolves the innermost wire [`CompressionCodec`] from `Content-Encoding`, if compressed.
    pub fn content_encoding_codec(&self) -> Option<CompressionCodec> {
        let ce = self.content_encoding()?;
        for tok in ce.rsplit(',') {
            let t = tok.trim().to_ascii_lowercase();
            match t.as_str() {
                "" | "identity" => continue,
                "gzip" | "x-gzip" => return Some(CompressionCodec::Gzip),
                "deflate" | "zlib" => return Some(CompressionCodec::Deflate),
                "zstd" | "x-zstd" => return Some(CompressionCodec::Zstd),
                "lz4" | "x-lz4" => return Some(CompressionCodec::Lz4),
                _ => {}
            }
        }
        None
    }

    /// Parsed `Content-Length` in bytes, if valid.
    pub fn content_length(&self) -> Option<u64> {
        self.get("content-length")?.trim().parse::<u64>().ok()
    }

    /// Parsed `ETag` value, if present.
    pub fn etag(&self) -> Option<&str> {
        self.get("etag")
    }

    /// Redirect `Location` header value, if present.
    pub fn location(&self) -> Option<&str> {
        self.get("location")
    }

    /// AWS `x-amz-bucket-region` discovery header returned by S3 on `HEAD`/`GET`/`301`/`400`.
    pub fn amz_bucket_region(&self) -> Option<&str> {
        self.get("x-amz-bucket-region")
    }

    /// Returns `true` if `Accept-Ranges: bytes` is advertised.
    pub fn accepts_byte_ranges(&self) -> bool {
        self.get("accept-ranges")
            .map(|v| v.to_ascii_lowercase().contains("bytes"))
            .unwrap_or(false)
    }

    /// Parses `Content-Range` into [`ContentRange`], if present.
    pub fn content_range(&self) -> Option<ContentRange> {
        ContentRange::parse(self.get("content-range")?)
    }

    /// Parses `Last-Modified` RFC 7231 / RFC 2822 HTTP-date into 64-bit UTC nanoseconds.
    pub fn last_modified_ns(&self) -> Option<i64> {
        parse_http_date_ns(self.get("last-modified")?)
    }

    /// Parses `Retry-After` (delta-seconds OR RFC 7231 HTTP-date) into a relative delay in
    /// 64-bit nanoseconds from `now_ns`.
    pub fn retry_after_delay_ns(&self, now_ns: i64) -> Option<i64> {
        let raw = self.get("retry-after")?;
        parse_retry_after_delay_ns(raw, now_ns)
    }

    /// Extracts best-effort `RateLimitInfo` from standard `x-ratelimit-*` / `ratelimit-*` headers.
    pub fn rate_limit_info(&self, now_ns: i64) -> RateLimitInfo {
        let limit = self
            .get("x-ratelimit-limit")
            .or_else(|| self.get("ratelimit-limit"))
            .and_then(|s| s.split(',').next()?.trim().parse::<u64>().ok());
        let remaining = self
            .get("x-ratelimit-remaining")
            .or_else(|| self.get("ratelimit-remaining"))
            .and_then(|s| s.trim().parse::<u64>().ok());
        let reset_at_ns = self
            .get("x-ratelimit-reset")
            .or_else(|| self.get("ratelimit-reset"))
            .and_then(|s| {
                let val = s.trim().parse::<f64>().ok()?;
                if !val.is_finite() || val < 0.0 {
                    return None;
                }
                // Distinguish epoch seconds (> 1_000_000_000) vs delta seconds
                if val > 1_000_000_000.0 {
                    Some((val * 1_000_000_000.0) as i64)
                } else {
                    Some(now_ns.saturating_add((val * 1_000_000_000.0) as i64))
                }
            });
        RateLimitInfo {
            limit,
            remaining,
            reset_at_ns,
        }
    }

    /// Parses `Cache-Control: max-age=<secs>` into 64-bit nanoseconds, if cacheable.
    pub fn cache_max_age_ns(&self) -> Option<i64> {
        let cc = self.get("cache-control")?;
        let lower = cc.to_ascii_lowercase();
        if lower.contains("no-store") {
            return Some(0);
        }
        for directive in lower.split(',') {
            let d = directive.trim();
            if let Some(secs_str) = d.strip_prefix("max-age=") {
                if let Ok(secs) = secs_str.trim_matches('"').parse::<u64>() {
                    return Some((secs as i64).saturating_mul(1_000_000_000));
                }
            }
        }
        None
    }

    /// True unless `Connection: close` is explicitly signaled.
    pub fn is_keep_alive(&self) -> bool {
        !self
            .get("connection")
            .map(|v| v.to_ascii_lowercase().contains("close"))
            .unwrap_or(false)
    }

    /// Converts to `reqwest::header::HeaderMap` on native targets.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn to_reqwest_header_map(&self) -> reqwest::header::HeaderMap {
        let mut map = reqwest::header::HeaderMap::with_capacity(self.entries.len());
        for e in &self.entries {
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(e.lower_name.as_bytes()),
                reqwest::header::HeaderValue::from_str(&e.value),
            ) {
                map.append(name, val);
            }
        }
        map
    }

    /// Builds `HttpHeaders` from a `reqwest::header::HeaderMap` on native targets.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn from_reqwest_header_map(map: &reqwest::header::HeaderMap) -> Self {
        let mut out = Self::new();
        for (name, val) in map.iter() {
            if let Ok(s) = val.to_str() {
                out.append(name.as_str(), s);
            }
        }
        out
    }
}

impl fmt::Debug for HttpHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        for e in &self.entries {
            if is_sensitive_header(&e.lower_name) {
                map.entry(&e.original_name, &"<REDACTED>");
            } else {
                map.entry(&e.original_name, &e.value);
            }
        }
        map.finish()
    }
}

fn is_sensitive_header(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-amz-security-token"
    )
}

fn sanitize_header_token(raw: String) -> String {
    raw.trim()
        .chars()
        .filter(|c| !c.is_control() && *c != ':')
        .collect()
}

fn sanitize_header_value(raw: String) -> String {
    raw.trim()
        .chars()
        .filter(|c| *c != '\r' && *c != '\n' && *c != '\0')
        .collect()
}

/// Parses `Retry-After` (delta seconds like `"3"` / `"0.5"` or HTTP-date) into delay nanoseconds.
pub fn parse_retry_after_delay_ns(raw: &str, now_ns: i64) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            return Some((secs * 1_000_000_000.0) as i64);
        }
    }
    let target_ns = parse_http_date_ns(trimmed)?;
    Some((target_ns - now_ns).max(0))
}

/// Parses an RFC 7231 / RFC 2822 / RFC 3339 HTTP date string into 64-bit UTC nanoseconds.
pub fn parse_http_date_ns(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
        return dt.timestamp_nanos_opt();
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return dt.timestamp_nanos_opt();
    }
    // RFC 7231 IMF-fixdate with explicit `%a, %d %b %Y %H:%M:%S GMT`
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, "%a, %d %b %Y %H:%M:%S GMT") {
        return naive.and_utc().timestamp_nanos_opt();
    }
    None
}
