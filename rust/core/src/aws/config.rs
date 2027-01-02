//! Centralized configuration for AWS cloud services (S3 storage, Bedrock, SageMaker,
//! STS, Glue/Iceberg REST catalogs, and incoming AWS services) with 64-bit nanosecond TTLs.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Nanoseconds per second (`1_000_000_000`).
pub const AWS_NANOS_PER_SEC: i64 = 1_000_000_000;

/// Default centralized AWS credential cache TTL in nanoseconds (15 minutes).
pub const DEFAULT_AWS_CREDENTIAL_TTL_NS: i64 = 15 * 60 * AWS_NANOS_PER_SEC;

/// Default proactive refresh skew before credential expiration in nanoseconds (60 seconds).
pub const DEFAULT_AWS_REFRESH_SKEW_NS: i64 = 60 * AWS_NANOS_PER_SEC;

/// Default AWS region (`"eu-central-2"` Zurich).
pub const DEFAULT_AWS_REGION: &str = "eu-central-2";

/// Canonical AWS service identifier centralizing SigV4 signing names and endpoint prefixes
/// across storage, AI model inference, IAM, SSO/OIDC, catalogs, and STS credential exchange.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AwsService {
    /// Amazon Simple Storage Service (`s3`).
    S3,
    /// Amazon S3 Tables / Iceberg REST (`s3tables`).
    S3Tables,
    /// Amazon Bedrock control plane (`bedrock`).
    Bedrock,
    /// Amazon Bedrock Runtime inference (`bedrock-runtime`, signed as `bedrock`).
    BedrockRuntime,
    /// Amazon SageMaker control plane (`sagemaker`).
    SageMaker,
    /// Amazon SageMaker Runtime inference (`runtime.sagemaker`, signed as `sagemaker`).
    SageMakerRuntime,
    /// AWS Identity and Access Management (`iam`, global signing region `us-east-1`).
    Iam,
    /// AWS Security Token Service (`sts`).
    Sts,
    /// AWS IAM Identity Center / SSO Portal (`sso`).
    Sso,
    /// AWS IAM Identity Center OIDC token service (`sso-oauth` / `oidc`).
    SsoOidc,
    /// AWS Glue Data Catalog / Iceberg REST (`glue`).
    Glue,
    /// Arbitrary / incoming AWS service (`signing_name`).
    Custom(String),
}

impl AwsService {
    /// Canonical AWS SigV4 signing service name (`credential_scope` service segment).
    pub fn signing_name(&self) -> &str {
        match self {
            Self::S3 => "s3",
            Self::S3Tables => "s3tables",
            Self::Bedrock | Self::BedrockRuntime => "bedrock",
            Self::SageMaker | Self::SageMakerRuntime => "sagemaker",
            Self::Iam => "iam",
            Self::Sts => "sts",
            Self::Sso => "sso",
            Self::SsoOidc => "sso-oauth",
            Self::Glue => "glue",
            Self::Custom(s) => s.as_str(),
        }
    }

    /// Standard regional DNS hostname prefix (`<prefix>.<region>.amazonaws.com`).
    pub fn endpoint_prefix(&self) -> &str {
        match self {
            Self::S3 => "s3",
            Self::S3Tables => "s3tables",
            Self::Bedrock => "bedrock",
            Self::BedrockRuntime => "bedrock-runtime",
            Self::SageMaker => "api.sagemaker",
            Self::SageMakerRuntime => "runtime.sagemaker",
            Self::Iam => "iam",
            Self::Sts => "sts",
            Self::Sso => "portal.sso",
            Self::SsoOidc => "oidc",
            Self::Glue => "glue",
            Self::Custom(s) => s.as_str(),
        }
    }

    /// Config map key used in `AwsConfig::service_endpoints`.
    pub fn config_key(&self) -> &str {
        match self {
            Self::S3 => "s3",
            Self::S3Tables => "s3tables",
            Self::Bedrock => "bedrock",
            Self::BedrockRuntime => "bedrock-runtime",
            Self::SageMaker => "sagemaker",
            Self::SageMakerRuntime => "sagemaker-runtime",
            Self::Iam => "iam",
            Self::Sts => "sts",
            Self::Sso => "sso",
            Self::SsoOidc => "sso-oidc",
            Self::Glue => "glue",
            Self::Custom(s) => s.as_str(),
        }
    }

    /// Parses a service name or hostname fragment into an `AwsService`.
    pub fn from_name(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "s3" => Self::S3,
            "s3tables" | "s3-tables" => Self::S3Tables,
            "bedrock" => Self::Bedrock,
            "bedrock-runtime" | "bedrock_runtime" => Self::BedrockRuntime,
            "sagemaker" | "api.sagemaker" => Self::SageMaker,
            "runtime.sagemaker" | "sagemaker-runtime" | "sagemaker_runtime" => {
                Self::SageMakerRuntime
            }
            "iam" => Self::Iam,
            "sts" => Self::Sts,
            "sso" | "portal.sso" => Self::Sso,
            "sso-oidc" | "sso_oidc" | "sso-oauth" | "oidc" => Self::SsoOidc,
            "glue" => Self::Glue,
            other => Self::Custom(other.to_string()),
        }
    }
}

impl fmt::Display for AwsService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.config_key())
    }
}

/// Execution backend for remote AWS model inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AwsBackend {
    /// AWS Bedrock Runtime Converse API.
    #[default]
    Bedrock,
    /// AWS SageMaker Runtime InvokeEndpoint API.
    SageMaker,
}

fn default_region() -> String {
    DEFAULT_AWS_REGION.to_string()
}

fn default_s3_prefix() -> String {
    "models".to_string()
}

fn default_remote_model() -> String {
    "anthropic.claude-3-5-haiku-20241022-v1:0".to_string()
}

const fn default_ttl_ns() -> i64 {
    DEFAULT_AWS_CREDENTIAL_TTL_NS
}

const fn default_skew_ns() -> i64 {
    DEFAULT_AWS_REFRESH_SKEW_NS
}

/// Centralized settings for AWS credentials, profiles, SSO/PKCE, STS AssumeRole, TTL caching,
/// S3 storage, Bedrock/SageMaker inference, Iceberg catalogs, and per-service endpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AwsConfig {
    /// Whether AWS cloud integration is enabled.
    pub enabled: bool,
    /// Default AWS region (default: `"eu-central-2"`).
    #[serde(default = "default_region")]
    pub region: String,
    /// Explicit AWS access key ID (`AWS_ACCESS_KEY_ID`).
    pub access_key_id: Option<String>,
    /// Explicit AWS secret access key (`AWS_SECRET_ACCESS_KEY`).
    pub secret_access_key: Option<String>,
    /// Optional AWS session token (`AWS_SESSION_TOKEN`).
    pub session_token: Option<String>,
    /// Named shared AWS profile (`AWS_PROFILE`, e.g. `"default"`, `"yggdryl-key"`).
    pub profile: Option<String>,
    /// Optional override path to `~/.aws/credentials` (`AWS_SHARED_CREDENTIALS_FILE`).
    pub credentials_file: Option<PathBuf>,
    /// Optional override path to `~/.aws/config` (`AWS_CONFIG_FILE`).
    pub config_file: Option<PathBuf>,
    /// Optional IAM role ARN for `AssumeRole` or `AssumeRoleWithWebIdentity` (`AWS_ROLE_ARN`).
    pub role_arn: Option<String>,
    /// Optional session name for STS role assumption (`AWS_ROLE_SESSION_NAME`).
    pub role_session_name: Option<String>,
    /// Optional STS `ExternalId` when assuming cross-account roles.
    pub external_id: Option<String>,
    /// Optional OIDC/JWT web-identity token file (`AWS_WEB_IDENTITY_TOKEN_FILE`).
    pub web_identity_token_file: Option<PathBuf>,
    /// Optional `[sso-session <name>]` reference in `~/.aws/config`.
    pub sso_session: Option<String>,
    /// Optional AWS IAM Identity Center start URL (`https://<org>.awsapps.com/start`).
    pub sso_start_url: Option<String>,
    /// Optional AWS IAM Identity Center home region (e.g. `"eu-central-1"`).
    pub sso_region: Option<String>,
    /// Optional 12-digit AWS account ID for SSO federation.
    pub sso_account_id: Option<String>,
    /// Optional AWS SSO permission-set role name.
    pub sso_role_name: Option<String>,
    /// Optional override directory for `~/.aws/sso/cache` (`YGGDRYL_AWS_SSO_CACHE_DIR`).
    pub sso_cache_dir: Option<PathBuf>,
    /// Credential cache TTL in 64-bit nanoseconds (default: 15 minutes).
    #[serde(default = "default_ttl_ns")]
    pub credential_ttl_ns: i64,
    /// Proactive refresh window before credential expiry in 64-bit nanoseconds (default: 60s).
    #[serde(default = "default_skew_ns")]
    pub refresh_skew_ns: i64,
    /// Whether EC2 Instance Metadata Service v2 (`169.254.169.254`) fallback is enabled.
    pub allow_imds: bool,
    /// Force path-style S3 addressing (`https://endpoint/bucket/key`) for MinIO/LocalStack.
    pub s3_force_path_style: bool,
    /// Optional S3 bucket hosting private model or table artifacts.
    pub s3_bucket: Option<String>,
    /// Optional S3 object prefix (e.g. `"models"`).
    #[serde(default = "default_s3_prefix")]
    pub s3_prefix: String,
    /// Preferred remote inference backend (`Bedrock` or `SageMaker`).
    pub backend: AwsBackend,
    /// Default Bedrock model ID or SageMaker endpoint name used when offloading.
    #[serde(default = "default_remote_model")]
    pub default_remote_model: String,
    /// Optional global custom endpoint override (LocalStack, MinIO, VPC endpoints, or mock tests).
    pub endpoint_override: Option<String>,
    /// Optional per-service endpoint overrides (`"s3"`, `"iam"`, `"sso"`, `"sso-oidc"`, `"bedrock"`, `"sts"`, `"glue"`, ...).
    pub service_endpoints: BTreeMap<String, String>,
}

impl Default for AwsConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

impl AwsConfig {
    /// Builds an `AwsConfig` populated from process environment variables (`AWS_*`, `YGGDRYL_AWS_*`)
    /// and standard `~/.aws/credentials` & `~/.aws/config` discovery.
    pub fn from_env() -> Self {
        let env_non_empty = |key: &str| {
            std::env::var(key)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let access_key_id = env_non_empty("AWS_ACCESS_KEY_ID");
        let secret_access_key = env_non_empty("AWS_SECRET_ACCESS_KEY");
        let session_token = env_non_empty("AWS_SESSION_TOKEN");
        let profile = env_non_empty("AWS_PROFILE").or_else(|| env_non_empty("AWS_DEFAULT_PROFILE"));
        let credentials_file = env_non_empty("AWS_SHARED_CREDENTIALS_FILE").map(PathBuf::from);
        let config_file = env_non_empty("AWS_CONFIG_FILE").map(PathBuf::from);
        let role_arn = env_non_empty("AWS_ROLE_ARN");
        let role_session_name = env_non_empty("AWS_ROLE_SESSION_NAME");
        let external_id = env_non_empty("YGGDRYL_AWS_EXTERNAL_ID");
        let web_identity_token_file =
            env_non_empty("AWS_WEB_IDENTITY_TOKEN_FILE").map(PathBuf::from);
        let sso_session = env_non_empty("YGGDRYL_AWS_SSO_SESSION");
        let sso_start_url = env_non_empty("YGGDRYL_AWS_SSO_START_URL");
        let sso_region = env_non_empty("YGGDRYL_AWS_SSO_REGION");
        let sso_account_id = env_non_empty("YGGDRYL_AWS_SSO_ACCOUNT_ID");
        let sso_role_name = env_non_empty("YGGDRYL_AWS_SSO_ROLE_NAME");
        let sso_cache_dir = env_non_empty("YGGDRYL_AWS_SSO_CACHE_DIR").map(PathBuf::from);

        let region = env_non_empty("AWS_REGION")
            .or_else(|| env_non_empty("AWS_DEFAULT_REGION"))
            .unwrap_or_else(default_region);
        let endpoint_override = env_non_empty("YGGDRYL_AWS_ENDPOINT")
            .or_else(|| env_non_empty("AWS_ENDPOINT_URL"));
        let allow_imds = env_non_empty("YGGDRYL_AWS_IMDS")
            .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);
        let s3_force_path_style = env_non_empty("YGGDRYL_AWS_S3_PATH_STYLE")
            .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);
        let ttl_secs = env_non_empty("YGGDRYL_AWS_CREDENTIAL_TTL_SECS")
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|&s| s > 0);

        let has_container_creds = env_non_empty("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI").is_some()
            || env_non_empty("AWS_CONTAINER_CREDENTIALS_FULL_URI").is_some();
        let has_web_identity = role_arn.is_some() && web_identity_token_file.is_some();
        let default_creds_on_disk = crate::error::platform_home_dir()
            .map(|h| {
                let aws_dir = h.join(".aws");
                aws_dir.join("credentials").exists() || aws_dir.join("config").exists()
            })
            .unwrap_or(false);
        let has_shared_profile = profile.is_some()
            || credentials_file.is_some()
            || config_file.is_some()
            || sso_start_url.is_some()
            || sso_session.is_some()
            || default_creds_on_disk;

        let enabled = (access_key_id.is_some() && secret_access_key.is_some())
            || has_container_creds
            || has_web_identity
            || has_shared_profile
            || endpoint_override.is_some()
            || allow_imds;

        let mut service_endpoints = BTreeMap::new();
        if let Some(s3_ep) = env_non_empty("AWS_ENDPOINT_URL_S3") {
            service_endpoints.insert("s3".to_string(), s3_ep);
        }
        if let Some(s3t_ep) = env_non_empty("AWS_ENDPOINT_URL_S3TABLES") {
            service_endpoints.insert("s3tables".to_string(), s3t_ep);
        }
        if let Some(br_ep) = env_non_empty("AWS_ENDPOINT_URL_BEDROCK_RUNTIME") {
            service_endpoints.insert("bedrock-runtime".to_string(), br_ep.clone());
            service_endpoints.insert("bedrock".to_string(), br_ep);
        }
        if let Some(brc_ep) = env_non_empty("AWS_ENDPOINT_URL_BEDROCK") {
            service_endpoints.insert("bedrock".to_string(), brc_ep);
        }
        if let Some(sm_ep) = env_non_empty("AWS_ENDPOINT_URL_SAGEMAKER") {
            service_endpoints.insert("sagemaker".to_string(), sm_ep);
        }
        if let Some(smr_ep) = env_non_empty("AWS_ENDPOINT_URL_SAGEMAKER_RUNTIME") {
            service_endpoints.insert("sagemaker-runtime".to_string(), smr_ep);
        }
        if let Some(iam_ep) = env_non_empty("AWS_ENDPOINT_URL_IAM") {
            service_endpoints.insert("iam".to_string(), iam_ep);
        }
        if let Some(sts_ep) = env_non_empty("AWS_ENDPOINT_URL_STS") {
            service_endpoints.insert("sts".to_string(), sts_ep);
        }
        if let Some(sso_ep) = env_non_empty("AWS_ENDPOINT_URL_SSO") {
            service_endpoints.insert("sso".to_string(), sso_ep);
        }
        if let Some(oidc_ep) = env_non_empty("AWS_ENDPOINT_URL_SSO_OIDC") {
            service_endpoints.insert("sso-oidc".to_string(), oidc_ep);
        }

        Self {
            enabled,
            region,
            access_key_id,
            secret_access_key,
            session_token,
            profile,
            credentials_file,
            config_file,
            role_arn,
            role_session_name,
            external_id,
            web_identity_token_file,
            sso_session,
            sso_start_url,
            sso_region,
            sso_account_id,
            sso_role_name,
            sso_cache_dir,
            credential_ttl_ns: ttl_secs
                .map(|s| s.saturating_mul(AWS_NANOS_PER_SEC))
                .unwrap_or(DEFAULT_AWS_CREDENTIAL_TTL_NS),
            refresh_skew_ns: DEFAULT_AWS_REFRESH_SKEW_NS,
            allow_imds,
            s3_force_path_style,
            s3_bucket: env_non_empty("YGGDRYL_AWS_S3_BUCKET"),
            s3_prefix: default_s3_prefix(),
            backend: AwsBackend::Bedrock,
            default_remote_model: default_remote_model(),
            endpoint_override,
            service_endpoints,
        }
    }

    /// Resolves the effective endpoint override for `service` (per-service override first,
    /// falling back to global `endpoint_override`).
    pub fn endpoint_for(&self, service: &AwsService) -> Option<&str> {
        self.service_endpoints
            .get(service.config_key())
            .or_else(|| self.service_endpoints.get(service.signing_name()))
            .map(String::as_str)
            .or(self.endpoint_override.as_deref())
    }

    /// Returns the path to the shared AWS credentials file (`~/.aws/credentials` by default).
    pub fn resolved_credentials_file(&self) -> Option<PathBuf> {
        if let Some(p) = &self.credentials_file {
            return Some(p.clone());
        }
        crate::error::platform_home_dir().map(|h| h.join(".aws").join("credentials"))
    }

    /// Returns the path to the shared AWS config file (`~/.aws/config` by default).
    pub fn resolved_config_file(&self) -> Option<PathBuf> {
        if let Some(p) = &self.config_file {
            return Some(p.clone());
        }
        crate::error::platform_home_dir().map(|h| h.join(".aws").join("config"))
    }

    /// Returns the path to the AWS SSO token cache directory (`~/.aws/sso/cache` by default).
    pub fn resolved_sso_cache_dir(&self) -> Option<PathBuf> {
        if let Some(p) = &self.sso_cache_dir {
            return Some(p.clone());
        }
        if let Ok(env_dir) = std::env::var("YGGDRYL_AWS_SSO_CACHE_DIR") {
            let trimmed = env_dir.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
        crate::error::platform_home_dir().map(|h| h.join(".aws").join("sso").join("cache"))
    }

    /// Active AWS profile name (`config.profile`, `AWS_PROFILE`, or `"default"`).
    pub fn effective_profile(&self) -> &str {
        self.profile
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("default")
    }

    /// Returns `true` if any credential source or custom endpoint is configured.
    pub fn has_credential_source(&self) -> bool {
        (self.access_key_id.is_some() && self.secret_access_key.is_some())
            || (self.role_arn.is_some() && self.web_identity_token_file.is_some())
            || self.sso_start_url.is_some()
            || self.sso_session.is_some()
            || self.allow_imds
            || std::env::var("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI")
                .ok()
                .filter(|s| !s.is_empty())
                .is_some()
            || std::env::var("AWS_CONTAINER_CREDENTIALS_FULL_URI")
                .ok()
                .filter(|s| !s.is_empty())
                .is_some()
            || self
                .resolved_credentials_file()
                .map(|p| p.exists())
                .unwrap_or(false)
            || self
                .resolved_config_file()
                .map(|p| p.exists())
                .unwrap_or(false)
    }

    /// Returns `true` if AWS is enabled and has credentials, profile/provider sources, or an endpoint override.
    pub fn is_ready(&self) -> bool {
        self.enabled
            && (self.has_credential_source()
                || self.endpoint_override.is_some()
                || !self.service_endpoints.is_empty())
    }
}
