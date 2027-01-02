//! Shared `Scheme` enum serving as the canonical scheme registry (supporting multiple
//! aliases per implementation such as `file`/`local`/`fs`, `mem`/`ram`/`memory`,
//! `s3`/`s3a`/`s3n`, `hf`/`huggingface`) and the primary parsing redirector for
//! `URI`, `URL`, and `URN`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::aws::{Arl, Arn};
use crate::error::{Error, Result};
use crate::iceberg::IcebergUri;
use crate::uri::{
    HttpUri, Lrl, Lrn, Mrl, Mrn, RawUri, RfcUrn, URI, URL, URN, is_native_local_path,
    is_valid_scheme,
};

/// Canonical URI scheme family supporting multiple aliases and acting as the
/// central redirector for `URI::parse`, `URL::parse`, and `URN::parse`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scheme {
    /// Local disk filesystem locator (`file`, `local`, `fs`, or native OS paths).
    Local,
    /// Local disk resource name (`lrn`).
    Lrn,
    /// In-process RAM memory locator (`mem`, `ram`, `memory`).
    Memory,
    /// In-process RAM memory resource name (`mrn`).
    Mrn,
    /// Plaintext HTTP (`http`, default port 80).
    Http,
    /// TLS-encrypted HTTPS (`https`, default port 443).
    Https,
    /// Plaintext WebSocket (`ws`, default port 80).
    Ws,
    /// TLS-encrypted WebSocket (`wss`, default port 443).
    Wss,
    /// AWS S3 locator (`s3`, `s3a`, `s3n`).
    S3,
    /// Amazon S3 Tables managed Iceberg locator (`s3tables`, `s3table`).
    S3Tables,
    /// Amazon Resource Name (`arn`).
    Arn,
    /// HuggingFace Hub locator (`hf`, `huggingface`).
    Hf,
    /// Apache Iceberg v3 table locator (`iceberg`, `ice`, `iceberg3`).
    Iceberg,
    /// RFC 8141 Uniform Resource Name (`urn`).
    Urn,
    /// Any other RFC 3986 valid scheme.
    Custom(String),
}

impl Scheme {
    /// Parses a scheme token (case-insensitively) into its canonical `Scheme` variant,
    /// mapping all recognized aliases to their shared implementation family.
    pub fn parse(raw: &str) -> Result<Self> {
        let lower = raw.trim().to_ascii_lowercase();
        if !is_valid_scheme(&lower) {
            return Err(Error::Config(format!("invalid URI scheme: '{raw}'")));
        }
        Ok(match lower.as_str() {
            "file" | "local" | "fs" => Self::Local,
            "lrn" => Self::Lrn,
            "mem" | "ram" | "memory" => Self::Memory,
            "mrn" => Self::Mrn,
            "http" => Self::Http,
            "https" => Self::Https,
            "ws" => Self::Ws,
            "wss" => Self::Wss,
            "s3" | "s3a" | "s3n" => Self::S3,
            "s3tables" | "s3table" => Self::S3Tables,
            "arn" => Self::Arn,
            "hf" | "huggingface" => Self::Hf,
            "iceberg" | "ice" | "iceberg3" => Self::Iceberg,
            "urn" => Self::Urn,
            _ => Self::Custom(lower),
        })
    }

    /// Detects the `Scheme` of a full URI, URL, URN, or native Windows/POSIX/relative path string.
    /// Permissively treats bare relative paths (e.g. `"models/smol.gguf"`, `"notes.txt"`) as `Scheme::Local`.
    pub fn detect(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(Error::Config("empty URI".to_string()));
        }
        if is_native_local_path(trimmed) {
            return Ok(Self::Local);
        }
        match trimmed.split_once(':') {
            Some((scheme_raw, _)) if is_valid_scheme(scheme_raw) => Self::parse(scheme_raw),
            // Permissively treat bare relative filenames/paths (e.g. `models/a.gguf`, `foo.txt`) as local disk.
            None => Ok(Self::Local),
            Some(_) if trimmed.contains('\\') || trimmed.contains('/') => Ok(Self::Local),
            Some((scheme_raw, _)) => Self::parse(scheme_raw),
        }
    }

    /// Canonical lowercase scheme string emitted when formatting URIs.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Local => "file",
            Self::Lrn => "lrn",
            Self::Memory => "mem",
            Self::Mrn => "mrn",
            Self::Http => "http",
            Self::Https => "https",
            Self::Ws => "ws",
            Self::Wss => "wss",
            Self::S3 => "s3",
            Self::S3Tables => "s3tables",
            Self::Arn => "arn",
            Self::Hf => "hf",
            Self::Iceberg => "iceberg",
            Self::Urn => "urn",
            Self::Custom(s) => s.as_str(),
        }
    }

    /// All recognized aliases for this `Scheme` family.
    pub fn aliases(&self) -> &'static [&'static str] {
        match self {
            Self::Local => &["file", "local", "fs"],
            Self::Lrn => &["lrn"],
            Self::Memory => &["mem", "ram", "memory"],
            Self::Mrn => &["mrn"],
            Self::Http => &["http"],
            Self::Https => &["https"],
            Self::Ws => &["ws"],
            Self::Wss => &["wss"],
            Self::S3 => &["s3", "s3a", "s3n"],
            Self::S3Tables => &["s3tables", "s3table"],
            Self::Arn => &["arn"],
            Self::Hf => &["hf", "huggingface"],
            Self::Iceberg => &["iceberg", "ice", "iceberg3"],
            Self::Urn => &["urn"],
            Self::Custom(_) => &[],
        }
    }

    /// Returns `true` if `raw` matches this scheme or any of its aliases (case-insensitive).
    pub fn matches(&self, raw: &str) -> bool {
        let lower = raw.trim().to_ascii_lowercase();
        match self {
            Self::Custom(s) => s == &lower,
            _ => self.aliases().contains(&lower.as_str()),
        }
    }

    /// Default network port for this scheme, if applicable.
    pub fn default_port(&self) -> Option<u16> {
        match self {
            Self::Http | Self::Ws => Some(80),
            Self::Https | Self::Wss => Some(443),
            _ => None,
        }
    }

    /// Returns `true` if this scheme addresses local disk resources (`file`, `local`, `fs`, `lrn`).
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local | Self::Lrn)
    }

    /// Returns `true` if this scheme addresses in-memory RAM resources (`mem`, `ram`, `memory`, `mrn`).
    pub fn is_memory(&self) -> bool {
        matches!(self, Self::Memory | Self::Mrn)
    }

    /// Returns `true` if this scheme uses HTTP/WebSocket transport (`http`, `https`, `ws`, `wss`).
    pub fn is_http(&self) -> bool {
        matches!(self, Self::Http | Self::Https | Self::Ws | Self::Wss)
    }

    /// Returns `true` if this scheme uses TLS (`https`, `wss`).
    pub fn is_tls(&self) -> bool {
        matches!(self, Self::Https | Self::Wss)
    }

    /// Returns `true` if this scheme is a WebSocket scheme (`ws`, `wss`).
    pub fn is_websocket(&self) -> bool {
        matches!(self, Self::Ws | Self::Wss)
    }

    /// Returns `true` if this scheme is an AWS scheme (`s3`, `s3a`, `s3n`, `s3tables`, `arn`).
    pub fn is_aws(&self) -> bool {
        matches!(self, Self::S3 | Self::S3Tables | Self::Arn)
    }

    /// Returns `true` if this scheme is a HuggingFace Hub scheme (`hf`, `huggingface`).
    pub fn is_hf(&self) -> bool {
        matches!(self, Self::Hf)
    }

    /// Returns `true` if this scheme addresses an Apache Iceberg v3 table (`iceberg`, `ice`, `iceberg3`).
    pub fn is_iceberg(&self) -> bool {
        matches!(self, Self::Iceberg)
    }

    /// Returns `true` if this scheme designates a logical Resource Name (`lrn`, `mrn`, `arn`, `urn`).
    pub fn is_urn(&self) -> bool {
        matches!(self, Self::Lrn | Self::Mrn | Self::Arn | Self::Urn)
    }

    /// Returns `true` if this scheme designates a concrete Resource Locator.
    pub fn is_url(&self) -> bool {
        matches!(
            self,
            Self::Local
                | Self::Memory
                | Self::Http
                | Self::Https
                | Self::Ws
                | Self::Wss
                | Self::S3
                | Self::S3Tables
                | Self::Hf
                | Self::Iceberg
        )
    }

    /// Main redirector: parses any string into the specialized `URI` variant using `Scheme::detect`.
    pub fn redirect_uri(raw: &str) -> Result<URI> {
        let trimmed = raw.trim();
        let scheme = Self::detect(trimmed)?;
        if scheme.is_urn() {
            return Ok(URI::Urn(Self::redirect_urn_with_scheme(&scheme, trimmed)?));
        }
        if scheme.is_url() {
            return Ok(URI::Url(Self::redirect_url_with_scheme(&scheme, trimmed)?));
        }
        Ok(URI::Raw(RawUri::parse(trimmed)?))
    }

    /// Main locator redirector: parses any locator string into the specialized `URL` variant.
    pub fn redirect_url(raw: &str) -> Result<URL> {
        let trimmed = raw.trim();
        let scheme = Self::detect(trimmed)?;
        Self::redirect_url_with_scheme(&scheme, trimmed)
    }

    /// Main resource-name redirector: parses any name string into the specialized `URN` variant.
    pub fn redirect_urn(raw: &str) -> Result<URN> {
        let trimmed = raw.trim();
        let scheme = Self::detect(trimmed)?;
        Self::redirect_urn_with_scheme(&scheme, trimmed)
    }

    fn redirect_url_with_scheme(scheme: &Self, trimmed: &str) -> Result<URL> {
        match scheme {
            Self::Local => Ok(URL::Lrl(Lrl::parse(trimmed)?)),
            Self::Memory => Ok(URL::Mrl(Mrl::parse(trimmed)?)),
            Self::S3 | Self::S3Tables => Ok(URL::Arl(Arl::parse(trimmed)?)),
            Self::Iceberg => Ok(URL::Iceberg(IcebergUri::parse(trimmed)?)),
            Self::Http | Self::Https => {
                if is_aws_http_endpoint(trimmed) {
                    Ok(URL::Arl(Arl::parse(trimmed)?))
                } else {
                    Ok(URL::Http(HttpUri::parse(trimmed)?))
                }
            }
            Self::Ws | Self::Wss | Self::Hf => Ok(URL::Http(HttpUri::parse(trimmed)?)),
            other => Err(Error::Config(format!(
                "scheme '{}' is not a supported URL locator scheme",
                other.as_str()
            ))),
        }
    }

    fn redirect_urn_with_scheme(scheme: &Self, trimmed: &str) -> Result<URN> {
        match scheme {
            Self::Lrn => Ok(URN::Lrn(Lrn::parse(trimmed)?)),
            Self::Mrn => Ok(URN::Mrn(Mrn::parse(trimmed)?)),
            Self::Arn => Ok(URN::Arn(Arn::parse(trimmed)?)),
            Self::Urn => Ok(URN::Rfc(RfcUrn::parse(trimmed)?)),
            other => Err(Error::Config(format!(
                "scheme '{}' is not a supported URN name scheme",
                other.as_str()
            ))),
        }
    }
}

fn is_aws_http_endpoint(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    if let Some((_, rest)) = lower.split_once("://") {
        let host = rest
            .split('/')
            .next()
            .unwrap_or("")
            .split('@')
            .next_back()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or("");
        return host.ends_with(".amazonaws.com")
            || host.ends_with(".amazonaws.com.cn")
            || host == "amazonaws.com";
    }
    false
}

impl fmt::Display for Scheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for Scheme {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}
