//! Generalized RFC 9110 Case-Insensitive Multi-Value `Headers` (`HttpHeaders` alias)
//! with `< 65 KB` (`MAX_METADATA_BYTES`) deterministic metadata compaction for HTTP, AWS S3,
//! Apache Arrow IPC, Parquet, Avro, and Iceberg v3, plus `MediaType`, `CompressionCodec`,
//! `Content-Range`, `Retry-After` (64-bit nanosecond), `RateLimitInfo`, and secret-redacting `Debug`.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use chrono::DateTime;
use serde::{Deserialize, Serialize};

use crate::compression::CompressionCodec;
use crate::media::{MediaType, MimeType};

type DefaultMediaType = MediaType<MimeType, MimeType>;

/// Strict `< 65 KB` metadata byte ceiling (`65,000` bytes, safely below `65,536` / `u16::MAX`)
/// shared across HTTP headers, Apache Arrow `Schema::metadata()`, Parquet `KeyValue` footers,
/// Avro headers, Iceberg v3 properties, and S3 Tables metadata blocks.
pub const MAX_METADATA_BYTES: usize = 65_000;

/// Strict `<= 2,000` byte ceiling for AWS S3 `x-amz-meta-*` user-defined object metadata headers
/// (safely below AWS S3's hard `2,048`-byte user metadata limit).
pub const MAX_S3_USER_META_BYTES: usize = 2_000;

/// Truncation marker appended when compacting oversized metadata values.
const TRUNCATED_SUFFIX: &str = "...[truncated]";

/// Zero-allocation canonical header and Yggdryl I/O / statistics metadata key constants.
pub mod header_keys {
    // -------------------------------------------------------------------------
    // Standard HTTP & AWS Cloud Wire Keys
    // -------------------------------------------------------------------------
    pub const CONTENT_TYPE: &str = "content-type";
    pub const CONTENT_LENGTH: &str = "content-length";
    pub const CONTENT_ENCODING: &str = "content-encoding";
    pub const ACCEPT_ENCODING: &str = "accept-encoding";
    pub const CONTENT_RANGE: &str = "content-range";
    pub const RANGE: &str = "range";
    pub const ACCEPT_RANGES: &str = "accept-ranges";
    pub const ETAG: &str = "etag";
    pub const IF_MATCH: &str = "if-match";
    pub const IF_NONE_MATCH: &str = "if-none-match";
    pub const LAST_MODIFIED: &str = "last-modified";
    pub const CACHE_CONTROL: &str = "cache-control";
    pub const RETRY_AFTER: &str = "retry-after";
    pub const LOCATION: &str = "location";
    pub const AUTHORIZATION: &str = "authorization";
    pub const COOKIE: &str = "cookie";
    pub const SET_COOKIE: &str = "set-cookie";
    pub const USER_AGENT: &str = "user-agent";
    pub const X_AMZ_DATE: &str = "x-amz-date";
    pub const X_AMZ_CONTENT_SHA256: &str = "x-amz-content-sha256";
    pub const X_AMZ_SECURITY_TOKEN: &str = "x-amz-security-token";
    pub const X_AMZ_BUCKET_REGION: &str = "x-amz-bucket-region";
    pub const X_AMZ_REQUEST_ID: &str = "x-amz-request-id";
    pub const X_AMZ_META_PREFIX: &str = "x-amz-meta-";

    // -------------------------------------------------------------------------
    // Yggdryl I/O, Table, Expression, Engine, Model & Agent Metadata Keys
    // -------------------------------------------------------------------------
    pub const YGGDRYL_PREFIX: &str = "x-yggdryl-";
    pub const META_URI: &str = "yggdryl.uri";
    pub const META_SCHEME: &str = "yggdryl.scheme";
    pub const META_FORMAT: &str = "yggdryl.format";
    pub const META_MEDIA_TYPE: &str = "yggdryl.media_type";
    pub const META_ROWS: &str = "yggdryl.stats.row_count";
    pub const META_BATCHES: &str = "yggdryl.stats.batch_count";
    pub const META_BYTES: &str = "yggdryl.bytes";
    pub const META_XXH3_64: &str = "yggdryl.xxh3_64";
    pub const META_UUID_V7: &str = "yggdryl.uuid_v7";
    pub const META_UPDATED_AT_NS: &str = "yggdryl.updated_at_ns";
    pub const META_EXPR_SQL: &str = "yggdryl.expr.sql";
    pub const META_ENGINE: &str = "yggdryl.engine";
    pub const META_MODEL_ID: &str = "yggdryl.model_id";
    pub const META_AGENT_ID: &str = "yggdryl.agent_id";
}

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

/// Generalized RFC 9110 case-insensitive, order-preserving, multi-value header and metadata
/// collection shared across HTTP sessions, `BaseURI::headers()`, Apache Arrow IPC streams,
/// Parquet/Avro/Iceberg v3 schemas, and AWS S3 object metadata (`< 65 KB` compacted).
///
/// Automatically redacts sensitive credentials (`Authorization`, `Cookie`, `Set-Cookie`,
/// `X-Amz-Security-Token`, `X-Api-Key`, `Proxy-Authorization`) in `fmt::Debug`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Headers {
    entries: Vec<HeaderEntry>,
}

/// Source-compatible alias preserving 100% compatibility with existing HTTP callers.
pub type HttpHeaders = Headers;

impl Headers {
    /// Creates an empty `Headers` map.
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Builds `Headers` from an iterator of `(name, value)` pairs (appending duplicates).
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
    pub fn merge_defaults(&mut self, defaults: &Headers) {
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
        self.remove(header_keys::AUTHORIZATION);
        self.remove("proxy-authorization");
        self.remove(header_keys::COOKIE);
        self.remove(header_keys::X_AMZ_SECURITY_TOKEN);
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
    // Yggdryl Metadata Helpers & `< 65 KB` Deterministic Compaction
    // -------------------------------------------------------------------------

    /// Sets a Yggdryl metadata attribute, normalizing `short_key` (e.g. `"model_id"`,
    /// `"yggdryl.model_id"`, or `"x-yggdryl-model_id"`) to canonical `"yggdryl.<key>"`.
    pub fn set_yggdryl_meta(&mut self, short_key: &str, value: impl Into<String>) {
        let bare = normalize_yggdryl_short_key(short_key);
        if bare.is_empty() {
            return;
        }
        let dashed = bare.replace('.', "-");
        self.remove(&format!("{}{bare}", header_keys::YGGDRYL_PREFIX));
        self.remove(&format!("{}{dashed}", header_keys::YGGDRYL_PREFIX));
        self.remove(&format!("{}yggdryl-{bare}", header_keys::X_AMZ_META_PREFIX));
        self.remove(&format!(
            "{}yggdryl-{dashed}",
            header_keys::X_AMZ_META_PREFIX
        ));
        self.insert(format!("yggdryl.{bare}"), value);
    }

    /// Looks up a Yggdryl metadata attribute across canonical `"yggdryl.<key>"`, HTTP wire
    /// `"x-yggdryl-<key>"`, S3 object metadata `"x-amz-meta-yggdryl-<key>"`, and bare `<key>`.
    pub fn get_yggdryl_meta(&self, short_key: &str) -> Option<&str> {
        let bare = normalize_yggdryl_short_key(short_key);
        if bare.is_empty() {
            return None;
        }
        let dashed = bare.replace('.', "-");
        let dotted = bare.replace('-', ".");
        self.get(&format!("yggdryl.{bare}"))
            .or_else(|| self.get(&format!("yggdryl.{dotted}")))
            .or_else(|| self.get(&format!("{}{bare}", header_keys::YGGDRYL_PREFIX)))
            .or_else(|| self.get(&format!("{}{dashed}", header_keys::YGGDRYL_PREFIX)))
            .or_else(|| self.get(&format!("{}yggdryl-{bare}", header_keys::X_AMZ_META_PREFIX)))
            .or_else(|| {
                self.get(&format!(
                    "{}yggdryl-{dashed}",
                    header_keys::X_AMZ_META_PREFIX
                ))
            })
            .or_else(|| self.get(&bare))
            .or_else(|| self.get(short_key))
    }

    /// Emits HTTP-safe wire header `(name, value)` pairs compacted to `MAX_METADATA_BYTES`,
    /// translating `"yggdryl.<key>"` metadata keys into `"x-yggdryl-<key>"` HTTP headers.
    pub fn to_http_wire_headers(&self) -> Vec<(String, String)> {
        let mut compacted = self.clone();
        compacted.compact_to_max_bytes(MAX_METADATA_BYTES);
        let mut out = Vec::with_capacity(compacted.entries.len());
        for e in &compacted.entries {
            let wire_name = if let Some(rest) = e.lower_name.strip_prefix("yggdryl.") {
                format!("{}{}", header_keys::YGGDRYL_PREFIX, sanitize_http_tchar(rest))
            } else if e.lower_name.contains(':') {
                // Non-HTTP metadata keys like `ARROW:extension:name` become `x-yggdryl-arrow-...` on HTTP wire
                format!(
                    "{}{}",
                    header_keys::YGGDRYL_PREFIX,
                    sanitize_http_tchar(&e.lower_name)
                )
            } else {
                sanitize_http_tchar(&e.lower_name)
            };
            if !wire_name.is_empty() {
                out.push((wire_name, sanitize_ascii_header_value(&e.value)));
            }
        }
        out
    }

    /// Total serialized `key.len() + value.len()` byte footprint across all entries.
    pub fn serialized_byte_size(&self) -> usize {
        self.entries
            .iter()
            .map(|e| e.original_name.len() + e.value.len())
            .sum()
    }

    /// Deterministically compacts total `key + value` byte size to `<= max_bytes`
    /// (typically [`MAX_METADATA_BYTES`] = `65,000` bytes):
    ///
    /// 1. Preserves core structural keys (`content-type`, `content-length`, `etag`,
    ///    `yggdryl.uri`, `yggdryl.format`, `yggdryl.xxh3_64`, `yggdryl.uuid_v7`,
    ///    `yggdryl.updated_at_ns`, `yggdryl.stats.row_count`, `yggdryl.model_id`,
    ///    `yggdryl.agent_id`, `ARROW:extension:*`).
    /// 2. Truncates oversized values (such as huge `yggdryl.expr.json`, long SQL strings, or wide
    ///    min/max string column stats) at UTF-8 char boundaries with `"...[truncated]"`, then
    ///    drops lowest-priority bulky custom keys deterministically until `serialized_byte_size() <= max_bytes`.
    pub fn compact_to_max_bytes(&mut self, max_bytes: usize) {
        let mut cur_size = self.serialized_byte_size();
        if cur_size <= max_bytes {
            return;
        }
        if max_bytes == 0 {
            self.entries.clear();
            return;
        }

        // Phase 1: Deterministically truncate oversized non-core values (lowest priority & largest value first).
        for cap in [(max_bytes / 4).max(512), 1024, 256, 96] {
            if cur_size <= max_bytes {
                return;
            }
            let mut order: Vec<usize> = (0..self.entries.len())
                .filter(|&i| {
                    metadata_key_priority(&self.entries[i].lower_name) < 3
                        && self.entries[i].value.len() > cap
                })
                .collect();
            order.sort_by(|&a, &b| {
                let pa = metadata_key_priority(&self.entries[a].lower_name);
                let pb = metadata_key_priority(&self.entries[b].lower_name);
                pa.cmp(&pb)
                    .then_with(|| self.entries[b].value.len().cmp(&self.entries[a].value.len()))
                    .then_with(|| self.entries[b].lower_name.cmp(&self.entries[a].lower_name))
            });

            for idx in order {
                if cur_size <= max_bytes {
                    return;
                }
                let old_len = self.entries[idx].value.len();
                let excess = cur_size - max_bytes;
                // Only truncate as much as needed (bounded below by `cap`) when a single bulky value is the culprit!
                let target_len = old_len.saturating_sub(excess).max(cap).min(old_len);
                let truncated = truncate_utf8_with_suffix(&self.entries[idx].value, target_len);
                if truncated.len() < old_len {
                    cur_size -= old_len - truncated.len();
                    self.entries[idx].value = truncated;
                }
            }
        }

        // Phase 2: Drop lowest-priority non-core keys (largest byte size first, reverse key tie-breaker).
        while cur_size > max_bytes {
            let candidate = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| metadata_key_priority(&e.lower_name) < 3)
                .min_by(|(ia, ea), (ib, eb)| {
                    let pa = metadata_key_priority(&ea.lower_name);
                    let pb = metadata_key_priority(&eb.lower_name);
                    let sa = ea.original_name.len() + ea.value.len();
                    let sb = eb.original_name.len() + eb.value.len();
                    pa.cmp(&pb)
                        .then_with(|| sb.cmp(&sa))
                        .then_with(|| eb.lower_name.cmp(&ea.lower_name))
                        .then_with(|| ib.cmp(ia))
                })
                .map(|(idx, _)| idx);

            if let Some(drop_idx) = candidate {
                let removed = self.entries.remove(drop_idx);
                cur_size = cur_size.saturating_sub(removed.original_name.len() + removed.value.len());
            } else {
                break;
            }
        }

        if cur_size <= max_bytes {
            return;
        }

        // Phase 3: Pathological fallback when core structural keys alone exceed `max_bytes`
        // (e.g. tiny `max_bytes` budget or multi-kilobyte URI): truncate largest core values first.
        let core_count = self.entries.len().max(1);
        let fair_val_share = (max_bytes / core_count).max(TRUNCATED_SUFFIX.len() + 8);
        let mut core_order: Vec<usize> = (0..self.entries.len()).collect();
        core_order.sort_by(|&a, &b| {
            self.entries[b]
                .value
                .len()
                .cmp(&self.entries[a].value.len())
                .then_with(|| self.entries[b].lower_name.cmp(&self.entries[a].lower_name))
        });
        for idx in core_order {
            if cur_size <= max_bytes {
                return;
            }
            let old_len = self.entries[idx].value.len();
            if old_len == 0 {
                continue;
            }
            let excess = cur_size - max_bytes;
            let target_len = old_len.saturating_sub(excess).min(fair_val_share);
            let truncated = truncate_utf8_with_suffix(&self.entries[idx].value, target_len);
            if truncated.len() < old_len {
                cur_size -= old_len - truncated.len();
                self.entries[idx].value = truncated;
            }
        }

        // Final guard if key names alone still exceed an ultra-tiny `max_bytes`.
        while cur_size > max_bytes && !self.entries.is_empty() {
            if let Some(removed) = self.entries.pop() {
                cur_size = cur_size.saturating_sub(removed.original_name.len() + removed.value.len());
            }
        }
    }

    /// Standalone helper compacting an Apache Arrow / Parquet / Iceberg metadata map
    /// (`&HashMap<String, String>` or `&arrow_schema::Metadata`) deterministically to `<= max_bytes`.
    pub fn compact_arrow_metadata_map<'a, I>(meta: I, max_bytes: usize) -> HashMap<String, String>
    where
        I: IntoIterator<Item = (&'a String, &'a String)>,
    {
        let pairs: Vec<(&'a String, &'a String)> = meta.into_iter().collect();
        let total: usize = pairs.iter().map(|(k, v)| k.len() + v.len()).sum();
        if total <= max_bytes {
            return pairs
                .into_iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
        }
        let mut hdrs = Self::from_arrow_metadata(pairs);
        hdrs.compact_to_max_bytes(max_bytes);
        let mut out = HashMap::with_capacity(hdrs.len());
        for (k, v) in hdrs.iter() {
            out.insert(k.to_string(), v.to_string());
        }
        out
    }

    /// Constructs `Headers` from an Apache Arrow `Schema::metadata()` map in deterministic sorted key order,
    /// preserving original key casing (e.g. `ARROW:extension:name`, `yggdryl.model_id`).
    pub fn from_arrow_metadata<'a, I>(meta: I) -> Self
    where
        I: IntoIterator<Item = (&'a String, &'a String)>,
    {
        let mut pairs: Vec<(&'a String, &'a String)> = meta.into_iter().collect();
        pairs.sort_by_key(|(ka, _)| *ka);
        let mut hdrs = Self::new();
        for (k, v) in pairs {
            hdrs.insert(k.as_str(), v.as_str());
        }
        hdrs
    }

    /// Exports `Headers` into an Apache Arrow `Schema::metadata()` `HashMap<String, String>`
    /// strictly bounded to `<= max_bytes` total `key + value` bytes.
    pub fn to_arrow_metadata_bounded(&self, max_bytes: usize) -> HashMap<String, String> {
        let mut merged: HashMap<String, String> = HashMap::with_capacity(self.entries.len());
        let mut key_case: HashMap<String, String> = HashMap::with_capacity(self.entries.len());
        for e in &self.entries {
            if is_sensitive_header(&e.lower_name) {
                continue;
            }
            let canonical_key = key_case
                .entry(e.lower_name.clone())
                .or_insert_with(|| e.original_name.clone())
                .clone();
            if let Some(existing) = merged.get_mut(&canonical_key) {
                existing.push_str(", ");
                existing.push_str(&e.value);
            } else {
                merged.insert(canonical_key, e.value.clone());
            }
        }
        Self::compact_arrow_metadata_map(&merged, max_bytes)
    }

    /// Emits ASCII-safe AWS S3 `x-amz-meta-*` request headers strictly bounded to
    /// `<= MAX_S3_USER_META_BYTES` (`2,000` bytes), prioritizing core Yggdryl metadata keys
    /// and excluding sensitive or standard HTTP transport headers.
    pub fn to_s3_amz_meta_headers(&self) -> Vec<(String, String)> {
        let mut candidates: Vec<(u8, String, String)> = Vec::new();
        for e in &self.entries {
            if is_sensitive_header(&e.lower_name) || is_standard_transport_header(&e.lower_name) {
                continue;
            }
            let suffix = if let Some(rest) = e.lower_name.strip_prefix(header_keys::X_AMZ_META_PREFIX) {
                sanitize_http_tchar(rest)
            } else if let Some(rest) = e.lower_name.strip_prefix("yggdryl.") {
                format!("yggdryl-{}", sanitize_http_tchar(rest))
            } else if let Some(rest) = e.lower_name.strip_prefix(header_keys::YGGDRYL_PREFIX) {
                format!("yggdryl-{}", sanitize_http_tchar(rest))
            } else {
                sanitize_http_tchar(&e.lower_name)
            };
            if suffix.is_empty() {
                continue;
            }
            let amz_key = format!("{}{suffix}", header_keys::X_AMZ_META_PREFIX);
            let ascii_val = sanitize_ascii_header_value(&e.value);
            let prio = metadata_key_priority(&e.lower_name);
            if let Some(existing) = candidates.iter_mut().find(|(_, k, _)| k == &amz_key) {
                existing.2 = ascii_val;
            } else {
                candidates.push((prio, amz_key, ascii_val));
            }
        }

        // Highest priority first, then smaller entries first, then deterministic key order.
        candidates.sort_by(|(pa, ka, va), (pb, kb, vb)| {
            pb.cmp(pa)
                .then_with(|| (ka.len() + va.len()).cmp(&(kb.len() + vb.len())))
                .then_with(|| ka.cmp(kb))
        });

        let mut out = Vec::new();
        let mut used_bytes = 0usize;
        for (_prio, key, val) in candidates {
            if key.len() >= MAX_S3_USER_META_BYTES.saturating_sub(used_bytes) {
                continue;
            }
            let remaining_for_val = MAX_S3_USER_META_BYTES - used_bytes - key.len();
            let final_val = if val.len() <= remaining_for_val {
                val
            } else if remaining_for_val > TRUNCATED_SUFFIX.len() + 8 {
                truncate_utf8_with_suffix(&val, remaining_for_val)
            } else {
                continue;
            };
            used_bytes += key.len() + final_val.len();
            out.push((key, final_val));
            if used_bytes >= MAX_S3_USER_META_BYTES {
                break;
            }
        }
        out
    }

    // -------------------------------------------------------------------------
    // Generic Project Integrations (`MediaType`, `CompressionCodec`, Timestamps)
    // -------------------------------------------------------------------------

    /// Raw `Content-Type` header value, if present.
    pub fn content_type(&self) -> Option<&str> {
        self.get(header_keys::CONTENT_TYPE)
    }

    /// Raw `Content-Encoding` header value, if present.
    pub fn content_encoding(&self) -> Option<&str> {
        self.get(header_keys::CONTENT_ENCODING)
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
        self.insert(header_keys::CONTENT_TYPE, media.to_content_type_header());
        if let Some(ce) = media.to_content_encoding_header() {
            self.insert(header_keys::CONTENT_ENCODING, ce);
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
        self.get(header_keys::CONTENT_LENGTH)?
            .trim()
            .parse::<u64>()
            .ok()
    }

    /// Parsed `ETag` value, if present.
    pub fn etag(&self) -> Option<&str> {
        self.get(header_keys::ETAG)
    }

    /// Redirect `Location` header value, if present.
    pub fn location(&self) -> Option<&str> {
        self.get(header_keys::LOCATION)
    }

    /// AWS `x-amz-bucket-region` discovery header returned by S3 on `HEAD`/`GET`/`301`/`400`.
    pub fn amz_bucket_region(&self) -> Option<&str> {
        self.get(header_keys::X_AMZ_BUCKET_REGION)
    }

    /// Returns `true` if `Accept-Ranges: bytes` is advertised.
    pub fn accepts_byte_ranges(&self) -> bool {
        self.get(header_keys::ACCEPT_RANGES)
            .map(|v| v.to_ascii_lowercase().contains("bytes"))
            .unwrap_or(false)
    }

    /// Parses `Content-Range` into [`ContentRange`], if present.
    pub fn content_range(&self) -> Option<ContentRange> {
        ContentRange::parse(self.get(header_keys::CONTENT_RANGE)?)
    }

    /// Parses `Last-Modified` RFC 7231 / RFC 2822 HTTP-date into 64-bit UTC nanoseconds.
    pub fn last_modified_ns(&self) -> Option<i64> {
        parse_http_date_ns(self.get(header_keys::LAST_MODIFIED)?)
    }

    /// Parses `Retry-After` (delta-seconds OR RFC 7231 HTTP-date) into a relative delay in
    /// 64-bit nanoseconds from `now_ns`.
    pub fn retry_after_delay_ns(&self, now_ns: i64) -> Option<i64> {
        let raw = self.get(header_keys::RETRY_AFTER)?;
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
        let cc = self.get(header_keys::CACHE_CONTROL)?;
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

    /// Builds `Headers` from a `reqwest::header::HeaderMap` on native targets.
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

/// Standalone helper compacting an Apache Arrow / Parquet / Iceberg metadata map
/// (`&HashMap<String, String>` or `&arrow_schema::Metadata`) deterministically to `<= max_bytes`.
pub fn compact_arrow_metadata_map<'a, I>(meta: I, max_bytes: usize) -> HashMap<String, String>
where
    I: IntoIterator<Item = (&'a String, &'a String)>,
{
    Headers::compact_arrow_metadata_map(meta, max_bytes)
}

impl fmt::Debug for Headers {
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

fn is_standard_transport_header(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "content-type"
            | "content-length"
            | "content-encoding"
            | "accept-encoding"
            | "accept"
            | "content-range"
            | "range"
            | "accept-ranges"
            | "etag"
            | "if-match"
            | "if-none-match"
            | "last-modified"
            | "cache-control"
            | "retry-after"
            | "location"
            | "user-agent"
            | "host"
            | "connection"
            | "transfer-encoding"
            | "date"
            | "server"
            | "x-amz-date"
            | "x-amz-content-sha256"
            | "x-amz-bucket-region"
            | "x-amz-request-id"
    )
}

/// Priority score (`3` = core structural, `2` = secondary standard/Yggdryl, `1` = verbose SQL/stats, `0` = custom).
fn metadata_key_priority(lower_name: &str) -> u8 {
    if lower_name.starts_with("arrow:extension:") {
        return 3;
    }
    match lower_name {
        "content-type"
        | "content-length"
        | "etag"
        | "yggdryl.uri"
        | "x-yggdryl-uri"
        | "yggdryl.format"
        | "x-yggdryl-format"
        | "yggdryl.xxh3_64"
        | "x-yggdryl-xxh3_64"
        | "yggdryl.uuid_v7"
        | "x-yggdryl-uuid_v7"
        | "yggdryl.updated_at_ns"
        | "x-yggdryl-updated_at_ns"
        | "yggdryl.stats.row_count"
        | "x-yggdryl-stats-row_count"
        | "x-yggdryl-stats.row_count"
        | "yggdryl.model_id"
        | "x-yggdryl-model_id"
        | "yggdryl.agent_id"
        | "x-yggdryl-agent_id" => 3,
        "content-encoding"
        | "content-range"
        | "last-modified"
        | "cache-control"
        | "location"
        | "yggdryl.scheme"
        | "x-yggdryl-scheme"
        | "yggdryl.media_type"
        | "x-yggdryl-media_type"
        | "yggdryl.bytes"
        | "x-yggdryl-bytes"
        | "yggdryl.stats.batch_count"
        | "x-yggdryl-stats-batch_count"
        | "yggdryl.engine"
        | "x-yggdryl-engine" => 2,
        _ if lower_name.starts_with("iceberg.") || lower_name.starts_with("arrow:") => 2,
        _ if lower_name.starts_with("yggdryl.")
            || lower_name.starts_with(header_keys::YGGDRYL_PREFIX)
            || lower_name.starts_with("x-amz-meta-yggdryl-") =>
        {
            1
        }
        _ => 0,
    }
}

fn normalize_yggdryl_short_key(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    let stripped = trimmed
        .strip_prefix("x-amz-meta-yggdryl-")
        .or_else(|| trimmed.strip_prefix("x-amz-meta-yggdryl."))
        .or_else(|| trimmed.strip_prefix(header_keys::YGGDRYL_PREFIX))
        .or_else(|| trimmed.strip_prefix("yggdryl."))
        .unwrap_or(&trimmed);
    stripped.trim_matches(|c: char| c.is_control() || c == ':').to_string()
}

fn truncate_utf8_with_suffix(value: &str, max_len: usize) -> String {
    if value.len() <= max_len {
        return value.to_string();
    }
    if max_len <= TRUNCATED_SUFFIX.len() {
        let mut cut = max_len;
        while cut > 0 && !value.is_char_boundary(cut) {
            cut -= 1;
        }
        return value[..cut].to_string();
    }
    let mut keep = max_len - TRUNCATED_SUFFIX.len();
    while keep > 0 && !value.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{}{TRUNCATED_SUFFIX}", &value[..keep])
}

fn sanitize_header_token(raw: String) -> String {
    raw.trim()
        .trim_matches(':')
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

fn sanitize_header_value(raw: String) -> String {
    raw.trim()
        .chars()
        .filter(|c| *c != '\r' && *c != '\n' && *c != '\0')
        .collect()
}

fn sanitize_http_tchar(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|c| {
            let lower = c.to_ascii_lowercase();
            if lower.is_ascii_alphanumeric() || matches!(lower, '-' | '_' | '.') {
                lower
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

fn sanitize_ascii_header_value(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| *c != '\r' && *c != '\n' && *c != '\0')
        .map(|c| if c.is_ascii() && !c.is_ascii_control() { c } else { '?' })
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
