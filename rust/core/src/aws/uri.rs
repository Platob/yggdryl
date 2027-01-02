//! Specialized AWS Resource Identifiers (`Ari`, `Arn`, `Arl`) implementing `BaseURI`,
//! `BaseURL`, and `BaseURN` with multi-scheme S3 aliases (`s3://`, `s3a://`, `s3n://`),
//! SigV4-authenticated byte I/O, full getters/setters/`with_*`, and `Arl <-> Arn` interop.

#[cfg(not(target_arch = "wasm32"))]
use std::collections::VecDeque;
use std::fmt;
use std::str::FromStr;

use async_trait::async_trait;
#[cfg(not(target_arch = "wasm32"))]
use chrono::Utc;
#[cfg(not(target_arch = "wasm32"))]
use futures_util::stream;
#[cfg(not(target_arch = "wasm32"))]
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};

use crate::aws::{AwsConfig, AwsService};
#[cfg(not(target_arch = "wasm32"))]
use crate::aws::{AwsContext, AwsSigV4, global_aws_context};
use crate::error::{Error, Result};
use crate::uri::{
    Authority, BaseURI, BaseURL, BaseURN, HttpUri, RawUri, Scheme, URI, URL, URN, UriStream,
    percent_decode, percent_encode_segment,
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

    /// Builds an Amazon S3 Tables Table Bucket ARN: `arn:aws:s3tables:<region>:<account_id>:bucket/<table_bucket>`.
    pub fn s3tables_bucket(
        region: &str,
        account_id: &str,
        table_bucket_name: &str,
    ) -> Result<Self> {
        let clean = table_bucket_name.trim_matches('/');
        Self::new(
            "aws",
            "s3tables",
            region,
            account_id,
            format!("bucket/{clean}"),
        )
    }

    /// Builds an Amazon S3 Tables Table ARN: `arn:aws:s3tables:<region>:<account_id>:bucket/<table_bucket>/table/<table_id>`.
    pub fn s3tables_table(
        region: &str,
        account_id: &str,
        table_bucket_name: &str,
        table_id: &str,
    ) -> Result<Self> {
        let clean_b = table_bucket_name.trim_matches('/');
        let clean_t = table_id.trim_matches('/');
        Self::new(
            "aws",
            "s3tables",
            region,
            account_id,
            format!("bucket/{clean_b}/table/{clean_t}"),
        )
    }

    /// Extracts `(bucket, key)` if this is an `s3` ARN.
    pub fn as_s3(&self) -> Option<(&str, &str)> {
        if self.service != "s3" {
            return None;
        }
        self.resource.split_once('/')
    }

    /// Extracts `(table_bucket_name, optional_table_id)` if this is an `s3tables` ARN.
    pub fn as_s3tables(&self) -> Option<(&str, Option<&str>)> {
        if self.service != "s3tables" {
            return None;
        }
        let rest = self.resource.strip_prefix("bucket/")?;
        if let Some((tb, tail)) = rest.split_once("/table/") {
            Some((tb, Some(tail)))
        } else {
            Some((rest.trim_end_matches('/'), None))
        }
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
        if self.service == "s3tables" {
            return Arl::s3tables_arn_http(self, region, endpoint_override);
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

    #[cfg(not(target_arch = "wasm32"))]
    async fn create(&self) -> Result<bool> {
        let ctx = global_aws_context();
        let cfg = ctx.config();
        let svc = AwsService::from_name(&self.service);
        let Ok(arl) = self.to_arl(&cfg.region, cfg.endpoint_for(&svc)) else {
            return Ok(false);
        };
        arl.create().await
    }

    #[cfg(target_arch = "wasm32")]
    async fn create(&self) -> Result<bool> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn read_bytes(&self) -> Result<Vec<u8>> {
        let ctx = global_aws_context();
        let cfg = ctx.config();
        let svc = AwsService::from_name(&self.service);
        self.to_arl(&cfg.region, cfg.endpoint_for(&svc))?
            .read_bytes()
            .await
    }

    #[cfg(target_arch = "wasm32")]
    async fn read_bytes(&self) -> Result<Vec<u8>> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn read_stream(
        &self,
        config: &crate::uri::StreamBatchConfig,
    ) -> Result<crate::uri::ByteStream> {
        let ctx = global_aws_context();
        let cfg = ctx.config();
        let svc = AwsService::from_name(&self.service);
        self.to_arl(&cfg.region, cfg.endpoint_for(&svc))?
            .read_stream(config)
            .await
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
        let ctx = global_aws_context();
        let cfg = ctx.config();
        let svc = AwsService::from_name(&self.service);
        self.to_arl(&cfg.region, cfg.endpoint_for(&svc))?
            .write_bytes(data)
            .await
    }

    #[cfg(target_arch = "wasm32")]
    async fn write_bytes(&self, _data: &[u8]) -> Result<()> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn exists(&self) -> Result<bool> {
        let ctx = global_aws_context();
        let cfg = ctx.config();
        let svc = AwsService::from_name(&self.service);
        let Ok(arl) = self.to_arl(&cfg.region, cfg.endpoint_for(&svc)) else {
            return Ok(false);
        };
        arl.exists().await
    }

    #[cfg(target_arch = "wasm32")]
    async fn exists(&self) -> Result<bool> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn ls(&self, recursive: bool) -> Result<UriStream> {
        let ctx = global_aws_context();
        let cfg = ctx.config();
        let svc = AwsService::from_name(&self.service);
        let Ok(arl) = self.to_arl(&cfg.region, cfg.endpoint_for(&svc)) else {
            return Ok(Box::pin(stream::empty()));
        };
        arl.ls(recursive).await
    }

    #[cfg(target_arch = "wasm32")]
    async fn ls(&self, _recursive: bool) -> Result<UriStream> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn glob(&self, pattern: &str) -> Result<UriStream> {
        let ctx = global_aws_context();
        let cfg = ctx.config();
        let svc = AwsService::from_name(&self.service);
        let Ok(arl) = self.to_arl(&cfg.region, cfg.endpoint_for(&svc)) else {
            return Ok(Box::pin(stream::empty()));
        };
        arl.glob(pattern).await
    }

    #[cfg(target_arch = "wasm32")]
    async fn glob(&self, _pattern: &str) -> Result<UriStream> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn delete(&self) -> Result<bool> {
        let ctx = global_aws_context();
        let cfg = ctx.config();
        let svc = AwsService::from_name(&self.service);
        let Ok(arl) = self.to_arl(&cfg.region, cfg.endpoint_for(&svc)) else {
            return Ok(false);
        };
        arl.delete().await
    }

    #[cfg(target_arch = "wasm32")]
    async fn delete(&self) -> Result<bool> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn headers(&self) -> Result<crate::http::Headers> {
        let ctx = global_aws_context();
        let cfg = ctx.config();
        let svc = AwsService::from_name(&self.service);
        let arl = self.to_arl(&cfg.region, cfg.endpoint_for(&svc))?;
        arl.headers().await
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
        #[cfg(not(target_arch = "wasm32"))]
        let cfg = global_aws_context().config();
        #[cfg(target_arch = "wasm32")]
        let cfg = AwsConfig::from_env();
        let svc = AwsService::from_name(&self.service);
        Ok(URL::Arl(self.to_arl(&cfg.region, cfg.endpoint_for(&svc))?))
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

/// Connection & authentication overrides extracted from an [`Arl`]'s authority `userinfo`
/// (`s3://profile@bucket/key` or `s3://AKIA...:SECRET@bucket/key`) and query parameters
/// (`?region=eu-central-2&profile=yggdryl-key&endpoint=http://127.0.0.1:9000&role_arn=...&path_style=true`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AwsUriOverrides {
    /// Named AWS profile (`~/.aws/credentials` or `~/.aws/config`, including SSO profiles).
    pub profile: Option<String>,
    /// Target AWS region override (e.g. `"eu-central-2"`).
    pub region: Option<String>,
    /// Custom service endpoint URL override (e.g. `"http://127.0.0.1:9000"`).
    pub endpoint: Option<String>,
    /// IAM Role ARN to assume via STS `AssumeRole`.
    pub role_arn: Option<String>,
    /// Explicit AWS Access Key ID from `AKIA...:SECRET@` userinfo or `?access_key_id=...`.
    pub access_key_id: Option<String>,
    /// Explicit AWS Secret Access Key from `AKIA...:SECRET@` userinfo or `?secret_access_key=...`.
    pub secret_access_key: Option<String>,
    /// Explicit path-style addressing flag (`?path_style=true`).
    pub force_path_style: Option<bool>,
}

impl AwsUriOverrides {
    /// Returns `true` when no authority or query overrides were specified on the URI.
    pub fn is_empty(&self) -> bool {
        self.profile.is_none()
            && self.region.is_none()
            && self.endpoint.is_none()
            && self.role_arn.is_none()
            && self.access_key_id.is_none()
            && self.secret_access_key.is_none()
            && self.force_path_style.is_none()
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

    /// Builds a canonical `s3tables://<table_bucket>/<namespace>/<table_name>` ARL.
    pub fn s3tables(table_bucket: &str, path_rest: &str) -> Self {
        let path = crate::uri::normalize_slash_path(path_rest, true, false, true, false);
        let inner = RawUri::new("s3tables", path)
            .with_authority_value(Authority::new(table_bucket.trim(), None));
        Self {
            scheme: Scheme::S3Tables,
            service: "s3tables".to_string(),
            region: None,
            inner,
        }
    }

    /// Builds an `Arl` from a pre-encoded `RawUri`, preserving encoded `%2F` / `%3A` path tokens (e.g. S3 Tables ARNs).
    pub fn from_raw_service(
        raw: RawUri,
        service: impl Into<String>,
        region: Option<&str>,
    ) -> Result<Self> {
        let http = HttpUri::from_preencoded_raw(raw)?;
        Ok(Self {
            scheme: http.scheme_kind(),
            service: service.into(),
            region: region.map(ToString::to_string),
            inner: http.as_raw().clone(),
        })
    }

    /// Builds an HTTPS (or custom endpoint override) ARL for an Amazon S3 Tables `Arn`.
    pub fn s3tables_arn_http(
        arn: &Arn,
        region: &str,
        endpoint_override: Option<&str>,
    ) -> Result<Self> {
        let bucket_arn = if let Some((tb_name, _)) = arn.as_s3tables() {
            Arn::s3tables_bucket(region, arn.account_id(), tb_name)?
        } else {
            arn.clone()
        };
        let encoded_bucket_arn = percent_encode_segment(&bucket_arn.to_string());
        let base_http = if let Some(ep) = endpoint_override {
            HttpUri::parse(ep)?
        } else {
            HttpUri::https(format!("s3tables.{region}.amazonaws.com"))?
        };
        let base_prefix = base_http.path().trim_end_matches('/');
        let mut raw = base_http.as_raw().clone();
        raw.path = format!("{base_prefix}/buckets/{encoded_bucket_arn}");
        Self::from_raw_service(raw, "s3tables", Some(region))
    }

    /// Builds an HTTPS (or custom endpoint override) ARL for an AWS S3 object.
    pub fn s3_http(
        bucket: &str,
        key: &str,
        region: &str,
        endpoint_override: Option<&str>,
    ) -> Result<Self> {
        Self::s3_http_with_style(bucket, key, region, endpoint_override, false)
    }

    /// Builds an HTTPS (or custom endpoint override) ARL for an AWS S3 object, supporting optional path-style addressing.
    pub fn s3_http_with_style(
        bucket: &str,
        key: &str,
        region: &str,
        endpoint_override: Option<&str>,
        force_path_style: bool,
    ) -> Result<Self> {
        let clean_key = key.trim_start_matches('/');
        let http = if let Some(ep) = endpoint_override {
            HttpUri::parse(ep)?.join_path(bucket).join_path(clean_key)
        } else if force_path_style {
            let host = format!("s3.{region}.amazonaws.com");
            let encoded_tail = clean_key
                .split('/')
                .filter(|s| !s.is_empty())
                .map(percent_encode_segment)
                .collect::<Vec<_>>()
                .join("/");
            let encoded_path = if encoded_tail.is_empty() {
                format!("/{}", percent_encode_segment(bucket))
            } else {
                format!("/{}/{encoded_tail}", percent_encode_segment(bucket))
            };
            HttpUri::try_from_raw(
                RawUri::new("https", encoded_path).with_authority_value(Authority::new(host, None)),
            )?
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

    /// Parses an `s3://`, `s3a://`, `s3n://`, `s3tables://`, or `http(s)://*.amazonaws.com/...` AWS locator string.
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
            Scheme::S3Tables => {
                raw_uri.scheme = "s3tables".to_string();
                let has_bucket = raw_uri
                    .authority
                    .as_ref()
                    .map(|a| !a.host.trim().is_empty())
                    .unwrap_or(false);
                if !has_bucket {
                    return Err(Error::Config(format!(
                        "S3Tables ARL '{raw}' is missing a table bucket name"
                    )));
                }
                if raw_uri.path.is_empty() {
                    raw_uri.path = "/".to_string();
                } else {
                    raw_uri.path =
                        crate::uri::normalize_slash_path(&raw_uri.path, true, false, true, false);
                }
                Ok(Self {
                    scheme: Scheme::S3Tables,
                    service: "s3tables".to_string(),
                    region: None,
                    inner: raw_uri,
                })
            }
            Scheme::Http | Scheme::Https => {
                let http = HttpUri::from_preencoded_raw(raw_uri)?;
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
                "unsupported ARL scheme '{}' (expected s3/s3a/s3n/s3tables or http/https)",
                other.as_str()
            ))),
        }
    }

    // --- Getters & Setters ---

    /// Returns the AWS signing service name (`s3`, `s3tables`, `bedrock`, `sagemaker`, ...).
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

    /// Converts this `Arl` into its corresponding logical `Arn` (for S3, S3 Tables, Bedrock, and SageMaker).
    pub fn to_arn(&self) -> Result<Arn> {
        if let Some((bucket, key)) = self.as_s3() {
            return Arn::s3("aws", bucket, &crate::uri::percent_decode(key)?);
        }
        let region = self
            .region
            .as_deref()
            .unwrap_or(crate::aws::DEFAULT_AWS_REGION);
        if self.scheme == Scheme::S3Tables {
            if let Some(tb) = self.host() {
                return Arn::s3tables_bucket(region, "", tb);
            }
        }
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

    /// Extracts connection & credential properties from authority `userinfo` (`s3://my-profile@bucket/key`
    /// or `s3://AKIA...:SECRET@bucket/key`) and Yggdryl query parameters (`?region=...&profile=...&endpoint=...&role_arn=...&path_style=true`),
    /// returning `(cleaned_arl, overrides)` where `cleaned_arl` strips `userinfo` and Yggdryl connection
    /// query args while preserving real AWS wire query parameters (`versionId`, `partNumber`, `uploadId`, `list-type`, `prefix`, ...).
    pub fn extract_aws_overrides(&self) -> (Self, AwsUriOverrides) {
        let mut cleaned = self.clone();
        let mut overrides = AwsUriOverrides::default();

        if let Some(ref mut auth) = cleaned.inner.authority {
            if let Some(raw_userinfo) = auth.userinfo.take() {
                let trimmed = raw_userinfo.trim();
                if !trimmed.is_empty() {
                    if let Some((ak, sk)) = trimmed.split_once(':') {
                        let ak_t = ak.trim();
                        let sk_t = sk.trim();
                        if !ak_t.is_empty() && !sk_t.is_empty() {
                            overrides.access_key_id = Some(ak_t.to_string());
                            overrides.secret_access_key = Some(sk_t.to_string());
                        }
                    } else {
                        overrides.profile = Some(trimmed.to_string());
                    }
                }
            }
        }

        if !cleaned.inner.query.is_empty() {
            let mut kept_query = Vec::with_capacity(cleaned.inner.query.len());
            for (k, v) in cleaned.inner.query.drain(..) {
                let kl = k.trim().to_ascii_lowercase();
                let vt = v.trim();
                match kl.as_str() {
                    "region" | "aws_region" => {
                        if !vt.is_empty() {
                            overrides.region = Some(vt.to_string());
                            cleaned.region = Some(vt.to_string());
                        }
                    }
                    "profile" | "aws_profile" => {
                        if !vt.is_empty() {
                            overrides.profile = Some(vt.to_string());
                        }
                    }
                    "endpoint" | "endpoint_url" | "aws_endpoint" => {
                        if !vt.is_empty() {
                            overrides.endpoint = Some(vt.to_string());
                        }
                    }
                    "role_arn" | "aws_role_arn" => {
                        if !vt.is_empty() {
                            overrides.role_arn = Some(vt.to_string());
                        }
                    }
                    "access_key_id" | "aws_access_key_id" => {
                        if !vt.is_empty() {
                            overrides.access_key_id = Some(vt.to_string());
                        }
                    }
                    "secret_access_key" | "aws_secret_access_key" => {
                        if !vt.is_empty() {
                            overrides.secret_access_key = Some(vt.to_string());
                        }
                    }
                    "path_style" | "force_path_style" | "s3_force_path_style" => {
                        let vl = vt.to_ascii_lowercase();
                        if matches!(vl.as_str(), "1" | "true" | "yes") {
                            overrides.force_path_style = Some(true);
                        } else if matches!(vl.as_str(), "0" | "false" | "no") {
                            overrides.force_path_style = Some(false);
                        }
                    }
                    _ => kept_query.push((k, v)),
                }
            }
            cleaned.inner.query = kept_query;
        }

        (cleaned, overrides)
    }

    /// Appends a query parameter `(key, value)` (infallible convenience builder).
    pub fn with_query(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.inner = self.inner.with_query_value(key, value);
        self
    }

    /// Converts this ARL into an `HttpUri` when using HTTP/HTTPS transport (preserving pre-encoded `%2F` tokens).
    pub fn to_http_uri(&self) -> Result<HttpUri> {
        HttpUri::from_preencoded_raw(self.inner.clone())
    }

    /// Extracts `(bucket, prefix_without_leading_slash)` for any S3 `Arl` (including bucket root `s3://my-bucket/`).
    pub fn s3_bucket_and_prefix(&self) -> Option<(String, String)> {
        if self.scheme == Scheme::S3 {
            let bucket = self.host()?.to_string();
            let raw = percent_decode(self.inner.path.trim_start_matches('/')).ok()?;
            return Some((bucket, raw));
        }
        if self.service == "s3" {
            let host = self.host()?;
            if let Some((bucket, _)) = host.split_once(".s3.") {
                if !bucket.is_empty() {
                    let raw = percent_decode(self.inner.path.trim_start_matches('/')).ok()?;
                    return Some((bucket.to_string(), raw));
                }
            }
            // Path-style S3 endpoint (`http://127.0.0.1:9000/<bucket>/<key>` or `https://s3.<region>.amazonaws.com/<bucket>/<key>`)
            let trimmed = self.inner.path.trim_start_matches('/');
            if !trimmed.is_empty() {
                let (b, rest) = match trimmed.split_once('/') {
                    Some((b, r)) => (b, r),
                    None => (trimmed, ""),
                };
                let bucket = percent_decode(b).ok()?;
                let prefix = percent_decode(rest).ok()?;
                if !bucket.is_empty() {
                    return Some((bucket, prefix));
                }
            }
        }
        None
    }

    /// Resolves `s3://` and `s3tables://` locators into callable HTTPS (or custom endpoint) URLs using `AwsConfig`,
    /// stripping authority/query connection overrides, honoring discovered `x-amz-bucket-region` mappings,
    /// and preserving real AWS wire query parameters for SigV4 canonical signing.
    pub fn resolve_http(&self, config: &AwsConfig) -> Result<Self> {
        let (clean, overrides) = self.extract_aws_overrides();
        let target_region = overrides
            .region
            .as_deref()
            .or_else(|| clean.region())
            .unwrap_or(&config.region);
        let force_path_style = overrides
            .force_path_style
            .unwrap_or(config.s3_force_path_style);

        if clean.scheme == Scheme::S3 {
            if let Some(bucket) = clean.host() {
                let key = percent_decode(clean.inner.path.trim_start_matches('/'))?;
                let ep = overrides
                    .endpoint
                    .as_deref()
                    .or_else(|| config.endpoint_for(&AwsService::S3));
                #[cfg(not(target_arch = "wasm32"))]
                let effective_reg = if ep.is_none() && overrides.region.is_none() {
                    crate::aws::s3::cached_s3_bucket_region(bucket)
                        .unwrap_or_else(|| target_region.to_string())
                } else {
                    target_region.to_string()
                };
                #[cfg(target_arch = "wasm32")]
                let effective_reg = target_region.to_string();

                let mut resolved = Self::s3_http_with_style(
                    bucket,
                    &key,
                    &effective_reg,
                    ep,
                    force_path_style,
                )?;
                resolved.inner.query = clean.inner.query.clone();
                resolved.inner.fragment = clean.inner.fragment.clone();
                return Ok(resolved);
            }
        } else if clean.scheme == Scheme::S3Tables {
            let ep = overrides
                .endpoint
                .as_deref()
                .or_else(|| config.endpoint_for(&AwsService::S3Tables));
            let base = if let Some(custom) = ep {
                HttpUri::parse(custom)?
            } else {
                HttpUri::https(format!("s3tables.{target_region}.amazonaws.com"))?
            };
            let mut raw = base.as_raw().clone();
            raw.path = "/buckets".to_string();
            if let Some(tb) = clean.host() {
                raw.query.push(("prefix".to_string(), tb.to_string()));
            }
            return Self::from_raw_service(raw, "s3tables", Some(target_region));
        }
        Ok(clean)
    }

    /// Executes a SigV4-signed HTTP request against this ARL using the centralized TTL-cached `AwsContext`.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn signed_request_with_context(
        &self,
        method: reqwest::Method,
        payload: &[u8],
        context: &AwsContext,
    ) -> Result<reqwest::Response> {
        let cfg = context.config();
        let http_arl = self.resolve_http(&cfg)?;
        let service = AwsService::from_name(http_arl.service());
        let headers = context
            .sign_uri_headers(
                &service,
                method.as_str(),
                &http_arl,
                http_arl.region(),
                payload,
                &[],
            )
            .await
            .ok()
            .flatten()
            .unwrap_or_default();

        let resp = context
            .client()
            .request(method, http_arl.to_string())
            .headers(headers)
            .body(payload.to_vec())
            .send()
            .await?;
        Ok(resp)
    }

    /// Executes a SigV4-signed HTTP request against this ARL using explicit `AwsConfig`.
    #[cfg(not(target_arch = "wasm32"))]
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

        let resp = global_aws_context()
            .client()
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
        if !matches!(
            scheme,
            Scheme::S3 | Scheme::S3Tables | Scheme::Http | Scheme::Https
        ) {
            return Err(Error::Config(format!(
                "ARL only supports s3/s3a/s3n/s3tables/http/https schemes, not '{}'",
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

    #[cfg(not(target_arch = "wasm32"))]
    async fn create(&self) -> Result<bool> {
        let (clean_arl, overrides) = self.extract_aws_overrides();
        let ctx = crate::aws::aws_context_for_overrides(&global_aws_context(), &overrides)?;
        if !ctx.is_ready() && ctx.config().endpoint_for(&AwsService::S3).is_none() {
            return Ok(false);
        }
        if let Some((bucket, key)) = clean_arl.s3_bucket_and_prefix() {
            if key.is_empty() {
                return crate::aws::s3::s3_create_bucket_if_missing(
                    &ctx,
                    &bucket,
                    clean_arl.region(),
                )
                .await;
            }
        }
        if clean_arl.exists().await.unwrap_or(false) && overrides.is_empty() {
            return Ok(false);
        }
        if !overrides.is_empty() && self.exists().await.unwrap_or(false) {
            return Ok(false);
        }
        match crate::aws::s3::s3_write_bytes_optimized(
            &ctx,
            &clean_arl,
            &[],
            &crate::aws::s3::S3TransferConfig::default(),
        )
        .await
        {
            Ok(_) => Ok(true),
            Err(_) => Ok(false),
        }
    }

    #[cfg(target_arch = "wasm32")]
    async fn create(&self) -> Result<bool> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn read_bytes(&self) -> Result<Vec<u8>> {
        let (clean_arl, overrides) = self.extract_aws_overrides();
        let ctx = crate::aws::aws_context_for_overrides(&global_aws_context(), &overrides)?;
        crate::aws::s3::s3_read_bytes_optimized(
            &ctx,
            &clean_arl,
            &crate::aws::s3::S3TransferConfig::default(),
        )
        .await
    }

    #[cfg(target_arch = "wasm32")]
    async fn read_bytes(&self) -> Result<Vec<u8>> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn read_stream(
        &self,
        config: &crate::uri::StreamBatchConfig,
    ) -> Result<crate::uri::ByteStream> {
        let (clean_arl, overrides) = self.extract_aws_overrides();
        let ctx = crate::aws::aws_context_for_overrides(&global_aws_context(), &overrides)?;
        let resp = crate::aws::s3::execute_aws_arl_request(
            &ctx,
            &clean_arl,
            crate::http::HttpMethod::Get,
            bytes::Bytes::new(),
            &[],
        )
        .await?;
        if !resp.is_success() {
            return Err(
                crate::aws::error::AwsApiError::from_http_response(clean_arl.service(), &resp)
                    .to_error(),
            );
        }
        Ok(resp.into_byte_stream(config))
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
        let (clean_arl, overrides) = self.extract_aws_overrides();
        let ctx = crate::aws::aws_context_for_overrides(&global_aws_context(), &overrides)?;
        crate::aws::s3::s3_write_bytes_optimized(
            &ctx,
            &clean_arl,
            data,
            &crate::aws::s3::S3TransferConfig::default(),
        )
        .await?;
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
        let (clean_arl, overrides) = self.extract_aws_overrides();
        let Ok(ctx) = crate::aws::aws_context_for_overrides(&global_aws_context(), &overrides)
        else {
            return Ok(false);
        };
        if !ctx.is_ready() && ctx.config().endpoint_for(&AwsService::S3).is_none() {
            return Ok(false);
        }
        if !clean_arl.has_trailing_slash() {
            if let Ok(resp) = crate::aws::s3::execute_aws_arl_request(
                &ctx,
                &clean_arl,
                crate::http::HttpMethod::Head,
                bytes::Bytes::new(),
                &[],
            )
            .await
            {
                if resp.is_success() {
                    return Ok(true);
                }
            }
        }
        // Check virtual S3 folder existence via `ListObjectsV2(max-keys=1)`!
        if let Some((bucket, prefix)) = clean_arl.s3_bucket_and_prefix() {
            let dir_prefix = if prefix.is_empty() {
                String::new()
            } else {
                format!("{}/", prefix.trim_end_matches('/'))
            };
            if let Ok(page) =
                s3_list_objects_v2_page(&ctx, &bucket, &dir_prefix, None, None, Some(1)).await
            {
                return Ok(!page.keys.is_empty() || !page.common_prefixes.is_empty());
            }
        }
        Ok(false)
    }

    #[cfg(target_arch = "wasm32")]
    async fn exists(&self) -> Result<bool> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn ls(&self, recursive: bool) -> Result<UriStream> {
        let (clean_arl, overrides) = self.extract_aws_overrides();
        let ctx = crate::aws::aws_context_for_overrides(&global_aws_context(), &overrides)?;
        let Some((bucket, raw_prefix)) = clean_arl.s3_bucket_and_prefix() else {
            // Non-S3 ARL (Bedrock / SageMaker): fallback to BaseURI default
            if self.exists().await? {
                let u = clean_arl.to_uri()?;
                return Ok(Box::pin(stream::once(async move { Ok(u) })));
            }
            return Ok(Box::pin(stream::empty()));
        };

        if !ctx.is_ready() && ctx.config().endpoint_for(&AwsService::S3).is_none() {
            return Ok(Box::pin(stream::empty()));
        }

        let explicit_dir = raw_prefix.is_empty() || raw_prefix.ends_with('/');
        let preserve_http = clean_arl.scheme != Scheme::S3;
        let self_clone = clean_arl;

        #[derive(Debug)]
        enum S3LsPhase {
            /// Probe slashless `raw_prefix` with `delimiter=/` to distinguish exact file vs virtual folder in 1 GET!
            ProbeFileOrDir(String),
            /// Paginated directory scan over `dir_prefix` (trailing `/` or empty root).
            ScanDir {
                dir_prefix: String,
                continuation_token: Option<String>,
            },
            Done,
        }

        let init_phase = if explicit_dir {
            S3LsPhase::ScanDir {
                dir_prefix: raw_prefix,
                continuation_token: None,
            }
        } else {
            S3LsPhase::ProbeFileOrDir(raw_prefix)
        };

        Ok(Box::pin(stream::unfold(
            (
                ctx,
                bucket,
                recursive,
                preserve_http,
                self_clone,
                init_phase,
                VecDeque::<URI>::new(),
            ),
            |(ctx, bucket, rec, keep_http, base_arl, mut phase, mut ready)| async move {
                loop {
                    if let Some(u) = ready.pop_front() {
                        return Some((Ok(u), (ctx, bucket, rec, keep_http, base_arl, phase, ready)));
                    }
                    match phase {
                        S3LsPhase::Done => return None,
                        S3LsPhase::ProbeFileOrDir(ref target_key) => {
                            let page = match s3_list_objects_v2_page(
                                &ctx,
                                &bucket,
                                target_key,
                                Some("/"),
                                None,
                                None,
                            )
                            .await
                            {
                                Ok(p) => p,
                                Err(e) => {
                                    return Some((
                                        Err(e),
                                        (
                                            ctx,
                                            bucket,
                                            rec,
                                            keep_http,
                                            base_arl,
                                            S3LsPhase::Done,
                                            ready,
                                        ),
                                    ));
                                }
                            };

                            let folder_cand = format!("{target_key}/");
                            let is_folder = page.common_prefixes.iter().any(|p| p == &folder_cand);
                            let is_exact_file = page.keys.iter().any(|k| k == target_key);

                            if is_folder {
                                phase = S3LsPhase::ScanDir {
                                    dir_prefix: folder_cand,
                                    continuation_token: None,
                                };
                                continue;
                            }
                            if is_exact_file {
                                let u = build_s3_entry_uri(
                                    &ctx,
                                    &bucket,
                                    target_key,
                                    keep_http,
                                    &base_arl,
                                );
                                ready.push_back(u);
                            }
                            phase = S3LsPhase::Done;
                        }
                        S3LsPhase::ScanDir {
                            ref dir_prefix,
                            ref continuation_token,
                        } => {
                            let delim = if rec { None } else { Some("/") };
                            let page = match s3_list_objects_v2_page(
                                &ctx,
                                &bucket,
                                dir_prefix,
                                delim,
                                continuation_token.as_deref(),
                                None,
                            )
                            .await
                            {
                                Ok(p) => p,
                                Err(e) => {
                                    return Some((
                                        Err(e),
                                        (
                                            ctx,
                                            bucket,
                                            rec,
                                            keep_http,
                                            base_arl,
                                            S3LsPhase::Done,
                                            ready,
                                        ),
                                    ));
                                }
                            };

                            for k in page.keys {
                                if k.is_empty() || &k == dir_prefix {
                                    continue;
                                }
                                if rec && k.ends_with('/') {
                                    continue;
                                }
                                ready.push_back(build_s3_entry_uri(
                                    &ctx, &bucket, &k, keep_http, &base_arl,
                                ));
                            }
                            if !rec {
                                for cp in page.common_prefixes {
                                    if cp.is_empty() || &cp == dir_prefix {
                                        continue;
                                    }
                                    ready.push_back(build_s3_entry_uri(
                                        &ctx, &bucket, &cp, keep_http, &base_arl,
                                    ));
                                }
                            }

                            if page.is_truncated {
                                if let Some(tok) = page.next_token {
                                    phase = S3LsPhase::ScanDir {
                                        dir_prefix: dir_prefix.clone(),
                                        continuation_token: Some(tok),
                                    };
                                    continue;
                                }
                            }
                            phase = S3LsPhase::Done;
                        }
                    }
                }
            },
        )))
    }

    #[cfg(target_arch = "wasm32")]
    async fn ls(&self, _recursive: bool) -> Result<UriStream> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn delete(&self) -> Result<bool> {
        let (clean_arl, overrides) = self.extract_aws_overrides();
        let Ok(ctx) = crate::aws::aws_context_for_overrides(&global_aws_context(), &overrides)
        else {
            return Ok(false);
        };
        if !ctx.is_ready() && ctx.config().endpoint_for(&AwsService::S3).is_none() {
            return Ok(false);
        }
        match crate::aws::s3::execute_aws_arl_request(
            &ctx,
            &clean_arl,
            crate::http::HttpMethod::Delete,
            bytes::Bytes::new(),
            &[],
        )
        .await
        {
            Ok(resp) => Ok(resp.is_success()),
            Err(_) => Ok(false),
        }
    }

    #[cfg(target_arch = "wasm32")]
    async fn delete(&self) -> Result<bool> {
        Err(Error::Unsupported(
            "HTTP transport requires native runtime or Node fetch bridge".to_string(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn headers(&self) -> Result<crate::http::Headers> {
        let (clean_arl, overrides) = self.extract_aws_overrides();
        let ctx = crate::aws::aws_context_for_overrides(&global_aws_context(), &overrides)?;
        let media = clean_arl.media_type();

        let resp = crate::aws::s3::execute_aws_arl_request(
            &ctx,
            &clean_arl,
            crate::http::HttpMethod::Head,
            bytes::Bytes::new(),
            &[],
        )
        .await?;
        if !resp.is_success() {
            return Err(
                crate::aws::error::AwsApiError::from_http_response(clean_arl.service(), &resp)
                    .to_error(),
            );
        }

        let mut hdrs = resp.headers;
        if !hdrs.contains(crate::http::header_keys::CONTENT_TYPE) {
            hdrs.set_media_type(&media);
        }
        if let Some(len) = hdrs.content_length() {
            hdrs.insert_if_missing(crate::http::header_keys::META_BYTES, len.to_string());
        }
        hdrs.insert(crate::http::header_keys::META_URI, clean_arl.canonical_string());
        hdrs.insert(crate::http::header_keys::META_SCHEME, clean_arl.scheme());
        hdrs.insert_if_missing(
            crate::http::header_keys::META_MEDIA_TYPE,
            media.encoding.as_str(),
        );
        hdrs.compact_to_max_bytes(crate::http::MAX_METADATA_BYTES);
        Ok(hdrs)
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Default)]
struct S3ListV2Page {
    keys: Vec<String>,
    common_prefixes: Vec<String>,
    is_truncated: bool,
    next_token: Option<String>,
}

#[cfg(not(target_arch = "wasm32"))]
fn build_s3_entry_uri(
    ctx: &AwsContext,
    bucket: &str,
    key: &str,
    keep_http: bool,
    base_arl: &Arl,
) -> URI {
    if keep_http {
        let cfg = ctx.config();
        let region = base_arl.region().unwrap_or(&cfg.region);
        let ep = cfg.endpoint_for(&AwsService::S3);
        if let Ok(mut arl) = Arl::s3_http(bucket, key, region, ep) {
            if key.ends_with('/') && !arl.inner.path.ends_with('/') {
                arl.inner.path.push('/');
            }
            return URI::from(arl);
        }
    }
    URI::from(Arl::s3(bucket, key))
}

#[cfg(not(target_arch = "wasm32"))]
async fn s3_list_objects_v2_page(
    ctx: &AwsContext,
    bucket: &str,
    prefix: &str,
    delimiter: Option<&str>,
    continuation_token: Option<&str>,
    max_keys: Option<usize>,
) -> Result<S3ListV2Page> {
    let mut list_arl = Arl::s3(bucket, "/").with_query("list-type", "2");
    if !prefix.is_empty() {
        list_arl = list_arl.with_query("prefix", prefix);
    }
    if let Some(d) = delimiter {
        list_arl = list_arl.with_query("delimiter", d);
    }
    if let Some(tok) = continuation_token {
        list_arl = list_arl.with_query("continuation-token", tok);
    }
    if let Some(mk) = max_keys {
        list_arl = list_arl.with_query("max-keys", mk.to_string());
    }

    let resp = crate::aws::s3::execute_aws_arl_request(
        ctx,
        &list_arl,
        crate::http::HttpMethod::Get,
        bytes::Bytes::new(),
        &[],
    )
    .await?;
    if resp.status.as_u16() == 404 {
        return Ok(S3ListV2Page::default());
    }
    if !resp.is_success() {
        return Err(Error::Network(format!(
            "S3 ListObjectsV2 HTTP {} on bucket '{bucket}' (prefix='{prefix}')",
            resp.status
        )));
    }
    let xml = resp.text()?;
    Ok(parse_s3_list_objects_v2_xml(&xml))
}

#[cfg(not(target_arch = "wasm32"))]
fn parse_s3_list_objects_v2_xml(xml: &str) -> S3ListV2Page {
    let mut page = S3ListV2Page::default();
    for contents_block in extract_all_xml_blocks(xml, "Contents") {
        if let Some(k) = extract_first_xml_tag(contents_block, "Key") {
            page.keys.push(unescape_xml(&k));
        }
    }
    for cp_block in extract_all_xml_blocks(xml, "CommonPrefixes") {
        if let Some(p) = extract_first_xml_tag(cp_block, "Prefix") {
            page.common_prefixes.push(unescape_xml(&p));
        }
    }
    page.is_truncated = extract_first_xml_tag(xml, "IsTruncated")
        .map(|s| s.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    page.next_token = extract_first_xml_tag(xml, "NextContinuationToken").map(|s| unescape_xml(&s));
    page
}

#[cfg(not(target_arch = "wasm32"))]
fn extract_all_xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(s) = rest.find(&open) {
        let after_open = &rest[s + open.len()..];
        let Some(e) = after_open.find(&close) else {
            break;
        };
        out.push(&after_open[..e]);
        rest = &after_open[e + close.len()..];
    }
    out
}

#[cfg(not(target_arch = "wasm32"))]
fn extract_first_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = xml.find(&open)?;
    let after = &xml[s + open.len()..];
    let e = after.find(&close)?;
    Some(after[..e].to_string())
}

#[cfg(not(target_arch = "wasm32"))]
fn unescape_xml(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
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
    /// Parses any AWS identifier (`arn:...`, `s3://`, `s3a://`, `s3n://`, `s3tables://`, or AWS HTTP endpoint).
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        match Scheme::detect(trimmed)? {
            Scheme::Arn => Ok(Self::Arn(Arn::parse(trimmed)?)),
            Scheme::S3 | Scheme::S3Tables | Scheme::Http | Scheme::Https => {
                Ok(Self::Arl(Arl::parse(trimmed)?))
            }
            other => Err(Error::Config(format!(
                "unsupported ARI scheme '{}' (expected arn:, s3/s3a/s3n/s3tables://, or AWS http/https)",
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

    async fn ls(&self, recursive: bool) -> Result<UriStream> {
        match self {
            Self::Arn(a) => a.ls(recursive).await,
            Self::Arl(l) => l.ls(recursive).await,
        }
    }

    async fn glob(&self, pattern: &str) -> Result<UriStream> {
        match self {
            Self::Arn(a) => a.glob(pattern).await,
            Self::Arl(l) => l.glob(pattern).await,
        }
    }

    async fn delete(&self) -> Result<bool> {
        match self {
            Self::Arn(a) => a.delete().await,
            Self::Arl(l) => l.delete().await,
        }
    }

    async fn headers(&self) -> Result<crate::http::Headers> {
        match self {
            Self::Arn(a) => a.headers().await,
            Self::Arl(l) => l.headers().await,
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
    if lower.starts_with("s3tables.") || lower.contains(".s3tables.") {
        if let Some(pos) = parts.iter().position(|p| *p == "s3tables") {
            let region = parts
                .get(pos + 1)
                .filter(|s| **s != "amazonaws")
                .map(|s| (*s).to_string());
            return ("s3tables".to_string(), region);
        }
        return ("s3tables".to_string(), None);
    }
    if lower.starts_with("sts.") || lower.contains(".sts.") {
        if let Some(pos) = parts.iter().position(|p| *p == "sts") {
            let region = parts
                .get(pos + 1)
                .filter(|s| **s != "amazonaws")
                .map(|s| (*s).to_string());
            return ("sts".to_string(), region);
        }
        return ("sts".to_string(), None);
    }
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
    if lower.contains(".s3.") || lower.starts_with("s3.") {
        if let Some(pos) = parts.iter().position(|p| *p == "s3") {
            let region = parts
                .get(pos + 1)
                .filter(|s| **s != "amazonaws")
                .map(|s| (*s).to_string());
            return ("s3".to_string(), region);
        }
    }
    ("s3".to_string(), None)
}
