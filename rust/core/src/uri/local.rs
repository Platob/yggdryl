//! Dedicated Local Disk Resource Identifiers (`Lri`, `Lrl`, `Lrn`) with transparent
//! cross-platform (Windows, Linux, macOS) percent-encoded URL normalization,
//! multi-scheme aliases (`file://`, `local://`, `fs://`), and atomic Disk byte I/O.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{StreamExt, stream};
#[cfg(not(target_arch = "wasm32"))]
use memmap2::Mmap;
use serde::{Deserialize, Serialize};
#[cfg(not(target_arch = "wasm32"))]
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
            return Self::from_native_disk_str_with_uri_meta(trimmed);
        }

        let uri = match RawUri::parse(trimmed) {
            Ok(u) => u,
            Err(_) if trimmed.contains('\\') || trimmed.contains('/') => {
                return Self::from_native_disk_str_with_uri_meta(trimmed);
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

    /// Parses a native Windows or POSIX path that may carry `?query` and/or `#fragment`
    /// parameters (e.g. `C:\data\bundle.zip#tables/events.csv` or `bundle.zip?entry=a.jsonl.gz`),
    /// safely preserving Windows `\\?\` extended-length prefixes.
    fn from_native_disk_str_with_uri_meta(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let (without_frag, frag_opt) = match trimmed.split_once('#') {
            Some((p, f)) => (p, Some(percent_decode(f)?)),
            None => (trimmed, None),
        };
        let query_split_start = if without_frag.starts_with(r"\\?\") {
            4
        } else {
            0
        };
        let (path_part, query_pairs) = match without_frag[query_split_start..].split_once('?') {
            Some((rel_p, q)) => (
                &without_frag[..query_split_start + rel_p.len()],
                crate::uri::parse_query_pairs(q)?,
            ),
            None => (without_frag, Vec::new()),
        };
        let mut lrl = Self::from_native_disk_str(path_part);
        lrl.inner.query = query_pairs;
        lrl.inner.fragment = frag_opt;
        Ok(lrl)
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

    #[cfg(not(target_arch = "wasm32"))]
    async fn create(&self) -> Result<bool> {
        let path = self.to_path()?;
        if self.inner.path.ends_with('/') {
            match tokio::fs::metadata(&path).await {
                Ok(_) => return Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    tokio::fs::create_dir_all(&path).await?;
                    return Ok(true);
                }
                Err(e) => return Err(Error::Io(e)),
            }
        }
        // Optimistic `create_new` first; auto-create parent directory ONLY on `NotFound`!
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await
        {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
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
                    Err(e2) if e2.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                    Err(e2) => Err(Error::Io(e2)),
                }
            }
            // On Windows, `create_new` on an existing directory yields `PermissionDenied`
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && path.is_dir() => Ok(false),
            Err(e) => Err(Error::Io(e)),
        }
    }

    #[cfg(target_arch = "wasm32")]
    async fn create(&self) -> Result<bool> {
        let path = self.to_path()?;
        if self.inner.path.ends_with('/') {
            match std::fs::metadata(&path) {
                Ok(_) => return Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir_all(&path)?;
                    return Ok(true);
                }
                Err(e) => return Err(Error::Io(e)),
            }
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = path.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent)?;
                    }
                }
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                {
                    Ok(_) => Ok(true),
                    Err(e2) if e2.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                    Err(e2) => Err(Error::Io(e2)),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && path.is_dir() => Ok(false),
            Err(e) => Err(Error::Io(e)),
        }
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_read_entry_bytes(&zspec).await;
        }
        let path = self.to_path()?;
        #[cfg(not(target_arch = "wasm32"))]
        {
            Ok(tokio::fs::read(&path).await?)
        }
        #[cfg(target_arch = "wasm32")]
        {
            Ok(std::fs::read(&path)?)
        }
    }

    async fn read_mmap(&self) -> Result<MappedBytes> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            let bytes = crate::compression::zip_read_entry_bytes(&zspec).await?;
            return Ok(MappedBytes::Owned(Bytes::from(bytes)));
        }
        let path = self.to_path()?;
        #[cfg(not(target_arch = "wasm32"))]
        {
            let file = std::fs::File::open(&path)?;
            let len = file.metadata()?.len();
            if len == 0 {
                return Ok(MappedBytes::Owned(Bytes::new()));
            }
            // SAFETY: Read-only mmap over a file whose writes use atomic temp-file + rename.
            let mmap = unsafe { Mmap::map(&file)? };
            Ok(MappedBytes::Mmap(Arc::new(mmap)))
        }
        #[cfg(target_arch = "wasm32")]
        {
            let bytes = std::fs::read(&path)?;
            Ok(MappedBytes::Owned(Bytes::from(bytes)))
        }
    }

    async fn read_stream(&self, config: &StreamBatchConfig) -> Result<ByteStream> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_read_entry_stream(&zspec, config).await;
        }
        let cfg = config.sanitized();
        #[cfg(not(target_arch = "wasm32"))]
        {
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
        #[cfg(target_arch = "wasm32")]
        {
            Ok(self.read_mmap().await?.into_stream(&cfg))
        }
    }

    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_write_entry_bytes(&zspec, data).await;
        }
        let path = self.to_path()?;
        let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut file = create_file_optimistic(&tmp).await?;
            file.write_all(data).await?;
            file.flush().await?;
            file.sync_all().await?;
            drop(file);
            rename_replace_optimistic(&tmp, &path).await?;
        }
        #[cfg(target_arch = "wasm32")]
        {
            use std::io::Write;
            let mut file = create_file_optimistic_sync(&tmp)?;
            file.write_all(data)?;
            file.flush()?;
            drop(file);
            rename_replace_optimistic_sync(&tmp, &path)?;
        }
        Ok(())
    }

    async fn write_stream(&self, mut stream: ByteStream, config: &StreamBatchConfig) -> Result<u64> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_write_entry_stream(&zspec, stream, config).await;
        }
        let cfg = config.sanitized();
        let path = self.to_path()?;
        let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut file = create_file_optimistic(&tmp).await?;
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
            rename_replace_optimistic(&tmp, &path).await?;
            Ok(total)
        }
        #[cfg(target_arch = "wasm32")]
        {
            use std::io::Write;
            let mut file = create_file_optimistic_sync(&tmp)?;
            let mut total: u64 = 0;
            let mut batch_count: usize = 0;

            while let Some(chunk_res) = stream.next().await {
                let chunk = match chunk_res {
                    Ok(c) => c,
                    Err(e) => {
                        drop(file);
                        let _ = std::fs::remove_file(&tmp);
                        return Err(e);
                    }
                };
                if let Err(e) = file.write_all(&chunk) {
                    drop(file);
                    let _ = std::fs::remove_file(&tmp);
                    return Err(Error::Io(e));
                }
                total += chunk.len() as u64;
                batch_count += 1;
                if batch_count.is_multiple_of(cfg.flush_every_batches) {
                    file.flush()?;
                }
            }
            file.flush()?;
            drop(file);
            rename_replace_optimistic_sync(&tmp, &path)?;
            Ok(total)
        }
    }

    async fn exists(&self) -> Result<bool> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_entry_exists(&zspec).await;
        }
        let path = self.to_path()?;
        #[cfg(not(target_arch = "wasm32"))]
        {
            match tokio::fs::metadata(&path).await {
                Ok(_) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(_) => Ok(path.exists()),
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            match std::fs::metadata(&path) {
                Ok(_) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(_) => Ok(path.exists()),
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn ls(&self, recursive: bool) -> Result<crate::uri::UriStream> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_list_entries(&zspec, recursive).await;
        }
        let root_path = self.to_path()?;
        let meta = match tokio::fs::metadata(&root_path).await {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Box::pin(stream::empty()));
            }
            Err(e) => return Err(Error::Io(e)),
        };

        // Performing `ls` on a single file yields that file iff it exists!
        if meta.is_file() {
            if self.inner.path.ends_with('/') {
                return Ok(Box::pin(stream::empty()));
            }
            let file_uri = URI::from(self.clone().without_trailing_slash()?);
            return Ok(Box::pin(stream::once(async move { Ok(file_uri) })));
        }
        if !meta.is_dir() {
            return Ok(Box::pin(stream::empty()));
        }

        // Stream directory entries lazily one directory at a time!
        let mut pending_dirs = std::collections::VecDeque::new();
        pending_dirs.push_back(root_path);
        let ready_items = std::collections::VecDeque::<URI>::new();

        Ok(Box::pin(stream::unfold(
            (pending_dirs, ready_items, recursive),
            |(mut dirs, mut items, rec)| async move {
                loop {
                    if let Some(uri) = items.pop_front() {
                        return Some((Ok(uri), (dirs, items, rec)));
                    }
                    let next_dir = dirs.pop_front()?;
                    let mut rd = match tokio::fs::read_dir(&next_dir).await {
                        Ok(r) => r,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => return Some((Err(Error::Io(e)), (dirs, items, rec))),
                    };

                    let mut local_entries: Vec<(PathBuf, bool)> = Vec::new();
                    loop {
                        match rd.next_entry().await {
                            Ok(Some(entry)) => {
                                let p = entry.path();
                                let is_dir = match entry.file_type().await {
                                    Ok(ft) => {
                                        if ft.is_symlink() {
                                            tokio::fs::metadata(&p)
                                                .await
                                                .map(|m| m.is_dir())
                                                .unwrap_or(false)
                                        } else {
                                            ft.is_dir()
                                        }
                                    }
                                    Err(_) => false,
                                };
                                local_entries.push((p, is_dir));
                            }
                            Ok(None) => break,
                            Err(e) => return Some((Err(Error::Io(e)), (dirs, items, rec))),
                        }
                    }
                    // Sort per-directory entries deterministically across Windows/Linux/macOS
                    local_entries.sort_by(|a, b| a.0.cmp(&b.0));

                    let mut child_dirs = Vec::new();
                    for (p, is_dir) in local_entries {
                        if is_dir {
                            if rec {
                                child_dirs.push(p);
                            } else {
                                let lrl = Lrl::from_path(&p)
                                    .with_trailing_slash()
                                    .unwrap_or_else(|_| Lrl::from_path(&p));
                                items.push_back(URI::from(lrl));
                            }
                        } else {
                            items.push_back(URI::from(Lrl::from_path(&p)));
                        }
                    }
                    // Prepend child_dirs in reverse so DFS traversal stays in deterministic sorted order
                    for cd in child_dirs.into_iter().rev() {
                        dirs.push_front(cd);
                    }
                }
            },
        )))
    }

    #[cfg(target_arch = "wasm32")]
    async fn ls(&self, recursive: bool) -> Result<crate::uri::UriStream> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_list_entries(&zspec, recursive).await;
        }
        let root_path = self.to_path()?;
        let meta = match std::fs::metadata(&root_path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Box::pin(stream::empty()));
            }
            Err(e) => return Err(Error::Io(e)),
        };

        if meta.is_file() {
            if self.inner.path.ends_with('/') {
                return Ok(Box::pin(stream::empty()));
            }
            let file_uri = URI::from(self.clone().without_trailing_slash()?);
            return Ok(Box::pin(stream::once(async move { Ok(file_uri) })));
        }
        if !meta.is_dir() {
            return Ok(Box::pin(stream::empty()));
        }

        let mut pending_dirs = std::collections::VecDeque::new();
        pending_dirs.push_back(root_path);
        let mut results: Vec<Result<URI>> = Vec::new();

        while let Some(next_dir) = pending_dirs.pop_front() {
            let rd = match std::fs::read_dir(&next_dir) {
                Ok(r) => r,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    results.push(Err(Error::Io(e)));
                    break;
                }
            };
            let mut local_entries: Vec<(PathBuf, bool)> = Vec::new();
            for entry_res in rd {
                match entry_res {
                    Ok(entry) => {
                        let p = entry.path();
                        let is_dir = entry
                            .file_type()
                            .map(|ft| {
                                if ft.is_symlink() {
                                    std::fs::metadata(&p).map(|m| m.is_dir()).unwrap_or(false)
                                } else {
                                    ft.is_dir()
                                }
                            })
                            .unwrap_or(false);
                        local_entries.push((p, is_dir));
                    }
                    Err(e) => {
                        results.push(Err(Error::Io(e)));
                        break;
                    }
                }
            }
            local_entries.sort_by(|a, b| a.0.cmp(&b.0));

            let mut child_dirs = Vec::new();
            for (p, is_dir) in local_entries {
                if is_dir {
                    if recursive {
                        child_dirs.push(p);
                    } else {
                        let lrl = Lrl::from_path(&p)
                            .with_trailing_slash()
                            .unwrap_or_else(|_| Lrl::from_path(&p));
                        results.push(Ok(URI::from(lrl)));
                    }
                } else {
                    results.push(Ok(URI::from(Lrl::from_path(&p))));
                }
            }
            for cd in child_dirs.into_iter().rev() {
                pending_dirs.push_front(cd);
            }
        }

        Ok(Box::pin(stream::iter(results)))
    }

    async fn delete(&self) -> Result<bool> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_delete_entry(&zspec).await;
        }
        let path = self.to_path()?;
        #[cfg(not(target_arch = "wasm32"))]
        {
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
        #[cfg(target_arch = "wasm32")]
        {
            match std::fs::symlink_metadata(&path) {
                Ok(meta) => {
                    let res = if meta.is_dir() {
                        std::fs::remove_dir_all(&path)
                    } else {
                        std::fs::remove_file(&path)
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
}

/// Optimistically creates `path` directly; auto-creates parent directories ONLY if `NotFound`.
#[cfg(not(target_arch = "wasm32"))]
async fn create_file_optimistic(path: &Path) -> Result<tokio::fs::File> {
    match tokio::fs::File::create(path).await {
        Ok(f) => Ok(f),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    tokio::fs::create_dir_all(parent).await?;
                }
            }
            Ok(tokio::fs::File::create(path).await?)
        }
        Err(e) => Err(Error::Io(e)),
    }
}

/// Optimistically renames `tmp -> dst` in a single syscall; falls back to remove + rename only on conflict.
#[cfg(not(target_arch = "wasm32"))]
async fn rename_replace_optimistic(tmp: &Path, dst: &Path) -> Result<()> {
    match tokio::fs::rename(tmp, dst).await {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            let _ = tokio::fs::remove_file(dst).await;
            tokio::fs::rename(tmp, dst).await?;
            Ok(())
        }
        Err(e) => Err(Error::Io(e)),
    }
}

#[cfg(target_arch = "wasm32")]
fn create_file_optimistic_sync(path: &Path) -> Result<std::fs::File> {
    match std::fs::File::create(path) {
        Ok(f) => Ok(f),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            Ok(std::fs::File::create(path)?)
        }
        Err(e) => Err(Error::Io(e)),
    }
}

#[cfg(target_arch = "wasm32")]
fn rename_replace_optimistic_sync(tmp: &Path, dst: &Path) -> Result<()> {
    match std::fs::rename(tmp, dst) {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            let _ = std::fs::remove_file(dst);
            std::fs::rename(tmp, dst)?;
            Ok(())
        }
        Err(e) => Err(Error::Io(e)),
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
        let mut base = crate::error::platform_data_local_dir()
            .or_else(crate::error::platform_cache_dir)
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

    async fn ls(&self, recursive: bool) -> Result<crate::uri::UriStream> {
        self.to_lrl().ls(recursive).await
    }

    async fn glob(&self, pattern: &str) -> Result<crate::uri::UriStream> {
        self.to_lrl().glob(pattern).await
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

    async fn ls(&self, recursive: bool) -> Result<crate::uri::UriStream> {
        match self {
            Self::Lrl(l) => l.ls(recursive).await,
            Self::Lrn(n) => n.ls(recursive).await,
        }
    }

    async fn glob(&self, pattern: &str) -> Result<crate::uri::UriStream> {
        match self {
            Self::Lrl(l) => l.glob(pattern).await,
            Self::Lrn(n) => n.glob(pattern).await,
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
