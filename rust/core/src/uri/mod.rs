//! Core URI architecture:
//! - Shared `Scheme` enum (`scheme.rs`) serving as multi-alias registry and main redirector
//! - `BaseURI` trait with full getters, setters, generic `with_*` builders, `clone_box`,
//!   `URI`/`URL`/`URN` interop, and generic async byte I/O (`read_bytes`/`write_bytes`/`exists`/`delete`)
//! - Dedicated Disk (`local.rs`: `Lri`/`Lrl`/`Lrn`), Memory (`mem.rs`: `Mri`/`Mrl`/`Mrn`),
//!   HTTP/WS/HF (`http.rs`: `HttpUri`), AWS (`aws/uri.rs`: `Ari`/`Arl`/`Arn`),
//!   generic `BaseURL`/`URL` (`url.rs`), and generic `BaseURN`/`URN` (`urn.rs`).

pub mod http;
pub mod local;
pub mod mem;
pub mod ops;
pub mod scheme;
pub mod stream;
pub mod url;
pub mod urn;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::aws::uri::{Ari, Arl, Arn};
use crate::error::{Error, Result};
use crate::iceberg::IcebergUri;

pub use crate::http::{Headers, MAX_METADATA_BYTES};
pub use http::HttpUri;
pub use local::{Lri, Lrl, Lrn};
pub use mem::{Mri, Mrl, Mrn, RamStore, ram_store};
pub use ops::{
    GlobMatcher, UriParents, UriStream, glob_uri_pattern, glob_uri_stream, has_glob_meta,
    merge_uris, normalize_slash_path, resolve_uri_reference, uri_content_sha256, uri_hash_sha256,
    uri_hash_short, uri_hash_u64, uri_shard_path,
};
pub use scheme::Scheme;
pub use stream::{
    ByteStream, MappedBytes, StreamBatchConfig, collect_stream, rebatch_stream, stream_from_bytes,
    stream_from_shared,
};
pub use url::{BaseURL, URL};
pub use urn::{BaseURN, RfcUrn, URN};

/// RFC 3986 authority component: `[userinfo@]host[:port]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Authority {
    /// Optional userinfo component (e.g. `user` or `user:pass`).
    pub userinfo: Option<String>,
    /// Hostname, IPv4, or bracketed IPv6 literal.
    pub host: String,
    /// Optional port number.
    pub port: Option<u16>,
}

impl Authority {
    /// Creates an `Authority` from host and optional port.
    pub fn new(host: impl Into<String>, port: Option<u16>) -> Self {
        Self {
            userinfo: None,
            host: host.into(),
            port,
        }
    }

    /// Getter for optional userinfo.
    pub fn userinfo(&self) -> Option<&str> {
        self.userinfo.as_deref()
    }

    /// Getter for host string.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Getter for optional port.
    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// Setter for userinfo.
    pub fn set_userinfo(&mut self, userinfo: Option<&str>) {
        self.userinfo = userinfo.map(ToString::to_string);
    }

    /// Setter for host.
    pub fn set_host(&mut self, host: impl Into<String>) {
        self.host = host.into();
    }

    /// Setter for port.
    pub fn set_port(&mut self, port: Option<u16>) {
        self.port = port;
    }

    /// Fluent builder attaching a userinfo component.
    pub fn with_userinfo(mut self, userinfo: impl Into<String>) -> Self {
        self.userinfo = Some(userinfo.into());
        self
    }

    /// Fluent builder updating the host component.
    pub fn with_host(mut self, host: impl Into<String>) -> Self {
        self.host = host.into();
        self
    }

    /// Fluent builder updating the port component.
    pub fn with_port(mut self, port: Option<u16>) -> Self {
        self.port = port;
        self
    }

    /// Parses `[userinfo@]host[:port]` (supports bracketed IPv6 hosts like `[::1]:8080`).
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let (userinfo, host_port) = match trimmed.rsplit_once('@') {
            Some((u, hp)) => (Some(percent_decode(u.trim())?), hp.trim()),
            None => (None, trimmed),
        };

        let (host, port) = if host_port.starts_with('[') {
            let end = host_port
                .find(']')
                .ok_or_else(|| Error::Config(format!("invalid IPv6 authority: '{raw}'")))?;
            let host = host_port[..=end].to_string();
            let rest = host_port[end + 1..].trim();
            let port = if let Some(p_str) = rest.strip_prefix(':') {
                let p_trimmed = p_str.trim();
                if p_trimmed.is_empty() {
                    None
                } else {
                    Some(p_trimmed.parse::<u16>().map_err(|_| {
                        Error::Config(format!("invalid port in authority: '{raw}'"))
                    })?)
                }
            } else if rest.is_empty() {
                None
            } else {
                return Err(Error::Config(format!("invalid authority suffix: '{raw}'")));
            };
            (host, port)
        } else if let Some((h, p_str)) = host_port.rsplit_once(':') {
            let p_trimmed = p_str.trim();
            if p_trimmed.is_empty() {
                (h.trim().to_string(), None)
            } else {
                let port = p_trimmed
                    .parse::<u16>()
                    .map_err(|_| Error::Config(format!("invalid port in authority: '{raw}'")))?;
                (h.trim().to_string(), Some(port))
            }
        } else {
            (host_port.to_string(), None)
        };

        Ok(Self {
            userinfo,
            host,
            port,
        })
    }

    /// Returns `host` or `host:port` suitable for HTTP `Host` headers and AWS SigV4 signing.
    pub fn host_header(&self) -> String {
        match self.port {
            Some(p) => format!("{}:{p}", self.host),
            None => self.host.clone(),
        }
    }
}

impl fmt::Display for Authority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(u) = &self.userinfo {
            write!(f, "{}@", percent_encode_component(u))?;
        }
        write!(f, "{}", self.host)?;
        if let Some(p) = self.port {
            write!(f, ":{p}")?;
        }
        Ok(())
    }
}

/// Core abstract `BaseURI` trait defining RFC 3986 getters, in-place setters, generic fluent
/// `with_*` builders, `URI`/`URL`/`URN` interop, dynamic `clone_box`, canonical cache keying,
/// and generic async byte I/O (`read_bytes`, `write_bytes`, `exists`, `delete`).
#[async_trait]
pub trait BaseURI: Send + Sync {
    // -------------------------------------------------------------------------
    // Getters
    // -------------------------------------------------------------------------

    /// Canonical `Scheme` family enum (`Local`, `Memory`, `Http`, `Https`, `S3`, `Arn`, ...).
    fn scheme_kind(&self) -> Scheme;

    /// Canonical lowercase URI scheme string (`file`, `mem`, `lrn`, `mrn`, `s3`, `arn`, `hf`, `https`, `urn`).
    fn scheme(&self) -> &str;

    /// Optional authority component (`userinfo@host:port`).
    fn authority(&self) -> Option<&Authority> {
        None
    }

    /// Path or scheme-specific body component.
    fn path(&self) -> &str;

    /// Ordered list of decoded `(key, value)` query arguments.
    fn query(&self) -> &[(String, String)] {
        &[]
    }

    /// Optional `#fragment`.
    fn fragment(&self) -> Option<&str> {
        None
    }

    /// Non-empty host from authority, if present.
    fn host(&self) -> Option<&str> {
        self.authority()
            .map(|a| a.host.as_str())
            .filter(|h| !h.is_empty())
    }

    /// Explicit port from authority, if present.
    fn port(&self) -> Option<u16> {
        self.authority().and_then(|a| a.port)
    }

    /// Optional userinfo from authority.
    fn userinfo(&self) -> Option<&str> {
        self.authority().and_then(|a| a.userinfo.as_deref())
    }

    /// Returns `host[:port]` when an authority with non-empty host is present.
    fn host_header(&self) -> Option<String> {
        self.authority()
            .filter(|a| !a.host.is_empty())
            .map(Authority::host_header)
    }

    /// Non-empty path segments split by `/`.
    fn path_segments(&self) -> Vec<&str> {
        self.path().split('/').filter(|s| !s.is_empty()).collect()
    }

    /// First query parameter matching `key`.
    fn query_param(&self, key: &str) -> Option<&str> {
        self.query()
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// All query parameter values matching `key` (in insertion order).
    fn query_params(&self, key: &str) -> Vec<&str> {
        self.query()
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    /// Query parameters collected into a deterministic sorted map (last value wins on duplicates).
    fn query_map(&self) -> BTreeMap<String, String> {
        self.query().iter().cloned().collect()
    }

    /// Canonically sorted RFC 3986 percent-encoded query string (used by AWS SigV4 and caches).
    fn canonical_query(&self) -> String {
        let q = self.query();
        if q.is_empty() {
            return String::new();
        }
        let mut encoded: Vec<(String, String)> = q
            .iter()
            .map(|(k, v)| (percent_encode_component(k), percent_encode_component(v)))
            .collect();
        encoded.sort();
        encoded
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&")
    }

    /// Deterministic canonical string (sorted query args, no fragment) suitable for cache indexing.
    fn canonical_string(&self) -> String {
        let mut out = format!("{}:", self.scheme());
        if let Some(auth) = self.authority() {
            out.push_str("//");
            out.push_str(&auth.to_string());
        }
        out.push_str(self.path());
        let q = self.canonical_query();
        if !q.is_empty() {
            out.push('?');
            out.push_str(&q);
        }
        out
    }

    /// Converts this URI into a clean cross-platform relative path for disk caching.
    fn to_cache_subpath(&self) -> PathBuf {
        let mut rel = PathBuf::from(sanitize_path_segment(self.scheme()));
        if let Some(auth) = self.authority() {
            if !auth.host.is_empty() {
                rel.push(sanitize_path_segment(&auth.host_header()));
            }
        }
        let segments: Vec<&str> = self
            .path()
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if segments.is_empty() {
            rel.push("_root");
        } else {
            let last_idx = segments.len() - 1;
            for (idx, seg) in segments.iter().enumerate() {
                let clean = sanitize_path_segment(seg);
                if idx == last_idx {
                    let q = self.canonical_query();
                    if !q.is_empty() {
                        rel.push(sanitize_path_segment(&q));
                    }
                    rel.push(clean);
                } else {
                    rel.push(clean);
                }
            }
        }
        rel
    }

    // -------------------------------------------------------------------------
    // Setters (&mut self, object-safe)
    // -------------------------------------------------------------------------

    /// Updates the URI scheme in place (validated by the concrete implementation).
    fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        Err(Error::Unsupported(format!(
            "scheme '{}' cannot be changed to '{}'",
            self.scheme(),
            scheme.as_str()
        )))
    }

    /// Replaces or clears the authority component in place.
    fn set_authority(&mut self, _authority: Option<Authority>) -> Result<()> {
        Err(Error::Unsupported(format!(
            "scheme '{}' does not support authority mutation",
            self.scheme()
        )))
    }

    /// Updates the host component inside `authority` in place.
    fn set_host(&mut self, host: &str) -> Result<()> {
        let mut auth = self
            .authority()
            .cloned()
            .unwrap_or_else(|| Authority::new(host, None));
        auth.set_host(host);
        self.set_authority(Some(auth))
    }

    /// Updates or clears the port inside `authority` in place.
    fn set_port(&mut self, port: Option<u16>) -> Result<()> {
        let mut auth = self.authority().cloned().ok_or_else(|| {
            Error::Config(format!(
                "cannot set port on URI without authority: '{}'",
                self.canonical_string()
            ))
        })?;
        auth.set_port(port);
        self.set_authority(Some(auth))
    }

    /// Updates or clears userinfo inside `authority` in place.
    fn set_userinfo(&mut self, userinfo: Option<&str>) -> Result<()> {
        let mut auth = self.authority().cloned().ok_or_else(|| {
            Error::Config(format!(
                "cannot set userinfo on URI without authority: '{}'",
                self.canonical_string()
            ))
        })?;
        auth.set_userinfo(userinfo);
        self.set_authority(Some(auth))
    }

    /// Replaces the path or scheme-specific body in place.
    fn set_path(&mut self, _path: &str) -> Result<()> {
        Err(Error::Unsupported(format!(
            "scheme '{}' does not support path mutation",
            self.scheme()
        )))
    }

    /// Replaces all query pairs in place.
    fn set_query(&mut self, _query: Vec<(String, String)>) -> Result<()> {
        Err(Error::Unsupported(format!(
            "scheme '{}' does not support query parameters",
            self.scheme()
        )))
    }

    /// Sets (replaces existing or inserts) a single query parameter `(key, value)`.
    fn set_query_param(&mut self, key: &str, value: &str) -> Result<()> {
        let mut q = self.query().to_vec();
        q.retain(|(k, _)| k != key);
        q.push((key.to_string(), value.to_string()));
        self.set_query(q)
    }

    /// Appends a query parameter `(key, value)` (allowing duplicate keys).
    fn add_query_param(&mut self, key: &str, value: &str) -> Result<()> {
        let mut q = self.query().to_vec();
        q.push((key.to_string(), value.to_string()));
        self.set_query(q)
    }

    /// Removes all query parameters matching `key`, returning `true` if any were removed.
    fn remove_query_param(&mut self, key: &str) -> Result<bool> {
        let mut q = self.query().to_vec();
        let before = q.len();
        q.retain(|(k, _)| k != key);
        let removed = q.len() != before;
        if removed {
            self.set_query(q)?;
        }
        Ok(removed)
    }

    /// Clears all query parameters.
    fn clear_query(&mut self) -> Result<()> {
        self.set_query(Vec::new())
    }

    /// Replaces or clears the `#fragment` in place.
    fn set_fragment(&mut self, _fragment: Option<&str>) -> Result<()> {
        Err(Error::Unsupported(format!(
            "scheme '{}' does not support fragment mutation",
            self.scheme()
        )))
    }

    // -------------------------------------------------------------------------
    // Generic fluent `with_*` builders (inherited by EVERY BaseURI type!)
    // -------------------------------------------------------------------------

    /// Fluent builder updating the scheme.
    fn with_scheme(mut self, scheme: Scheme) -> Result<Self>
    where
        Self: Sized,
    {
        self.set_scheme(scheme)?;
        Ok(self)
    }

    /// Fluent builder updating the authority.
    fn with_authority(mut self, authority: Option<Authority>) -> Result<Self>
    where
        Self: Sized,
    {
        self.set_authority(authority)?;
        Ok(self)
    }

    /// Fluent builder updating the host.
    fn with_host(mut self, host: &str) -> Result<Self>
    where
        Self: Sized,
    {
        self.set_host(host)?;
        Ok(self)
    }

    /// Fluent builder updating the port.
    fn with_port(mut self, port: Option<u16>) -> Result<Self>
    where
        Self: Sized,
    {
        self.set_port(port)?;
        Ok(self)
    }

    /// Fluent builder updating userinfo.
    fn with_userinfo(mut self, userinfo: Option<&str>) -> Result<Self>
    where
        Self: Sized,
    {
        self.set_userinfo(userinfo)?;
        Ok(self)
    }

    /// Fluent builder updating the path.
    fn with_path(mut self, path: &str) -> Result<Self>
    where
        Self: Sized,
    {
        self.set_path(path)?;
        Ok(self)
    }

    /// Fluent builder replacing all query pairs.
    fn with_query_pairs(mut self, query: Vec<(String, String)>) -> Result<Self>
    where
        Self: Sized,
    {
        self.set_query(query)?;
        Ok(self)
    }

    /// Fluent builder setting (inserting or replacing) a query parameter.
    fn with_query_param(mut self, key: &str, value: &str) -> Result<Self>
    where
        Self: Sized,
    {
        self.set_query_param(key, value)?;
        Ok(self)
    }

    /// Fluent builder appending a query parameter (preserving duplicates).
    fn with_added_query(mut self, key: &str, value: &str) -> Result<Self>
    where
        Self: Sized,
    {
        self.add_query_param(key, value)?;
        Ok(self)
    }

    /// Fluent builder removing all query parameters matching `key`.
    fn without_query_param(mut self, key: &str) -> Result<Self>
    where
        Self: Sized,
    {
        let _ = self.remove_query_param(key)?;
        Ok(self)
    }

    /// Fluent builder updating or clearing the `#fragment`.
    fn with_fragment(mut self, fragment: Option<&str>) -> Result<Self>
    where
        Self: Sized,
    {
        self.set_fragment(fragment)?;
        Ok(self)
    }

    // -------------------------------------------------------------------------
    // Generic Path Operations, Trailing `/`, Deduplication & Filename Helpers
    // -------------------------------------------------------------------------

    /// Decoded non-empty path segments (works uniformly on URLs and URNs).
    fn path_parts(&self) -> Vec<String> {
        ops::uri_path_parts(self)
    }

    /// Number of non-empty path segments.
    fn depth(&self) -> usize {
        self.path_parts().len()
    }

    /// Returns `true` if the path ends with `/` (directory-like or root).
    fn has_trailing_slash(&self) -> bool {
        self.path().ends_with('/')
    }

    /// Returns `true` if this URI represents a root or trailing-slash directory path.
    fn is_dir_like(&self) -> bool {
        let p = self.path();
        p == "/" || p.ends_with('/')
    }

    /// Decoded final filename segment, or `None` for root or trailing-slash directory paths.
    fn file_name(&self) -> Option<String> {
        ops::uri_file_name(self)
    }

    /// Filename stem (filename without final `.ext`), preserving dotfiles like `.gitignore`.
    fn file_stem(&self) -> Option<String> {
        ops::uri_file_stem(self)
    }

    /// Final file extension without leading `.`, or `None` if absent.
    fn extension(&self) -> Option<String> {
        ops::uri_extension(self)
    }

    /// Parent path string (preserving URN prefix if any), or `None` if at root.
    fn parent_path(&self) -> Option<String> {
        ops::uri_parent_path(self)
    }

    /// Returns a cloned URI pointing to the parent directory, or `None` if at root.
    fn parent_uri(&self) -> Result<Option<Self>>
    where
        Self: Sized + Clone,
    {
        let Some(p) = self.parent_path() else {
            return Ok(None);
        };
        let mut cloned = self.clone();
        cloned.set_path(&p)?;
        Ok(Some(cloned))
    }

    /// Returns a lazy generic iterator yielding all successive ancestor URIs (`Self`)
    /// up to the filesystem, bucket, or namespace root (`URI`, `URL`, `URN`, `Lrl`, `Mrl`, `Arl`, ...).
    fn parents(&self) -> UriParents<Self>
    where
        Self: Sized + Clone,
    {
        UriParents::new(self.clone())
    }

    /// Object-safe lazy ancestor iterator yielding successive parent `URI`s from `&dyn BaseURI`.
    fn ancestors_uri(&self) -> Box<dyn Iterator<Item = URI> + Send> {
        match self.to_uri() {
            Ok(u) => Box::new(UriParents::new(u)),
            Err(_) => Box::new(std::iter::empty()),
        }
    }

    /// Computes relative path from `base` to `self` when both share scheme and authority/host.
    fn relative_to(&self, base: &dyn BaseURI) -> Option<String> {
        ops::relative_path_between(self, base)
    }

    /// Segment-aware prefix match (`"/models/v1"` starts with `"/models"`, not `"/mod"`).
    fn starts_with_path(&self, prefix: &str) -> bool {
        ops::path_starts_with(self, prefix)
    }

    /// Segment-aware suffix match (`"/a/b/c.gguf"` ends with `"b/c.gguf"`).
    fn ends_with_path(&self, suffix: &str) -> bool {
        ops::path_ends_with(self, suffix)
    }

    /// Joins a relative path (supporting multiple segments, `\`, `//`, `.`/`..`, and trailing `/`) in place.
    fn join_path_in_place(&mut self, relative: &str) -> Result<()> {
        let next = ops::join_uri_path(self, relative);
        self.set_path(&next)
    }

    /// Joins multiple path segments in sequence in place.
    fn join_paths_in_place(&mut self, parts: &[&str]) -> Result<()> {
        for part in parts {
            self.join_path_in_place(part)?;
        }
        Ok(())
    }

    /// Non-consuming fluent path join returning a cloned URI with `relative` cleanly appended.
    fn join(&self, relative: &str) -> Result<Self>
    where
        Self: Sized + Clone,
    {
        let mut cloned = self.clone();
        cloned.join_path_in_place(relative)?;
        Ok(cloned)
    }

    /// Non-consuming fluent join of multiple path segments (`uri.join_all(&["a", "b", "c.gguf"])?`).
    fn join_all(&self, parts: &[&str]) -> Result<Self>
    where
        Self: Sized + Clone,
    {
        let mut cloned = self.clone();
        cloned.join_paths_in_place(parts)?;
        Ok(cloned)
    }

    /// Removes the final path segment in place, returning `true` if a segment was popped.
    fn pop_segment(&mut self) -> Result<bool> {
        let Some(parent) = self.parent_path() else {
            return Ok(false);
        };
        self.set_path(&parent)?;
        Ok(true)
    }

    /// Replaces the final filename segment (or appends if directory/root) in place.
    fn set_file_name(&mut self, name: &str) -> Result<()> {
        let next = ops::replace_uri_file_name(self, name);
        self.set_path(&next)
    }

    /// Fluent builder replacing the final filename segment.
    fn with_file_name(mut self, name: &str) -> Result<Self>
    where
        Self: Sized,
    {
        self.set_file_name(name)?;
        Ok(self)
    }

    /// Replaces the filename stem while preserving the existing extension in place.
    fn set_file_stem(&mut self, stem: &str) -> Result<()> {
        let next = ops::replace_uri_file_stem(self, stem);
        self.set_path(&next)
    }

    /// Fluent builder replacing the filename stem while preserving extension.
    fn with_file_stem(mut self, stem: &str) -> Result<Self>
    where
        Self: Sized,
    {
        self.set_file_stem(stem)?;
        Ok(self)
    }

    /// Replaces, adds, or removes (`None`) the final file extension in place.
    fn set_extension(&mut self, ext: Option<&str>) -> Result<()> {
        if let Some(next) = ops::replace_uri_extension(self, ext) {
            self.set_path(&next)?;
        }
        Ok(())
    }

    /// Fluent builder replacing, adding, or removing (`None`) the file extension.
    fn with_extension(mut self, ext: Option<&str>) -> Result<Self>
    where
        Self: Sized,
    {
        self.set_extension(ext)?;
        Ok(self)
    }

    /// Fluent builder inserting `suffix` before the extension (`"smol.gguf"` + `"-q4"` -> `"smol-q4.gguf"`).
    fn with_suffix_before_ext(mut self, suffix: &str) -> Result<Self>
    where
        Self: Sized,
    {
        if let Some(next) = ops::append_suffix_before_ext(&self, suffix) {
            self.set_path(&next)?;
        }
        Ok(self)
    }

    /// Ensures the path ends with a single trailing `/` in place (no duplicate `//`).
    fn ensure_trailing_slash(&mut self) -> Result<()> {
        let next = ops::set_trailing_slash_str(self, true);
        self.set_path(&next)
    }

    /// Fluent builder ensuring a single trailing `/`.
    fn with_trailing_slash(mut self) -> Result<Self>
    where
        Self: Sized,
    {
        self.ensure_trailing_slash()?;
        Ok(self)
    }

    /// Strips any trailing `/` (preserving root `/`) in place.
    fn strip_trailing_slash(&mut self) -> Result<()> {
        let next = ops::set_trailing_slash_str(self, false);
        self.set_path(&next)
    }

    /// Fluent builder removing any trailing `/` (preserving root `/`).
    fn without_trailing_slash(mut self) -> Result<Self>
    where
        Self: Sized,
    {
        self.strip_trailing_slash()?;
        Ok(self)
    }

    /// Deduplicates duplicate slashes (`//`) and collapses `.`/`..` segments in place.
    fn dedup_path(&mut self) -> Result<()> {
        let next = ops::dedup_uri_path_str(self);
        self.set_path(&next)
    }

    /// Deduplicates query parameters in place (keeping the last value per key),
    /// returning the number of duplicate entries removed.
    fn dedup_query(&mut self) -> Result<usize> {
        let orig = self.query();
        if orig.len() <= 1 {
            return Ok(0);
        }
        let mut deduped: Vec<(String, String)> = Vec::with_capacity(orig.len());
        let mut removed = 0usize;
        for (k, v) in orig {
            if let Some(pos) = deduped.iter().position(|(ek, _)| ek == k) {
                deduped[pos].1 = v.clone();
                removed += 1;
            } else {
                deduped.push((k.clone(), v.clone()));
            }
        }
        if removed > 0 {
            self.set_query(deduped)?;
        }
        Ok(removed)
    }

    /// Fluent builder normalizing/deduplicating both path and query parameters.
    fn normalized(mut self) -> Result<Self>
    where
        Self: Sized,
    {
        let _ = self.dedup_path();
        let _ = self.dedup_query();
        Ok(self)
    }

    // -------------------------------------------------------------------------
    // Generic URI Merging, Relative Resolution & Deterministic Hashing
    // -------------------------------------------------------------------------

    /// Merges `other` onto `self` (combining paths cleanly, deduplicating & overriding
    /// query parameters, and applying authority/fragment overrides).
    fn merge(&self, other: &dyn BaseURI) -> Result<URI> {
        ops::merge_uris(self, other)
    }

    /// Resolves an RFC 3986 reference (`../v2/a.gguf`, `/abs/path`, `?q=1`, `#frag`, `//host/p`, or full URI)
    /// against `self`.
    fn resolve_ref(&self, reference: &str) -> Result<URI> {
        ops::resolve_uri_reference(self, reference)
    }

    /// Deterministic 64-char hex SHA-256 hash of `canonical_string()`.
    fn hash_sha256(&self) -> String {
        ops::uri_hash_sha256(self)
    }

    /// Deterministic 16-char short hex hash prefix of `hash_sha256()`.
    fn hash_short(&self) -> String {
        ops::uri_hash_short(self)
    }

    /// Deterministic cross-platform 64-bit FNV-1a hash of `canonical_string()`.
    fn hash_u64(&self) -> u64 {
        ops::uri_hash_u64(self)
    }

    /// Deterministic sharded relative path (`ab/cd/<sha256>`) for content-addressed storage.
    fn shard_path(&self, levels: usize) -> PathBuf {
        ops::uri_shard_path(self, levels)
    }

    /// Streams the underlying resource bytes via `read_stream` and computes its SHA-256 hex digest.
    async fn content_sha256(&self) -> Result<String> {
        ops::uri_content_sha256(self, &StreamBatchConfig::default()).await
    }

    // -------------------------------------------------------------------------
    // Dynamic Cloning & URI/URL/URN Interop
    // -------------------------------------------------------------------------

    /// Clones this URI into a heap-allocated `Box<dyn BaseURI>` for polymorphic cloning.
    fn clone_box(&self) -> Box<dyn BaseURI>;

    /// Converts this resource identifier into a generic `URI`.
    fn to_uri(&self) -> Result<URI> {
        URI::parse(&self.canonical_string())
    }

    /// Resolves or converts this resource identifier into a concrete `URL`.
    fn to_url(&self) -> Result<URL> {
        self.to_uri()?.into_url()
    }

    /// Converts this resource identifier into a logical `URN`.
    fn to_urn(&self) -> Result<URN> {
        self.to_uri()?.into_urn()
    }

    // -------------------------------------------------------------------------
    // Generic Async Byte I/O, Streamed Listings (`ls`, `glob`) & Lifecycle
    // -------------------------------------------------------------------------

    /// Best-effort idempotent resource creation (creates an empty file/dir/RAM slot/object
    /// when missing). Returns `Ok(true)` if newly created, or `Ok(false)` if it already existed
    /// or is a non-materializable logical URI (never fails strictly for logical URIs).
    async fn create(&self) -> Result<bool> {
        Ok(false)
    }

    /// Best-effort creation initialized with `data` only if the resource does not yet exist.
    /// Returns `Ok(true)` if created and written, `Ok(false)` if already present.
    async fn create_with_bytes(&self, data: &[u8]) -> Result<bool> {
        if self.exists().await.unwrap_or(false) {
            return Ok(false);
        }
        self.write_bytes(data).await?;
        Ok(true)
    }

    /// Guarantees best-effort existence without failing on already-present or logical URIs.
    async fn ensure(&self) -> Result<()> {
        let _ = self.create().await?;
        Ok(())
    }

    /// Reads all bytes from the underlying resource (disk, RAM, HTTP, or AWS S3).
    async fn read_bytes(&self) -> Result<Vec<u8>>;

    /// Zero-copy read via OS `mmap` (Disk `Lrl`) or shared `Arc<Vec<u8>>` (RAM `Mrl`),
    /// falling back to owned `Bytes` for network resources.
    async fn read_mmap(&self) -> Result<MappedBytes> {
        Ok(MappedBytes::Owned(bytes::Bytes::from(
            self.read_bytes().await?,
        )))
    }

    /// Streams resource bytes in configurable `StreamBatchConfig` batches (using `mmap`
    /// or true async streaming on specialized backends).
    async fn read_stream(&self, config: &StreamBatchConfig) -> Result<ByteStream> {
        Ok(self.read_mmap().await?.into_stream(config))
    }

    /// Writes all bytes to the underlying resource (atomic disk write, RAM store, HTTP PUT, or AWS S3 PUT).
    async fn write_bytes(&self, data: &[u8]) -> Result<()>;

    /// Writes a batched `ByteStream` to the underlying resource, returning total bytes written.
    async fn write_stream(&self, stream: ByteStream, config: &StreamBatchConfig) -> Result<u64> {
        let cfg = config.sanitized();
        let data = collect_stream(stream, cfg.max_memory_bytes).await?;
        let written = data.len() as u64;
        self.write_bytes(&data).await?;
        Ok(written)
    }

    /// Checks whether the addressed resource currently exists.
    async fn exists(&self) -> Result<bool>;

    /// Streamed listing of resources under `self`:
    /// - If `self` addresses a directory/prefix, streams immediate children (`recursive == false`,
    ///   with trailing `/` on child directories) or all nested leaf resources (`recursive == true`).
    /// - If `self` addresses a single file/object, yields `[Ok(self)]` **if and only if it exists**
    ///   (and an empty stream if absent).
    async fn ls(&self, _recursive: bool) -> Result<UriStream> {
        if self.exists().await? {
            let u = self.to_uri()?;
            Ok(Box::pin(futures_util::stream::once(async move { Ok(u) })))
        } else {
            Ok(Box::pin(futures_util::stream::empty()))
        }
    }

    /// Streamed glob matching (`*`, `**`, `?`, `[abc]`, `[!a-z]`, `{a,b}`) relative to `self`,
    /// pushing down static non-wildcard directory prefixes into `ls(needs_recursive)`!
    async fn glob(&self, pattern: &str) -> Result<UriStream> {
        ops::glob_uri_stream(self, pattern).await
    }

    /// Best-effort idempotent deletion, returning `Ok(true)` if the resource existed and was
    /// removed, or `Ok(false)` if absent or purely logical (never fails strictly on missing resources).
    async fn delete(&self) -> Result<bool> {
        Ok(false)
    }

    // -------------------------------------------------------------------------
    // Generic MediaType, MimeType, Compression & ZIP Virtual-Archive Helpers
    // -------------------------------------------------------------------------

    /// Resolves the full [`crate::media::MediaType`] (`MediaType<MimeType, MimeType>`) for this URI,
    /// inspecting scheme (`iceberg://`, `mem://`, `dram://`), `.zip#entry` / `?entry=...` virtual paths,
    /// chained multi-part extensions (`.jsonl.gz`, `.csv.zst`, `.tar.gz`), and query overrides!
    fn media_type(&self) -> crate::media::MediaType {
        crate::media::MediaType::from_uri(self)
    }

    /// Resolves the inner decoded payload [`crate::media::MimeType`] for this URI
    /// (e.g. `MimeType::TextCsv` for `bundle.zip#sales.csv.gz`).
    fn mime_type(&self) -> crate::media::MimeType {
        self.media_type().encoding
    }

    /// Resolves the ordered outer archive/compression [`crate::media::MimeType`] chain for this URI
    /// (e.g. `[MimeType::ApplicationZip, MimeType::ApplicationGzip]` for `bundle.zip#sales.csv.gz`).
    fn compression_mime_types(&self) -> Vec<crate::media::MimeType> {
        self.media_type().compressions
    }

    /// Extracts all dot-separated extensions on the effective target filename in left-to-right order
    /// (e.g. `["jsonl", "gz"]` for `s3://bucket/logs/events.jsonl.gz` or `archive.zip#events.jsonl.gz`).
    fn full_extensions(&self) -> Vec<String> {
        crate::media::MediaType::extract_extensions(&self.effective_target_path())
    }

    /// Returns the effective target path for format & filename detection:
    /// - For `.zip#inner/path.csv` or `.zip?entry=inner/path.csv`, returns the virtual entry path (`"inner/path.csv"`).
    /// - Otherwise returns `self.path().to_string()`.
    fn effective_target_path(&self) -> String {
        if let Ok(Some(zspec)) = crate::compression::ZipUriSpec::parse_from_uri(self) {
            if !zspec.entry_path.is_empty() {
                return zspec.entry_path;
            }
        }
        self.path().to_string()
    }

    /// Joins `child` onto the virtual `.zip#entry` path when `self` targets a `.zip` entry/root,
    /// or joins `child` onto `self.path()` for standard directory URIs.
    fn join_virtual_child(&self, child: &str) -> Result<URI> {
        if let Ok(Some(zspec)) = crate::compression::ZipUriSpec::parse_from_uri(self) {
            let base = zspec.entry_path.trim_end_matches('/');
            let c = child.trim_start_matches('/');
            let joined = if base.is_empty() {
                c.to_string()
            } else {
                format!("{base}/{c}")
            };
            return zspec.child_uri(&joined);
        }
        let mut target = self.to_uri()?;
        let base = target.path().trim_end_matches('/').to_string();
        let c = child.trim_start_matches('/');
        target.set_path(&format!("{base}/{c}"))?;
        Ok(target)
    }

    /// Appends a file suffix (e.g. `"._arrow_schema.json"`) onto the virtual `.zip#entry` path
    /// or onto `self.path()` for standard file URIs.
    fn with_virtual_file_suffix(&self, suffix: &str) -> Result<URI> {
        if let Ok(Some(zspec)) = crate::compression::ZipUriSpec::parse_from_uri(self) {
            let base = zspec.entry_path.trim_end_matches('/');
            return zspec.child_uri(&format!("{base}{suffix}"));
        }
        let mut target = self.to_uri()?;
        let base = target.path().trim_end_matches('/').to_string();
        target.set_path(&format!("{base}{suffix}"))?;
        Ok(target)
    }

    /// Reads bytes and transparently decompresses if `codec` (or magic bytes / URI `.gz`/`.zst`/`.lz4`) indicates compression.
    async fn read_bytes_with_compression(
        &self,
        codec: crate::compression::CompressionCodec,
    ) -> Result<Vec<u8>> {
        use crate::compression::{BaseCompressor, CompressionCodec, detect_codec_from_uri};
        let mapped = self.read_mmap().await?;
        let effective = match codec {
            CompressionCodec::Auto => detect_codec_from_uri(self)
                .and_then(|c| {
                    if c == CompressionCodec::None {
                        Some(CompressionCodec::None)
                    } else {
                        crate::compression::detect_codec_from_magic(mapped.as_slice()).or(Some(c))
                    }
                })
                .unwrap_or(CompressionCodec::Auto),
            other => other,
        };
        let out = effective.decompress(mapped.as_slice())?;
        drop(mapped);
        Ok(out)
    }

    /// Reads bytes and transparently decompresses any Gzip/Zstd/LZ4 stream or `.zip#entry` target.
    async fn read_decoded_bytes(&self) -> Result<Vec<u8>> {
        self.read_bytes_with_compression(crate::compression::CompressionCodec::Auto)
            .await
    }

    /// Streams decompressed bytes in bounded `O(config.batch_bytes)` memory (using true incremental
    /// multi-member Gzip streaming for `.gz` resources!).
    async fn read_stream_with_compression(
        &self,
        codec: crate::compression::CompressionCodec,
        config: &StreamBatchConfig,
    ) -> Result<ByteStream> {
        use crate::compression::{BaseCompressor, CompressionCodec, detect_codec_from_uri};
        let raw_stream = self.read_stream(config).await?;
        let effective = match codec {
            CompressionCodec::Auto => match detect_codec_from_uri(self) {
                Some(CompressionCodec::None) => CompressionCodec::None,
                _ => CompressionCodec::Auto,
            },
            other => other,
        };
        effective.decode_stream(raw_stream, config)
    }

    /// Convenience alias for `read_stream_with_compression(CompressionCodec::Auto, config)`.
    async fn read_decoded_stream(&self, config: &StreamBatchConfig) -> Result<ByteStream> {
        self.read_stream_with_compression(crate::compression::CompressionCodec::Auto, config)
            .await
    }

    /// Compresses `data` according to `options` (honoring `.gz`/`.zst`/`.lz4` URI suffixes when
    /// `options.codec == Auto`) and writes to `self`.
    async fn write_bytes_with_compression(
        &self,
        data: &[u8],
        options: &crate::compression::CompressionOptions,
    ) -> Result<()> {
        use crate::compression::{BaseCompressor, CompressionCodec, detect_codec_from_uri};
        let target_codec = match options.codec {
            CompressionCodec::Auto => detect_codec_from_uri(self).unwrap_or(CompressionCodec::None),
            other => other,
        };
        if matches!(target_codec, CompressionCodec::None) {
            return self.write_bytes(data).await;
        }
        let encoded = target_codec.compress(data, options)?;
        self.write_bytes(&encoded).await
    }

    /// Incrementally compresses `stream` according to `options` (using bounded-memory streaming Gzip
    /// when target codec is `Gzip`!) and writes to `self`.
    async fn write_stream_with_compression(
        &self,
        stream: ByteStream,
        options: &crate::compression::CompressionOptions,
        config: &StreamBatchConfig,
    ) -> Result<u64> {
        use crate::compression::{BaseCompressor, CompressionCodec, detect_codec_from_uri};
        let target_codec = match options.codec {
            CompressionCodec::Auto => detect_codec_from_uri(self).unwrap_or(CompressionCodec::None),
            other => other,
        };
        if matches!(target_codec, CompressionCodec::None) {
            return self.write_stream(stream, config).await;
        }
        let encoded_stream = target_codec.encode_stream(stream, options, config)?;
        self.write_stream(encoded_stream, config).await
    }

    // -------------------------------------------------------------------------
    // Optimistic Text/Bytes Reads, Streaming XXH3 Hashing & `< 65 KB` Headers
    // -------------------------------------------------------------------------

    /// Reads decompressed resource bytes and decodes them into a UTF-8 `String`
    /// (zero-copy when already valid UTF-8, transparently transcoding Windows-1252 / Latin-1 otherwise).
    async fn read_text(&self) -> Result<String> {
        let bytes = self.read_decoded_bytes().await?;
        let charset = self.media_type().charset;
        Ok(crate::media::charset::decode_bytes_to_utf8_string(
            bytes,
            charset.as_deref(),
        ))
    }

    /// Optimistically reads and decodes resource text, returning `Ok(String::new())` on `NotFound`
    /// without issuing preflight `exists()` syscalls or remote round-trips.
    async fn read_text_or_default(&self) -> Result<String> {
        match self.read_text().await {
            Ok(text) => Ok(text),
            Err(Error::Io(ref e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(Error::Network(ref msg))
                if msg.starts_with("HTTP 404 ")
                    || msg.contains("404 Not Found")
                    || msg.contains("NoSuchKey") =>
            {
                Ok(String::new())
            }
            Err(err) => Err(err),
        }
    }

    /// Optimistically reads raw resource bytes, returning `Ok(Vec::new())` on `NotFound`
    /// without issuing preflight `exists()` syscalls or remote round-trips.
    async fn read_bytes_or_default(&self) -> Result<Vec<u8>> {
        match self.read_bytes().await {
            Ok(bytes) => Ok(bytes),
            Err(Error::Io(ref e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(Error::Network(ref msg))
                if msg.starts_with("HTTP 404 ")
                    || msg.contains("404 Not Found")
                    || msg.contains("NoSuchKey") =>
            {
                Ok(Vec::new())
            }
            Err(err) => Err(err),
        }
    }

    /// Streams resource bytes via `read_stream` and computes the 64-bit XXH3 digest (`seed = 0`).
    async fn xxh3_64(&self) -> Result<u64> {
        let st = self.read_stream(&StreamBatchConfig::default()).await?;
        let (h64, _h128, _bytes) = crate::xxhash::hash_byte_stream_xxh3(st, 0).await?;
        Ok(h64)
    }

    /// Streams resource bytes via `read_stream` and computes the 128-bit XXH3 digest (`seed = 0`).
    async fn xxh3_128(&self) -> Result<u128> {
        let st = self.read_stream(&StreamBatchConfig::default()).await?;
        let (_h64, h128, _bytes) = crate::xxhash::hash_byte_stream_xxh3(st, 0).await?;
        Ok(h128)
    }

    /// Builds `< 65 KB` [`Headers`] metadata for this resource (`content-type`, `content-encoding`,
    /// `yggdryl.uri`, `yggdryl.scheme`, `yggdryl.media_type`), overridden by HTTP URIs to enrich
    /// via an optimistic `HEAD` request.
    async fn headers(&self) -> Result<Headers> {
        let mut hdrs = Headers::new();
        let media = self.media_type();
        hdrs.set_media_type(&media);
        hdrs.insert(crate::http::header_keys::META_URI, self.canonical_string());
        hdrs.insert(crate::http::header_keys::META_SCHEME, self.scheme());
        hdrs.insert(
            crate::http::header_keys::META_MEDIA_TYPE,
            media.encoding.as_str(),
        );
        hdrs.compact_to_max_bytes(MAX_METADATA_BYTES);
        Ok(hdrs)
    }
}

impl Clone for Box<dyn BaseURI> {
    fn clone(&self) -> Self {
        self.clone_box()
    }
}

/// Low-level RFC 3986 URI structure used as building block and fallback variant in `URI`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RawUri {
    /// Normalized lowercase URI scheme.
    pub scheme: String,
    /// Optional authority (`//userinfo@host:port`).
    pub authority: Option<Authority>,
    /// Path component.
    pub path: String,
    /// Ordered list of decoded `(key, value)` query arguments.
    pub query: Vec<(String, String)>,
    /// Optional `#fragment`.
    pub fragment: Option<String>,
}

impl RawUri {
    /// Constructs a new `RawUri` with scheme and path.
    pub fn new(scheme: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            scheme: scheme.into().to_ascii_lowercase(),
            authority: None,
            path: path.into(),
            query: Vec::new(),
            fragment: None,
        }
    }

    /// Infallible builder attaching an `Authority`.
    pub fn with_authority_value(mut self, authority: Authority) -> Self {
        self.authority = Some(authority);
        self
    }

    /// Infallible builder appending a query parameter `(key, value)`.
    pub fn with_query_value(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.query.push((key.into(), value.into()));
        self
    }

    /// Infallible builder attaching a fragment (`#fragment`).
    pub fn with_fragment_value(mut self, fragment: impl Into<String>) -> Self {
        self.fragment = Some(fragment.into());
        self
    }

    /// Parses any RFC 3986 URI string.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(Error::Config("empty URI".to_string()));
        }

        let (scheme_raw, after_scheme) = trimmed
            .split_once(':')
            .ok_or_else(|| Error::Config(format!("missing scheme in URI: '{trimmed}'")))?;

        if !is_valid_scheme(scheme_raw) {
            return Err(Error::Config(format!(
                "invalid URI scheme '{scheme_raw}' in '{trimmed}'"
            )));
        }
        let scheme = scheme_raw.to_ascii_lowercase();

        let (before_frag, fragment) = match after_scheme.split_once('#') {
            Some((left, frag)) => (left, Some(percent_decode(frag)?)),
            None => (after_scheme, None),
        };

        let (hier_part, query_raw) = if matches!(scheme.as_str(), "urn" | "lrn" | "mrn") {
            (before_frag, None)
        } else {
            match before_frag.split_once('?') {
                Some((left, q)) => (left, Some(q)),
                None => (before_frag, None),
            }
        };

        let (authority, path) = if let Some(after_slashes) = hier_part.strip_prefix("//") {
            match after_slashes.find('/') {
                Some(idx) => {
                    let auth_raw = &after_slashes[..idx];
                    let path_part = &after_slashes[idx..];
                    let authority = if auth_raw.is_empty() {
                        Some(Authority::new("", None))
                    } else {
                        Some(Authority::parse(auth_raw)?)
                    };
                    (authority, path_part.to_string())
                }
                None => {
                    let authority = if after_slashes.is_empty() {
                        Some(Authority::new("", None))
                    } else {
                        Some(Authority::parse(after_slashes)?)
                    };
                    (authority, String::new())
                }
            }
        } else {
            (None, hier_part.to_string())
        };

        let query = match query_raw {
            Some(q) if !q.is_empty() => parse_query_pairs(q)?,
            _ => Vec::new(),
        };

        Ok(Self {
            scheme,
            authority,
            path,
            query,
            fragment,
        })
    }

    /// Joins a path segment cleanly onto `path`.
    pub fn join_path(&self, segment: &str) -> Self {
        let mut cloned = self.clone();
        let base = cloned.path.trim_end_matches('/');
        let add = segment.trim_start_matches('/');
        cloned.path = if base.is_empty() {
            format!("/{add}")
        } else if add.is_empty() {
            base.to_string()
        } else {
            format!("{base}/{add}")
        };
        cloned
    }

    /// Returns the raw query string preserving insertion order.
    pub fn encoded_query(&self) -> String {
        self.query
            .iter()
            .map(|(k, v)| {
                format!(
                    "{}={}",
                    percent_encode_component(k),
                    percent_encode_component(v)
                )
            })
            .collect::<Vec<_>>()
            .join("&")
    }
}

#[async_trait]
impl BaseURI for RawUri {
    fn scheme_kind(&self) -> Scheme {
        Scheme::parse(&self.scheme).unwrap_or_else(|_| Scheme::Custom(self.scheme.clone()))
    }

    fn scheme(&self) -> &str {
        &self.scheme
    }

    fn authority(&self) -> Option<&Authority> {
        self.authority.as_ref()
    }

    fn path(&self) -> &str {
        &self.path
    }

    fn query(&self) -> &[(String, String)] {
        &self.query
    }

    fn fragment(&self) -> Option<&str> {
        self.fragment.as_deref()
    }

    fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        self.scheme = scheme.as_str().to_string();
        Ok(())
    }

    fn set_authority(&mut self, authority: Option<Authority>) -> Result<()> {
        self.authority = authority;
        Ok(())
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        self.path = path.to_string();
        Ok(())
    }

    fn set_query(&mut self, query: Vec<(String, String)>) -> Result<()> {
        self.query = query;
        Ok(())
    }

    fn set_fragment(&mut self, fragment: Option<&str>) -> Result<()> {
        self.fragment = fragment.map(ToString::to_string);
        Ok(())
    }

    fn clone_box(&self) -> Box<dyn BaseURI> {
        Box::new(self.clone())
    }

    fn to_uri(&self) -> Result<URI> {
        Ok(URI::Raw(self.clone()))
    }

    async fn create(&self) -> Result<bool> {
        Ok(false)
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        Err(Error::Unsupported(format!(
            "raw URI scheme '{}' does not support direct byte reads",
            self.scheme
        )))
    }

    async fn write_bytes(&self, _data: &[u8]) -> Result<()> {
        Err(Error::Unsupported(format!(
            "raw URI scheme '{}' does not support direct byte writes",
            self.scheme
        )))
    }

    async fn exists(&self) -> Result<bool> {
        Ok(false)
    }

    async fn delete(&self) -> Result<bool> {
        Ok(false)
    }
}

impl fmt::Display for RawUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:", self.scheme)?;
        if let Some(auth) = &self.authority {
            write!(f, "//{auth}")?;
        }
        write!(f, "{}", self.path)?;
        if !self.query.is_empty() {
            write!(f, "?{}", self.encoded_query())?;
        }
        if let Some(frag) = &self.fragment {
            write!(f, "#{}", percent_encode_fragment(frag))?;
        }
        Ok(())
    }
}

impl FromStr for RawUri {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

/// Generic adaptive `URI` enum unifying `URL` (locators) and `URN` (names),
/// redirecting via `Scheme::redirect_uri` to specialized implementations:
/// - `URI::Url(URL)` -> `Lrl` (Disk), `Mrl` (RAM), `Arl` (AWS), `HttpUri` (HTTP/WS/HF)
/// - `URI::Urn(URN)` -> `Lrn` (Disk name), `Mrn` (RAM name), `Arn` (AWS ARN), `RfcUrn` (RFC 8141)
/// - `URI::Raw(RawUri)` -> arbitrary RFC 3986 fallback
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum URI {
    /// Any concrete locator (`Lrl`, `Mrl`, `Arl`, `HttpUri`).
    Url(URL),
    /// Any logical resource name (`Lrn`, `Mrn`, `Arn`, `RfcUrn`).
    Urn(URN),
    /// Fallback arbitrary RFC 3986 URI.
    Raw(RawUri),
}

impl URI {
    /// Parses any string by delegating to the central `Scheme::redirect_uri` dispatcher.
    pub fn parse(raw: &str) -> Result<Self> {
        Scheme::redirect_uri(raw)
    }

    /// Evaluates a full URI pattern containing inline glob wildcards (`*`, `**`, `?`, `[...]`, `{a,b}`),
    /// returning a lazy async `UriStream` across Disk, RAM, or AWS S3.
    pub async fn glob_pattern(pattern_uri: &str) -> Result<UriStream> {
        ops::glob_uri_pattern(pattern_uri).await
    }

    /// Creates a disk-backed `URI::Url(URL::Lrl(...))` from a filesystem `Path`.
    pub fn from_local_path(path: &Path) -> Self {
        Self::Url(URL::from_local_path(path))
    }

    /// Creates a RAM-backed `URI::Url(URL::Mrl(...))` in `namespace` at `path`.
    pub fn from_mem(namespace: &str, path: &str) -> Result<Self> {
        Ok(Self::Url(URL::from_mem(namespace, path)?))
    }

    /// Returns `true` if this `URI` wraps a `URL`.
    pub fn is_url(&self) -> bool {
        matches!(self, Self::Url(_))
    }

    /// Returns `true` if this `URI` wraps a `URN`.
    pub fn is_urn(&self) -> bool {
        matches!(self, Self::Urn(_))
    }

    /// Borrows the inner `URL` if this is `URI::Url`.
    pub fn as_url(&self) -> Option<&URL> {
        match self {
            Self::Url(u) => Some(u),
            _ => None,
        }
    }

    /// Borrows the inner `URN` if this is `URI::Urn`.
    pub fn as_urn(&self) -> Option<&URN> {
        match self {
            Self::Urn(n) => Some(n),
            _ => None,
        }
    }

    /// Consumes `self` and converts/resolves it into a concrete `URL`.
    pub fn into_url(self) -> Result<URL> {
        match self {
            Self::Url(u) => Ok(u),
            Self::Urn(n) => n.resolve_url(),
            Self::Raw(r) => URL::parse(&r.to_string()),
        }
    }

    /// Consumes `self` and converts it into a logical `URN`.
    pub fn into_urn(self) -> Result<URN> {
        match self {
            Self::Urn(n) => Ok(n),
            Self::Url(u) => u.to_urn(),
            Self::Raw(r) => URN::parse(&r.to_string()),
        }
    }

    /// Projects this `URI` into a specialized disk `Lri` if it addresses a local disk resource (`Lrl` or `Lrn`).
    pub fn as_lri(&self) -> Option<Lri> {
        match self {
            Self::Url(URL::Lrl(l)) => Some(Lri::Lrl(l.clone())),
            Self::Urn(URN::Lrn(n)) => Some(Lri::Lrn(n.clone())),
            _ => None,
        }
    }

    /// Projects this `URI` into a specialized RAM `Mri` if it addresses a memory resource (`Mrl` or `Mrn`).
    pub fn as_mri(&self) -> Option<Mri> {
        match self {
            Self::Url(URL::Mrl(l)) => Some(Mri::Mrl(l.clone())),
            Self::Urn(URN::Mrn(n)) => Some(Mri::Mrn(n.clone())),
            _ => None,
        }
    }

    /// Projects this `URI` into a specialized AWS `Ari` if it addresses an AWS resource (`Arl` or `Arn`).
    pub fn as_ari(&self) -> Option<Ari> {
        match self {
            Self::Url(URL::Arl(l)) => Some(Ari::Arl(l.clone())),
            Self::Urn(URN::Arn(a)) => Some(Ari::Arn(a.clone())),
            _ => None,
        }
    }

    /// Borrows the inner `HttpUri` if this is `URI::Url(URL::Http(_))`.
    pub fn as_http(&self) -> Option<&HttpUri> {
        match self {
            Self::Url(URL::Http(h)) => Some(h),
            _ => None,
        }
    }

    /// Borrows the inner `IcebergUri` if this is `URI::Url(URL::Iceberg(_))`.
    pub fn as_iceberg(&self) -> Option<&IcebergUri> {
        match self {
            Self::Url(URL::Iceberg(i)) => Some(i),
            _ => None,
        }
    }
}

#[async_trait]
impl BaseURI for URI {
    fn scheme_kind(&self) -> Scheme {
        match self {
            Self::Url(v) => v.scheme_kind(),
            Self::Urn(v) => v.scheme_kind(),
            Self::Raw(v) => v.scheme_kind(),
        }
    }

    fn scheme(&self) -> &str {
        match self {
            Self::Url(v) => v.scheme(),
            Self::Urn(v) => v.scheme(),
            Self::Raw(v) => v.scheme(),
        }
    }

    fn authority(&self) -> Option<&Authority> {
        match self {
            Self::Url(v) => v.authority(),
            Self::Urn(v) => v.authority(),
            Self::Raw(v) => v.authority(),
        }
    }

    fn path(&self) -> &str {
        match self {
            Self::Url(v) => v.path(),
            Self::Urn(v) => v.path(),
            Self::Raw(v) => v.path(),
        }
    }

    fn query(&self) -> &[(String, String)] {
        match self {
            Self::Url(v) => v.query(),
            Self::Urn(v) => v.query(),
            Self::Raw(v) => v.query(),
        }
    }

    fn fragment(&self) -> Option<&str> {
        match self {
            Self::Url(v) => v.fragment(),
            Self::Urn(v) => v.fragment(),
            Self::Raw(v) => v.fragment(),
        }
    }

    fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        match self {
            Self::Url(v) => v.set_scheme(scheme),
            Self::Urn(v) => v.set_scheme(scheme),
            Self::Raw(v) => v.set_scheme(scheme),
        }
    }

    fn set_authority(&mut self, authority: Option<Authority>) -> Result<()> {
        match self {
            Self::Url(v) => v.set_authority(authority),
            Self::Urn(v) => v.set_authority(authority),
            Self::Raw(v) => v.set_authority(authority),
        }
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        match self {
            Self::Url(v) => v.set_path(path),
            Self::Urn(v) => v.set_path(path),
            Self::Raw(v) => v.set_path(path),
        }
    }

    fn set_query(&mut self, query: Vec<(String, String)>) -> Result<()> {
        match self {
            Self::Url(v) => v.set_query(query),
            Self::Urn(v) => v.set_query(query),
            Self::Raw(v) => v.set_query(query),
        }
    }

    fn set_fragment(&mut self, fragment: Option<&str>) -> Result<()> {
        match self {
            Self::Url(v) => v.set_fragment(fragment),
            Self::Urn(v) => v.set_fragment(fragment),
            Self::Raw(v) => v.set_fragment(fragment),
        }
    }

    fn clone_box(&self) -> Box<dyn BaseURI> {
        Box::new(self.clone())
    }

    fn to_uri(&self) -> Result<URI> {
        Ok(self.clone())
    }

    fn to_url(&self) -> Result<URL> {
        self.clone().into_url()
    }

    fn to_urn(&self) -> Result<URN> {
        self.clone().into_urn()
    }

    fn canonical_string(&self) -> String {
        match self {
            Self::Url(v) => v.canonical_string(),
            Self::Urn(v) => v.canonical_string(),
            Self::Raw(v) => v.canonical_string(),
        }
    }

    fn to_cache_subpath(&self) -> PathBuf {
        match self {
            Self::Url(v) => v.to_cache_subpath(),
            Self::Urn(v) => v.to_cache_subpath(),
            Self::Raw(v) => v.to_cache_subpath(),
        }
    }

    async fn create(&self) -> Result<bool> {
        match self {
            Self::Url(v) => v.create().await,
            Self::Urn(v) => v.create().await,
            Self::Raw(v) => v.create().await,
        }
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        match self {
            Self::Url(v) => v.read_bytes().await,
            Self::Urn(v) => v.read_bytes().await,
            Self::Raw(v) => v.read_bytes().await,
        }
    }

    async fn read_mmap(&self) -> Result<MappedBytes> {
        match self {
            Self::Url(v) => v.read_mmap().await,
            Self::Urn(v) => v.read_mmap().await,
            Self::Raw(v) => v.read_mmap().await,
        }
    }

    async fn read_stream(&self, config: &StreamBatchConfig) -> Result<ByteStream> {
        match self {
            Self::Url(v) => v.read_stream(config).await,
            Self::Urn(v) => v.read_stream(config).await,
            Self::Raw(v) => v.read_stream(config).await,
        }
    }

    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        match self {
            Self::Url(v) => v.write_bytes(data).await,
            Self::Urn(v) => v.write_bytes(data).await,
            Self::Raw(v) => v.write_bytes(data).await,
        }
    }

    async fn write_stream(&self, stream: ByteStream, config: &StreamBatchConfig) -> Result<u64> {
        match self {
            Self::Url(v) => v.write_stream(stream, config).await,
            Self::Urn(v) => v.write_stream(stream, config).await,
            Self::Raw(v) => v.write_stream(stream, config).await,
        }
    }

    async fn exists(&self) -> Result<bool> {
        match self {
            Self::Url(v) => v.exists().await,
            Self::Urn(v) => v.exists().await,
            Self::Raw(v) => v.exists().await,
        }
    }

    async fn ls(&self, recursive: bool) -> Result<UriStream> {
        match self {
            Self::Url(v) => v.ls(recursive).await,
            Self::Urn(v) => v.ls(recursive).await,
            Self::Raw(v) => v.ls(recursive).await,
        }
    }

    async fn glob(&self, pattern: &str) -> Result<UriStream> {
        match self {
            Self::Url(v) => v.glob(pattern).await,
            Self::Urn(v) => v.glob(pattern).await,
            Self::Raw(v) => v.glob(pattern).await,
        }
    }

    async fn delete(&self) -> Result<bool> {
        match self {
            Self::Url(v) => v.delete().await,
            Self::Urn(v) => v.delete().await,
            Self::Raw(v) => v.delete().await,
        }
    }

    async fn read_text(&self) -> Result<String> {
        match self {
            Self::Url(v) => v.read_text().await,
            Self::Urn(v) => v.read_text().await,
            Self::Raw(v) => v.read_text().await,
        }
    }

    async fn read_text_or_default(&self) -> Result<String> {
        match self {
            Self::Url(v) => v.read_text_or_default().await,
            Self::Urn(v) => v.read_text_or_default().await,
            Self::Raw(v) => v.read_text_or_default().await,
        }
    }

    async fn read_bytes_or_default(&self) -> Result<Vec<u8>> {
        match self {
            Self::Url(v) => v.read_bytes_or_default().await,
            Self::Urn(v) => v.read_bytes_or_default().await,
            Self::Raw(v) => v.read_bytes_or_default().await,
        }
    }

    async fn xxh3_64(&self) -> Result<u64> {
        match self {
            Self::Url(v) => v.xxh3_64().await,
            Self::Urn(v) => v.xxh3_64().await,
            Self::Raw(v) => v.xxh3_64().await,
        }
    }

    async fn xxh3_128(&self) -> Result<u128> {
        match self {
            Self::Url(v) => v.xxh3_128().await,
            Self::Urn(v) => v.xxh3_128().await,
            Self::Raw(v) => v.xxh3_128().await,
        }
    }

    async fn headers(&self) -> Result<Headers> {
        match self {
            Self::Url(URL::Http(v)) => v.headers().await,
            Self::Url(URL::Lrl(v)) => v.headers().await,
            Self::Url(URL::Mrl(v)) => v.headers().await,
            Self::Url(URL::Arl(v)) => v.headers().await,
            Self::Url(URL::Iceberg(v)) => v.headers().await,
            Self::Urn(v) => v.headers().await,
            Self::Raw(v) => v.headers().await,
        }
    }
}

impl fmt::Display for URI {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url(v) => write!(f, "{v}"),
            Self::Urn(v) => write!(f, "{v}"),
            Self::Raw(v) => write!(f, "{v}"),
        }
    }
}

impl FromStr for URI {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl Serialize for URI {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for URI {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        URI::parse(&s).map_err(serde::de::Error::custom)
    }
}

// -----------------------------------------------------------------------------
// Interop `From` / `TryFrom` implementations across URI, URL, URN & specialists
// -----------------------------------------------------------------------------

impl From<URL> for URI {
    fn from(v: URL) -> Self {
        Self::Url(v)
    }
}
impl From<URN> for URI {
    fn from(v: URN) -> Self {
        Self::Urn(v)
    }
}
impl From<Lri> for URI {
    fn from(v: Lri) -> Self {
        match v {
            Lri::Lrl(l) => Self::Url(URL::Lrl(l)),
            Lri::Lrn(n) => Self::Urn(URN::Lrn(n)),
        }
    }
}
impl From<Lrl> for URI {
    fn from(v: Lrl) -> Self {
        Self::Url(URL::Lrl(v))
    }
}
impl From<Lrn> for URI {
    fn from(v: Lrn) -> Self {
        Self::Urn(URN::Lrn(v))
    }
}
impl From<Mri> for URI {
    fn from(v: Mri) -> Self {
        match v {
            Mri::Mrl(l) => Self::Url(URL::Mrl(l)),
            Mri::Mrn(n) => Self::Urn(URN::Mrn(n)),
        }
    }
}
impl From<Mrl> for URI {
    fn from(v: Mrl) -> Self {
        Self::Url(URL::Mrl(v))
    }
}
impl From<Mrn> for URI {
    fn from(v: Mrn) -> Self {
        Self::Urn(URN::Mrn(v))
    }
}
impl From<Ari> for URI {
    fn from(v: Ari) -> Self {
        match v {
            Ari::Arl(l) => Self::Url(URL::Arl(l)),
            Ari::Arn(a) => Self::Urn(URN::Arn(a)),
        }
    }
}
impl From<Arn> for URI {
    fn from(v: Arn) -> Self {
        Self::Urn(URN::Arn(v))
    }
}
impl From<Arl> for URI {
    fn from(v: Arl) -> Self {
        Self::Url(URL::Arl(v))
    }
}
impl From<HttpUri> for URI {
    fn from(v: HttpUri) -> Self {
        Self::Url(URL::Http(v))
    }
}
impl From<RfcUrn> for URI {
    fn from(v: RfcUrn) -> Self {
        Self::Urn(URN::Rfc(v))
    }
}
impl From<RawUri> for URI {
    fn from(v: RawUri) -> Self {
        Self::Raw(v)
    }
}

impl TryFrom<URI> for Lri {
    type Error = Error;

    fn try_from(v: URI) -> Result<Self> {
        v.as_lri()
            .ok_or_else(|| Error::Config(format!("URI '{v}' is not a local disk LRI")))
    }
}
impl TryFrom<URI> for Lrl {
    type Error = Error;

    fn try_from(v: URI) -> Result<Self> {
        match v {
            URI::Url(URL::Lrl(l)) => Ok(l),
            URI::Urn(URN::Lrn(n)) => Ok(n.to_lrl()),
            other => Err(Error::Config(format!(
                "URI '{other}' cannot be converted to disk LRL"
            ))),
        }
    }
}
impl TryFrom<URI> for Lrn {
    type Error = Error;

    fn try_from(v: URI) -> Result<Self> {
        match v {
            URI::Urn(URN::Lrn(n)) => Ok(n),
            URI::Url(URL::Lrl(l)) => l.to_lrn(),
            other => Err(Error::Config(format!(
                "URI '{other}' cannot be converted to disk LRN"
            ))),
        }
    }
}
impl TryFrom<URI> for Mri {
    type Error = Error;

    fn try_from(v: URI) -> Result<Self> {
        v.as_mri()
            .ok_or_else(|| Error::Config(format!("URI '{v}' is not a memory MRI")))
    }
}
impl TryFrom<URI> for Mrl {
    type Error = Error;

    fn try_from(v: URI) -> Result<Self> {
        match v {
            URI::Url(URL::Mrl(l)) => Ok(l),
            URI::Urn(URN::Mrn(n)) => Ok(n.to_mrl()),
            other => Err(Error::Config(format!(
                "URI '{other}' cannot be converted to memory MRL"
            ))),
        }
    }
}
impl TryFrom<URI> for Mrn {
    type Error = Error;

    fn try_from(v: URI) -> Result<Self> {
        match v {
            URI::Urn(URN::Mrn(n)) => Ok(n),
            URI::Url(URL::Mrl(l)) => l.to_mrn(),
            other => Err(Error::Config(format!(
                "URI '{other}' cannot be converted to memory MRN"
            ))),
        }
    }
}
impl TryFrom<URI> for Ari {
    type Error = Error;

    fn try_from(v: URI) -> Result<Self> {
        v.as_ari()
            .ok_or_else(|| Error::Config(format!("URI '{v}' is not an AWS ARI")))
    }
}
impl TryFrom<URI> for Arl {
    type Error = Error;

    fn try_from(v: URI) -> Result<Self> {
        match v {
            URI::Url(URL::Arl(l)) => Ok(l),
            URI::Urn(URN::Arn(a)) => match a.resolve_url()? {
                URL::Arl(l) => Ok(l),
                _ => Err(Error::Config(format!("ARN '{a}' did not resolve to ARL"))),
            },
            other => Err(Error::Config(format!(
                "URI '{other}' cannot be converted to AWS ARL"
            ))),
        }
    }
}
impl TryFrom<URI> for Arn {
    type Error = Error;

    fn try_from(v: URI) -> Result<Self> {
        match v {
            URI::Urn(URN::Arn(a)) => Ok(a),
            URI::Url(URL::Arl(l)) => l.to_arn(),
            other => Err(Error::Config(format!(
                "URI '{other}' cannot be converted to AWS ARN"
            ))),
        }
    }
}
impl TryFrom<URI> for HttpUri {
    type Error = Error;

    fn try_from(v: URI) -> Result<Self> {
        match v {
            URI::Url(URL::Http(h)) => Ok(h),
            URI::Urn(URN::Rfc(r)) => match r.resolve_url()? {
                URL::Http(h) => Ok(h),
                _ => Err(Error::Config(format!("URN '{r}' did not resolve to HttpUri"))),
            },
            other => Err(Error::Config(format!(
                "URI '{other}' cannot be converted to HttpUri"
            ))),
        }
    }
}

impl From<IcebergUri> for URI {
    fn from(v: IcebergUri) -> Self {
        Self::Url(URL::Iceberg(v))
    }
}

impl TryFrom<URI> for IcebergUri {
    type Error = Error;

    fn try_from(v: URI) -> Result<Self> {
        match v {
            URI::Url(URL::Iceberg(i)) => Ok(i),
            URI::Urn(URN::Rfc(r)) => match r.resolve_url()? {
                URL::Iceberg(i) => Ok(i),
                _ => Err(Error::Config(format!("URN '{r}' did not resolve to IcebergUri"))),
            },
            other => Err(Error::Config(format!(
                "URI '{other}' cannot be converted to IcebergUri"
            ))),
        }
    }
}

impl TryFrom<&str> for URI {
    type Error = Error;

    fn try_from(raw: &str) -> Result<Self> {
        Self::parse(raw)
    }
}

impl TryFrom<&String> for URI {
    type Error = Error;

    fn try_from(raw: &String) -> Result<Self> {
        Self::parse(raw)
    }
}

impl TryFrom<String> for URI {
    type Error = Error;

    fn try_from(raw: String) -> Result<Self> {
        Self::parse(&raw)
    }
}

// -----------------------------------------------------------------------------
// Shared cross-platform normalization & percent-encoding utilities
// -----------------------------------------------------------------------------

/// Detects native Windows (`C:\...`, `C:/...`, `\\server\share`, `\\?\C:\...`)
/// or Unix/POSIX (`/path`, `./path`, `../path`, `.\path`, `..\path`) local paths.
pub(crate) fn is_native_local_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    let win_drive = bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/');
    win_drive
        || s.starts_with(r"\\")
        || s.starts_with('/')
        || s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with(r".\")
        || s.starts_with(r"..\")
}

/// Validates RFC 3986 scheme syntax: `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`.
pub(crate) fn is_valid_scheme(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Normalizes a slash-separated path into canonical percent-encoded `/seg1/seg2[/]`,
/// deduplicating slashes, resolving `.` and `..` segments, preserving intentional trailing `/`,
/// and canonicalizing Windows drive letters (`c:` -> `C:`).
pub(crate) fn encode_canonical_segments(slashed: &str, preserve_windows_drive: bool) -> String {
    ops::normalize_slash_path(slashed, true, preserve_windows_drive, true, true)
}

/// Collapses `.` and `..` segments without popping past a root or Windows drive letter.
pub(crate) fn normalize_dot_segments(
    segments: Vec<&str>,
    preserve_windows_drive: bool,
) -> Vec<String> {
    let mut stack: Vec<String> = Vec::with_capacity(segments.len());
    for seg in segments {
        match seg {
            "." => {}
            ".." => {
                let can_pop = match stack.last() {
                    Some(last)
                        if preserve_windows_drive
                            && stack.len() == 1
                            && is_windows_drive_segment(last) =>
                    {
                        false
                    }
                    Some(_) => true,
                    None => false,
                };
                if can_pop {
                    stack.pop();
                }
            }
            other => stack.push(other.to_string()),
        }
    }
    stack
}

fn is_windows_drive_segment(seg: &str) -> bool {
    let b = seg.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// Parses `a=1&b=2` into decoded `(key, value)` pairs.
pub(crate) fn parse_query_pairs(query: &str) -> Result<Vec<(String, String)>> {
    let mut pairs = Vec::new();
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = match part.split_once('=') {
            Some((k, v)) => (k, v),
            None => (part, ""),
        };
        pairs.push((percent_decode(k)?, percent_decode(v)?));
    }
    Ok(pairs)
}

/// RFC 3986 unreserved percent-encoding for query keys, values, fragments, and userinfo.
pub fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        if is_unreserved(*byte) {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

/// Percent-encodes a single URI path segment.
pub fn percent_encode_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        if is_unreserved(*byte)
            || matches!(
                *byte,
                b'@' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'='
            )
        {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

/// RFC 3986 §3.5 percent-encoding for `#fragment` (`*( pchar / "/" / "?" )`),
/// preserving `/`, `?`, `:`, `@`, and sub-delims unescaped so `.zip#dir/file.parquet`
/// renders cleanly while escaping spaces, `#`, `%`, control characters, and non-ASCII bytes.
pub fn percent_encode_fragment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        if is_unreserved(*byte)
            || matches!(
                *byte,
                b'/' | b'?' | b':' | b'@' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*'
                    | b'+' | b',' | b';' | b'='
            )
        {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

/// Permissively decodes `%XX` sequences into UTF-8 text.
/// Literal `%` characters not followed by two valid hex digits (e.g. `model_50%_q4.gguf`)
/// are safely preserved rather than failing strictly.
pub fn percent_decode(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (from_hex_opt(bytes[i + 1]), from_hex_opt(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    Ok(String::from_utf8(out)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn from_hex_opt(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Sanitizes an arbitrary identifier segment into a safe cross-platform path component.
pub(crate) fn sanitize_path_segment(input: &str) -> String {
    let cleaned: String = input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "_".to_string()
    } else {
        cleaned
    }
}
