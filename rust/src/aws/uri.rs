//! Specialized AWS Resource Identifiers (`Ari`, `Arn`, `Arl`) implementing `BaseURI`,
//! `BaseURL`, and `BaseURN` with multi-scheme S3 aliases (`s3://`, `s3a://`, `s3n://`),
//! SigV4-authenticated byte I/O, full getters/setters/`with_*`, and `Arl <-> Arn` interop.

use std::fmt;
use std::str::FromStr;

use async_trait::async_trait;
use chrono::Utc;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};

use crate::aws::{AwsConfig, AwsSigV4};
use crate::error::{Error, Result};
use crate::uri::{
    Authority, BaseURI, BaseURL, BaseURN, HttpUri, RawUri, Scheme, URI, URL, URN,
    percent_encode_segment,
};

/// **ARN** — Amazon Resource Name (`arn:<partition>:<service>:<region>:<account-id>:<resource>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Arn {
    /// AWS partition (`aws`, `aws-cn`, `aws-us-gov`).
    pub partition: String,
    /// AWS service namespace (`s3`, `bedrock`, `sagemaker`, ...).
    pub service: String,
    /// AWS region (empty for global services like `s3`).
    pub region: String,
    /// 12-digit AWS account ID (empty for foundation models / S3).
    pub account_id: String,
    /// Service-specific resource portion (may contain `/` or `:`).
    pub resource: String,
    full_path: String,
}

impl Arn {
    /// Constructs a validated `Arn`.
    pub fn new(
        partition: impl Into<String>,
        service: impl Into<String>,
        region: impl Into<String>,
        account_id: impl Into<String>,
        resource: impl Into<String>,
    ) -> Result<Self> {
        let partition = partition.into();
        let service = service.into();
        let region = region.into();
        let account_id = account_id.into();
        let resource = resource.into();

        if partition.is_empty() || service.is_empty() || resource.is_empty() {
            return Err(Error::Config(
                "ARN requires non-empty partition, service, and resource".to_string(),
            ));
        }
        let full_path = format!("{partition}:{service}:{region}:{account_id}:{resource}");
        Ok(Self {
            partition,
            service,
            region,
            account_id,
            resource,
            full_path,
        })
    }

    /// Parses `arn:<partition>:<service>:<region>:<account-id>:<resource>`.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let mut parts = trimmed.splitn(6, ':');
        let prefix = parts.next().unwrap_or("");
        if Scheme::parse(prefix).ok() != Some(Scheme::Arn) {
            return Err(Error::Config(format!(
                "ARN must start with 'arn:': '{trimmed}'"
            )));
        }

        let partition = parts
            .next()
            .ok_or_else(|| Error::Config(format!("missing partition in ARN: '{trimmed}'")))?;
        let service = parts
            .next()
            .ok_or_else(|| Error::Config(format!("missing service in ARN: '{trimmed}'")))?;
        let region = parts
            .next()
            .ok_or_else(|| Error::Config(format!("missing region in ARN: '{trimmed}'")))?;
        let account_id = parts
            .next()
            .ok_or_else(|| Error::Config(format!("missing account_id in ARN: '{trimmed}'")))?;
        let resource = parts
            .next()
            .ok_or_else(|| Error::Config(format!("missing resource in ARN: '{trimmed}'")))?;

        Self::new(partition, service, region, account_id, resource)
    }

    // --- Getters ---

    /// AWS partition (`aws`, `aws-cn`, `aws-us-gov`).
    pub fn partition(&self) -> &str {
        &self.partition
    }

    /// AWS service name (`s3`, `bedrock`, `sagemaker`, ...).
    pub fn service(&self) -> &str {
        &self.service
    }

    /// AWS region (empty string for global services).
    pub fn region(&self) -> &str {
        &self.region
    }

    /// AWS 12-digit account ID (empty string if omitted).
    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    /// Resource portion of the ARN.
    pub fn resource(&self) -> &str {
        &self.resource
    }

    // --- Setters (&mut self) ---

    /// Updates partition in place.
    pub fn set_partition(&mut self, partition: impl Into<String>) -> Result<()> {
        let p = partition.into();
        if p.is_empty() {
            return Err(Error::Config("ARN partition cannot be empty".to_string()));
        }
        self.partition = p;
        self.rebuild_full_path();
        Ok(())
    }

    /// Updates service in place.
    pub fn set_service(&mut self, service: impl Into<String>) -> Result<()> {
        let s = service.into();
        if s.is_empty() {
            return Err(Error::Config("ARN service cannot be empty".to_string()));
        }
        self.service = s;
        self.rebuild_full_path();
        Ok(())
    }

    /// Updates region in place.
    pub fn set_region(&mut self, region: impl Into<String>) {
        self.region = region.into();
        self.rebuild_full_path();
    }

    /// Updates account ID in place.
    pub fn set_account_id(&mut self, account_id: impl Into<String>) {
        self.account_id = account_id.into();
        self.rebuild_full_path();
    }

    /// Updates resource in place.
    pub fn set_resource(&mut self, resource: impl Into<String>) -> Result<()> {
        let r = resource.into();
        if r.is_empty() {
            return Err(Error::Config("ARN resource cannot be empty".to_string()));
        }
        self.resource = r;
        self.rebuild_full_path();
        Ok(())
    }

    // --- Fluent `with_*` builders ---

    /// Fluent builder updating partition.
    pub fn with_partition(mut self, partition: impl Into<String>) -> Result<Self> {
        self.set_partition(partition)?;
        Ok(self)
    }

    /// Fluent builder updating service.
    pub fn with_service(mut self, service: impl Into<String>) -> Result<Self> {
        self.set_service(service)?;
        Ok(self)
    }

    /// Fluent builder updating region.
    pub fn with_region(mut self, region: impl Into<String>) -> Self {
        self.set_region(region);
        self
    }

    /// Fluent builder updating account ID.
    pub fn with_account_id(mut self, account_id: impl Into<String>) -> Self {
        self.set_account_id(account_id);
        self
    }

    /// Fluent builder updating resource.
    pub fn with_resource(mut self, resource: impl Into<String>) -> Result<Self> {
        self.set_resource(resource)?;
        Ok(self)
    }

    /// Splits `resource` into `(resource_type, resource_id)` on the first `/` or `:`.
    pub fn resource_parts(&self) -> (Option<&str>, &str) {
        let slash = self.resource.find('/');
        let colon = self.resource.find(':');
        let sep = match (slash, colon) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        match sep {
            Some(idx) => (Some(&self.resource[..idx]), &self.resource[idx + 1..]),
            None => (None, &self.resource),
        }
    }

    /// Builds an S3 object ARN: `arn:<partition>:s3:::<bucket>/<key>`.
    pub fn s3(partition: &str, bucket: &str, key: &str) -> Result<Self> {
        let clean = key.trim_start_matches('/');
        Self::new(partition, "s3", "", "", format!("{bucket}/{clean}"))
    }

    /// Builds a Bedrock foundation-model ARN.
    pub fn bedrock_model(region: &str, model_id: &str) -> Result<Self> {
        Self::new(
            "aws",
            "bedrock",
            region,
            "",
            format!("foundation-model/{model_id}"),
        )
    }

    /// Builds a SageMaker endpoint ARN.
    pub fn sagemaker_endpoint(
        region: &str,
        account_id: &str,
        endpoint_name: &str,
    ) -> Result<Self> {
        Self::new(
            "aws",
            "sagemaker",
            region,
            account_id,
            format!("endpoint/{endpoint_name}"),
        )
    }

    /// Extracts `(bucket, key)` if this is an `s3` ARN.
    pub fn as_s3(&self) -> Option<(&str, &str)> {
        if self.service != "s3" {
            return None;
        }
        self.resource.split_once('/')
    }

    /// Extracts the Bedrock model ID if this is a `bedrock` ARN.
    pub fn as_bedrock_model_id(&self) -> Option<&str> {
        if self.service != "bedrock" {
            return None;
        }
        let (kind, id) = self.resource_parts();
        match kind {
            Some("foundation-model") | Some("inference-profile") => Some(id),
            _ => Some(&self.resource),
        }
    }

    /// Extracts the SageMaker endpoint name if this is a `sagemaker` ARN.
    pub fn as_sagemaker_endpoint(&self) -> Option<&str> {
        if self.service != "sagemaker" {
            return None;
        }
        let (kind, name) = self.resource_parts();
        match kind {
            Some("endpoint") => Some(name),
            _ => Some(&self.resource),
        }
    }

    /// Converts this `Arn` into a concrete `Arl` locator ready for HTTP/SigV4 execution.
    pub fn to_arl(&self, default_region: &str, endpoint_override: Option<&str>) -> Result<Arl> {
        let region = if self.region.is_empty() {
            default_region
        } else {
            &self.region
        };

        if let Some((bucket, key)) = self.as_s3() {
            return Arl::s3_http(bucket, key, region, endpoint_override);
        }
        if let Some(model_id) = self.as_bedrock_model_id() {
            return Arl::bedrock_converse(region, model_id, endpoint_override);
        }
        if let Some(endpoint) = self.as_sagemaker_endpoint() {
            return Arl::sagemaker_invoke(region, endpoint, endpoint_override);
        }

        Err(Error::Unsupported(format!(
            "cannot resolve ARN '{self}' to an AWS Resource Locator (ARL)"
        )))
    }

    fn rebuild_full_path(&mut self) {
        self.full_path = format!(
            "{}:{}:{}:{}:{}",
            self.partition, self.service, self.region, self.account_id, self.resource
        );
    }
}

#[async_trait]
impl BaseURI for Arn {
    fn scheme_kind(&self) -> Scheme {
        Scheme::Arn
    }

    fn scheme(&self) -> &str {
        "arn"
    }

    fn path(&self) -> &str {
        &self.full_path
    }

    fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        if scheme != Scheme::Arn {
            return Err(Error::Config(format!(
                "ARN only supports scheme 'arn', not '{}'",
                scheme.as_str()
            )));
        }
        Ok(())
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        let rebuilt = Self::parse(&format!("arn:{path}"))?;
        *self = rebuilt;
        Ok(())
    }

    fn clone_box(&self) -> Box<dyn BaseURI> {
        Box::new(self.clone())
    }

    fn to_uri(&self) -> Result<URI> {
        Ok(URI::Urn(URN::Arn(self.clone())))
    }

    fn to_url(&self) -> Result<URL> {
        self.resolve_url()
    }

    fn to_urn(&self) -> Result<URN> {
        Ok(URN::Arn(self.clone()))
    }

    async fn create(&self) -> Result<bool> {
        let cfg = AwsConfig::default();
        let Ok(arl) = self.to_arl(&cfg.region, cfg.endpoint_override.as_deref()) else {
            return Ok(false);
        };
        arl.create().await
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        let cfg = AwsConfig::default();
        self.to_arl(&cfg.region, cfg.endpoint_override.as_deref())?
            .read_bytes()
            .await
    }

    async fn read_stream(
        &self,
        config: &crate::uri::StreamBatchConfig,
    ) -> Result<crate::uri::ByteStream> {
        let cfg = AwsConfig::default();
        self.to_arl(&cfg.region, cfg.endpoint_override.as_deref())?
            .read_stream(config)
            .await
    }

    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        let cfg = AwsConfig::default();
        self.to_arl(&cfg.region, cfg.endpoint_override.as_deref())?
            .write_bytes(data)
            .await
    }

    async fn exists(&self) -> Result<bool> {
        let cfg = AwsConfig::default();
        let Ok(arl) = self.to_arl(&cfg.region, cfg.endpoint_override.as_deref()) else {
            return Ok(false);
        };
        arl.exists().await
    }

    async fn delete(&self) -> Result<bool> {
        let cfg = AwsConfig::default();
        let Ok(arl) = self.to_arl(&cfg.region, cfg.endpoint_override.as_deref()) else {
            return Ok(false);
        };
        arl.delete().await
    }
}

#[async_trait]
impl BaseURN for Arn {
    fn namespace(&self) -> &str {
        &self.service
    }

    fn specific(&self) -> &str {
        &self.resource
    }

    fn set_namespace(&mut self, ns: &str) -> Result<()> {
        self.set_service(ns)
    }

    fn set_specific(&mut self, specific: &str) -> Result<()> {
        self.set_resource(specific)
    }

    fn resolve_url(&self) -> Result<URL> {
        let cfg = AwsConfig::default();
        Ok(URL::Arl(
            self.to_arl(&cfg.region, cfg.endpoint_override.as_deref())?,
        ))
    }
}

impl fmt::Display for Arn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "arn:{}", self.full_path)
    }
}

impl FromStr for Arn {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl Serialize for Arn {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Arn {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Arn::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// **ARL** — Amazon Resource Locator addressing AWS S3 objects (`s3://`, `s3a://`, `s3n://`
/// or virtual-host HTTPS), Bedrock Converse endpoints, and SageMaker Runtime endpoints
/// with SigV4-authenticated byte I/O.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Arl {
    scheme: Scheme,
    service: String,
    region: Option<String>,
    inner: RawUri,
}

impl Arl {
    /// Builds a canonical `s3://<bucket>/<key>` ARL.
    pub fn s3(bucket: &str, key: &str) -> Self {
        let path = crate::uri::normalize_slash_path(key, true, false, true, false);
        let inner =
            RawUri::new("s3", path).with_authority_value(Authority::new(bucket.trim(), None));
        Self {
            scheme: Scheme::S3,
            service: "s3".to_string(),
            region: None,
            inner,
        }
    }

    /// Builds an HTTPS (or custom endpoint override) ARL for an AWS S3 object.
    pub fn s3_http(
        bucket: &str,
        key: &str,
        region: &str,
        endpoint_override: Option<&str>,
    ) -> Result<Self> {
        let clean_key = key.trim_start_matches('/');
        let http = if let Some(ep) = endpoint_override {
            HttpUri::parse(ep)?.join_path(bucket).join_path(clean_key)
        } else {
            let host = format!("{bucket}.s3.{region}.amazonaws.com");
            let encoded_path = format!(
                "/{}",
                clean_key
                    .split('/')
                    .map(percent_encode_segment)
                    .collect::<Vec<_>>()
                    .join("/")
            );
            HttpUri::try_from_raw(
                RawUri::new("https", encoded_path).with_authority_value(Authority::new(host, None)),
            )?
        };
        Ok(Self {
            scheme: http.scheme_kind(),
            service: "s3".to_string(),
            region: Some(region.to_string()),
            inner: http.as_raw().clone(),
        })
    }

    /// Builds an AWS Bedrock Runtime Converse ARL.
    pub fn bedrock_converse(
        region: &str,
        model_id: &str,
        endpoint_override: Option<&str>,
    ) -> Result<Self> {
        let path = format!("/model/{model_id}/converse");
        let http = if let Some(ep) = endpoint_override {
            HttpUri::parse(ep)?.with_path(&path)?
        } else {
            let host = format!("bedrock-runtime.{region}.amazonaws.com");
            HttpUri::try_from_raw(
                RawUri::new("https", path).with_authority_value(Authority::new(host, None)),
            )?
        };
        Ok(Self {
            scheme: http.scheme_kind(),
            service: "bedrock".to_string(),
            region: Some(region.to_string()),
            inner: http.as_raw().clone(),
        })
    }

    /// Builds an AWS SageMaker Runtime InvokeEndpoint ARL.
    pub fn sagemaker_invoke(
        region: &str,
        endpoint_name: &str,
        endpoint_override: Option<&str>,
    ) -> Result<Self> {
        let path = format!("/endpoints/{endpoint_name}/invocations");
        let http = if let Some(ep) = endpoint_override {
            HttpUri::parse(ep)?.with_path(&path)?
        } else {
            let host = format!("runtime.sagemaker.{region}.amazonaws.com");
            HttpUri::try_from_raw(
                RawUri::new("https", path).with_authority_value(Authority::new(host, None)),
            )?
        };
        Ok(Self {
            scheme: http.scheme_kind(),
            service: "sagemaker".to_string(),
            region: Some(region.to_string()),
            inner: http.as_raw().clone(),
        })
    }

    /// Parses an `s3://`, `s3a://`, `s3n://`, or `http(s)://*.amazonaws.com/...` AWS locator string.
    pub fn parse(raw: &str) -> Result<Self> {
        let mut raw_uri = RawUri::parse(raw)?;
        let scheme = Scheme::parse(&raw_uri.scheme)?;
        match scheme {
            Scheme::S3 => {
                // Canonicalize s3a:// and s3n:// aliases to canonical `s3://`.
                raw_uri.scheme = "s3".to_string();
                let has_bucket = raw_uri
                    .authority
                    .as_ref()
                    .map(|a| !a.host.trim().is_empty())
                    .unwrap_or(false);
                if !has_bucket {
                    return Err(Error::Config(format!(
                        "S3 ARL '{raw}' is missing a bucket name"
                    )));
                }
                if raw_uri.path.is_empty() {
                    raw_uri.path = "/".to_string();
                } else {
                    raw_uri.path =
                        crate::uri::normalize_slash_path(&raw_uri.path, true, false, true, false);
                }
                Ok(Self {
                    scheme: Scheme::S3,
                    service: "s3".to_string(),
                    region: None,
                    inner: raw_uri,
                })
            }
            Scheme::Http | Scheme::Https => {
                let http = HttpUri::try_from_raw(raw_uri)?;
                let host = http.host().unwrap_or("");
                let (service, region) = detect_aws_service_and_region(host);
                Ok(Self {
                    scheme: http.scheme_kind(),
                    service,
                    region,
                    inner: http.as_raw().clone(),
                })
            }
            other => Err(Error::Config(format!(
                "unsupported ARL scheme '{}' (expected s3/s3a/s3n or http/https)",
                other.as_str()
            ))),
        }
    }

    // --- Getters & Setters ---

    /// Returns the AWS signing service name (`s3`, `bedrock`, `sagemaker`, ...).
    pub fn service(&self) -> &str {
        &self.service
    }

    /// Updates the AWS signing service name in place.
    pub fn set_service(&mut self, service: impl Into<String>) {
        self.service = service.into();
    }

    /// Fluent builder updating the AWS signing service name.
    pub fn with_service(mut self, service: impl Into<String>) -> Self {
        self.set_service(service);
        self
    }

    /// Returns the detected AWS region if encoded in this ARL.
    pub fn region(&self) -> Option<&str> {
        self.region.as_deref()
    }

    /// Updates or clears the AWS region in place.
    pub fn set_region(&mut self, region: Option<&str>) {
        self.region = region.map(ToString::to_string);
    }

    /// Fluent builder updating the AWS region.
    pub fn with_region(mut self, region: Option<&str>) -> Self {
        self.set_region(region);
        self
    }

    /// Extracts `(bucket, key)` if this ARL is `s3://bucket/key` or virtual-host `https://<bucket>.s3.<region>.amazonaws.com/<key>`.
    pub fn as_s3(&self) -> Option<(&str, &str)> {
        if self.scheme == Scheme::S3 {
            let bucket = self.host()?;
            let key = self.inner.path.trim_start_matches('/');
            if !key.is_empty() {
                return Some((bucket, key));
            }
        } else if self.service == "s3" {
            let host = self.host()?;
            if let Some((bucket, _)) = host.split_once(".s3.") {
                let key = self.inner.path.trim_start_matches('/');
                if !bucket.is_empty() && !key.is_empty() {
                    return Some((bucket, key));
                }
            }
        }
        None
    }

    /// Converts this `Arl` into its corresponding logical `Arn` (for S3, Bedrock, and SageMaker).
    pub fn to_arn(&self) -> Result<Arn> {
        if let Some((bucket, key)) = self.as_s3() {
            return Arn::s3("aws", bucket, &crate::uri::percent_decode(key)?);
        }
        let region = self.region.as_deref().unwrap_or("us-east-1");
        if self.service == "bedrock" {
            let segs = self.segments();
            if segs.len() >= 2 && segs[0] == "model" {
                return Arn::bedrock_model(region, &crate::uri::percent_decode(segs[1])?);
            }
        }
        if self.service == "sagemaker" {
            let segs = self.segments();
            if segs.len() >= 2 && segs[0] == "endpoints" {
                return Arn::sagemaker_endpoint(region, "", &crate::uri::percent_decode(segs[1])?);
            }
        }
        Err(Error::Unsupported(format!(
            "cannot derive ARN from ARL '{self}'"
        )))
    }

    /// Appends a query parameter `(key, value)` (infallible convenience builder).
    pub fn with_query(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.inner = self.inner.with_query_value(key, value);
        self
    }

    /// Converts this ARL into an `HttpUri` when using HTTP/HTTPS transport.
    pub fn to_http_uri(&self) -> Result<HttpUri> {
        HttpUri::try_from_raw(self.inner.clone())
    }

    /// Resolves `s3://` locators into callable HTTPS URLs using `AwsConfig`.
    pub fn resolve_http(&self, config: &AwsConfig) -> Result<Self> {
        if self.scheme == Scheme::S3 {
            if let Some((bucket, key)) = self.as_s3() {
                return Self::s3_http(
                    bucket,
                    key,
                    &config.region,
                    config.endpoint_override.as_deref(),
                );
            }
        }
        Ok(self.clone())
    }

    /// Executes a SigV4-signed HTTP request against this ARL using `config`.
    pub async fn signed_request(
        &self,
        method: reqwest::Method,
        payload: &[u8],
        config: &AwsConfig,
    ) -> Result<reqwest::Response> {
        let http_arl = self.resolve_http(config)?;
        let mut headers = HeaderMap::new();
        if let Some(signer) = AwsSigV4::from_config(config) {
            let signed = signer.sign_uri(
                http_arl.service(),
                method.as_str(),
                &http_arl,
                payload,
                Utc::now(),
                &[],
            )?;
            for (k, v) in signed {
                if k == "host" {
                    continue;
                }
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(&v),
                ) {
                    headers.insert(hn, hv);
                }
            }
        }

        let resp = reqwest::Client::new()
            .request(method, http_arl.to_string())
            .headers(headers)
            .body(payload.to_vec())
            .send()
            .await?;
        Ok(resp)
    }
}

#[async_trait]
impl BaseURI for Arl {
    fn scheme_kind(&self) -> Scheme {
        self.scheme.clone()
    }

    fn scheme(&self) -> &str {
        &self.inner.scheme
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
        if !matches!(scheme, Scheme::S3 | Scheme::Http | Scheme::Https) {
            return Err(Error::Config(format!(
                "ARL only supports s3/s3a/s3n/http/https schemes, not '{}'",
                scheme.as_str()
            )));
        }
        self.scheme = scheme.clone();
        self.inner.scheme = scheme.as_str().to_string();
        Ok(())
    }

    fn set_authority(&mut self, authority: Option<Authority>) -> Result<()> {
        let auth = authority
            .filter(|a| !a.host.trim().is_empty())
            .ok_or_else(|| Error::Config("ARL requires a non-empty host/bucket".to_string()))?;
        self.inner.authority = Some(auth);
        Ok(())
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        let decoded = crate::uri::percent_decode(path)?;
        self.inner.path = crate::uri::normalize_slash_path(&decoded, true, false, true, true);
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
        Ok(URI::Url(URL::Arl(self.clone())))
    }

    fn to_url(&self) -> Result<URL> {
        Ok(URL::Arl(self.clone()))
    }

    fn to_urn(&self) -> Result<URN> {
        Ok(URN::Arn(self.to_arn()?))
    }

    async fn create(&self) -> Result<bool> {
        let cfg = AwsConfig::default();
        if !cfg.is_ready() {
            return Ok(false);
        }
        if self.exists().await.unwrap_or(false) {
            return Ok(false);
        }
        match self.signed_request(reqwest::Method::PUT, &[], &cfg).await {
            Ok(resp) => Ok(resp.status().is_success()),
            Err(_) => Ok(false),
        }
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        let cfg = AwsConfig::default();
        let resp = self.signed_request(reqwest::Method::GET, &[], &cfg).await?;
        if !resp.status().is_success() {
            return Err(Error::Network(format!(
                "AWS HTTP {} reading {self}",
                resp.status()
            )));
        }
        Ok(resp.bytes().await?.to_vec())
    }

    async fn read_stream(
        &self,
        config: &crate::uri::StreamBatchConfig,
    ) -> Result<crate::uri::ByteStream> {
        let cfg = AwsConfig::default();
        let resp = self.signed_request(reqwest::Method::GET, &[], &cfg).await?;
        if !resp.status().is_success() {
            return Err(Error::Network(format!(
                "AWS HTTP {} streaming {self}",
                resp.status()
            )));
        }
        Ok(crate::uri::rebatch_stream(resp.bytes_stream(), config))
    }

    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        let cfg = AwsConfig::default();
        let resp = self
            .signed_request(reqwest::Method::PUT, data, &cfg)
            .await?;
        if !resp.status().is_success() {
            return Err(Error::Network(format!(
                "AWS HTTP {} writing {self}",
                resp.status()
            )));
        }
        Ok(())
    }

    async fn exists(&self) -> Result<bool> {
        let cfg = AwsConfig::default();
        if !cfg.is_ready() {
            return Ok(false);
        }
        match self.signed_request(reqwest::Method::HEAD, &[], &cfg).await {
            Ok(resp) => Ok(resp.status().is_success()),
            Err(_) => Ok(false),
        }
    }

    async fn delete(&self) -> Result<bool> {
        let cfg = AwsConfig::default();
        if !cfg.is_ready() {
            return Ok(false);
        }
        match self
            .signed_request(reqwest::Method::DELETE, &[], &cfg)
            .await
        {
            Ok(resp) => Ok(resp.status().is_success()),
            Err(_) => Ok(false),
        }
    }
}

#[async_trait]
impl BaseURL for Arl {}

impl fmt::Display for Arl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.inner)
    }
}

impl FromStr for Arl {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl Serialize for Arl {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Arl {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Arl::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// **ARI** — Amazon Resource Identifier unifying `Arn` (name) and `Arl` (locator).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Ari {
    /// Amazon Resource Name (`arn:aws:...`).
    Arn(Arn),
    /// Amazon Resource Locator (`s3://`, `s3a://`, `s3n://`, `https://*.amazonaws.com/...`).
    Arl(Arl),
}

impl Ari {
    /// Parses any AWS identifier (`arn:...`, `s3://`, `s3a://`, `s3n://`, or AWS HTTP endpoint).
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        match Scheme::detect(trimmed)? {
            Scheme::Arn => Ok(Self::Arn(Arn::parse(trimmed)?)),
            Scheme::S3 | Scheme::Http | Scheme::Https => Ok(Self::Arl(Arl::parse(trimmed)?)),
            other => Err(Error::Config(format!(
                "unsupported ARI scheme '{}' (expected arn:, s3/s3a/s3n://, or AWS http/https)",
                other.as_str()
            ))),
        }
    }

    /// Resolves this `Ari` into a callable `Arl`.
    pub fn to_arl(&self, default_region: &str, endpoint_override: Option<&str>) -> Result<Arl> {
        match self {
            Self::Arn(arn) => arn.to_arl(default_region, endpoint_override),
            Self::Arl(arl) => Ok(arl.clone()),
        }
    }

    /// Converts this `Ari` into a logical `Arn`.
    pub fn to_arn(&self) -> Result<Arn> {
        match self {
            Self::Arn(arn) => Ok(arn.clone()),
            Self::Arl(arl) => arl.to_arn(),
        }
    }
}

#[async_trait]
impl BaseURI for Ari {
    fn scheme_kind(&self) -> Scheme {
        match self {
            Self::Arn(a) => a.scheme_kind(),
            Self::Arl(l) => l.scheme_kind(),
        }
    }

    fn scheme(&self) -> &str {
        match self {
            Self::Arn(a) => a.scheme(),
            Self::Arl(l) => l.scheme(),
        }
    }

    fn authority(&self) -> Option<&Authority> {
        match self {
            Self::Arn(a) => a.authority(),
            Self::Arl(l) => l.authority(),
        }
    }

    fn path(&self) -> &str {
        match self {
            Self::Arn(a) => a.path(),
            Self::Arl(l) => l.path(),
        }
    }

    fn query(&self) -> &[(String, String)] {
        match self {
            Self::Arn(a) => a.query(),
            Self::Arl(l) => l.query(),
        }
    }

    fn fragment(&self) -> Option<&str> {
        match self {
            Self::Arn(a) => a.fragment(),
            Self::Arl(l) => l.fragment(),
        }
    }

    fn set_scheme(&mut self, scheme: Scheme) -> Result<()> {
        match self {
            Self::Arn(a) => a.set_scheme(scheme),
            Self::Arl(l) => l.set_scheme(scheme),
        }
    }

    fn set_authority(&mut self, authority: Option<Authority>) -> Result<()> {
        match self {
            Self::Arn(a) => a.set_authority(authority),
            Self::Arl(l) => l.set_authority(authority),
        }
    }

    fn set_path(&mut self, path: &str) -> Result<()> {
        match self {
            Self::Arn(a) => a.set_path(path),
            Self::Arl(l) => l.set_path(path),
        }
    }

    fn set_query(&mut self, query: Vec<(String, String)>) -> Result<()> {
        match self {
            Self::Arn(a) => a.set_query(query),
            Self::Arl(l) => l.set_query(query),
        }
    }

    fn set_fragment(&mut self, fragment: Option<&str>) -> Result<()> {
        match self {
            Self::Arn(a) => a.set_fragment(fragment),
            Self::Arl(l) => l.set_fragment(fragment),
        }
    }

    fn clone_box(&self) -> Box<dyn BaseURI> {
        Box::new(self.clone())
    }

    fn to_uri(&self) -> Result<URI> {
        Ok(URI::from(self.clone()))
    }

    fn to_url(&self) -> Result<URL> {
        match self {
            Self::Arn(a) => a.to_url(),
            Self::Arl(l) => l.to_url(),
        }
    }

    fn to_urn(&self) -> Result<URN> {
        Ok(URN::Arn(self.to_arn()?))
    }

    async fn create(&self) -> Result<bool> {
        match self {
            Self::Arn(a) => a.create().await,
            Self::Arl(l) => l.create().await,
        }
    }

    async fn read_bytes(&self) -> Result<Vec<u8>> {
        match self {
            Self::Arn(a) => a.read_bytes().await,
            Self::Arl(l) => l.read_bytes().await,
        }
    }

    async fn read_stream(
        &self,
        config: &crate::uri::StreamBatchConfig,
    ) -> Result<crate::uri::ByteStream> {
        match self {
            Self::Arn(a) => a.read_stream(config).await,
            Self::Arl(l) => l.read_stream(config).await,
        }
    }

    async fn write_bytes(&self, data: &[u8]) -> Result<()> {
        match self {
            Self::Arn(a) => a.write_bytes(data).await,
            Self::Arl(l) => l.write_bytes(data).await,
        }
    }

    async fn exists(&self) -> Result<bool> {
        match self {
            Self::Arn(a) => a.exists().await,
            Self::Arl(l) => l.exists().await,
        }
    }

    async fn delete(&self) -> Result<bool> {
        match self {
            Self::Arn(a) => a.delete().await,
            Self::Arl(l) => l.delete().await,
        }
    }
}

impl fmt::Display for Ari {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Arn(a) => write!(f, "{a}"),
            Self::Arl(l) => write!(f, "{l}"),
        }
    }
}

impl FromStr for Ari {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl From<Arn> for Ari {
    fn from(v: Arn) -> Self {
        Self::Arn(v)
    }
}

impl From<Arl> for Ari {
    fn from(v: Arl) -> Self {
        Self::Arl(v)
    }
}

impl TryFrom<Arl> for Arn {
    type Error = Error;

    fn try_from(v: Arl) -> Result<Self> {
        v.to_arn()
    }
}

impl Serialize for Ari {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Ari {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ari::parse(&s).map_err(serde::de::Error::custom)
    }
}

fn detect_aws_service_and_region(host: &str) -> (String, Option<String>) {
    let lower = host.to_ascii_lowercase();
    let parts: Vec<&str> = lower.split('.').collect();
    if lower.contains("bedrock") {
        let region = parts.get(1).map(|s| (*s).to_string());
        return ("bedrock".to_string(), region);
    }
    if lower.contains("sagemaker") {
        let region = parts
            .iter()
            .find(|p| p.contains('-') && p.len() >= 9)
            .map(|s| (*s).to_string());
        return ("sagemaker".to_string(), region);
    }
    if lower.contains(".s3.") {
        if let Some(pos) = parts.iter().position(|p| *p == "s3") {
            let region = parts.get(pos + 1).map(|s| (*s).to_string());
            return ("s3".to_string(), region);
        }
    }
    ("s3".to_string(), None)
}
