//! Full-featured HTTP/HTTPS/WS/WSS/HF URI implementation (`HttpUri`) with
//! default-port awareness, origin/TLS/WebSocket transforms, full getters/setters/`with_*`,
//! HuggingFace Hub builders, and async HTTP byte I/O.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use async_trait::async_trait;
#[cfg(not(target_arch = "wasm32"))]
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::uri::{
    Authority, BaseURI, BaseURL, RawUri, RfcUrn, Scheme, URI, URL, URN,
    encode_canonical_segments, percent_decode,
};

/// Full-featured HTTP/HTTPS/WebSocket/HuggingFace locator URI (`http://`, `https://`,
/// `ws://`, `wss://`, `hf://`, `huggingface://`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HttpUri {
    scheme: Scheme,
    inner: RawUri,
}

impl HttpUri {
    /// Creates a new `HttpUri` with the given HTTP/WS/HF `Scheme` and host.
    pub fn new(scheme: Scheme, host: impl Into<String>) -> Result<Self> {
        ensure_http_family(&scheme)?;
        let host = host.into().trim().to_ascii_lowercase();
        if host.is_empty() {
            return Err(Error::Config("HttpUri requires a non-empty host".to_string()));
        }
        let inner = RawUri::new(scheme.as_str(), "/").with_authority_value(Authority::new(host, None));
        Ok(Self { scheme, inner })
    }

    /// Creates an `http://<host>/` URI.
    pub fn http(host: impl Into<String>) -> Result<Self> {
        Self::new(Scheme::Http, host)
    }

    /// Creates an `https://<host>/` URI.
    pub fn https(host: impl Into<String>) -> Result<Self> {
        Self::new(Scheme::Https, host)
    }

    /// Creates a `ws://<host>/` URI.
    pub fn ws(host: impl Into<String>) -> Result<Self> {
        Self::new(Scheme::Ws, host)
    }

    /// Creates a `wss://<host>/` URI.
    pub fn wss(host: impl Into<String>) -> Result<Self> {
        Self::new(Scheme::Wss, host)
    }

    /// Parses any `http://`, `https://`, `ws://`, `wss://`, `hf://`, or `huggingface://` string.
    pub fn parse(raw: &str) -> Result<Self> {
        let uri = RawUri::parse(raw)?;
        Self::try_from_raw(uri)
    }

    /// Validates and normalizes a `RawUri` into an `HttpUri`.
    pub fn try_from_raw(mut uri: RawUri) -> Result<Self> {
        let scheme = Scheme::parse(&uri.scheme)?;
        ensure_http_family(&scheme)?;
        uri.scheme = scheme.as_str().to_string();

        let has_host = uri
            .authority
            .as_ref()
            .map(|a| !a.host.trim().is_empty())
            .unwrap_or(false);
        if !has_host {
            return Err(Error::Config(format!("HTTP URI '{uri}' is missing a host")));
        }

        if let Some(auth) = uri.authority.as_mut() {
            auth.host = auth.host.trim().to_ascii_lowercase();
            // Strip redundant default port (`:80` for http/ws, `:443` for https/wss).
            if auth.port.is_some() && auth.port == scheme.default_port() {
                auth.port = None;
            }
        }

        if uri.path.is_empty() {
            uri.path = "/".to_string();
        } else {
            let decoded = percent_decode(&uri.path)?;
            uri.path = encode_canonical_segments(&decoded, false);
        }

        Ok(Self { scheme, inner: uri })
    }

    /// Builds a HuggingFace Hub resolve URL: `{endpoint}/{repo_id}/resolve/{revision}/{filename}`.
    pub fn hf_resolve(endpoint: &str, repo_id: &str, revision: &str, filename: &str) -> Result<Self> {
        let base = Self::parse(endpoint)?;
        Ok(base
            .join_path(repo_id)
            .join_path("resolve")
            .join_path(revision)
            .join_path(filename))
    }

    /// Builds a HuggingFace Hub model search URL with properly encoded query arguments.
    pub fn hf_search(endpoint: &str, search: &str, limit: usize, tag: Option<&str>) -> Result<Self> {
        let mut url = Self::parse(endpoint)?
            .join_path("api")
            .join_path("models")
            .with_query_param("search", search)?
            .with_query_param("limit", &limit.clamp(1, 50).to_string())?;
        if let Some(filter) = tag {
            url = url.with_query_param("filter", filter)?;
        }
        Ok(url)
    }

    /// Builds a canonical `hf://{owner}/{repo}/{filename}?revision={revision}` locator URI.
    pub fn hf_locator(repo_id: &str, revision: &str, filename: &str) -> Result<Self> {
        let (owner, repo) = repo_id
            .split_once('/')
            .ok_or_else(|| Error::Config(format!("invalid HF repo_id '{repo_id}'")))?;
        let raw = RawUri::new("hf", format!("/{repo}/{filename}"))
            .with_authority_value(Authority::new(owner.to_ascii_lowercase(), None))
            .with_query_value("revision", revision);
        Self::try_from_raw(raw)
    }

    /// Returns `true` if this URI uses TLS (`https://` or `wss://`).
    pub fn is_tls(&self) -> bool {
        self.scheme.is_tls()
    }

    /// Returns `true` if this URI is a WebSocket (`ws://` or `wss://`).
    pub fn is_websocket(&self) -> bool {
        self.scheme.is_websocket()
    }

    /// Returns `true` if this URI is a HuggingFace Hub locator (`hf://`).
    pub fn is_hf(&self) -> bool {
        self.scheme.is_hf()
    }

    /// Returns the explicit port if set, otherwise the scheme default port (`80` or `443`).
    pub fn effective_port(&self) -> Option<u16> {
        self.port().or_else(|| self.scheme.default_port())
    }

    /// Returns the RFC 6454 origin (`<scheme>://<host>[:<port>]`).
    pub fn origin(&self) -> String {
        let host = self.host_header().unwrap_or_default();
        format!("{}://{host}", self.scheme.as_str())
    }

    /// Returns a cloned copy upgraded to TLS (`http` -> `https`, `ws` -> `wss`).
    pub fn upgrade_tls(&self) -> Self {
        let mut cloned = self.clone();
        let next = match cloned.scheme {
            Scheme::Http => Scheme::Https,
            Scheme::Ws => Scheme::Wss,
            ref other => other.clone(),
        };
        let _ = cloned.set_scheme(next);
        cloned
    }

    /// Returns a cloned copy downgraded from TLS (`https` -> `http`, `wss` -> `ws`).
    pub fn downgrade_tls(&self) -> Self {
        let mut cloned = self.clone();
        let next = match cloned.scheme {
            Scheme::Https => Scheme::Http,
            Scheme::Wss => Scheme::Ws,
            ref other => other.clone(),
        };
        let _ = cloned.set_scheme(next);
        cloned
    }

    /// Converts HTTP(S) to WS(S), preserving TLS state.
    pub fn to_websocket(&self) -> Self {
        let mut cloned = self.clone();
        let next = match cloned.scheme {
            Scheme::Http => Scheme::Ws,
            Scheme::Https => Scheme::Wss,
            ref other => other.clone(),
        };
        let _ = cloned.set_scheme(next);
        cloned
    }

    /// Joins a relative path segment cleanly onto this URI's path.
    pub fn join_path(&self, segment: &str) -> Self {
        let mut cloned = self.clone();
        cloned.inner = cloned.inner.join_path(segment);
        cloned
    }

    /// Returns the decoded last path segment (file name), if present.
    pub fn file_name(&self) -> Option<String> {
        let decoded = percent_decode(&self.inner.path).ok()?;
        decoded
            .rsplit('/')
            .find(|s| !s.is_empty())
            .map(ToString::to_string)
    }

    /// Returns the file extension (without leading `.`) of the final path segment, if any.
    pub fn extension(&self) -> Option<String> {
        let name = self.file_name()?;
        let (_, ext) = name.rsplit_once('.')?;
        if ext.is_empty() {
            None
        } else {
            Some(ext.to_string())
        }
    }

    /// Returns the parent directory `HttpUri`.
    pub fn parent(&self) -> Option<Self> {
        let decoded = percent_decode(&self.inner.path).ok()?;
        let trimmed = decoded.trim_end_matches('/');
        let (parent_part, _) = trimmed.rsplit_once('/')?;
        let mut cloned = self.clone();
        let _ = cloned.set_path(if parent_part.is_empty() { "/" } else { parent_part });
        Some(cloned)
    }

    /// Borrows the underlying `RawUri`.
    pub fn as_raw(&self) -> &RawUri {
        &self.inner
    }

    /// Resolves `hf://` locators to their callable `https://` Hub URL (or returns `self` for HTTP/HTTPS).
    pub fn to_http_url(&self) -> Result<String> {
        match self.scheme {
            Scheme::Http | Scheme::Https => Ok(self.to_string()),
            Scheme::Hf => {
                let owner = self
                    .host()
                    .ok_or_else(|| Error::Config(format!("hf URL missing owner: '{self}'")))?;
                let segs = self.segments();
                if segs.len() < 2 {
                    return Err(Error::Config(format!("invalid hf URL '{self}'")));
                }
                let repo_id = format!("{owner}/{}", segs[0]);
                let filename = segs[1..].join("/");
                let rev = self.query_param("revision").unwrap_or("main");
                let endpoint = std::env::var("HF_ENDPOINT")
                    .unwrap_or_else(|_| "https://huggingface.co".to_string());
                Ok(Self::hf_resolve(&endpoint, &repo_id, rev, &filename)?.to_string())
            }
            ref other => Err(Error::Unsupported(format!(
                "URI scheme '{}' does not support direct HTTP byte I/O",
                other.as_str()
            ))),
        }
    }

    /// Performs an HTTP GET with custom request headers and returns the response bytes.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn get_with_headers(&self, extra_headers: &[(&str, &str)]) -> Result<Vec<u8>> {
        let http_url = self.to_http_url()?;
        let headers = build_header_map(extra_headers)?;
        let resp = reqwest::Client::new()
            .get(&http_url)
            .headers(headers)
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(Error::Network(format!(
                "HTTP {} reading {http_url}",
                resp.status()
            )));
        }
        Ok(resp.bytes().await?.to_vec())
    }

    /// Performs an HTTP GET with custom request headers and returns the response bytes.
    #[cfg(target_arch = "wasm32")]
    pub async fn get_with_headers(&self, _extra_headers: &[(&str, &str)]) -> Result<Vec<u8>> {
        let _ = self.to_http_url()?;
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    /// Performs an HTTP POST with optional `Content-Type` header and returns response bytes.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn post_bytes(&self, body: &[u8], content_type: Option<&str>) -> Result<Vec<u8>> {
        let http_url = self.to_http_url()?;
        let mut req = reqwest::Client::new().post(&http_url).body(body.to_vec());
        if let Some(ct) = content_type {
            req = req.header(CONTENT_TYPE, ct);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            return Err(Error::Network(format!(
                "HTTP {} posting to {http_url}",
                resp.status()
            )));
        }
        Ok(resp.bytes().await?.to_vec())
    }

    /// Performs an HTTP POST with optional `Content-Type` header and returns response bytes.
    #[cfg(target_arch = "wasm32")]
    pub async fn post_bytes(&self, _body: &[u8], _content_type: Option<&str>) -> Result<Vec<u8>> {
        let _ = self.to_http_url()?;
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    /// Performs an HTTP HEAD request and returns response headers as a sorted map.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn head_headers(&self) -> Result<BTreeMap<String, String>> {
        let http_url = self.to_http_url()?;
        let resp = reqwest::Client::new().head(&http_url).send().await?;
        if !resp.status().is_success() {
            return Err(Error::Network(format!(
                "HTTP {} inspecting {http_url}",
                resp.status()
            )));
        }
        let mut out = BTreeMap::new();
        for (k, v) in resp.headers() {
            if let Ok(val) = v.to_str() {
                out.insert(k.as_str().to_string(), val.to_string());
            }
        }
        Ok(out)
    }

    /// Performs an HTTP HEAD request and returns response headers as a sorted map.
    #[cfg(target_arch = "wasm32")]
    pub async fn head_headers(&self) -> Result<BTreeMap<String, String>> {
        let _ = self.to_http_url()?;
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    /// Converts this `HttpUri` into an RFC 8141 `RfcUrn` (`urn:yggdryl:<scheme>:<host><path>`).
    pub fn to_rfc_urn(&self) -> Result<RfcUrn> {
        let host = self.host_header().unwrap_or_default();
        let clean_path = self.path().trim_start_matches('/');
        let nss = if clean_path.is_empty() {
            format!("{}:{host}", self.scheme.as_str())
        } else {
            format!("{}:{host}/{clean_path}", self.scheme.as_str())
        };
        let mut urn = RfcUrn::new("yggdryl", nss)?;
        if let Some(frag) = self.fragment() {
            urn.set_fragment(Some(frag))?;
        }
        Ok(urn)
    }
}

fn ensure_http_family(scheme: &Scheme) -> Result<()> {
    if matches!(
        scheme,
        Scheme::Http | Scheme::Https | Scheme::Ws | Scheme::Wss | Scheme::Hf
    ) {
        Ok(())
    } else {
        Err(Error::Config(format!(
            "unsupported HttpUri scheme '{}' (expected http, https, ws, wss, or hf)",
            scheme.as_str()
        )))
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn build_header_map(pairs: &[(&str, &str)]) -> Result<HeaderMap> {
    let mut map = HeaderMap::new();
    for (k, v) in pairs {
        let name = HeaderName::from_bytes(k.as_bytes())
            .map_err(|e| Error::Config(format!("invalid HTTP header name '{k}': {e}")))?;
        let val = HeaderValue::from_str(v)
            .map_err(|e| Error::Config(format!("invalid HTTP header value for '{k}': {e}")))?;
        map.insert(name, val);
    }
    Ok(map)
}

#[async_trait]
impl BaseURI for HttpUri {
    fn scheme_kind(&self) -> Scheme {
        self.scheme.clone()
    }

    fn scheme(&self) -> &str {
        self.scheme.as_str()
    }

    fn authority(&self) -> Option<&Authority> {
        self.inner.authority.as_ref()
    }

    fn path(&self) -> &str {
        if self.inner.path.is_empty() {
            "/"
        } else {
            &self.inner.path
        }
    }

    fn query(&self) -> &[(String, String)] {
        &self.inner.query
    }

    fn fragment(&self) -> Option<&str> {
        self.inner.fragment.as_deref()
    }

    fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        ensure_http_family(&scheme)?;
        self.scheme = scheme.clone();
        self.inner.scheme = scheme.as_str().to_string();
        if let Some(auth) = self.inner.authority.as_mut() {
            if auth.port.is_some() && auth.port == scheme.default_port() {
                auth.port = None;
            }
        }
        Ok(())
    }

    fn set_authority(&mut self, authority: Option<Authority>) -> Result<()> {
        let mut auth = authority
            .filter(|a| !a.host.trim().is_empty())
            .ok_or_else(|| Error::Config("HttpUri requires a non-empty host".to_string()))?;
        auth.host = auth.host.trim().to_ascii_lowercase();
        if auth.port.is_some() && auth.port == self.scheme.default_port() {
            auth.port = None;
        }
        self.inner.authority = Some(auth);
        Ok(())
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        let decoded = percent_decode(path)?;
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
        Ok(URI::Url(URL::Http(self.clone())))
    }

    fn to_url(&self) -> Result<URL> {
        Ok(URL::Http(self.clone()))
    }

    fn to_urn(&self) -> Result<URN> {
        Ok(URN::Rfc(self.to_rfc_urn()?))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn create(&self) -> Result<bool> {
        let Ok(http_url) = self.to_http_url() else {
            return Ok(false);
        };
        if self.exists().await.unwrap_or(false) {
            return Ok(false);
        }
        match reqwest::Client::new()
            .put(&http_url)
            .body(Vec::new())
            .send()
            .await
        {
            Ok(resp) => Ok(resp.status().is_success()),
            Err(_) => Ok(false),
        }
    }

    #[cfg(target_arch = "wasm32")]
    async fn create(&self) -> Result<bool> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        self.get_with_headers(&[]).await
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn read_stream(
        &self,
        config: &crate::uri::StreamBatchConfig,
    ) -> Result<crate::uri::ByteStream> {
        let http_url = self.to_http_url()?;
        let resp = reqwest::Client::new().get(&http_url).send().await?;
        if !resp.status().is_success() {
            return Err(Error::Network(format!(
                "HTTP {} streaming {http_url}",
                resp.status()
            )));
        }
        Ok(crate::uri::rebatch_stream(resp.bytes_stream(), config))
    }

    #[cfg(target_arch = "wasm32")]
    async fn read_stream(
        &self,
        _config: &crate::uri::StreamBatchConfig,
    ) -> Result<crate::uri::ByteStream> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        let http_url = self.to_http_url()?;
        let resp = reqwest::Client::new()
            .put(&http_url)
            .body(data.to_vec())
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(Error::Network(format!(
                "HTTP {} writing {http_url}",
                resp.status()
            )));
        }
        Ok(())
    }

    #[cfg(target_arch = "wasm32")]
    async fn write_bytes(&self, _data: &[u8]) -> Result<()> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn exists(&self) -> Result<bool> {
        let Ok(http_url) = self.to_http_url() else {
            return Ok(false);
        };
        match reqwest::Client::new().head(&http_url).send().await {
            Ok(resp) => Ok(resp.status().is_success()),
            Err(_) => Ok(false),
        }
    }

    #[cfg(target_arch = "wasm32")]
    async fn exists(&self) -> Result<bool> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn delete(&self) -> Result<bool> {
        let Ok(http_url) = self.to_http_url() else {
            return Ok(false);
        };
        match reqwest::Client::new().delete(&http_url).send().await {
            Ok(resp) => Ok(resp.status().is_success()),
            Err(_) => Ok(false),
        }
    }

    #[cfg(target_arch = "wasm32")]
    async fn delete(&self) -> Result<bool> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }
}

#[async_trait]
impl BaseURL for HttpUri {}

impl fmt::Display for HttpUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.inner)
    }
}

impl FromStr for HttpUri {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl Serialize for HttpUri {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for HttpUri {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        HttpUri::parse(&s).map_err(serde::de::Error::custom)
    }
}
