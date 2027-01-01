//! Dedicated Local Disk Resource Identifiers (`Lri`, `Lrl`, `Lrn`) with transparent
//! cross-platform (Windows, Linux, macOS) percent-encoded URL normalization,
//! multi-scheme aliases (`file://`, `local://`, `fs://`), and atomic Disk byte I/O.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use memmap2::Mmap;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::{Error, Result};
use crate::uri::{
    Authority, BaseURI, BaseURL, BaseURN, ByteStream, MappedBytes, RawUri, Scheme,
    StreamBatchConfig, URI, URL, URN, encode_canonical_segments, is_native_local_path,
    normalize_dot_segments, percent_decode, sanitize_path_segment,
};

/// **LRL** — Dedicated Disk Local Resource Locator addressing bytes on the local filesystem.
///
/// Supports `file://`, `local://`, `fs://` (via `Scheme::Local`), Windows drives (`C:\...`,
/// `\\?\C:\...`), UNC paths (`\\server\share\...`), POSIX paths (`/var/...`), and
/// percent-encoded URLs (`%20`, `%3A`, UTF-8), normalizing all equivalent representations
/// into the **exact same canonical `Lrl` value** across Windows, Linux, and macOS.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Lrl {
    inner: RawUri,
}

impl Lrl {
    /// Creates a canonically normalized disk-backed `Lrl` (`file://...`) from any Windows or POSIX `Path`.
    pub fn from_path(path: &Path) -> Self {
        let raw = path.to_string_lossy();
        Self::from_native_disk_str(&raw)
    }

    /// Alias for `Lrl::from_path` (preserves ergonomic `Lrl::disk(path)` construction).
    pub fn disk(path: &Path) -> Self {
        Self::from_path(path)
    }

    /// Parses any `file://`, `local://`, `fs://`, Windows path (`C:\...`, `\\server\share\...`,
    /// `\\?\C:\...`), POSIX path (`/var/...`, `./rel/...`), or bare relative path (`models/a.gguf`)
    /// into a canonically normalized `Lrl`.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(Error::Config("empty LRL".to_string()));
        }

        if is_native_local_path(trimmed) || !trimmed.contains(':') {
            return Ok(Self::from_native_disk_str(trimmed));
        }

        let uri = match RawUri::parse(trimmed) {
            Ok(u) => u,
            Err(_) if trimmed.contains('\\') || trimmed.contains('/') => {
                return Ok(Self::from_native_disk_str(trimmed));
            }
            Err(e) => return Err(e),
        };
        let scheme = Scheme::parse(&uri.scheme)?;
        if scheme != Scheme::Local {
            return Err(Error::Config(format!(
                "unsupported LRL scheme '{}' (expected file://, local://, fs://, or local disk path)",
                uri.scheme
            )));
        }

        Self::normalize_local_uri(uri)
    }

    /// Normalizes a native Windows or POSIX path string into a canonical `file://` `Lrl`.
    fn from_native_disk_str(raw: &str) -> Self {
        let mut s = raw.trim();
        // Strip Windows extended-length path prefix (`\\?\UNC\...` or `\\?\C:\...`).
        if let Some(rest) = s
            .strip_prefix(r"\\?\UNC\")
            .or_else(|| s.strip_prefix(r"\\?\unc\"))
        {
            let replaced = rest.replace('\\', "/");
            if let Some((host, tail)) = replaced.split_once('/') {
                let path = encode_canonical_segments(tail, false);
                return Self {
                    inner: RawUri::new("file", path)
                        .with_authority_value(Authority::new(host, None)),
                };
            }
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            s = rest;
        }

        // Handle Windows UNC network paths (`\\server\share\path`).
        if let Some(after_unc) = s.strip_prefix(r"\\") {
            let replaced = after_unc.replace('\\', "/");
            if let Some((host, tail)) = replaced.split_once('/') {
                let path = encode_canonical_segments(tail, false);
                return Self {
                    inner: RawUri::new("file", path)
                        .with_authority_value(Authority::new(host, None)),
                };
            }
        }

        let slashed = s.replace('\\', "/");
        let canonical_path = encode_canonical_segments(&slashed, true);
        Self {
            inner: RawUri::new("file", canonical_path)
                .with_authority_value(Authority::new("", None)),
        }
    }

    /// Normalizes any parsed `file:` / `local:` / `fs:` `RawUri` into one canonical `file://` `Lrl`.
    fn normalize_local_uri(uri: RawUri) -> Result<Self> {
        let host = uri
            .authority
            .as_ref()
            .map(|a| a.host.as_str())
            .unwrap_or("");
        // Treat `localhost` as empty authority per RFC 8089 so `file://localhost/a` == `file:///a`.
        let canonical_host = if host.eq_ignore_ascii_case("localhost") {
            ""
        } else {
            host
        };

        let decoded_path = percent_decode(&uri.path)?.replace('\\', "/");
        let canonical_path = encode_canonical_segments(&decoded_path, canonical_host.is_empty());

        let mut norm = RawUri::new("file", canonical_path)
            .with_authority_value(Authority::new(canonical_host, None));
        norm.query = uri.query;
        norm.fragment = uri.fragment;
        Ok(Self { inner: norm })
    }

    /// Returns a canonical POSIX-style path using `/` separators (identical on Windows, Linux, and macOS).
    /// Windows drive paths render as `C:/dir/file`, UNC paths as `//server/share/file`, Unix as `/dir/file`.
    pub fn to_posix_path(&self) -> Result<String> {
        let decoded = percent_decode(&self.inner.path)?;
        let host = self
            .inner
            .authority
            .as_ref()
            .map(|a| a.host.as_str())
            .unwrap_or("");

        if !host.is_empty() {
            return Ok(format!("//{host}{decoded}"));
        }

        if let Some(stripped) = strip_leading_slash_for_windows_drive(&decoded) {
            return Ok(stripped.to_string());
        }
        Ok(decoded)
    }

    /// Returns a Windows-formatted path using `\` separators (e.g. `C:\dir\file` or `\\server\share\file`).
    pub fn to_windows_path(&self) -> Result<String> {
        Ok(self.to_posix_path()?.replace('/', "\\"))
    }

    /// Converts this disk `Lrl` into a native OS `PathBuf`.
    pub fn to_path(&self) -> Result<PathBuf> {
        let posix = self.to_posix_path()?;
        if cfg!(windows) {
            Ok(PathBuf::from(posix.replace('/', "\\")))
        } else {
            Ok(PathBuf::from(posix))
        }
    }

    /// Returns the decoded file name component, if present.
    pub fn file_name(&self) -> Option<String> {
        let decoded = percent_decode(&self.inner.path).ok()?;
        decoded
            .rsplit('/')
            .find(|s| !s.is_empty())
            .map(ToString::to_string)
    }

    /// Returns the file extension (without leading `.`), if present.
    pub fn extension(&self) -> Option<String> {
        let name = self.file_name()?;
        let (_, ext) = name.rsplit_once('.')?;
        if ext.is_empty() {
            None
        } else {
            Some(ext.to_string())
        }
    }

    /// Returns the parent directory `Lrl`, if not already at root.
    pub fn parent(&self) -> Option<Self> {
        let decoded = percent_decode(&self.inner.path).ok()?;
        let trimmed = decoded.trim_end_matches('/');
        let (parent_part, _) = trimmed.rsplit_once('/')?;
        let mut cloned = self.clone();
        let _ = cloned.set_path(if parent_part.is_empty() { "/" } else { parent_part });
        Some(cloned)
    }

    /// Joins a child path segment onto this disk `Lrl`.
    pub fn join(&self, child: &str) -> Result<Self> {
        let mut cloned = self.clone();
        cloned.push_segment(child)?;
        Ok(cloned)
    }

    /// Converts this disk `Lrl` into a logical disk `Lrn` (`lrn:fs:<normalized-path>`).
    pub fn to_lrn(&self) -> Result<Lrn> {
        let posix = self.to_posix_path()?;
        let clean = posix.trim_start_matches('/');
        if clean.is_empty() {
            return Err(Error::Config(format!(
                "cannot derive LRN from root disk LRL '{self}'"
            )));
        }
        Lrn::new("fs", clean)
    }

    /// Converts this `Lrl` into an `Lri::Lrl`.
    pub fn to_lri(&self) -> Lri {
        Lri::Lrl(self.clone())
    }
}

#[async_trait]
impl BaseURI for Lrl {
    fn scheme_kind(&self) -> Scheme {
        Scheme::Local
    }

    fn scheme(&self) -> &str {
        &self.inner.scheme
    }

    fn authority(&self) -> Option<&Authority> {
        self.inner.authority.as_ref()
    }

    fn path(&self) -> &str {
        &self.inner.path
    }

    fn query(&self) -> &[(String, String)] {
        &self.inner.query
    }

    fn fragment(&self) -> Option<&str> {
        self.inner.fragment.as_deref()
    }

    fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        if scheme != Scheme::Local {
            return Err(Error::Config(format!(
                "LRL only supports local disk schemes (file/local/fs), not '{}'",
                scheme.as_str()
            )));
        }
        self.inner.scheme = "file".to_string();
        Ok(())
    }

    fn set_authority(&mut self, authority: Option<Authority>) -> Result<()> {
        let host = authority
            .map(|a| a.host)
            .filter(|h| !h.eq_ignore_ascii_case("localhost"))
            .unwrap_or_default();
        self.inner.authority = Some(Authority::new(host, None));
        Ok(())
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        let decoded = percent_decode(path)?.replace('\\', "/");
        let empty_host = self
            .inner
            .authority
            .as_ref()
            .map(|a| a.host.is_empty())
            .unwrap_or(true);
        self.inner.path = encode_canonical_segments(&decoded, empty_host);
        Ok(())
    }

    fn set_query(&mut self, query: Vec<(String, String)>) -> Result<()> {
        self.inner.query = query;
        Ok(())
    }

    fn set_fragment(&mut self, fragment: Option<&str>) -> Result<()> {
        self.inner.fragment = fragment.map(ToString::to_string);
        Ok(())
    }

    fn clone_box(&self) -> Box<dyn BaseURI> {
        Box::new(self.clone())
    }

    fn to_uri(&self) -> Result<URI> {
        Ok(URI::Url(URL::Lrl(self.clone())))
    }

    fn to_url(&self) -> Result<URL> {
        Ok(URL::Lrl(self.clone()))
    }

    fn to_urn(&self) -> Result<URN> {
        Ok(URN::Lrn(self.to_lrn()?))
    }

    async fn create(&self) -> Result<bool> {
        let path = self.to_path()?;
        if path.exists() {
            return Ok(false);
        }
        if self.inner.path.ends_with('/') {
            tokio::fs::create_dir_all(&path).await?;
            return Ok(true);
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent).await?;
            }
        }
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await
        {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(Error::Io(e)),
        }
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        let path = self.to_path()?;
        Ok(tokio::fs::read(&path).await?)
    }

    async fn read_mmap(&self) -> Result<MappedBytes> {
        let path = self.to_path()?;
        let file = std::fs::File::open(&path)?;
        let len = file.metadata()?.len();
        if len == 0 {
            return Ok(MappedBytes::Owned(Bytes::new()));
        }
        // SAFETY: Read-only mmap over a file whose writes use atomic temp-file + rename.
        let mmap = unsafe { Mmap::map(&file)? };
        Ok(MappedBytes::Mmap(Arc::new(mmap)))
    }

    async fn read_stream(&self, config: &StreamBatchConfig) -> Result<ByteStream> {
        let cfg = config.sanitized();
        if cfg.use_mmap {
            return Ok(self.read_mmap().await?.into_stream(&cfg));
        }
        let path = self.to_path()?;
        let file = tokio::fs::File::open(&path).await?;
        let batch = cfg.batch_bytes;
        Ok(Box::pin(stream::unfold(
            (file, vec![0u8; batch]),
            move |(mut f, mut buf)| async move {
                match f.read(&mut buf).await {
                    Ok(0) => None,
                    Ok(n) => Some((Ok(Bytes::copy_from_slice(&buf[..n])), (f, buf))),
                    Err(e) => Some((Err(Error::Io(e)), (f, buf))),
                }
            },
        )))
    }

    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        let path = self.to_path()?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
        let mut file = tokio::fs::File::create(&tmp).await?;
        file.write_all(data).await?;
        file.flush().await?;
        file.sync_all().await?;
        drop(file);
        if path.exists() {
            let _ = tokio::fs::remove_file(&path).await;
        }
        tokio::fs::rename(&tmp, &path).await?;
        Ok(())
    }

    async fn write_stream(&self, mut stream: ByteStream, config: &StreamBatchConfig) -> Result<u64> {
        let cfg = config.sanitized();
        let path = self.to_path()?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
        let mut file = tokio::fs::File::create(&tmp).await?;
        let mut total: u64 = 0;
        let mut batch_count: usize = 0;

        while let Some(chunk_res) = stream.next().await {
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(e) => {
                    drop(file);
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return Err(e);
                }
            };
            if let Err(e) = file.write_all(&chunk).await {
                drop(file);
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(Error::Io(e));
            }
            total += chunk.len() as u64;
            batch_count += 1;
            if batch_count.is_multiple_of(cfg.flush_every_batches) {
                file.flush().await?;
            }
        }
        file.flush().await?;
        file.sync_all().await?;
        drop(file);
        if path.exists() {
            let _ = tokio::fs::remove_file(&path).await;
        }
        tokio::fs::rename(&tmp, &path).await?;
        Ok(total)
    }

    async fn exists(&self) -> Result<bool> {
        Ok(self.to_path()?.exists())
    }

    async fn delete(&self) -> Result<bool> {
        let path = self.to_path()?;
        match tokio::fs::symlink_metadata(&path).await {
            Ok(meta) => {
                let res = if meta.is_dir() {
                    tokio::fs::remove_dir_all(&path).await
                } else {
                    tokio::fs::remove_file(&path).await
                };
                match res {
                    Ok(()) => Ok(true),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                    Err(e) => Err(Error::Io(e)),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(_) => Ok(false),
        }
    }
}

#[async_trait]
impl BaseURL for Lrl {}

impl fmt::Display for Lrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.inner)
    }
}

impl FromStr for Lrl {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl Serialize for Lrl {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Lrl {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Lrl::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// **LRN** — Dedicated Disk Local Resource Name (`lrn:<namespace>:<name>`),
/// location-independent logical disk identifier normalizing slashes and resolving
/// transparently to a persistent disk `Lrl` (`file:///...`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Lrn {
    /// Logical disk namespace (e.g. `"weights"`, `"cache"`, `"blobs"`).
    pub namespace: String,
    /// Normalized POSIX-style resource name within the namespace.
    pub name: String,
    full_path: String,
    /// Optional `#fragment`.
    pub fragment: Option<String>,
}

impl Lrn {
    /// Builds a cross-platform normalized disk `Lrn` (`lrn:<namespace>:<name>`).
    /// Permissively defaults an empty namespace to `"default"`.
    pub fn new(namespace: impl Into<String>, name: impl Into<String>) -> Result<Self> {
        let raw_ns = namespace.into().trim().to_ascii_lowercase();
        let namespace = if raw_ns.is_empty() {
            "default".to_string()
        } else {
            raw_ns
        };
        let clean_name = normalize_lrn_name(&name.into());

        if clean_name.is_empty() {
            return Err(Error::Config("LRN requires a non-empty name".to_string()));
        }
        let full_path = format!("{namespace}:{clean_name}");
        Ok(Self {
            namespace,
            name: clean_name,
            full_path,
            fragment: None,
        })
    }

    /// Convenience alias for `Lrn::new(namespace, name)` (explicit disk-backed constructor).
    pub fn disk(namespace: impl Into<String>, name: impl Into<String>) -> Result<Self> {
        Self::new(namespace, name)
    }

    /// Parses `lrn:<namespace>:<name>[#fragment]`, permissively accepting single-segment
    /// `lrn:<name>` (default namespace `"default"`) as well as `lrn:disk:<ns>:<name>` and `lrn:local:<ns>:<name>`.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let (scheme_part, rest) = trimmed
            .split_once(':')
            .ok_or_else(|| Error::Config(format!("LRN must start with 'lrn:': '{trimmed}'")))?;
        if Scheme::parse(scheme_part)? != Scheme::Lrn {
            return Err(Error::Config(format!(
                "LRN must start with 'lrn:': '{trimmed}'"
            )));
        }

        let (before_frag, fragment) = match rest.split_once('#') {
            Some((left, f)) => (left, Some(percent_decode(f)?)),
            None => (rest, None),
        };

        let (namespace, name) = match before_frag.split_once(':') {
            Some((first, tail)) => {
                if matches!(first.to_ascii_lowercase().as_str(), "disk" | "local" | "file") {
                    if let Some((ns, actual_name)) = tail.split_once(':') {
                        (ns, actual_name)
                    } else {
                        ("default", tail)
                    }
                } else {
                    (first, tail)
                }
            }
            None => ("default", before_frag),
        };

        let mut lrn = Self::new(namespace, percent_decode(name)?)?;
        lrn.fragment = fragment;
        Ok(lrn)
    }

    /// Resolves this logical disk `Lrn` into a concrete filesystem `Lrl` (`file:///...`).
    pub fn to_lrl(&self) -> Lrl {
        let mut base = dirs::data_local_dir()
            .or_else(dirs::cache_dir)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("yggdryl")
            .join("lrn")
            .join(sanitize_path_segment(&self.namespace));
        for seg in self.name.split('/').filter(|s| !s.is_empty()) {
            base.push(sanitize_path_segment(seg));
        }
        let mut lrl = Lrl::from_path(&base);
        if let Some(frag) = &self.fragment {
            let _ = lrl.set_fragment(Some(frag));
        }
        lrl
    }

    /// Converts this `Lrn` into an `Lri::Lrn`.
    pub fn to_lri(&self) -> Lri {
        Lri::Lrn(self.clone())
    }

    fn rebuild_full_path(&mut self) {
        self.full_path = format!("{}:{}", self.namespace, self.name);
    }
}

fn normalize_lrn_name(raw: &str) -> String {
    let slashed = raw.trim().replace('\\', "/");
    normalize_dot_segments(
        slashed.split('/').filter(|s| !s.is_empty()).collect(),
        false,
    )
    .join("/")
}

#[async_trait]
impl BaseURI for Lrn {
    fn scheme_kind(&self) -> Scheme {
        Scheme::Lrn
    }

    fn scheme(&self) -> &str {
        "lrn"
    }

    fn path(&self) -> &str {
        &self.full_path
    }

    fn fragment(&self) -> Option<&str> {
        self.fragment.as_deref()
    }

    fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        if scheme != Scheme::Lrn {
            return Err(Error::Config(format!(
                "LRN only supports scheme 'lrn', not '{}'",
                scheme.as_str()
            )));
        }
        Ok(())
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        let (ns, name) = path
            .split_once(':')
            .ok_or_else(|| Error::Config(format!("LRN path must be '<namespace>:<name>': '{path}'")))?;
        let rebuilt = Self::new(ns, percent_decode(name)?)?;
        self.namespace = rebuilt.namespace;
        self.name = rebuilt.name;
        self.full_path = rebuilt.full_path;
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
        Ok(URI::Urn(URN::Lrn(self.clone())))
    }

    fn to_url(&self) -> Result<URL> {
        self.resolve_url()
    }

    fn to_urn(&self) -> Result<URN> {
        Ok(URN::Lrn(self.clone()))
    }

    async fn create(&self) -> Result<bool> {
        self.to_lrl().create().await
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        self.to_lrl().read_bytes().await
    }

    async fn read_mmap(&self) -> Result<MappedBytes> {
        self.to_lrl().read_mmap().await
    }

    async fn read_stream(&self, config: &StreamBatchConfig) -> Result<ByteStream> {
        self.to_lrl().read_stream(config).await
    }

    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        self.to_lrl().write_bytes(data).await
    }

    async fn write_stream(&self, stream: ByteStream, config: &StreamBatchConfig) -> Result<u64> {
        self.to_lrl().write_stream(stream, config).await
    }

    async fn exists(&self) -> Result<bool> {
        self.to_lrl().exists().await
    }

    async fn delete(&self) -> Result<bool> {
        self.to_lrl().delete().await
    }
}

#[async_trait]
impl BaseURN for Lrn {
    fn namespace(&self) -> &str {
        &self.namespace
    }

    fn specific(&self) -> &str {
        &self.name
    }

    fn set_namespace(&mut self, ns: &str) -> Result<()> {
        let clean = ns.trim().to_ascii_lowercase();
        if clean.is_empty() {
            return Err(Error::Config("LRN namespace cannot be empty".to_string()));
        }
        self.namespace = clean;
        self.rebuild_full_path();
        Ok(())
    }

    fn set_specific(&mut self, specific: &str) -> Result<()> {
        let clean = normalize_lrn_name(specific);
        if clean.is_empty() {
            return Err(Error::Config("LRN name cannot be empty".to_string()));
        }
        self.name = clean;
        self.rebuild_full_path();
        Ok(())
    }

    fn resolve_url(&self) -> Result<URL> {
        Ok(URL::Lrl(self.to_lrl()))
    }
}

impl fmt::Display for Lrn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "lrn:{}", self.full_path)?;
        if let Some(frag) = &self.fragment {
            write!(f, "#{frag}")?;
        }
        Ok(())
    }
}

impl FromStr for Lrn {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl Serialize for Lrn {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Lrn {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Lrn::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// **LRI** — Dedicated Disk Local Resource Identifier unifying `Lrl` (`file://`/`local://`/`fs://`/OS paths)
/// and `Lrn` (`lrn:<namespace>:<name>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Lri {
    /// Concrete local disk locator (`file://...`).
    Lrl(Lrl),
    /// Logical local disk resource name (`lrn:...`).
    Lrn(Lrn),
}

impl Lri {
    /// Parses any local disk identifier (`lrn:...`, `file://...`, `local://...`, `fs://...`, or OS path).
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        match Scheme::detect(trimmed)? {
            Scheme::Lrn => Ok(Self::Lrn(Lrn::parse(trimmed)?)),
            Scheme::Local => Ok(Self::Lrl(Lrl::parse(trimmed)?)),
            other => Err(Error::Config(format!(
                "unsupported LRI scheme '{}' (expected file://, local://, fs://, lrn:..., or OS path)",
                other.as_str()
            ))),
        }
    }

    /// Materializes this `Lri` into a concrete disk `Lrl`.
    pub fn to_lrl(&self) -> Lrl {
        match self {
            Self::Lrl(l) => l.clone(),
            Self::Lrn(n) => n.to_lrl(),
        }
    }

    /// Converts this `Lri` into a logical disk `Lrn`.
    pub fn to_lrn(&self) -> Result<Lrn> {
        match self {
            Self::Lrl(l) => l.to_lrn(),
            Self::Lrn(n) => Ok(n.clone()),
        }
    }

    /// Materializes the native OS filesystem `PathBuf`.
    pub fn to_path(&self) -> Result<PathBuf> {
        self.to_lrl().to_path()
    }
}

#[async_trait]
impl BaseURI for Lri {
    fn scheme_kind(&self) -> Scheme {
        match self {
            Self::Lrl(l) => l.scheme_kind(),
            Self::Lrn(n) => n.scheme_kind(),
        }
    }

    fn scheme(&self) -> &str {
        match self {
            Self::Lrl(l) => l.scheme(),
            Self::Lrn(n) => n.scheme(),
        }
    }

    fn authority(&self) -> Option<&Authority> {
        match self {
            Self::Lrl(l) => l.authority(),
            Self::Lrn(n) => n.authority(),
        }
    }

    fn path(&self) -> &str {
        match self {
            Self::Lrl(l) => l.path(),
            Self::Lrn(n) => n.path(),
        }
    }

    fn query(&self) -> &[(String, String)] {
        match self {
            Self::Lrl(l) => l.query(),
            Self::Lrn(n) => n.query(),
        }
    }

    fn fragment(&self) -> Option<&str> {
        match self {
            Self::Lrl(l) => l.fragment(),
            Self::Lrn(n) => n.fragment(),
        }
    }

    fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        match self {
            Self::Lrl(l) => l.set_scheme(scheme),
            Self::Lrn(n) => n.set_scheme(scheme),
        }
    }

    fn set_authority(&mut self, authority: Option<Authority>) -> Result<()> {
        match self {
            Self::Lrl(l) => l.set_authority(authority),
            Self::Lrn(n) => n.set_authority(authority),
        }
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        match self {
            Self::Lrl(l) => l.set_path(path),
            Self::Lrn(n) => n.set_path(path),
        }
    }

    fn set_query(&mut self, query: Vec<(String, String)>) -> Result<()> {
        match self {
            Self::Lrl(l) => l.set_query(query),
            Self::Lrn(n) => n.set_query(query),
        }
    }

    fn set_fragment(&mut self, fragment: Option<&str>) -> Result<()> {
        match self {
            Self::Lrl(l) => l.set_fragment(fragment),
            Self::Lrn(n) => n.set_fragment(fragment),
        }
    }

    fn clone_box(&self) -> Box<dyn BaseURI> {
        Box::new(self.clone())
    }

    fn to_uri(&self) -> Result<URI> {
        Ok(URI::from(self.clone()))
    }

    fn to_url(&self) -> Result<URL> {
        Ok(URL::Lrl(self.to_lrl()))
    }

    fn to_urn(&self) -> Result<URN> {
        Ok(URN::Lrn(self.to_lrn()?))
    }

    async fn create(&self) -> Result<bool> {
        match self {
            Self::Lrl(l) => l.create().await,
            Self::Lrn(n) => n.create().await,
        }
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        match self {
            Self::Lrl(l) => l.read_bytes().await,
            Self::Lrn(n) => n.read_bytes().await,
        }
    }

    async fn read_mmap(&self) -> Result<MappedBytes> {
        match self {
            Self::Lrl(l) => l.read_mmap().await,
            Self::Lrn(n) => n.read_mmap().await,
        }
    }

    async fn read_stream(&self, config: &StreamBatchConfig) -> Result<ByteStream> {
        match self {
            Self::Lrl(l) => l.read_stream(config).await,
            Self::Lrn(n) => n.read_stream(config).await,
        }
    }

    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        match self {
            Self::Lrl(l) => l.write_bytes(data).await,
            Self::Lrn(n) => n.write_bytes(data).await,
        }
    }

    async fn write_stream(&self, stream: ByteStream, config: &StreamBatchConfig) -> Result<u64> {
        match self {
            Self::Lrl(l) => l.write_stream(stream, config).await,
            Self::Lrn(n) => n.write_stream(stream, config).await,
        }
    }

    async fn exists(&self) -> Result<bool> {
        match self {
            Self::Lrl(l) => l.exists().await,
            Self::Lrn(n) => n.exists().await,
        }
    }

    async fn delete(&self) -> Result<bool> {
        match self {
            Self::Lrl(l) => l.delete().await,
            Self::Lrn(n) => n.delete().await,
        }
    }
}

impl fmt::Display for Lri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lrl(l) => write!(f, "{l}"),
            Self::Lrn(n) => write!(f, "{n}"),
        }
    }
}

impl FromStr for Lri {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl From<Lrl> for Lri {
    fn from(v: Lrl) -> Self {
        Self::Lrl(v)
    }
}

impl From<Lrn> for Lri {
    fn from(v: Lrn) -> Self {
        Self::Lrn(v)
    }
}

impl TryFrom<Lrl> for Lrn {
    type Error = Error;

    fn try_from(v: Lrl) -> Result<Self> {
        v.to_lrn()
    }
}

impl From<Lrn> for Lrl {
    fn from(v: Lrn) -> Self {
        v.to_lrl()
    }
}

impl Serialize for Lri {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Lri {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Lri::parse(&s).map_err(serde::de::Error::custom)
    }
}

fn strip_leading_slash_for_windows_drive(decoded: &str) -> Option<&str> {
    let b = decoded.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        Some(&decoded[1..])
    } else {
        None
    }
}
