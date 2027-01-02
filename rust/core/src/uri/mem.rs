//! Dedicated Memory (RAM) Resource Identifiers (`Mri`, `Mrl`, `Mrn`) and thread-safe
//! zero-disk-I/O `RamStore` supporting `mem://`, `ram://`, `memory://`, and `mrn:...` schemes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, OnceLock, RwLock};

use async_trait::async_trait;
use futures_util::stream;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::uri::{
    Authority, BaseURI, BaseURL, BaseURN, ByteStream, MappedBytes, RawUri, Scheme,
    StreamBatchConfig, URI, URL, URN, collect_stream, encode_canonical_segments,
    normalize_dot_segments, percent_decode,
};

/// Thread-safe, zero-disk-I/O in-process RAM byte store backing `Mrl`, `Mrn`, and `Mri`.
/// Uses `BTreeMap` so prefix directory existence checks and sorted `ls(recursive)` scans
/// execute in $O(\log N + K)$ without scanning unrelated keys or sorting!
#[derive(Debug, Default)]
pub struct RamStore {
    entries: RwLock<BTreeMap<String, Arc<Vec<u8>>>>,
}

impl RamStore {
    /// Creates an isolated `RamStore` instance.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads a cloned `Vec<u8>` from RAM under `key`.
    pub fn read(&self, key: &str) -> Result<Vec<u8>> {
        let guard = self
            .entries
            .read()
            .map_err(|_| Error::Cache("RAM store lock poisoned".to_string()))?;
        guard
            .get(key)
            .map(|b| b.as_ref().clone())
            .ok_or_else(|| {
                Error::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("RAM resource not found: '{key}'"),
                ))
            })
    }

    /// Returns a zero-copy `Arc<Vec<u8>>` handle to a RAM entry if present.
    pub fn read_shared(&self, key: &str) -> Option<Arc<Vec<u8>>> {
        self.entries.read().ok()?.get(key).cloned()
    }

    /// Writes bytes into RAM under `key`.
    pub fn write(&self, key: impl Into<String>, data: &[u8]) -> Result<()> {
        let mut guard = self
            .entries
            .write()
            .map_err(|_| Error::Cache("RAM store lock poisoned".to_string()))?;
        guard.insert(key.into(), Arc::new(data.to_vec()));
        Ok(())
    }

    /// Writes a pre-allocated `Arc<Vec<u8>>` into RAM without copying.
    pub fn write_shared(&self, key: impl Into<String>, data: Arc<Vec<u8>>) -> Result<()> {
        let mut guard = self
            .entries
            .write()
            .map_err(|_| Error::Cache("RAM store lock poisoned".to_string()))?;
        guard.insert(key.into(), data);
        Ok(())
    }

    /// Atomically creates an empty entry under `key` if absent, returning `true` if created.
    pub fn create_if_absent(&self, key: impl Into<String>) -> Result<bool> {
        let mut guard = self
            .entries
            .write()
            .map_err(|_| Error::Cache("RAM store lock poisoned".to_string()))?;
        let key = key.into();
        if guard.contains_key(&key) {
            return Ok(false);
        }
        guard.insert(key, Arc::new(Vec::new()));
        Ok(true)
    }

    /// Returns `true` if exact `key` exists in RAM.
    pub fn contains(&self, key: &str) -> bool {
        self.entries
            .read()
            .map(|g| g.contains_key(key))
            .unwrap_or(false)
    }

    /// Returns `true` in $O(\log N)$ if at least one key exists under `dir_prefix_with_slash`
    /// (excluding the bare directory marker itself if empty).
    pub fn has_prefix(&self, prefix: &str) -> bool {
        self.entries
            .read()
            .map(|g| {
                g.range(prefix.to_string()..)
                    .next()
                    .map(|(k, _)| k.starts_with(prefix))
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    }

    /// Removes `key` from RAM, returning `true` if it was present.
    pub fn remove(&self, key: &str) -> Result<bool> {
        let mut guard = self
            .entries
            .write()
            .map_err(|_| Error::Cache("RAM store lock poisoned".to_string()))?;
        Ok(guard.remove(key).is_some())
    }

    /// Removes all keys starting with `prefix` from RAM, returning the count removed.
    pub fn remove_prefix(&self, prefix: &str) -> Result<usize> {
        let mut guard = self
            .entries
            .write()
            .map_err(|_| Error::Cache("RAM store lock poisoned".to_string()))?;
        let keys: Vec<String> = guard
            .range(prefix.to_string()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, _)| k.clone())
            .collect();
        let count = keys.len();
        for k in keys {
            guard.remove(&k);
        }
        Ok(count)
    }

    /// Lists all keys starting with `prefix` in $O(\log N + K)$ deterministic sorted order.
    pub fn list_prefix(&self, prefix: &str) -> Vec<String> {
        self.entries
            .read()
            .map(|g| {
                g.range(prefix.to_string()..)
                    .take_while(|(k, _)| k.starts_with(prefix))
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Number of entries currently stored in RAM.
    pub fn len(&self) -> usize {
        self.entries.read().map(|g| g.len()).unwrap_or(0)
    }

    /// Returns `true` if no entries are stored in RAM.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total bytes currently held across all RAM entries.
    pub fn total_bytes(&self) -> usize {
        self.entries
            .read()
            .map(|g| g.values().map(|v| v.len()).sum())
            .unwrap_or(0)
    }

    /// Clears all RAM entries.
    pub fn clear(&self) {
        if let Ok(mut guard) = self.entries.write() {
            guard.clear();
        }
    }
}

/// Process-wide optimized RAM store backing `Mrl`, `Mrn`, and `Mri`.
pub fn ram_store() -> &'static RamStore {
    static STORE: OnceLock<RamStore> = OnceLock::new();
    STORE.get_or_init(RamStore::new)
}

/// **MRL** — Memory Resource Locator (`mem://<namespace>/<path>`).
///
/// Accepts `mem://`, `ram://`, and `memory://` scheme aliases via `Scheme::Memory` and
/// normalizes namespaces, slashes, percent-encoding, and dot-segments identically across OSes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Mrl {
    inner: RawUri,
}

impl Mrl {
    /// Creates a canonically normalized RAM-backed `Mrl` (`mem://<namespace>/<path>`).
    /// Permissively defaults an empty namespace to `"default"`.
    pub fn new(namespace: &str, path: &str) -> Result<Self> {
        let raw_ns = namespace.trim().to_ascii_lowercase();
        let ns = if raw_ns.is_empty() {
            "default".to_string()
        } else {
            raw_ns
        };
        let slashed = path.replace('\\', "/");
        let canonical_path = encode_canonical_segments(&slashed, false);
        Ok(Self {
            inner: RawUri::new("mem", canonical_path).with_authority_value(Authority::new(ns, None)),
        })
    }

    /// Parses any `mem://`, `ram://`, or `memory://` locator into a canonical `Mrl`.
    /// Permissively defaults omitted namespaces (e.g. `mem:///key`) to `"default"`.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(Error::Config("empty MRL".to_string()));
        }
        let uri = RawUri::parse(trimmed)?;
        let scheme = Scheme::parse(&uri.scheme)?;
        if scheme != Scheme::Memory {
            return Err(Error::Config(format!(
                "unsupported MRL scheme '{}' (expected mem://, ram://, or memory://)",
                uri.scheme
            )));
        }
        let ns = uri
            .authority
            .as_ref()
            .map(|a| a.host.trim())
            .filter(|h| !h.is_empty())
            .unwrap_or("default")
            .to_ascii_lowercase();

        let decoded_path = percent_decode(&uri.path)?.replace('\\', "/");
        let canonical_path = encode_canonical_segments(&decoded_path, false);

        let mut norm =
            RawUri::new("mem", canonical_path).with_authority_value(Authority::new(ns, None));
        norm.query = uri.query;
        norm.fragment = uri.fragment;
        Ok(Self { inner: norm })
    }

    /// Logical memory namespace (authority host, e.g. `"kv"`, `"weights"`).
    pub fn namespace(&self) -> &str {
        self.inner
            .authority
            .as_ref()
            .map(|a| a.host.as_str())
            .unwrap_or("default")
    }

    /// Updates the memory namespace in place.
    pub fn set_namespace(&mut self, namespace: &str) -> Result<()> {
        let ns = namespace.trim().to_ascii_lowercase();
        if ns.is_empty() {
            return Err(Error::Config("MRL namespace cannot be empty".to_string()));
        }
        self.inner.authority = Some(Authority::new(ns, None));
        Ok(())
    }

    /// Fluent builder returning a copy with updated memory namespace.
    pub fn with_namespace(mut self, namespace: &str) -> Result<Self> {
        self.set_namespace(namespace)?;
        Ok(self)
    }

    /// Decoded key path within the memory namespace (without leading `/`).
    pub fn key(&self) -> Result<String> {
        let decoded = percent_decode(&self.inner.path)?;
        Ok(decoded.trim_start_matches('/').to_string())
    }

    /// Canonical internal key used in `RamStore`.
    pub fn ram_key(&self) -> String {
        format!("mem://{}{}", self.namespace(), self.inner.path)
    }

    /// Returns a zero-copy `Arc<Vec<u8>>` handle from the global `RamStore` if present.
    pub fn read_shared(&self) -> Option<Arc<Vec<u8>>> {
        ram_store().read_shared(&self.ram_key())
    }

    /// Writes a pre-allocated `Arc<Vec<u8>>` directly into the global `RamStore` without copying.
    pub fn write_shared(&self, data: Arc<Vec<u8>>) -> Result<()> {
        ram_store().write_shared(self.ram_key(), data)
    }

    /// Lists all sibling keys in `RamStore` sharing this MRL as a prefix.
    pub fn list_children(&self) -> Vec<String> {
        ram_store().list_prefix(&self.ram_key())
    }

    /// Converts this `Mrl` (`mem://<ns>/<key>`) into its corresponding `Mrn` (`mrn:<ns>:<key>`).
    pub fn to_mrn(&self) -> Result<Mrn> {
        let key = self.key()?;
        Mrn::new(self.namespace(), key)
    }

    /// Converts this `Mrl` into an `Mri::Mrl`.
    pub fn to_mri(&self) -> Mri {
        Mri::Mrl(self.clone())
    }
}

#[async_trait]
impl BaseURI for Mrl {
    fn scheme_kind(&self) -> Scheme {
        Scheme::Memory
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
        if scheme != Scheme::Memory {
            return Err(Error::Config(format!(
                "MRL only supports memory schemes (mem/ram/memory), not '{}'",
                scheme.as_str()
            )));
        }
        self.inner.scheme = "mem".to_string();
        Ok(())
    }

    fn set_authority(&mut self, authority: Option<Authority>) -> Result<()> {
        let host = authority
            .map(|a| a.host.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "default".to_string());
        self.inner.authority = Some(Authority::new(host, None));
        Ok(())
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        let decoded = percent_decode(path)?.replace('\\', "/");
        self.inner.path = encode_canonical_segments(&decoded, false);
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
        Ok(URI::Url(URL::Mrl(self.clone())))
    }

    fn to_url(&self) -> Result<URL> {
        Ok(URL::Mrl(self.clone()))
    }

    fn to_urn(&self) -> Result<URN> {
        Ok(URN::Mrn(self.to_mrn()?))
    }

    async fn create(&self) -> Result<bool> {
        ram_store().create_if_absent(self.ram_key())
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_read_entry_bytes(&zspec).await;
        }
        ram_store().read(&self.ram_key())
    }

    async fn read_mmap(&self) -> Result<MappedBytes> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            let bytes = crate::compression::zip_read_entry_bytes(&zspec).await?;
            return Ok(MappedBytes::Owned(bytes::Bytes::from(bytes)));
        }
        let shared = ram_store().read_shared(&self.ram_key()).ok_or_else(|| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("RAM resource not found: '{}'", self.ram_key()),
            ))
        })?;
        Ok(MappedBytes::Shared(shared))
    }

    async fn read_stream(&self, config: &StreamBatchConfig) -> Result<ByteStream> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_read_entry_stream(&zspec, config).await;
        }
        Ok(self.read_mmap().await?.into_stream(config))
    }

    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_write_entry_bytes(&zspec, data).await;
        }
        ram_store().write(self.ram_key(), data)
    }

    async fn write_stream(&self, stream: ByteStream, config: &StreamBatchConfig) -> Result<u64> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_write_entry_stream(&zspec, stream, config).await;
        }
        let cfg = config.sanitized();
        let data = collect_stream(stream, cfg.max_memory_bytes).await?;
        let written = data.len() as u64;
        ram_store().write_shared(self.ram_key(), Arc::new(data))?;
        Ok(written)
    }

    async fn exists(&self) -> Result<bool> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_entry_exists(&zspec).await;
        }
        let exact = self.ram_key();
        if ram_store().contains(&exact) {
            return Ok(true);
        }
        let dir_prefix = format!("{}/", exact.trim_end_matches('/'));
        Ok(ram_store().has_prefix(&dir_prefix))
    }

    async fn ls(&self, recursive: bool) -> Result<crate::uri::UriStream> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_list_entries(&zspec, recursive).await;
        }
        let raw_key = self.ram_key();
        let is_explicit_dir = self.inner.path == "/" || self.inner.path.ends_with('/');

        // Performing `ls` on a single RAM file yields `[self]` iff it exists!
        if !is_explicit_dir && ram_store().contains(&raw_key) {
            let u = self.to_uri()?;
            return Ok(Box::pin(stream::once(async move { Ok(u) })));
        }

        let dir_prefix = format!("{}/", raw_key.trim_end_matches('/'));
        let matching_keys = ram_store().list_prefix(&dir_prefix);
        if matching_keys.is_empty() {
            return Ok(Box::pin(stream::empty()));
        }

        if recursive {
            let items: Vec<Result<URI>> = matching_keys
                .into_iter()
                .filter(|k| k != &dir_prefix)
                .map(|k| Mrl::parse(&k).map(URI::from))
                .collect();
            return Ok(Box::pin(stream::iter(items)));
        }

        // Non-recursive: yield immediate child files + deduplicated immediate child directories (`.../seg/`)
        let mut seen = BTreeSet::new();
        let mut items: Vec<Result<URI>> = Vec::new();
        for k in matching_keys {
            let rest = &k[dir_prefix.len()..];
            if rest.is_empty() {
                continue;
            }
            if let Some(slash_idx) = rest.find('/') {
                let child_dir = format!("{}{}/", dir_prefix, &rest[..slash_idx]);
                if seen.insert(child_dir.clone()) {
                    items.push(Mrl::parse(&child_dir).map(URI::from));
                }
            } else if seen.insert(k.clone()) {
                items.push(Mrl::parse(&k).map(URI::from));
            }
        }
        Ok(Box::pin(stream::iter(items)))
    }

    async fn delete(&self) -> Result<bool> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_delete_entry(&zspec).await;
        }
        let exact = self.ram_key();
        if ram_store().remove(&exact)? {
            return Ok(true);
        }
        let dir_prefix = format!("{}/", exact.trim_end_matches('/'));
        let removed = ram_store().remove_prefix(&dir_prefix)?;
        Ok(removed > 0)
    }
}

#[async_trait]
impl BaseURL for Mrl {}

impl fmt::Display for Mrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.inner)
    }
}

impl FromStr for Mrl {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl Serialize for Mrl {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Mrl {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Mrl::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// **MRN** — Memory Resource Name (`mrn:<namespace>:<name>`), location-independent logical
/// identifier for RAM-resident objects, resolving losslessly to an `Mrl` (`mem://<namespace>/<name>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Mrn {
    /// Logical RAM namespace (normalized lowercase, e.g. `"kv"`, `"weights"`, `"tensors"`).
    pub namespace: String,
    /// Normalized POSIX-style resource name within the namespace.
    pub name: String,
    full_path: String,
    /// Optional `#fragment`.
    pub fragment: Option<String>,
}

impl Mrn {
    /// Builds a cross-platform normalized `Mrn` (`mrn:<namespace>:<name>`).
    /// Permissively defaults an empty namespace to `"default"`.
    pub fn new(namespace: impl Into<String>, name: impl Into<String>) -> Result<Self> {
        let raw_ns = namespace.into().trim().to_ascii_lowercase();
        let namespace = if raw_ns.is_empty() {
            "default".to_string()
        } else {
            raw_ns
        };
        let clean_name = normalize_mrn_name(&name.into());
        if clean_name.is_empty() {
            return Err(Error::Config("MRN requires a non-empty name".to_string()));
        }
        let full_path = format!("{namespace}:{clean_name}");
        Ok(Self {
            namespace,
            name: clean_name,
            full_path,
            fragment: None,
        })
    }

    /// Parses `mrn:<namespace>:<name>[#fragment]`, permissively accepting single-segment
    /// `mrn:<name>` (default namespace `"default"`) as well as `mrn:ram:<ns>:<name>` / `mrn:mem:<ns>:<name>`.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let (scheme_part, rest) = trimmed
            .split_once(':')
            .ok_or_else(|| Error::Config(format!("MRN must start with 'mrn:': '{trimmed}'")))?;
        if Scheme::parse(scheme_part)? != Scheme::Mrn {
            return Err(Error::Config(format!(
                "MRN must start with 'mrn:': '{trimmed}'"
            )));
        }

        let (before_frag, fragment) = match rest.split_once('#') {
            Some((left, f)) => (left, Some(percent_decode(f)?)),
            None => (rest, None),
        };

        let (namespace, name) = match before_frag.split_once(':') {
            Some((ns, name_raw)) => {
                if matches!(ns.to_ascii_lowercase().as_str(), "ram" | "mem" | "memory") {
                    if let Some((actual_ns, actual_name)) = name_raw.split_once(':') {
                        (actual_ns, actual_name)
                    } else {
                        ("default", name_raw)
                    }
                } else {
                    (ns, name_raw)
                }
            }
            None => ("default", before_frag),
        };

        let mut mrn = Self::new(namespace, percent_decode(name)?)?;
        mrn.fragment = fragment;
        Ok(mrn)
    }

    /// Resolves this `Mrn` into a concrete `Mrl` (`mem://<namespace>/<name>`).
    pub fn to_mrl(&self) -> Mrl {
        let mut mrl = Mrl::new(&self.namespace, &self.name).expect("validated MRN yields valid MRL");
        if let Some(frag) = &self.fragment {
            let _ = mrl.set_fragment(Some(frag));
        }
        mrl
    }

    /// Zero-copy `Arc<Vec<u8>>` read directly from the process-wide `RamStore`.
    pub fn read_shared(&self) -> Option<Arc<Vec<u8>>> {
        self.to_mrl().read_shared()
    }

    /// Zero-copy `Arc<Vec<u8>>` write directly into the process-wide `RamStore`.
    pub fn write_shared(&self, data: Arc<Vec<u8>>) -> Result<()> {
        self.to_mrl().write_shared(data)
    }

    /// Converts this `Mrn` into an `Mri::Mrn`.
    pub fn to_mri(&self) -> Mri {
        Mri::Mrn(self.clone())
    }

    fn rebuild_full_path(&mut self) {
        self.full_path = format!("{}:{}", self.namespace, self.name);
    }
}

fn normalize_mrn_name(raw: &str) -> String {
    let slashed = raw.trim().replace('\\', "/");
    normalize_dot_segments(
        slashed.split('/').filter(|s| !s.is_empty()).collect(),
        false,
    )
    .join("/")
}

#[async_trait]
impl BaseURI for Mrn {
    fn scheme_kind(&self) -> Scheme {
        Scheme::Mrn
    }

    fn scheme(&self) -> &str {
        "mrn"
    }

    fn path(&self) -> &str {
        &self.full_path
    }

    fn fragment(&self) -> Option<&str> {
        self.fragment.as_deref()
    }

    fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        if scheme != Scheme::Mrn {
            return Err(Error::Config(format!(
                "MRN only supports scheme 'mrn', not '{}'",
                scheme.as_str()
            )));
        }
        Ok(())
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        let (ns, name) = path
            .split_once(':')
            .ok_or_else(|| Error::Config(format!("MRN path must be '<namespace>:<name>': '{path}'")))?;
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
        Ok(URI::Urn(URN::Mrn(self.clone())))
    }

    fn to_url(&self) -> Result<URL> {
        self.resolve_url()
    }

    fn to_urn(&self) -> Result<URN> {
        Ok(URN::Mrn(self.clone()))
    }

    async fn create(&self) -> Result<bool> {
        self.to_mrl().create().await
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        self.to_mrl().read_bytes().await
    }

    async fn read_mmap(&self) -> Result<MappedBytes> {
        self.to_mrl().read_mmap().await
    }

    async fn read_stream(&self, config: &StreamBatchConfig) -> Result<ByteStream> {
        self.to_mrl().read_stream(config).await
    }

    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        self.to_mrl().write_bytes(data).await
    }

    async fn write_stream(&self, stream: ByteStream, config: &StreamBatchConfig) -> Result<u64> {
        self.to_mrl().write_stream(stream, config).await
    }

    async fn exists(&self) -> Result<bool> {
        self.to_mrl().exists().await
    }

    async fn ls(&self, recursive: bool) -> Result<crate::uri::UriStream> {
        self.to_mrl().ls(recursive).await
    }

    async fn glob(&self, pattern: &str) -> Result<crate::uri::UriStream> {
        self.to_mrl().glob(pattern).await
    }

    async fn delete(&self) -> Result<bool> {
        self.to_mrl().delete().await
    }
}

#[async_trait]
impl BaseURN for Mrn {
    fn namespace(&self) -> &str {
        &self.namespace
    }

    fn specific(&self) -> &str {
        &self.name
    }

    fn set_namespace(&mut self, ns: &str) -> Result<()> {
        let clean = ns.trim().to_ascii_lowercase();
        if clean.is_empty() {
            return Err(Error::Config("MRN namespace cannot be empty".to_string()));
        }
        self.namespace = clean;
        self.rebuild_full_path();
        Ok(())
    }

    fn set_specific(&mut self, specific: &str) -> Result<()> {
        let clean = normalize_mrn_name(specific);
        if clean.is_empty() {
            return Err(Error::Config("MRN name cannot be empty".to_string()));
        }
        self.name = clean;
        self.rebuild_full_path();
        Ok(())
    }

    fn resolve_url(&self) -> Result<URL> {
        Ok(URL::Mrl(self.to_mrl()))
    }
}

impl fmt::Display for Mrn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "mrn:{}", self.full_path)?;
        if let Some(frag) = &self.fragment {
            write!(f, "#{frag}")?;
        }
        Ok(())
    }
}

impl FromStr for Mrn {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl Serialize for Mrn {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Mrn {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Mrn::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// **MRI** — Memory Resource Identifier unifying `Mrl` (`mem://`/`ram://`/`memory://`)
/// and `Mrn` (`mrn:...`) for pure RAM-backed resource access.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Mri {
    /// Concrete memory locator (`mem://...`).
    Mrl(Mrl),
    /// Logical memory resource name (`mrn:...`).
    Mrn(Mrn),
}

impl Mri {
    /// Parses any memory identifier (`mrn:...`, `mem://...`, `ram://...`, `memory://...`).
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        match Scheme::detect(trimmed)? {
            Scheme::Mrn => Ok(Self::Mrn(Mrn::parse(trimmed)?)),
            Scheme::Memory => Ok(Self::Mrl(Mrl::parse(trimmed)?)),
            other => Err(Error::Config(format!(
                "unsupported MRI scheme '{}' (expected mem://, ram://, memory://, or mrn:...)",
                other.as_str()
            ))),
        }
    }

    /// Logical memory namespace.
    pub fn namespace(&self) -> &str {
        match self {
            Self::Mrl(l) => l.namespace(),
            Self::Mrn(n) => n.namespace(),
        }
    }

    /// Materializes this `Mri` into a concrete `Mrl`.
    pub fn to_mrl(&self) -> Mrl {
        match self {
            Self::Mrl(l) => l.clone(),
            Self::Mrn(n) => n.to_mrl(),
        }
    }

    /// Converts this `Mri` into a logical `Mrn`.
    pub fn to_mrn(&self) -> Result<Mrn> {
        match self {
            Self::Mrl(l) => l.to_mrn(),
            Self::Mrn(n) => Ok(n.clone()),
        }
    }

    /// Zero-copy `Arc<Vec<u8>>` read directly from the global `RamStore`.
    pub fn read_shared(&self) -> Option<Arc<Vec<u8>>> {
        self.to_mrl().read_shared()
    }

    /// Zero-copy `Arc<Vec<u8>>` write directly into the global `RamStore`.
    pub fn write_shared(&self, data: Arc<Vec<u8>>) -> Result<()> {
        self.to_mrl().write_shared(data)
    }
}

#[async_trait]
impl BaseURI for Mri {
    fn scheme_kind(&self) -> Scheme {
        match self {
            Self::Mrl(l) => l.scheme_kind(),
            Self::Mrn(n) => n.scheme_kind(),
        }
    }

    fn scheme(&self) -> &str {
        match self {
            Self::Mrl(l) => l.scheme(),
            Self::Mrn(n) => n.scheme(),
        }
    }

    fn authority(&self) -> Option<&Authority> {
        match self {
            Self::Mrl(l) => l.authority(),
            Self::Mrn(n) => n.authority(),
        }
    }

    fn path(&self) -> &str {
        match self {
            Self::Mrl(l) => l.path(),
            Self::Mrn(n) => n.path(),
        }
    }

    fn query(&self) -> &[(String, String)] {
        match self {
            Self::Mrl(l) => l.query(),
            Self::Mrn(n) => n.query(),
        }
    }

    fn fragment(&self) -> Option<&str> {
        match self {
            Self::Mrl(l) => l.fragment(),
            Self::Mrn(n) => n.fragment(),
        }
    }

    fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        match self {
            Self::Mrl(l) => l.set_scheme(scheme),
            Self::Mrn(n) => n.set_scheme(scheme),
        }
    }

    fn set_authority(&mut self, authority: Option<Authority>) -> Result<()> {
        match self {
            Self::Mrl(l) => l.set_authority(authority),
            Self::Mrn(n) => n.set_authority(authority),
        }
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        match self {
            Self::Mrl(l) => l.set_path(path),
            Self::Mrn(n) => n.set_path(path),
        }
    }

    fn set_query(&mut self, query: Vec<(String, String)>) -> Result<()> {
        match self {
            Self::Mrl(l) => l.set_query(query),
            Self::Mrn(n) => n.set_query(query),
        }
    }

    fn set_fragment(&mut self, fragment: Option<&str>) -> Result<()> {
        match self {
            Self::Mrl(l) => l.set_fragment(fragment),
            Self::Mrn(n) => n.set_fragment(fragment),
        }
    }

    fn clone_box(&self) -> Box<dyn BaseURI> {
        Box::new(self.clone())
    }

    fn to_uri(&self) -> Result<URI> {
        Ok(URI::from(self.clone()))
    }

    fn to_url(&self) -> Result<URL> {
        Ok(URL::Mrl(self.to_mrl()))
    }

    fn to_urn(&self) -> Result<URN> {
        Ok(URN::Mrn(self.to_mrn()?))
    }

    async fn create(&self) -> Result<bool> {
        match self {
            Self::Mrl(l) => l.create().await,
            Self::Mrn(n) => n.create().await,
        }
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        match self {
            Self::Mrl(l) => l.read_bytes().await,
            Self::Mrn(n) => n.read_bytes().await,
        }
    }

    async fn read_mmap(&self) -> Result<MappedBytes> {
        match self {
            Self::Mrl(l) => l.read_mmap().await,
            Self::Mrn(n) => n.read_mmap().await,
        }
    }

    async fn read_stream(&self, config: &StreamBatchConfig) -> Result<ByteStream> {
        match self {
            Self::Mrl(l) => l.read_stream(config).await,
            Self::Mrn(n) => n.read_stream(config).await,
        }
    }

    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        match self {
            Self::Mrl(l) => l.write_bytes(data).await,
            Self::Mrn(n) => n.write_bytes(data).await,
        }
    }

    async fn write_stream(&self, stream: ByteStream, config: &StreamBatchConfig) -> Result<u64> {
        match self {
            Self::Mrl(l) => l.write_stream(stream, config).await,
            Self::Mrn(n) => n.write_stream(stream, config).await,
        }
    }

    async fn exists(&self) -> Result<bool> {
        match self {
            Self::Mrl(l) => l.exists().await,
            Self::Mrn(n) => n.exists().await,
        }
    }

    async fn ls(&self, recursive: bool) -> Result<crate::uri::UriStream> {
        match self {
            Self::Mrl(l) => l.ls(recursive).await,
            Self::Mrn(n) => n.ls(recursive).await,
        }
    }

    async fn glob(&self, pattern: &str) -> Result<crate::uri::UriStream> {
        match self {
            Self::Mrl(l) => l.glob(pattern).await,
            Self::Mrn(n) => n.glob(pattern).await,
        }
    }

    async fn delete(&self) -> Result<bool> {
        match self {
            Self::Mrl(l) => l.delete().await,
            Self::Mrn(n) => n.delete().await,
        }
    }
}

impl fmt::Display for Mri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mrl(l) => write!(f, "{l}"),
            Self::Mrn(n) => write!(f, "{n}"),
        }
    }
}

impl FromStr for Mri {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl From<Mrl> for Mri {
    fn from(v: Mrl) -> Self {
        Self::Mrl(v)
    }
}

impl From<Mrn> for Mri {
    fn from(v: Mrn) -> Self {
        Self::Mrn(v)
    }
}

impl TryFrom<Mrl> for Mrn {
    type Error = Error;

    fn try_from(v: Mrl) -> Result<Self> {
        v.to_mrn()
    }
}

impl From<Mrn> for Mrl {
    fn from(v: Mrn) -> Self {
        v.to_mrl()
    }
}

impl Serialize for Mri {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Mri {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Mri::parse(&s).map_err(serde::de::Error::custom)
    }
}
