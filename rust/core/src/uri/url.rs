//! Generic URL abstraction (`BaseURL`) and adaptive `URL` enum redirecting via `Scheme`
//! to specialized locators: `Lrl` (Disk), `Mrl` (RAM), `Arl` (AWS), and `HttpUri` (HTTP/WS/HF).

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::aws::Arl;
use crate::error::{Error, Result};
use crate::iceberg::IcebergUri;
use crate::uri::{Authority, BaseURI, HttpUri, Lrl, Mrl, Scheme, URI, URN};

/// Core abstract `BaseURL` trait extending `BaseURI` with locator-specific getters,
/// path mutation setters, and fluent `with_*` helpers.
#[async_trait]
pub trait BaseURL: BaseURI {
    /// Non-empty path segments split by `/`.
    fn segments(&self) -> Vec<&str> {
        self.path().split('/').filter(|s| !s.is_empty()).collect()
    }

    /// Effective port (explicit port if set, else scheme default port).
    fn effective_port(&self) -> Option<u16> {
        self.port().or_else(|| self.scheme_kind().default_port())
    }

    /// Origin string (`<scheme>://<host>[:<port>]`) when a non-empty host is present.
    fn origin(&self) -> Option<String> {
        let host = self.host_header()?;
        Some(format!("{}://{host}", self.scheme()))
    }

    /// Appends a relative segment onto this locator's path in place.
    fn push_segment(&mut self, segment: &str) -> Result<()> {
        let base = self.path().trim_end_matches('/');
        let add = segment.trim_start_matches('/');
        let joined = if base.is_empty() {
            format!("/{add}")
        } else if add.is_empty() {
            base.to_string()
        } else {
            format!("{base}/{add}")
        };
        self.set_path(&joined)
    }

    /// Fluent builder appending a path segment onto this locator.
    fn with_joined_path(mut self, segment: &str) -> Result<Self>
    where
        Self: Sized,
    {
        self.push_segment(segment)?;
        Ok(self)
    }

    /// Best-effort creation of the resource located by this `BaseURL`.
    async fn create_url(&self) -> Result<bool> {
        self.create().await
    }

    /// Best-effort deletion of the resource located by this `BaseURL`.
    async fn delete_url(&self) -> Result<bool> {
        self.delete().await
    }
}

/// Generic adaptive `URL` enum redirecting transparently via `Scheme::redirect_url`:
/// - `Lrl` (local Disk: `file://`, `local://`, `fs://`, native Windows/POSIX paths)
/// - `Mrl` (in-process RAM: `mem://`, `ram://`, `memory://`)
/// - `Arl` (AWS: `s3://`, `s3a://`, `s3n://`, `https://*.amazonaws.com/...`)
/// - `Http` (Web/HF: `http://`, `https://`, `ws://`, `wss://`, `hf://`, `huggingface://`)
/// - `Iceberg` (Apache Iceberg v3 table locator: `iceberg://`, `ice://`, `iceberg3://`)
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum URL {
    /// Local Disk Resource Locator.
    Lrl(Lrl),
    /// Memory RAM Resource Locator.
    Mrl(Mrl),
    /// AWS Resource Locator (S3, Bedrock, SageMaker).
    Arl(Arl),
    /// HTTP / HTTPS / WebSocket / HuggingFace locator.
    Http(HttpUri),
    /// Apache Iceberg v3 Table Resource Locator.
    Iceberg(IcebergUri),
}

impl URL {
    /// Parses any locator string using the central `Scheme::redirect_url` dispatcher.
    pub fn parse(raw: &str) -> Result<Self> {
        Scheme::redirect_url(raw)
    }

    /// Convenience builder for a disk-backed `URL::Lrl`.
    pub fn from_local_path(path: &Path) -> Self {
        Self::Lrl(Lrl::from_path(path))
    }

    /// Convenience builder for a RAM-backed `URL::Mrl`.
    pub fn from_mem(namespace: &str, path: &str) -> Result<Self> {
        Ok(Self::Mrl(Mrl::new(namespace, path)?))
    }

    /// Convenience builder for an AWS S3 `URL::Arl`.
    pub fn s3(bucket: &str, key: &str) -> Self {
        Self::Arl(Arl::s3(bucket, key))
    }

    /// Convenience builder for a local Apache Iceberg v3 table `URL::Iceberg`.
    pub fn iceberg_local(namespace: &str, table: &str) -> Result<Self> {
        Ok(Self::Iceberg(IcebergUri::local(namespace, table)?))
    }

    /// Convenience builder for an `http://` `URL::Http`.
    pub fn http(host: impl Into<String>) -> Result<Self> {
        Ok(Self::Http(HttpUri::http(host)?))
    }

    /// Convenience builder for an `https://` `URL::Http`.
    pub fn https(host: impl Into<String>) -> Result<Self> {
        Ok(Self::Http(HttpUri::https(host)?))
    }

    /// Convenience builder for a HuggingFace Hub resolve `URL::Http`.
    pub fn hf_resolve(endpoint: &str, repo_id: &str, revision: &str, filename: &str) -> Result<Self> {
        Ok(Self::Http(HttpUri::hf_resolve(
            endpoint, repo_id, revision, filename,
        )?))
    }

    /// Convenience builder for a HuggingFace Hub search `URL::Http`.
    pub fn hf_search(endpoint: &str, search: &str, limit: usize, tag: Option<&str>) -> Result<Self> {
        Ok(Self::Http(HttpUri::hf_search(endpoint, search, limit, tag)?))
    }

    /// Convenience builder for a canonical `hf://owner/repo/file?revision=...` `URL::Http`.
    pub fn hf_locator(repo_id: &str, revision: &str, filename: &str) -> Result<Self> {
        Ok(Self::Http(HttpUri::hf_locator(repo_id, revision, filename)?))
    }

    /// Borrows the inner `Lrl` if this is `URL::Lrl`.
    pub fn as_lrl(&self) -> Option<&Lrl> {
        match self {
            Self::Lrl(v) => Some(v),
            _ => None,
        }
    }

    /// Borrows the inner `Mrl` if this is `URL::Mrl`.
    pub fn as_mrl(&self) -> Option<&Mrl> {
        match self {
            Self::Mrl(v) => Some(v),
            _ => None,
        }
    }

    /// Borrows the inner `Arl` if this is `URL::Arl`.
    pub fn as_arl(&self) -> Option<&Arl> {
        match self {
            Self::Arl(v) => Some(v),
            _ => None,
        }
    }

    /// Borrows the inner `HttpUri` if this is `URL::Http`.
    pub fn as_http(&self) -> Option<&HttpUri> {
        match self {
            Self::Http(v) => Some(v),
            _ => None,
        }
    }

    /// Borrows the inner `IcebergUri` if this is `URL::Iceberg`.
    pub fn as_iceberg(&self) -> Option<&IcebergUri> {
        match self {
            Self::Iceberg(v) => Some(v),
            _ => None,
        }
    }
}

#[async_trait]
impl BaseURI for URL {
    fn scheme_kind(&self) -> Scheme {
        match self {
            Self::Lrl(v) => v.scheme_kind(),
            Self::Mrl(v) => v.scheme_kind(),
            Self::Arl(v) => v.scheme_kind(),
            Self::Http(v) => v.scheme_kind(),
            Self::Iceberg(v) => v.scheme_kind(),
        }
    }

    fn scheme(&self) -> &str {
        match self {
            Self::Lrl(v) => v.scheme(),
            Self::Mrl(v) => v.scheme(),
            Self::Arl(v) => v.scheme(),
            Self::Http(v) => v.scheme(),
            Self::Iceberg(v) => v.scheme(),
        }
    }

    fn authority(&self) -> Option<&Authority> {
        match self {
            Self::Lrl(v) => v.authority(),
            Self::Mrl(v) => v.authority(),
            Self::Arl(v) => v.authority(),
            Self::Http(v) => v.authority(),
            Self::Iceberg(v) => v.authority(),
        }
    }

    fn path(&self) -> &str {
        match self {
            Self::Lrl(v) => v.path(),
            Self::Mrl(v) => v.path(),
            Self::Arl(v) => v.path(),
            Self::Http(v) => v.path(),
            Self::Iceberg(v) => v.path(),
        }
    }

    fn query(&self) -> &[(String, String)] {
        match self {
            Self::Lrl(v) => v.query(),
            Self::Mrl(v) => v.query(),
            Self::Arl(v) => v.query(),
            Self::Http(v) => v.query(),
            Self::Iceberg(v) => v.query(),
        }
    }

    fn fragment(&self) -> Option<&str> {
        match self {
            Self::Lrl(v) => v.fragment(),
            Self::Mrl(v) => v.fragment(),
            Self::Arl(v) => v.fragment(),
            Self::Http(v) => v.fragment(),
            Self::Iceberg(v) => v.fragment(),
        }
    }

    fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        match self {
            Self::Lrl(v) => v.set_scheme(scheme),
            Self::Mrl(v) => v.set_scheme(scheme),
            Self::Arl(v) => v.set_scheme(scheme),
            Self::Http(v) => v.set_scheme(scheme),
            Self::Iceberg(v) => v.set_scheme(scheme),
        }
    }

    fn set_authority(&mut self, authority: Option<Authority>) -> Result<()> {
        match self {
            Self::Lrl(v) => v.set_authority(authority),
            Self::Mrl(v) => v.set_authority(authority),
            Self::Arl(v) => v.set_authority(authority),
            Self::Http(v) => v.set_authority(authority),
            Self::Iceberg(v) => v.set_authority(authority),
        }
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        match self {
            Self::Lrl(v) => v.set_path(path),
            Self::Mrl(v) => v.set_path(path),
            Self::Arl(v) => v.set_path(path),
            Self::Http(v) => v.set_path(path),
            Self::Iceberg(v) => v.set_path(path),
        }
    }

    fn set_query(&mut self, query: Vec<(String, String)>) -> Result<()> {
        match self {
            Self::Lrl(v) => v.set_query(query),
            Self::Mrl(v) => v.set_query(query),
            Self::Arl(v) => v.set_query(query),
            Self::Http(v) => v.set_query(query),
            Self::Iceberg(v) => v.set_query(query),
        }
    }

    fn set_fragment(&mut self, fragment: Option<&str>) -> Result<()> {
        match self {
            Self::Lrl(v) => v.set_fragment(fragment),
            Self::Mrl(v) => v.set_fragment(fragment),
            Self::Arl(v) => v.set_fragment(fragment),
            Self::Http(v) => v.set_fragment(fragment),
            Self::Iceberg(v) => v.set_fragment(fragment),
        }
    }

    fn clone_box(&self) -> Box<dyn BaseURI> {
        Box::new(self.clone())
    }

    fn to_uri(&self) -> Result<URI> {
        Ok(URI::Url(self.clone()))
    }

    fn to_url(&self) -> Result<URL> {
        Ok(self.clone())
    }

    fn to_urn(&self) -> Result<URN> {
        match self {
            Self::Lrl(v) => v.to_urn(),
            Self::Mrl(v) => v.to_urn(),
            Self::Arl(v) => v.to_urn(),
            Self::Http(v) => v.to_urn(),
            Self::Iceberg(v) => v.to_urn(),
        }
    }

    async fn create(&self) -> Result<bool> {
        match self {
            Self::Lrl(v) => v.create().await,
            Self::Mrl(v) => v.create().await,
            Self::Arl(v) => v.create().await,
            Self::Http(v) => v.create().await,
            Self::Iceberg(v) => v.create().await,
        }
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_read_entry_bytes(&zspec).await;
        }
        match self {
            Self::Lrl(v) => v.read_bytes().await,
            Self::Mrl(v) => v.read_bytes().await,
            Self::Arl(v) => v.read_bytes().await,
            Self::Http(v) => v.read_bytes().await,
            Self::Iceberg(v) => v.read_bytes().await,
        }
    }

    async fn read_mmap(&self) -> Result<crate::uri::MappedBytes> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            let bytes = crate::compression::zip_read_entry_bytes(&zspec).await?;
            return Ok(crate::uri::MappedBytes::Owned(bytes::Bytes::from(bytes)));
        }
        match self {
            Self::Lrl(v) => v.read_mmap().await,
            Self::Mrl(v) => v.read_mmap().await,
            Self::Arl(v) => v.read_mmap().await,
            Self::Http(v) => v.read_mmap().await,
            Self::Iceberg(v) => v.read_mmap().await,
        }
    }

    async fn read_stream(
        &self,
        config: &crate::uri::StreamBatchConfig,
    ) -> Result<crate::uri::ByteStream> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_read_entry_stream(&zspec, config).await;
        }
        match self {
            Self::Lrl(v) => v.read_stream(config).await,
            Self::Mrl(v) => v.read_stream(config).await,
            Self::Arl(v) => v.read_stream(config).await,
            Self::Http(v) => v.read_stream(config).await,
            Self::Iceberg(v) => v.read_stream(config).await,
        }
    }

    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_write_entry_bytes(&zspec, data).await;
        }
        match self {
            Self::Lrl(v) => v.write_bytes(data).await,
            Self::Mrl(v) => v.write_bytes(data).await,
            Self::Arl(v) => v.write_bytes(data).await,
            Self::Http(v) => v.write_bytes(data).await,
            Self::Iceberg(v) => v.write_bytes(data).await,
        }
    }

    async fn write_stream(
        &self,
        stream: crate::uri::ByteStream,
        config: &crate::uri::StreamBatchConfig,
    ) -> Result<u64> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_write_entry_stream(&zspec, stream, config).await;
        }
        match self {
            Self::Lrl(v) => v.write_stream(stream, config).await,
            Self::Mrl(v) => v.write_stream(stream, config).await,
            Self::Arl(v) => v.write_stream(stream, config).await,
            Self::Http(v) => v.write_stream(stream, config).await,
            Self::Iceberg(v) => v.write_stream(stream, config).await,
        }
    }

    async fn exists(&self) -> Result<bool> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_entry_exists(&zspec).await;
        }
        match self {
            Self::Lrl(v) => v.exists().await,
            Self::Mrl(v) => v.exists().await,
            Self::Arl(v) => v.exists().await,
            Self::Http(v) => v.exists().await,
            Self::Iceberg(v) => v.exists().await,
        }
    }

    async fn ls(&self, recursive: bool) -> Result<crate::uri::UriStream> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_list_entries(&zspec, recursive).await;
        }
        match self {
            Self::Lrl(v) => v.ls(recursive).await,
            Self::Mrl(v) => v.ls(recursive).await,
            Self::Arl(v) => v.ls(recursive).await,
            Self::Http(v) => v.ls(recursive).await,
            Self::Iceberg(v) => v.ls(recursive).await,
        }
    }

    async fn glob(&self, pattern: &str) -> Result<crate::uri::UriStream> {
        if crate::compression::ZipUriSpec::parse_from_uri(self)?.is_some() {
            return crate::uri::ops::glob_uri_stream(self, pattern).await;
        }
        match self {
            Self::Lrl(v) => v.glob(pattern).await,
            Self::Mrl(v) => v.glob(pattern).await,
            Self::Arl(v) => v.glob(pattern).await,
            Self::Http(v) => v.glob(pattern).await,
            Self::Iceberg(v) => v.glob(pattern).await,
        }
    }

    async fn delete(&self) -> Result<bool> {
        if let Some(zspec) = crate::compression::ZipUriSpec::parse_from_uri(self)? {
            return crate::compression::zip_delete_entry(&zspec).await;
        }
        match self {
            Self::Lrl(v) => v.delete().await,
            Self::Mrl(v) => v.delete().await,
            Self::Arl(v) => v.delete().await,
            Self::Http(v) => v.delete().await,
            Self::Iceberg(v) => v.delete().await,
        }
    }
}

#[async_trait]
impl BaseURL for URL {}

impl fmt::Display for URL {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lrl(v) => write!(f, "{v}"),
            Self::Mrl(v) => write!(f, "{v}"),
            Self::Arl(v) => write!(f, "{v}"),
            Self::Http(v) => write!(f, "{v}"),
            Self::Iceberg(v) => write!(f, "{v}"),
        }
    }
}

impl FromStr for URL {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl From<Lrl> for URL {
    fn from(v: Lrl) -> Self {
        Self::Lrl(v)
    }
}

impl From<Mrl> for URL {
    fn from(v: Mrl) -> Self {
        Self::Mrl(v)
    }
}

impl From<Arl> for URL {
    fn from(v: Arl) -> Self {
        Self::Arl(v)
    }
}

impl From<HttpUri> for URL {
    fn from(v: HttpUri) -> Self {
        Self::Http(v)
    }
}

impl From<IcebergUri> for URL {
    fn from(v: IcebergUri) -> Self {
        Self::Iceberg(v)
    }
}

impl TryFrom<URN> for URL {
    type Error = Error;

    fn try_from(urn: URN) -> Result<Self> {
        urn.to_url()
    }
}

impl TryFrom<URI> for URL {
    type Error = Error;

    fn try_from(uri: URI) -> Result<Self> {
        uri.into_url()
    }
}

impl Serialize for URL {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for URL {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        URL::parse(&s).map_err(serde::de::Error::custom)
    }
}
