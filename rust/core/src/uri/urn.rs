//! Generic URN abstraction (`BaseURN`), adaptive `URN` enum (`Lrn | Mrn | Arn | Rfc`),
//! and RFC 8141 `RfcUrn` (`urn:<nid>:<nss>`).

use std::fmt;
use std::str::FromStr;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::aws::Arn;
use crate::error::{Error, Result};
use crate::uri::{BaseURI, Lrn, Mrn, Scheme, URI, URL, percent_decode};

/// Core abstract `BaseURN` trait extending `BaseURI` for location-independent resource names
/// (`Lrn`, `Mrn`, `Arn`, `RfcUrn`, and generic `URN`).
#[async_trait]
pub trait BaseURN: BaseURI {
    /// Logical namespace (`nid` for RFC 8141, `service` for AWS `Arn`, `namespace` for `Lrn`/`Mrn`).
    fn namespace(&self) -> &str;

    /// Namespace-specific resource identifier (`nss`, `Arn::resource`, or `Lrn::name`/`Mrn::name`).
    fn specific(&self) -> &str;

    /// Updates the logical namespace in place.
    fn set_namespace(&mut self, ns: &str) -> Result<()>;

    /// Updates the namespace-specific identifier in place.
    fn set_specific(&mut self, specific: &str) -> Result<()>;

    /// Fluent builder updating the logical namespace.
    fn with_namespace(mut self, ns: &str) -> Result<Self>
    where
        Self: Sized,
    {
        self.set_namespace(ns)?;
        Ok(self)
    }

    /// Fluent builder updating the namespace-specific identifier.
    fn with_specific(mut self, specific: &str) -> Result<Self>
    where
        Self: Sized,
    {
        self.set_specific(specific)?;
        Ok(self)
    }

    /// Resolves this logical name into a concrete callable `URL` (`Lrl`, `Mrl`, or `Arl`) when supported.
    fn resolve_url(&self) -> Result<URL>;

    /// Best-effort creation for this `BaseURN`: resolves to a concrete `URL` and creates it
    /// when supported, or returns `Ok(false)` gracefully for purely logical names.
    async fn create_urn(&self) -> Result<bool> {
        match self.resolve_url() {
            Ok(url) => url.create().await,
            Err(_) => Ok(false),
        }
    }

    /// Best-effort deletion for this `BaseURN`: resolves to a concrete `URL` and deletes it
    /// when supported, or returns `Ok(false)` gracefully for purely logical names.
    async fn delete_urn(&self) -> Result<bool> {
        match self.resolve_url() {
            Ok(url) => url.delete().await,
            Err(_) => Ok(false),
        }
    }
}

/// RFC 8141 Uniform Resource Name (`urn:<nid>:<nss>[?+<r>][?=<q>][#<f>]`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RfcUrn {
    /// Namespace Identifier (normalized lowercase, 2..=32 chars).
    pub nid: String,
    /// Namespace-Specific String.
    pub nss: String,
    full_path: String,
    /// Optional resolution component (`?+...`).
    pub r_component: Option<String>,
    /// Optional query component (`?=...`).
    pub q_component: Option<String>,
    /// Optional fragment component (`#...`).
    pub f_component: Option<String>,
}

impl RfcUrn {
    /// Constructs a normalized `RfcUrn` (permissively trims whitespace and lowercases `nid`).
    pub fn new(nid: impl Into<String>, nss: impl Into<String>) -> Result<Self> {
        let nid = nid.into().trim().to_ascii_lowercase();
        let nss = nss.into().trim().to_string();
        if !is_valid_nid(&nid) {
            return Err(Error::Config(format!("invalid URN namespace id '{nid}'")));
        }
        if nss.is_empty() {
            return Err(Error::Config(
                "URN namespace-specific string cannot be empty".to_string(),
            ));
        }
        let full_path = format!("{nid}:{nss}");
        Ok(Self {
            nid,
            nss,
            full_path,
            r_component: None,
            q_component: None,
            f_component: None,
        })
    }

    /// Parses an RFC 8141 `urn:<nid>:<nss>` string.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let (scheme_part, rest) = trimmed
            .split_once(':')
            .ok_or_else(|| Error::Config(format!("URN must start with 'urn:': '{trimmed}'")))?;
        if Scheme::parse(scheme_part)? != Scheme::Urn {
            return Err(Error::Config(format!(
                "URN must start with 'urn:': '{trimmed}'"
            )));
        }

        let (before_f, f_component) = match rest.split_once('#') {
            Some((left, f)) => (left, Some(percent_decode(f)?)),
            None => (rest, None),
        };

        let (before_q, q_component) = match before_f.split_once("?=") {
            Some((left, q)) => (left, Some(percent_decode(q)?)),
            None => (before_f, None),
        };

        let (id_part, r_component) = match before_q.split_once("?+") {
            Some((left, r)) => (left, Some(percent_decode(r)?)),
            None => (before_q, None),
        };

        let (nid, nss) = id_part
            .split_once(':')
            .ok_or_else(|| Error::Config(format!("URN missing '<nid>:<nss>': '{trimmed}'")))?;

        let mut urn = Self::new(nid, nss)?;
        urn.r_component = r_component;
        urn.q_component = q_component;
        urn.f_component = f_component;
        Ok(urn)
    }

    /// Getter for RFC 8141 r-component (`?+...`).
    pub fn r_component(&self) -> Option<&str> {
        self.r_component.as_deref()
    }

    /// Setter for RFC 8141 r-component (`?+...`).
    pub fn set_r(&mut self, r: Option<&str>) {
        self.r_component = r.map(ToString::to_string);
    }

    /// Fluent builder attaching an RFC 8141 r-component (`?+...`).
    pub fn with_r(mut self, r: impl Into<String>) -> Self {
        self.r_component = Some(r.into());
        self
    }

    /// Getter for RFC 8141 q-component (`?=...`).
    pub fn q_component(&self) -> Option<&str> {
        self.q_component.as_deref()
    }

    /// Setter for RFC 8141 q-component (`?=...`).
    pub fn set_q(&mut self, q: Option<&str>) {
        self.q_component = q.map(ToString::to_string);
    }

    /// Fluent builder attaching an RFC 8141 q-component (`?=...`).
    pub fn with_q(mut self, q: impl Into<String>) -> Self {
        self.q_component = Some(q.into());
        self
    }

    /// Getter for RFC 8141 f-component (`#...`).
    pub fn f_component(&self) -> Option<&str> {
        self.f_component.as_deref()
    }

    /// Setter for RFC 8141 f-component (`#...`).
    pub fn set_f(&mut self, f: Option<&str>) {
        self.f_component = f.map(ToString::to_string);
    }

    /// Fluent builder attaching a fragment (`#...`).
    pub fn with_f(mut self, f: impl Into<String>) -> Self {
        self.f_component = Some(f.into());
        self
    }

    /// Builds a canonical Yggdryl model URN: `urn:yggdryl:model:<family>:<id>`.
    pub fn model(family: &str, model_id: &str) -> Self {
        let nss = format!("model:{family}:{model_id}");
        let full_path = format!("yggdryl:{nss}");
        Self {
            nid: "yggdryl".to_string(),
            nss,
            full_path,
            r_component: None,
            q_component: None,
            f_component: None,
        }
    }

    /// Builds a canonical Yggdryl cache URN: `urn:yggdryl:cache:<source>:<namespace>:<revision>:<filename>`.
    pub fn cache(source: &str, namespace: &str, revision: &str, filename: &str) -> Self {
        let nss = format!("cache:{source}:{namespace}:{revision}:{filename}");
        let full_path = format!("yggdryl:{nss}");
        Self {
            nid: "yggdryl".to_string(),
            nss,
            full_path,
            r_component: None,
            q_component: None,
            f_component: None,
        }
    }

    fn rebuild_full_path(&mut self) {
        self.full_path = format!("{}:{}", self.nid, self.nss);
    }
}

#[async_trait]
impl BaseURI for RfcUrn {
    fn scheme_kind(&self) -> Scheme {
        Scheme::Urn
    }

    fn scheme(&self) -> &str {
        "urn"
    }

    fn path(&self) -> &str {
        &self.full_path
    }

    fn fragment(&self) -> Option<&str> {
        self.f_component.as_deref()
    }

    fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        if scheme != Scheme::Urn {
            return Err(Error::Config(format!(
                "RfcUrn only supports scheme 'urn', not '{}'",
                scheme.as_str()
            )));
        }
        Ok(())
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        let (nid, nss) = path
            .split_once(':')
            .ok_or_else(|| Error::Config(format!("RFC URN path must be '<nid>:<nss>': '{path}'")))?;
        let rebuilt = Self::new(nid, nss)?;
        self.nid = rebuilt.nid;
        self.nss = rebuilt.nss;
        self.full_path = rebuilt.full_path;
        Ok(())
    }

    fn set_fragment(&mut self, fragment: Option<&str>) -> Result<()> {
        self.f_component = fragment.map(ToString::to_string);
        Ok(())
    }

    fn clone_box(&self) -> Box<dyn BaseURI> {
        Box::new(self.clone())
    }

    fn to_uri(&self) -> Result<URI> {
        Ok(URI::Urn(URN::Rfc(self.clone())))
    }

    fn to_url(&self) -> Result<URL> {
        self.resolve_url()
    }

    fn to_urn(&self) -> Result<URN> {
        Ok(URN::Rfc(self.clone()))
    }

    async fn create(&self) -> Result<bool> {
        if let Ok(url) = self.resolve_url() {
            return url.create().await;
        }
        Ok(false)
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        if let Ok(url) = self.resolve_url() {
            return url.read_bytes().await;
        }
        Err(Error::Unsupported(format!(
            "RFC URN '{self}' is a logical name without a bound storage locator"
        )))
    }

    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        if let Ok(url) = self.resolve_url() {
            return url.write_bytes(data).await;
        }
        Err(Error::Unsupported(format!(
            "RFC URN '{self}' is a logical name without a bound storage locator"
        )))
    }

    async fn exists(&self) -> Result<bool> {
        if let Ok(url) = self.resolve_url() {
            return url.exists().await;
        }
        Ok(false)
    }

    async fn delete(&self) -> Result<bool> {
        if let Ok(url) = self.resolve_url() {
            return url.delete().await;
        }
        Ok(false)
    }
}

#[async_trait]
impl BaseURN for RfcUrn {
    fn namespace(&self) -> &str {
        &self.nid
    }

    fn specific(&self) -> &str {
        &self.nss
    }

    fn set_namespace(&mut self, ns: &str) -> Result<()> {
        let lower = ns.trim().to_ascii_lowercase();
        if !is_valid_nid(&lower) {
            return Err(Error::Config(format!("invalid URN namespace id '{ns}'")));
        }
        self.nid = lower;
        self.rebuild_full_path();
        Ok(())
    }

    fn set_specific(&mut self, specific: &str) -> Result<()> {
        if specific.is_empty() {
            return Err(Error::Config(
                "URN namespace-specific string cannot be empty".to_string(),
            ));
        }
        self.nss = specific.to_string();
        self.rebuild_full_path();
        Ok(())
    }

    fn resolve_url(&self) -> Result<URL> {
        // Rehydrate `urn:yggdryl:<http|https|ws|wss|hf|iceberg>:...` back into a concrete `URL`!
        if self.nid == "yggdryl" {
            if let Some((scheme_str, rest)) = self.nss.split_once(':') {
                if let Ok(scheme) = Scheme::parse(scheme_str) {
                    if scheme.is_http() || scheme.is_hf() {
                        let candidate = format!("{}://{rest}", scheme.as_str());
                        let mut url = URL::parse(&candidate)?;
                        if let Some(frag) = &self.f_component {
                            let _ = url.set_fragment(Some(frag));
                        }
                        return Ok(url);
                    }
                    if scheme.is_iceberg() {
                        let slashed = rest.replace(':', "/");
                        let candidate = format!("iceberg://{slashed}");
                        let mut url = URL::parse(&candidate)?;
                        if let Some(frag) = &self.f_component {
                            let _ = url.set_fragment(Some(frag));
                        }
                        return Ok(url);
                    }
                }
            }
        }
        Err(Error::Unsupported(format!(
            "RFC URN '{self}' does not map directly to a concrete URL"
        )))
    }
}

fn is_valid_nid(nid: &str) -> bool {
    let bytes = nid.as_bytes();
    if bytes.len() < 2 || bytes.len() > 32 {
        return false;
    }
    bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

impl fmt::Display for RfcUrn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "urn:{}:{}", self.nid, self.nss)?;
        if let Some(r) = &self.r_component {
            write!(f, "?+{r}")?;
        }
        if let Some(q) = &self.q_component {
            write!(f, "?={q}")?;
        }
        if let Some(frag) = &self.f_component {
            write!(f, "#{frag}")?;
        }
        Ok(())
    }
}

impl FromStr for RfcUrn {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl Serialize for RfcUrn {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for RfcUrn {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        RfcUrn::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// Generic adaptive `URN` enum redirecting transparently via `Scheme::redirect_urn`:
/// - `Lrn` (Disk Local Resource Name: `lrn:<namespace>:<name>`)
/// - `Mrn` (Memory Resource Name: `mrn:<namespace>:<name>`)
/// - `Arn` (Amazon Resource Name: `arn:aws:...`)
/// - `Rfc` (RFC 8141 URN: `urn:<nid>:<nss>`)
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum URN {
    /// Local Disk Resource Name resolving to disk `Lrl`.
    Lrn(Lrn),
    /// Memory RAM Resource Name resolving to RAM `Mrl`.
    Mrn(Mrn),
    /// Amazon Resource Name resolving to AWS `Arl`.
    Arn(Arn),
    /// Generic RFC 8141 URN.
    Rfc(RfcUrn),
}

impl URN {
    /// Parses any resource name (`arn:...`, `lrn:...`, `mrn:...`, `urn:...`) via `Scheme::redirect_urn`.
    pub fn parse(raw: &str) -> Result<Self> {
        Scheme::redirect_urn(raw)
    }

    /// Convenience builder for a Yggdryl model URN (`urn:yggdryl:model:<family>:<id>`).
    pub fn model(family: &str, model_id: &str) -> Self {
        Self::Rfc(RfcUrn::model(family, model_id))
    }

    /// Convenience builder for a Disk-backed `URN::Lrn`.
    pub fn disk(namespace: impl Into<String>, name: impl Into<String>) -> Result<Self> {
        Ok(Self::Lrn(Lrn::new(namespace, name)?))
    }

    /// Convenience builder for a RAM-backed `URN::Mrn`.
    pub fn mem(namespace: impl Into<String>, name: impl Into<String>) -> Result<Self> {
        Ok(Self::Mrn(Mrn::new(namespace, name)?))
    }

    /// Borrows the inner `Lrn` if this is `URN::Lrn`.
    pub fn as_lrn(&self) -> Option<&Lrn> {
        match self {
            Self::Lrn(v) => Some(v),
            _ => None,
        }
    }

    /// Borrows the inner `Mrn` if this is `URN::Mrn`.
    pub fn as_mrn(&self) -> Option<&Mrn> {
        match self {
            Self::Mrn(v) => Some(v),
            _ => None,
        }
    }

    /// Borrows the inner `Arn` if this is `URN::Arn`.
    pub fn as_arn(&self) -> Option<&Arn> {
        match self {
            Self::Arn(v) => Some(v),
            _ => None,
        }
    }

    /// Borrows the inner `RfcUrn` if this is `URN::Rfc`.
    pub fn as_rfc(&self) -> Option<&RfcUrn> {
        match self {
            Self::Rfc(v) => Some(v),
            _ => None,
        }
    }
}

#[async_trait]
impl BaseURI for URN {
    fn scheme_kind(&self) -> Scheme {
        match self {
            Self::Lrn(v) => v.scheme_kind(),
            Self::Mrn(v) => v.scheme_kind(),
            Self::Arn(v) => v.scheme_kind(),
            Self::Rfc(v) => v.scheme_kind(),
        }
    }

    fn scheme(&self) -> &str {
        match self {
            Self::Lrn(v) => v.scheme(),
            Self::Mrn(v) => v.scheme(),
            Self::Arn(v) => v.scheme(),
            Self::Rfc(v) => v.scheme(),
        }
    }

    fn path(&self) -> &str {
        match self {
            Self::Lrn(v) => v.path(),
            Self::Mrn(v) => v.path(),
            Self::Arn(v) => v.path(),
            Self::Rfc(v) => v.path(),
        }
    }

    fn fragment(&self) -> Option<&str> {
        match self {
            Self::Lrn(v) => v.fragment(),
            Self::Mrn(v) => v.fragment(),
            Self::Arn(v) => v.fragment(),
            Self::Rfc(v) => v.fragment(),
        }
    }

    fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        match self {
            Self::Lrn(v) => v.set_scheme(scheme),
            Self::Mrn(v) => v.set_scheme(scheme),
            Self::Arn(v) => v.set_scheme(scheme),
            Self::Rfc(v) => v.set_scheme(scheme),
        }
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        match self {
            Self::Lrn(v) => v.set_path(path),
            Self::Mrn(v) => v.set_path(path),
            Self::Arn(v) => v.set_path(path),
            Self::Rfc(v) => v.set_path(path),
        }
    }

    fn set_fragment(&mut self, fragment: Option<&str>) -> Result<()> {
        match self {
            Self::Lrn(v) => v.set_fragment(fragment),
            Self::Mrn(v) => v.set_fragment(fragment),
            Self::Arn(v) => v.set_fragment(fragment),
            Self::Rfc(v) => v.set_fragment(fragment),
        }
    }

    fn clone_box(&self) -> Box<dyn BaseURI> {
        Box::new(self.clone())
    }

    fn to_uri(&self) -> Result<URI> {
        Ok(URI::Urn(self.clone()))
    }

    fn to_url(&self) -> Result<URL> {
        self.resolve_url()
    }

    fn to_urn(&self) -> Result<URN> {
        Ok(self.clone())
    }

    async fn create(&self) -> Result<bool> {
        match self {
            Self::Lrn(v) => v.create().await,
            Self::Mrn(v) => v.create().await,
            Self::Arn(v) => v.create().await,
            Self::Rfc(v) => v.create().await,
        }
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        match self {
            Self::Lrn(v) => v.read_bytes().await,
            Self::Mrn(v) => v.read_bytes().await,
            Self::Arn(v) => v.read_bytes().await,
            Self::Rfc(v) => v.read_bytes().await,
        }
    }

    async fn read_mmap(&self) -> Result<crate::uri::MappedBytes> {
        match self {
            Self::Lrn(v) => v.read_mmap().await,
            Self::Mrn(v) => v.read_mmap().await,
            Self::Arn(v) => v.read_mmap().await,
            Self::Rfc(v) => v.read_mmap().await,
        }
    }

    async fn read_stream(
        &self,
        config: &crate::uri::StreamBatchConfig,
    ) -> Result<crate::uri::ByteStream> {
        match self {
            Self::Lrn(v) => v.read_stream(config).await,
            Self::Mrn(v) => v.read_stream(config).await,
            Self::Arn(v) => v.read_stream(config).await,
            Self::Rfc(v) => v.read_stream(config).await,
        }
    }

    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        match self {
            Self::Lrn(v) => v.write_bytes(data).await,
            Self::Mrn(v) => v.write_bytes(data).await,
            Self::Arn(v) => v.write_bytes(data).await,
            Self::Rfc(v) => v.write_bytes(data).await,
        }
    }

    async fn write_stream(
        &self,
        stream: crate::uri::ByteStream,
        config: &crate::uri::StreamBatchConfig,
    ) -> Result<u64> {
        match self {
            Self::Lrn(v) => v.write_stream(stream, config).await,
            Self::Mrn(v) => v.write_stream(stream, config).await,
            Self::Arn(v) => v.write_stream(stream, config).await,
            Self::Rfc(v) => v.write_stream(stream, config).await,
        }
    }

    async fn exists(&self) -> Result<bool> {
        match self {
            Self::Lrn(v) => v.exists().await,
            Self::Mrn(v) => v.exists().await,
            Self::Arn(v) => v.exists().await,
            Self::Rfc(v) => v.exists().await,
        }
    }

    async fn ls(&self, recursive: bool) -> Result<crate::uri::UriStream> {
        match self {
            Self::Lrn(v) => v.ls(recursive).await,
            Self::Mrn(v) => v.ls(recursive).await,
            Self::Arn(v) => v.ls(recursive).await,
            Self::Rfc(v) => {
                if let Ok(url) = v.resolve_url() {
                    url.ls(recursive).await
                } else {
                    v.ls(recursive).await
                }
            }
        }
    }

    async fn glob(&self, pattern: &str) -> Result<crate::uri::UriStream> {
        match self {
            Self::Lrn(v) => v.glob(pattern).await,
            Self::Mrn(v) => v.glob(pattern).await,
            Self::Arn(v) => v.glob(pattern).await,
            Self::Rfc(v) => {
                if let Ok(url) = v.resolve_url() {
                    url.glob(pattern).await
                } else {
                    v.glob(pattern).await
                }
            }
        }
    }

    async fn delete(&self) -> Result<bool> {
        match self {
            Self::Lrn(v) => v.delete().await,
            Self::Mrn(v) => v.delete().await,
            Self::Arn(v) => v.delete().await,
            Self::Rfc(v) => v.delete().await,
        }
    }
}

#[async_trait]
impl BaseURN for URN {
    fn namespace(&self) -> &str {
        match self {
            Self::Lrn(v) => v.namespace(),
            Self::Mrn(v) => v.namespace(),
            Self::Arn(v) => v.namespace(),
            Self::Rfc(v) => v.namespace(),
        }
    }

    fn specific(&self) -> &str {
        match self {
            Self::Lrn(v) => v.specific(),
            Self::Mrn(v) => v.specific(),
            Self::Arn(v) => v.specific(),
            Self::Rfc(v) => v.specific(),
        }
    }

    fn set_namespace(&mut self, ns: &str) -> Result<()> {
        match self {
            Self::Lrn(v) => v.set_namespace(ns),
            Self::Mrn(v) => v.set_namespace(ns),
            Self::Arn(v) => v.set_namespace(ns),
            Self::Rfc(v) => v.set_namespace(ns),
        }
    }

    fn set_specific(&mut self, specific: &str) -> Result<()> {
        match self {
            Self::Lrn(v) => v.set_specific(specific),
            Self::Mrn(v) => v.set_specific(specific),
            Self::Arn(v) => v.set_specific(specific),
            Self::Rfc(v) => v.set_specific(specific),
        }
    }

    fn resolve_url(&self) -> Result<URL> {
        match self {
            Self::Lrn(v) => v.resolve_url(),
            Self::Mrn(v) => v.resolve_url(),
            Self::Arn(v) => v.resolve_url(),
            Self::Rfc(v) => v.resolve_url(),
        }
    }
}

impl fmt::Display for URN {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lrn(v) => write!(f, "{v}"),
            Self::Mrn(v) => write!(f, "{v}"),
            Self::Arn(v) => write!(f, "{v}"),
            Self::Rfc(v) => write!(f, "{v}"),
        }
    }
}

impl FromStr for URN {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl From<Lrn> for URN {
    fn from(v: Lrn) -> Self {
        Self::Lrn(v)
    }
}

impl From<Mrn> for URN {
    fn from(v: Mrn) -> Self {
        Self::Mrn(v)
    }
}

impl From<Arn> for URN {
    fn from(v: Arn) -> Self {
        Self::Arn(v)
    }
}

impl From<RfcUrn> for URN {
    fn from(v: RfcUrn) -> Self {
        Self::Rfc(v)
    }
}

impl TryFrom<URL> for URN {
    type Error = Error;

    fn try_from(url: URL) -> Result<Self> {
        url.to_urn()
    }
}

impl TryFrom<URI> for URN {
    type Error = Error;

    fn try_from(uri: URI) -> Result<Self> {
        uri.into_urn()
    }
}

impl Serialize for URN {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for URN {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        URN::parse(&s).map_err(serde::de::Error::custom)
    }
}
