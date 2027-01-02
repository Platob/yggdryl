//! Centralized, TTL-cached AWS credential provider chain and shared `AwsContext`
//! usable across S3 storage (`Arl`/`Arn`), AI model sources (`AwsSource`), remote inference
//! (`AwsEngine`), Apache Iceberg REST catalogs (`RestIcebergCatalog`), and incoming AWS services.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};

use crate::aws::uri::AwsUriOverrides;
use crate::aws::{
    AWS_NANOS_PER_SEC, AwsConfig, AwsService, AwsSigV4, DEFAULT_AWS_CREDENTIAL_TTL_NS,
};
use crate::error::{Error, Result};
use crate::iceberg::monotonic_now_ns;
use crate::uri::BaseURI;

/// Origin from which an `AwsCredentials` bundle was resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AwsCredentialSource {
    /// Explicit fields on `AwsConfig`.
    Explicit,
    /// Process environment variables (`AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`).
    Environment,
    /// Shared AWS profile (`~/.aws/credentials` & `~/.aws/config`, `[profile]`).
    SharedProfile(String),
    /// AWS IAM Identity Center (SSO) federated profile (`~/.aws/config`, `[sso-session]`).
    SsoProfile(String),
    /// AWS STS `AssumeRole` temporary role session.
    AssumedRole(String),
    /// Amazon ECS / Fargate container credentials endpoint.
    EcsContainer,
    /// AWS STS `AssumeRoleWithWebIdentity` OIDC token exchange.
    WebIdentitySts,
    /// Amazon EC2 Instance Metadata Service v2 (`IMDSv2`).
    Ec2ImdsV2,
    /// Custom/mock provider.
    Custom(String),
}

impl fmt::Display for AwsCredentialSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Explicit => write!(f, "explicit"),
            Self::Environment => write!(f, "environment"),
            Self::SharedProfile(p) => write!(f, "shared_profile({p})"),
            Self::SsoProfile(p) => write!(f, "sso_profile({p})"),
            Self::AssumedRole(r) => write!(f, "assumed_role({r})"),
            Self::EcsContainer => write!(f, "ecs_container"),
            Self::WebIdentitySts => write!(f, "web_identity_sts"),
            Self::Ec2ImdsV2 => write!(f, "ec2_imdsv2"),
            Self::Custom(name) => write!(f, "custom({name})"),
        }
    }
}

/// Resolved AWS credentials with 64-bit nanosecond UTC fetch & TTL expiration timestamps.
#[derive(Clone, Serialize, Deserialize)]
pub struct AwsCredentials {
    /// AWS access key ID (`AKIA...` or temporary `ASIA...`).
    pub access_key_id: String,
    /// AWS secret access key.
    pub secret_access_key: String,
    /// Optional temporary session token.
    pub session_token: Option<String>,
    /// Optional upstream token expiration timestamp in 64-bit UTC nanoseconds.
    pub expiration_ns: Option<i64>,
    /// UTC timestamp in 64-bit nanoseconds when these credentials were resolved.
    pub fetched_at_ns: i64,
    /// Effective cache deadline in 64-bit UTC nanoseconds (`min(fetched + ttl, expiration - skew)`).
    pub cached_until_ns: i64,
    /// Effective AWS region resolved alongside credentials.
    pub region: String,
    /// Source provider that produced these credentials.
    pub source: AwsCredentialSource,
}

impl fmt::Debug for AwsCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let masked_ak = if self.access_key_id.len() > 4 {
            format!("{}***", &self.access_key_id[..4])
        } else {
            "***".to_string()
        };
        f.debug_struct("AwsCredentials")
            .field("access_key_id", &masked_ak)
            .field("has_session_token", &self.session_token.is_some())
            .field("expiration_ns", &self.expiration_ns)
            .field("cached_until_ns", &self.cached_until_ns)
            .field("region", &self.region)
            .field("source", &self.source)
            .finish()
    }
}

impl AwsCredentials {
    /// Creates a new `AwsCredentials` and computes its 64-bit nanosecond `cached_until_ns` deadline.
    pub fn new(
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
        session_token: Option<String>,
        expiration_ns: Option<i64>,
        region: impl Into<String>,
        source: AwsCredentialSource,
        config: &AwsConfig,
    ) -> Self {
        let now_ns = monotonic_now_ns();
        let ttl_ns = if config.credential_ttl_ns > 0 {
            config.credential_ttl_ns
        } else {
            DEFAULT_AWS_CREDENTIAL_TTL_NS
        };
        let skew_ns = config.refresh_skew_ns.max(0);
        let ttl_deadline = now_ns.saturating_add(ttl_ns);
        let cached_until_ns = match expiration_ns {
            Some(exp_ns) => ttl_deadline.min(exp_ns.saturating_sub(skew_ns)),
            None => ttl_deadline,
        };
        Self {
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            session_token,
            expiration_ns,
            fetched_at_ns: now_ns,
            cached_until_ns,
            region: region.into(),
            source,
        }
    }

    /// Returns `true` if these credentials remain within their TTL window and un-expired at `now_ns`.
    pub fn is_valid_at(&self, now_ns: i64) -> bool {
        now_ns < self.cached_until_ns
            && self
                .expiration_ns
                .map(|exp| now_ns < exp)
                .unwrap_or(true)
    }

    /// Remaining cache lifetime in nanoseconds at `now_ns` (`<= 0` if expired).
    pub fn remaining_ttl_ns(&self, now_ns: i64) -> i64 {
        self.cached_until_ns.saturating_sub(now_ns)
    }

    /// Builds an `AwsSigV4` request signer from these credentials.
    pub fn to_sigv4(&self, region_override: Option<&str>) -> AwsSigV4 {
        let reg = region_override
            .filter(|r| !r.is_empty())
            .unwrap_or(&self.region);
        AwsSigV4::new(
            self.access_key_id.clone(),
            self.secret_access_key.clone(),
            self.session_token.clone(),
            reg.to_string(),
        )
    }
}

/// Telemetry counters for centralized AWS credential caching.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwsCacheStats {
    /// Number of fast in-memory TTL cache hits.
    pub cache_hits: u64,
    /// Number of provider-chain credential resolutions / refreshes.
    pub refreshes: u64,
    /// Number of manual or config-change cache invalidations.
    pub invalidations: u64,
    /// Currently cached credential source, if warm.
    pub active_source: Option<AwsCredentialSource>,
    /// Remaining TTL in nanoseconds for the currently cached credentials (`0` if empty/expired).
    pub remaining_ttl_ns: i64,
}

/// Pluggable AWS credential provider trait (`Explicit`, `Env`, `SharedProfile`, `Sso`, `AssumeRole`, `Ecs`, `WebIdentity`, `ImdsV2`, or custom).
#[async_trait]
pub trait BaseAwsCredentialProvider: Send + Sync {
    /// Short provider identifier.
    fn name(&self) -> &str;

    /// Optional synchronous fast-path resolution (implemented by local/in-memory providers).
    fn resolve_sync(&self, _config: &AwsConfig) -> Result<Option<AwsCredentials>> {
        Ok(None)
    }

    /// Async resolution (supports remote STS, AWS SSO OIDC/Portal, ECS container metadata, and EC2 IMDSv2).
    async fn resolve(
        &self,
        config: &AwsConfig,
        client: &reqwest::Client,
    ) -> Result<Option<AwsCredentials>>;
}

/// 1. Explicit credentials stored directly on `AwsConfig`.
pub struct ExplicitCredentialProvider;

#[async_trait]
impl BaseAwsCredentialProvider for ExplicitCredentialProvider {
    fn name(&self) -> &str {
        "explicit"
    }

    fn resolve_sync(&self, config: &AwsConfig) -> Result<Option<AwsCredentials>> {
        if config
            .role_arn
            .as_deref()
            .is_some_and(|r| !r.trim().is_empty())
            && config.web_identity_token_file.is_none()
        {
            return Ok(None);
        }
        match (&config.access_key_id, &config.secret_access_key) {
            (Some(ak), Some(sk)) if !ak.trim().is_empty() && !sk.trim().is_empty() => {
                Ok(Some(AwsCredentials::new(
                    ak.trim(),
                    sk.trim(),
                    config
                        .session_token
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string),
                    None,
                    config.region.clone(),
                    AwsCredentialSource::Explicit,
                    config,
                )))
            }
            _ => Ok(None),
        }
    }

    async fn resolve(
        &self,
        config: &AwsConfig,
        _client: &reqwest::Client,
    ) -> Result<Option<AwsCredentials>> {
        self.resolve_sync(config)
    }
}

/// 2. Live process environment credentials (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`).
pub struct EnvCredentialProvider;

#[async_trait]
impl BaseAwsCredentialProvider for EnvCredentialProvider {
    fn name(&self) -> &str {
        "environment"
    }

    fn resolve_sync(&self, config: &AwsConfig) -> Result<Option<AwsCredentials>> {
        if config
            .role_arn
            .as_deref()
            .is_some_and(|r| !r.trim().is_empty())
            && config.web_identity_token_file.is_none()
        {
            return Ok(None);
        }
        // When an explicit profile override was configured (e.g. `s3://analytics@bucket/...`),
        // let the named profile / SSO / AssumeRole provider chain resolve that profile first!
        if let Some(explicit_prof) = config
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let env_prof = std::env::var("AWS_PROFILE")
                .ok()
                .or_else(|| std::env::var("AWS_DEFAULT_PROFILE").ok());
            if env_prof.as_deref().map(str::trim) != Some(explicit_prof) {
                return Ok(None);
            }
        }
        let non_empty = |k: &str| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let (Some(ak), Some(sk)) = (
            non_empty("AWS_ACCESS_KEY_ID"),
            non_empty("AWS_SECRET_ACCESS_KEY"),
        ) else {
            return Ok(None);
        };
        let token = non_empty("AWS_SESSION_TOKEN");
        let region = non_empty("AWS_REGION")
            .or_else(|| non_empty("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|| config.region.clone());
        Ok(Some(AwsCredentials::new(
            ak,
            sk,
            token,
            None,
            region,
            AwsCredentialSource::Environment,
            config,
        )))
    }

    async fn resolve(
        &self,
        config: &AwsConfig,
        _client: &reqwest::Client,
    ) -> Result<Option<AwsCredentials>> {
        self.resolve_sync(config)
    }
}

/// Parsed profile properties from `~/.aws/credentials` and `~/.aws/config` (including `[sso-session <name>]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwsProfileSettings {
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<String>,
    pub session_token: Option<String>,
    pub region: Option<String>,
    pub endpoint_url: Option<String>,
    pub role_arn: Option<String>,
    pub role_session_name: Option<String>,
    pub external_id: Option<String>,
    pub web_identity_token_file: Option<String>,
    pub source_profile: Option<String>,
    pub sso_session: Option<String>,
    pub sso_start_url: Option<String>,
    pub sso_region: Option<String>,
    pub sso_account_id: Option<String>,
    pub sso_role_name: Option<String>,
    pub sso_registration_scopes: Option<String>,
    pub expiration_ns: Option<i64>,
}

/// Parses standard AWS INI files (`~/.aws/credentials` and `~/.aws/config`), normalizing
/// both `[default]` / `[prod]` and `[profile prod]` section headers.
pub fn parse_aws_ini_profiles(content: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut current_profile: Option<String> = None;

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let inner = trimmed[1..trimmed.len() - 1].trim();
            // Skip nested `[services ...]` or `[sso-session ...]` blocks here (parsed separately via `parse_aws_ini_sso_sessions`)
            if inner.starts_with("services ") || inner.starts_with("sso-session ") {
                current_profile = None;
                continue;
            }
            let norm_name = inner
                .strip_prefix("profile ")
                .map(str::trim)
                .unwrap_or(inner)
                .to_string();
            sections.entry(norm_name.clone()).or_default();
            current_profile = Some(norm_name);
            continue;
        }
        if let Some(ref prof) = current_profile {
            if raw_line.starts_with(' ') || raw_line.starts_with('\t') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                let key = k.trim().to_ascii_lowercase();
                let val_clean = v.trim().trim_matches('"').trim_matches('\'').to_string();
                if !key.is_empty() && !val_clean.is_empty() {
                    if let Some(map) = sections.get_mut(prof) {
                        map.insert(key, val_clean);
                    }
                }
            }
        }
    }
    sections
}

/// Parses `[sso-session <name>]` blocks inside `~/.aws/config`.
pub fn parse_aws_ini_sso_sessions(content: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut sessions: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut current_session: Option<String> = None;

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let inner = trimmed[1..trimmed.len() - 1].trim();
            if let Some(sess_name) = inner.strip_prefix("sso-session ").map(str::trim) {
                if !sess_name.is_empty() {
                    sessions.entry(sess_name.to_string()).or_default();
                    current_session = Some(sess_name.to_string());
                    continue;
                }
            }
            current_session = None;
            continue;
        }
        if let Some(ref sess) = current_session {
            if raw_line.starts_with(' ') || raw_line.starts_with('\t') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                let key = k.trim().to_ascii_lowercase();
                let val_clean = v.trim().trim_matches('"').trim_matches('\'').to_string();
                if !key.is_empty() && !val_clean.is_empty() {
                    if let Some(map) = sessions.get_mut(sess) {
                        map.insert(key, val_clean);
                    }
                }
            }
        }
    }
    sessions
}

/// Lists all distinct AWS profile names discovered across `credentials_file` and `config_file`.
pub fn list_aws_profiles(
    credentials_file: Option<&Path>,
    config_file: Option<&Path>,
) -> Vec<String> {
    let mut names = BTreeSet::new();
    if let Some(cfg_path) = config_file {
        if let Ok(raw) = std::fs::read_to_string(cfg_path) {
            for k in parse_aws_ini_profiles(&raw).into_keys() {
                names.insert(k);
            }
        }
    }
    if let Some(cred_path) = credentials_file {
        if let Ok(raw) = std::fs::read_to_string(cred_path) {
            for k in parse_aws_ini_profiles(&raw).into_keys() {
                names.insert(k);
            }
        }
    }
    names.into_iter().collect()
}

/// Loads merged profile settings from `config_file` (`~/.aws/config`) and `credentials_file`
/// (`~/.aws/credentials`), resolving `[sso-session <name>]` blocks and `source_profile` inheritance.
pub fn load_aws_profile_settings(
    profile_name: &str,
    credentials_file: Option<&Path>,
    config_file: Option<&Path>,
) -> Option<AwsProfileSettings> {
    let mut merged_sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut sso_sessions: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();

    if let Some(cfg_path) = config_file {
        if let Ok(raw) = std::fs::read_to_string(cfg_path) {
            sso_sessions = parse_aws_ini_sso_sessions(&raw);
            for (sec, kvs) in parse_aws_ini_profiles(&raw) {
                let entry = merged_sections.entry(sec).or_default();
                for (k, v) in kvs {
                    entry.insert(k, v);
                }
            }
        }
    }
    if let Some(cred_path) = credentials_file {
        if let Ok(raw) = std::fs::read_to_string(cred_path) {
            for (sec, kvs) in parse_aws_ini_profiles(&raw) {
                let entry = merged_sections.entry(sec).or_default();
                for (k, v) in kvs {
                    entry.insert(k, v);
                }
            }
        }
    }

    let mut out = AwsProfileSettings::default();
    let mut cursor = profile_name.to_string();
    for hop in 0..4 {
        let props = if hop == 0 {
            merged_sections.get(&cursor)?
        } else {
            let Some(p) = merged_sections.get(&cursor) else {
                break;
            };
            p
        };

        if out.region.is_none() {
            out.region = props.get("region").cloned();
        }
        if out.endpoint_url.is_none() {
            out.endpoint_url = props.get("endpoint_url").cloned();
        }
        if hop == 0 {
            out.role_arn = props.get("role_arn").cloned();
            out.role_session_name = props.get("role_session_name").cloned();
            out.external_id = props.get("external_id").cloned();
            out.web_identity_token_file = props.get("web_identity_token_file").cloned();
            out.source_profile = props.get("source_profile").cloned();
        }

        // When a profile defines `role_arn` + `source_profile`, `source_profile` is used by
        // `AssumeRoleCredentialProvider` to sign `sts:AssumeRole` — do NOT flatten base keys onto `out`!
        let delegates_to_assume_role =
            hop > 0 && out.role_arn.is_some() && out.web_identity_token_file.is_none();
        if !delegates_to_assume_role {
            if out.access_key_id.is_none() {
                out.access_key_id = props.get("aws_access_key_id").cloned();
            }
            if out.secret_access_key.is_none() {
                out.secret_access_key = props.get("aws_secret_access_key").cloned();
            }
            if out.session_token.is_none() {
                out.session_token = props
                    .get("aws_session_token")
                    .or_else(|| props.get("aws_security_token"))
                    .cloned();
            }
            if out.sso_session.is_none() {
                out.sso_session = props.get("sso_session").cloned();
            }
            if out.sso_start_url.is_none() {
                out.sso_start_url = props.get("sso_start_url").cloned();
            }
            if out.sso_region.is_none() {
                out.sso_region = props.get("sso_region").cloned();
            }
            if out.sso_account_id.is_none() {
                out.sso_account_id = props.get("sso_account_id").cloned();
            }
            if out.sso_role_name.is_none() {
                out.sso_role_name = props.get("sso_role_name").cloned();
            }
            if out.sso_registration_scopes.is_none() {
                out.sso_registration_scopes = props.get("sso_registration_scopes").cloned();
            }
            if out.expiration_ns.is_none() {
                out.expiration_ns = props
                    .get("aws_credential_expiration")
                    .or_else(|| props.get("expiration"))
                    .and_then(|s| parse_rfc3339_to_ns(s));
            }
        }

        match props.get("source_profile") {
            Some(parent) if parent != &cursor && out.access_key_id.is_none() => {
                cursor = parent.clone();
            }
            _ => break,
        }
    }

    // Hydrate `[sso-session <name>]` fields when `sso_session` is referenced!
    if let Some(ref sess_name) = out.sso_session {
        if let Some(sess_props) = sso_sessions.get(sess_name) {
            if out.sso_start_url.is_none() {
                out.sso_start_url = sess_props.get("sso_start_url").cloned();
            }
            if out.sso_region.is_none() {
                out.sso_region = sess_props.get("sso_region").cloned();
            }
            if out.sso_registration_scopes.is_none() {
                out.sso_registration_scopes = sess_props.get("sso_registration_scopes").cloned();
            }
        }
    }

    Some(out)
}

/// Discovers a fallback credentialed profile name inside `~/.aws/credentials` when `[default]` is absent,
/// preferring `yggdryl*` profiles first, then the first profile defining `aws_access_key_id` + `aws_secret_access_key`.
fn discover_fallback_credential_profile(credentials_file: Option<&Path>) -> Option<String> {
    let raw = std::fs::read_to_string(credentials_file?).ok()?;
    let sections = parse_aws_ini_profiles(&raw);
    let mut candidates: Vec<String> = sections
        .into_iter()
        .filter_map(|(name, kvs)| {
            let has_ak = kvs
                .get("aws_access_key_id")
                .is_some_and(|v| !v.trim().is_empty());
            let has_sk = kvs
                .get("aws_secret_access_key")
                .is_some_and(|v| !v.trim().is_empty());
            (has_ak && has_sk).then_some(name)
        })
        .collect();
    candidates.sort_by_key(|name| {
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("yggdryl") {
            (0u8, lower)
        } else {
            (1u8, lower)
        }
    });
    candidates.into_iter().next()
}

/// 3. Shared AWS static profile provider (`~/.aws/credentials` & `~/.aws/config`).
pub struct SharedProfileCredentialProvider;

#[async_trait]
impl BaseAwsCredentialProvider for SharedProfileCredentialProvider {
    fn name(&self) -> &str {
        "shared_profile"
    }

    fn resolve_sync(&self, config: &AwsConfig) -> Result<Option<AwsCredentials>> {
        if config
            .role_arn
            .as_deref()
            .is_some_and(|r| !r.trim().is_empty())
            && config.web_identity_token_file.is_none()
        {
            return Ok(None);
        }
        let env_prof = std::env::var("AWS_PROFILE")
            .ok()
            .or_else(|| std::env::var("AWS_DEFAULT_PROFILE").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let explicit_prof = config
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or(env_prof);

        let cred_file = config.resolved_credentials_file();
        let cfg_file = config.resolved_config_file();

        let requested = explicit_prof.as_deref().unwrap_or("default");
        let mut resolved_name = requested.to_string();
        let mut settings_opt =
            load_aws_profile_settings(requested, cred_file.as_deref(), cfg_file.as_deref());

        let is_sso_or_role_profile = settings_opt.as_ref().is_some_and(|s| {
            s.sso_start_url.is_some()
                || s.sso_session.is_some()
                || (s.role_arn.is_some() && s.web_identity_token_file.is_none())
        });

        let has_keys = settings_opt
            .as_ref()
            .is_some_and(|s| s.access_key_id.is_some() && s.secret_access_key.is_some());

        // When no explicit profile was requested and `[default]` has neither static keys nor SSO/role_arn,
        // auto-discover a named credentialed profile in `~/.aws/credentials` (e.g. `[yggdryl-key]`)!
        if !has_keys && !is_sso_or_role_profile && explicit_prof.is_none() {
            if let Some(fallback_prof) = discover_fallback_credential_profile(cred_file.as_deref())
            {
                if let Some(fb_settings) = load_aws_profile_settings(
                    &fallback_prof,
                    cred_file.as_deref(),
                    cfg_file.as_deref(),
                ) {
                    if fb_settings.access_key_id.is_some() && fb_settings.secret_access_key.is_some()
                    {
                        resolved_name = fallback_prof;
                        settings_opt = Some(fb_settings);
                    }
                }
            }
        }

        let Some(settings) = settings_opt else {
            return Ok(None);
        };
        let (Some(ak), Some(sk)) = (settings.access_key_id, settings.secret_access_key) else {
            return Ok(None);
        };
        let region = settings.region.unwrap_or_else(|| config.region.clone());
        Ok(Some(AwsCredentials::new(
            ak,
            sk,
            settings.session_token,
            settings.expiration_ns,
            region,
            AwsCredentialSource::SharedProfile(resolved_name),
            config,
        )))
    }

    async fn resolve(
        &self,
        config: &AwsConfig,
        _client: &reqwest::Client,
    ) -> Result<Option<AwsCredentials>> {
        self.resolve_sync(config)
    }
}

/// 4. AWS IAM Identity Center (SSO) federated profile provider (`~/.aws/config` + `~/.aws/sso/cache/*.json`).
pub struct SsoCredentialProvider;

#[async_trait]
impl BaseAwsCredentialProvider for SsoCredentialProvider {
    fn name(&self) -> &str {
        "sso_profile"
    }

    async fn resolve(
        &self,
        config: &AwsConfig,
        _client: &reqwest::Client,
    ) -> Result<Option<AwsCredentials>> {
        let profile_name = config.effective_profile().to_string();
        let prof = load_aws_profile_settings(
            &profile_name,
            config.resolved_credentials_file().as_deref(),
            config.resolved_config_file().as_deref(),
        )
        .unwrap_or_default();

        let sso_session = config.sso_session.clone().or(prof.sso_session);
        let sso_start_url = config.sso_start_url.clone().or(prof.sso_start_url);
        let sso_region = config
            .sso_region
            .clone()
            .or(prof.sso_region)
            .or_else(|| prof.region.clone())
            .unwrap_or_else(|| config.region.clone());
        let sso_account_id = config.sso_account_id.clone().or(prof.sso_account_id);
        let sso_role_name = config.sso_role_name.clone().or(prof.sso_role_name);

        if sso_start_url.is_none() && sso_session.is_none() {
            return Ok(None);
        }
        let (Some(account_id), Some(role_name)) = (sso_account_id, sso_role_name) else {
            return Ok(None);
        };

        let Some(cached_tok) = crate::aws::sso::load_or_refresh_sso_token(
            config,
            sso_start_url.as_deref(),
            &sso_region,
            sso_session.as_deref(),
        )
        .await?
        else {
            return Err(Error::Config(format!(
                "no cached AWS SSO login found for profile '{profile_name}' — Hint: run 'yggdryl aws sso login' to authenticate"
            )));
        };

        let mut eff_cfg = config.clone();
        if let Some(r) = prof.region.filter(|s| !s.trim().is_empty()) {
            if config.region == crate::aws::DEFAULT_AWS_REGION {
                eff_cfg.region = r;
            }
        }

        let creds = crate::aws::sso::sso_get_role_credentials_with_config(
            &eff_cfg,
            &profile_name,
            &sso_region,
            &cached_tok.access_token,
            &account_id,
            &role_name,
        )
        .await?;
        Ok(Some(creds))
    }
}

/// 5. AWS STS `AssumeRole` provider (supports `AwsConfig.role_arn`, URI `?role_arn=...`, and `~/.aws/config` `role_arn` + `source_profile`).
pub struct AssumeRoleCredentialProvider;

#[async_trait]
impl BaseAwsCredentialProvider for AssumeRoleCredentialProvider {
    fn name(&self) -> &str {
        "assume_role"
    }

    async fn resolve(
        &self,
        config: &AwsConfig,
        client: &reqwest::Client,
    ) -> Result<Option<AwsCredentials>> {
        if config.web_identity_token_file.is_some() {
            return Ok(None);
        }

        let active_prof = config.effective_profile().to_string();
        let prof = load_aws_profile_settings(
            &active_prof,
            config.resolved_credentials_file().as_deref(),
            config.resolved_config_file().as_deref(),
        );

        if prof
            .as_ref()
            .and_then(|p| p.web_identity_token_file.as_ref())
            .is_some()
        {
            return Ok(None);
        }

        let role_arn = config
            .role_arn
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                prof.as_ref()
                    .and_then(|p| p.role_arn.clone())
                    .filter(|s| !s.trim().is_empty())
            });
        let Some(target_role_arn) = role_arn else {
            return Ok(None);
        };

        let session_name = config.role_session_name.clone().or_else(|| {
            prof.as_ref()
                .and_then(|p| p.role_session_name.clone())
        });
        let external_id = config.external_id.clone().or_else(|| {
            prof.as_ref()
                .and_then(|p| p.external_id.clone())
        });

        let mut base_cfg = config.clone();
        base_cfg.role_arn = None;
        if base_cfg.access_key_id.is_none() {
            if let Some(src_prof) = prof.as_ref().and_then(|p| p.source_profile.clone()) {
                base_cfg.profile = Some(src_prof);
            }
        }
        if let Some(prof_reg) = prof
            .as_ref()
            .and_then(|p| p.region.clone())
            .filter(|s| !s.trim().is_empty())
        {
            if base_cfg.region == crate::aws::DEFAULT_AWS_REGION {
                base_cfg.region = prof_reg;
            }
        }

        let base_providers: [&dyn BaseAwsCredentialProvider; 6] = [
            &ExplicitCredentialProvider,
            &SharedProfileCredentialProvider,
            &SsoCredentialProvider,
            &EnvCredentialProvider,
            &EcsContainerCredentialProvider,
            &ImdsV2CredentialProvider::default(),
        ];

        let mut base_creds_opt = None;
        for bp in base_providers {
            if let Some(c) = bp.resolve(&base_cfg, client).await? {
                base_creds_opt = Some(c);
                break;
            }
        }

        let base_creds = base_creds_opt.ok_or_else(|| {
            Error::Config(format!(
                "cannot assume IAM role '{target_role_arn}': no base/source_profile credentials available"
            ))
        })?;

        let assumed = crate::aws::sso::sts_assume_role(
            &base_cfg,
            &base_creds,
            &target_role_arn,
            session_name.as_deref(),
            external_id.as_deref(),
            None,
        )
        .await?;
        Ok(Some(assumed))
    }
}

/// 4. Amazon ECS / Fargate container credentials provider (`AWS_CONTAINER_CREDENTIALS_*`).
pub struct EcsContainerCredentialProvider;

#[async_trait]
impl BaseAwsCredentialProvider for EcsContainerCredentialProvider {
    fn name(&self) -> &str {
        "ecs_container"
    }

    async fn resolve(
        &self,
        config: &AwsConfig,
        client: &reqwest::Client,
    ) -> Result<Option<AwsCredentials>> {
        let url = if let Ok(rel) = std::env::var("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI") {
            let trimmed = rel.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(format!("http://169.254.170.2{}", if trimmed.starts_with('/') { trimmed.to_string() } else { format!("/{trimmed}") }))
            }
        } else {
            std::env::var("AWS_CONTAINER_CREDENTIALS_FULL_URI")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let Some(endpoint) = url else {
            return Ok(None);
        };

        let mut req = client.get(&endpoint).timeout(Duration::from_secs(3));
        if let Ok(tok_file) = std::env::var("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE") {
            if !tok_file.trim().is_empty() {
                if let Ok(tok) = tokio::fs::read_to_string(tok_file.trim()).await {
                    req = req.header("Authorization", tok.trim());
                }
            }
        } else if let Ok(tok) = std::env::var("AWS_CONTAINER_AUTHORIZATION_TOKEN") {
            if !tok.trim().is_empty() {
                req = req.header("Authorization", tok.trim());
            }
        }

        let resp = req
            .send()
            .await
            .map_err(|e| Error::Config(format!("ECS container credentials fetch failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(Error::Config(format!(
                "ECS container credentials returned HTTP {}",
                resp.status()
            )));
        }
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| Error::Config(format!("invalid ECS credentials JSON: {e}")))?;
        parse_json_credentials_payload(&body, AwsCredentialSource::EcsContainer, config)
    }
}

/// 5. AWS STS `AssumeRoleWithWebIdentity` provider (EKS IRSA / GitHub Actions OIDC / Kubernetes).
pub struct WebIdentityStsCredentialProvider;

#[async_trait]
impl BaseAwsCredentialProvider for WebIdentityStsCredentialProvider {
    fn name(&self) -> &str {
        "web_identity_sts"
    }

    async fn resolve(
        &self,
        config: &AwsConfig,
        client: &reqwest::Client,
    ) -> Result<Option<AwsCredentials>> {
        let mut role_arn = config.role_arn.clone();
        let mut token_path = config.web_identity_token_file.clone();

        if role_arn.is_none() || token_path.is_none() {
            if let Some(prof_settings) = load_aws_profile_settings(
                config.effective_profile(),
                config.resolved_credentials_file().as_deref(),
                config.resolved_config_file().as_deref(),
            ) {
                if role_arn.is_none() {
                    role_arn = prof_settings.role_arn;
                }
                if token_path.is_none() {
                    token_path = prof_settings.web_identity_token_file.map(Into::into);
                }
            }
        }

        let (Some(role), Some(tpath)) = (role_arn, token_path) else {
            return Ok(None);
        };
        let jwt = tokio::fs::read_to_string(&tpath).await.map_err(|e| {
            Error::Config(format!(
                "failed reading web identity token '{}': {e}",
                tpath.display()
            ))
        })?;
        let jwt_trimmed = jwt.trim();
        if jwt_trimmed.is_empty() {
            return Err(Error::Config("web identity token file is empty".to_string()));
        }

        let session_name = config
            .role_session_name
            .clone()
            .unwrap_or_else(|| "yggdryl-session".to_string());
        let sts_base = config
            .endpoint_for(&AwsService::Sts)
            .map(|s| s.trim_end_matches('/').to_string())
            .unwrap_or_else(|| format!("https://sts.{}.amazonaws.com", config.region));

        let resp = client
            .post(&sts_base)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .form(&[
                ("Action", "AssumeRoleWithWebIdentity"),
                ("Version", "2011-06-15"),
                ("RoleArn", role.as_str()),
                ("RoleSessionName", session_name.as_str()),
                ("WebIdentityToken", jwt_trimmed),
            ])
            .send()
            .await
            .map_err(|e| Error::Config(format!("STS AssumeRoleWithWebIdentity failed: {e}")))?;

        let status = resp.status();
        let xml = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(Error::Config(format!(
                "STS AssumeRoleWithWebIdentity HTTP {status}: {xml}"
            )));
        }

        parse_sts_xml_credentials(&xml, AwsCredentialSource::WebIdentitySts, config)
    }
}

/// 6. Amazon EC2 Instance Metadata Service v2 (`IMDSv2`) provider (opt-in via `config.allow_imds`).
pub struct ImdsV2CredentialProvider {
    base_url: String,
}

impl Default for ImdsV2CredentialProvider {
    fn default() -> Self {
        let base_url = std::env::var("AWS_EC2_METADATA_SERVICE_ENDPOINT")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "http://169.254.169.254".to_string());
        Self { base_url }
    }
}

impl ImdsV2CredentialProvider {
    /// Creates an IMDSv2 provider pointing at a custom metadata base URL (useful for tests).
    pub fn with_endpoint(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
        }
    }
}

#[async_trait]
impl BaseAwsCredentialProvider for ImdsV2CredentialProvider {
    fn name(&self) -> &str {
        "ec2_imdsv2"
    }

    async fn resolve(
        &self,
        config: &AwsConfig,
        client: &reqwest::Client,
    ) -> Result<Option<AwsCredentials>> {
        if !config.allow_imds {
            return Ok(None);
        }
        let token_resp = client
            .put(format!("{}/latest/api/token", self.base_url))
            .header("X-aws-ec2-metadata-token-ttl-seconds", "21600")
            .timeout(Duration::from_millis(1500))
            .send()
            .await
            .map_err(|e| Error::Config(format!("IMDSv2 token PUT failed: {e}")))?;
        if !token_resp.status().is_success() {
            return Ok(None);
        }
        let imds_token = token_resp.text().await.unwrap_or_default();
        let role_list = client
            .get(format!(
                "{}/latest/meta-data/iam/security-credentials/",
                self.base_url
            ))
            .header("X-aws-ec2-metadata-token", imds_token.trim())
            .timeout(Duration::from_millis(1500))
            .send()
            .await
            .map_err(|e| Error::Config(format!("IMDSv2 role list GET failed: {e}")))?
            .text()
            .await
            .unwrap_or_default();
        let Some(role_name) = role_list.lines().map(str::trim).find(|l| !l.is_empty()) else {
            return Ok(None);
        };
        let creds_resp = client
            .get(format!(
                "{}/latest/meta-data/iam/security-credentials/{role_name}",
                self.base_url
            ))
            .header("X-aws-ec2-metadata-token", imds_token.trim())
            .timeout(Duration::from_millis(1500))
            .send()
            .await
            .map_err(|e| Error::Config(format!("IMDSv2 credentials GET failed: {e}")))?;
        if !creds_resp.status().is_success() {
            return Ok(None);
        }
        let body: serde_json::Value = creds_resp
            .json()
            .await
            .map_err(|e| Error::Config(format!("invalid IMDSv2 credentials JSON: {e}")))?;
        parse_json_credentials_payload(&body, AwsCredentialSource::Ec2ImdsV2, config)
    }
}

/// Centralized, thread-safe, TTL-cached AWS credential manager & request-signing context
/// shared across S3 (`Arl`/`Arn`), Bedrock/SageMaker (`AwsSource`/`AwsEngine`), Iceberg REST, and tables.
pub struct AwsContext {
    config: RwLock<AwsConfig>,
    cached: RwLock<Option<AwsCredentials>>,
    refresh_lock: tokio::sync::Mutex<()>,
    providers: Vec<Arc<dyn BaseAwsCredentialProvider>>,
    client: reqwest::Client,
    cache_hits: AtomicU64,
    refreshes: AtomicU64,
    invalidations: AtomicU64,
}

impl AwsContext {
    /// Creates a new centralized `AwsContext` with the full 8-stage AWS credential provider chain
    /// (`AssumeRole` -> `Explicit` -> `Env` -> `SharedProfile` -> `SsoProfile` -> `EcsContainer` -> `WebIdentitySts` -> `ImdsV2`).
    pub fn new(config: AwsConfig) -> Result<Self> {
        let providers: Vec<Arc<dyn BaseAwsCredentialProvider>> = vec![
            Arc::new(AssumeRoleCredentialProvider),
            Arc::new(ExplicitCredentialProvider),
            Arc::new(EnvCredentialProvider),
            Arc::new(SharedProfileCredentialProvider),
            Arc::new(SsoCredentialProvider),
            Arc::new(EcsContainerCredentialProvider),
            Arc::new(WebIdentityStsCredentialProvider),
            Arc::new(ImdsV2CredentialProvider::default()),
        ];
        Self::with_providers(config, providers)
    }

    /// Creates a new `AwsContext` with a custom ordered list of `BaseAwsCredentialProvider`s.
    pub fn with_providers(
        config: AwsConfig,
        providers: Vec<Arc<dyn BaseAwsCredentialProvider>>,
    ) -> Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()?;
        Ok(Self {
            config: RwLock::new(config),
            cached: RwLock::new(None),
            refresh_lock: tokio::sync::Mutex::new(()),
            providers,
            client,
            cache_hits: AtomicU64::new(0),
            refreshes: AtomicU64::new(0),
            invalidations: AtomicU64::new(0),
        })
    }

    /// Shared connection-pooled HTTP client for all AWS services.
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Snapshot of the current `AwsConfig`.
    pub fn config(&self) -> AwsConfig {
        self.config
            .read()
            .map(|c| c.clone())
            .unwrap_or_default()
    }

    /// Atomically updates `AwsConfig` and invalidates any cached credentials so subsequent calls
    /// immediately reflect the new region/profile/keys.
    pub fn update_config(&self, config: AwsConfig) {
        if let Ok(mut guard) = self.config.write() {
            *guard = config;
        }
        self.invalidate_cache();
        clear_aws_override_context_cache();
    }

    /// Explicitly evicts cached credentials, forcing the next call to re-evaluate the provider chain.
    pub fn invalidate_cache(&self) {
        if let Ok(mut guard) = self.cached.write() {
            *guard = None;
        }
        self.invalidations.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns live TTL cache hit / refresh telemetry.
    pub fn stats(&self) -> AwsCacheStats {
        let now_ns = monotonic_now_ns();
        let (active_source, remaining_ttl_ns) = self
            .cached
            .read()
            .ok()
            .and_then(|g| {
                g.as_ref().map(|c| {
                    (
                        Some(c.source.clone()),
                        c.remaining_ttl_ns(now_ns).max(0),
                    )
                })
            })
            .unwrap_or((None, 0));
        AwsCacheStats {
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            refreshes: self.refreshes.load(Ordering::Relaxed),
            invalidations: self.invalidations.load(Ordering::Relaxed),
            active_source,
            remaining_ttl_ns,
        }
    }

    /// Returns `true` if AWS is enabled and either cached/resolvable credentials or an endpoint override exist.
    pub fn is_ready(&self) -> bool {
        let cfg = self.config();
        if !cfg.enabled {
            return false;
        }
        if cfg.endpoint_override.is_some() || !cfg.service_endpoints.is_empty() {
            return true;
        }
        self.resolve_credentials_sync().is_some() || cfg.has_credential_source()
    }

    /// Fast synchronous credential lookup: checks the nanosecond TTL cache first, and on miss
    /// evaluates synchronous providers (`Explicit` -> `Env` -> `SharedProfile`) and populates the cache.
    pub fn resolve_credentials_sync(&self) -> Option<AwsCredentials> {
        let now_ns = monotonic_now_ns();
        if let Ok(guard) = self.cached.read() {
            if let Some(ref creds) = *guard {
                if creds.is_valid_at(now_ns) {
                    self.cache_hits.fetch_add(1, Ordering::Relaxed);
                    return Some(creds.clone());
                }
            }
        }

        let cfg = self.config();
        if !cfg.enabled {
            return None;
        }

        for provider in &self.providers {
            if let Ok(Some(creds)) = provider.resolve_sync(&cfg) {
                if let Ok(mut guard) = self.cached.write() {
                    *guard = Some(creds.clone());
                }
                self.refreshes.fetch_add(1, Ordering::Relaxed);
                return Some(creds);
            }
        }
        None
    }

    /// Async TTL-cached credential resolution with single-flight refresh locking across all 8 providers
    /// (`AssumeRole` -> `Explicit` -> `Env` -> `SharedProfile` -> `SsoProfile` -> `EcsContainer` -> `WebIdentitySts` -> `ImdsV2`).
    pub async fn resolve_credentials(&self) -> Result<Option<AwsCredentials>> {
        let now_ns = monotonic_now_ns();
        if let Ok(guard) = self.cached.read() {
            if let Some(ref creds) = *guard {
                if creds.is_valid_at(now_ns) {
                    self.cache_hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(Some(creds.clone()));
                }
            }
        }

        let _single_flight = self.refresh_lock.lock().await;
        let now_after_lock = monotonic_now_ns();
        if let Ok(guard) = self.cached.read() {
            if let Some(ref creds) = *guard {
                if creds.is_valid_at(now_after_lock) {
                    self.cache_hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(Some(creds.clone()));
                }
            }
        }

        let cfg = self.config();
        if !cfg.enabled {
            return Ok(None);
        }

        for provider in &self.providers {
            if let Some(creds) = provider.resolve(&cfg, &self.client).await? {
                if let Ok(mut guard) = self.cached.write() {
                    *guard = Some(creds.clone());
                }
                self.refreshes.fetch_add(1, Ordering::Relaxed);
                return Ok(Some(creds));
            }
        }
        Ok(None)
    }

    /// Resolves a TTL-cached `AwsSigV4` signer for `region_override` (or the credential/config region).
    pub async fn signer(&self, region_override: Option<&str>) -> Result<Option<AwsSigV4>> {
        Ok(self
            .resolve_credentials()
            .await?
            .map(|c| c.to_sigv4(region_override)))
    }

    /// Synchronous fast-path `AwsSigV4` lookup.
    pub fn signer_sync(&self, region_override: Option<&str>) -> Option<AwsSigV4> {
        self.resolve_credentials_sync()
            .map(|c| c.to_sigv4(region_override))
    }

    /// Signs any `BaseURI` for `service` (`AwsService::S3`, `BedrockRuntime`, `SageMakerRuntime`, `Iam`, `Glue`, ...)
    /// using TTL-cached credentials and returns HTTP headers ready to attach to a `reqwest::RequestBuilder`.
    pub async fn sign_uri_headers(
        &self,
        service: &AwsService,
        method: &str,
        uri: &dyn BaseURI,
        region_override: Option<&str>,
        payload: &[u8],
        extra_headers: &[(&str, &str)],
    ) -> Result<Option<HeaderMap>> {
        let Some(signer) = self.signer(region_override).await? else {
            return Ok(None);
        };
        let signed = signer.sign_uri(
            service.signing_name(),
            method,
            uri,
            payload,
            Utc::now(),
            extra_headers,
        )?;
        let mut hmap = HeaderMap::new();
        for (k, v) in signed {
            if k == "host" {
                continue;
            }
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(&v),
            ) {
                hmap.insert(hn, hv);
            }
        }
        Ok(Some(hmap))
    }
}

/// Type alias highlighting credential management responsibilities on `AwsContext`.
pub type AwsCredentialManager = AwsContext;

static GLOBAL_AWS_CONTEXT: OnceLock<Arc<AwsContext>> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AwsOverrideRegistryKey {
    base_ptr: usize,
    base_generation: u64,
    overrides: AwsUriOverrides,
}

static AWS_OVERRIDE_CONTEXT_REGISTRY: OnceLock<
    RwLock<HashMap<AwsOverrideRegistryKey, Arc<AwsContext>>>,
> = OnceLock::new();

fn override_registry() -> &'static RwLock<HashMap<AwsOverrideRegistryKey, Arc<AwsContext>>> {
    AWS_OVERRIDE_CONTEXT_REGISTRY.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Clears all derived URI-override `AwsContext` entries from the centralized registry.
pub fn clear_aws_override_context_cache() {
    if let Ok(mut guard) = override_registry().write() {
        guard.clear();
    }
}

/// Resolves a centralized, TTL-cached `Arc<AwsContext>` derived from `base` and `overrides`
/// (`s3://profile@bucket/...`, `s3://AKIA:SECRET@bucket/...`, `?region=...&endpoint=...&role_arn=...&path_style=true`)
/// so repeated URI calls share warm STS/SSO credentials without redundant network round-trips!
pub fn aws_context_for_overrides(
    base: &Arc<AwsContext>,
    overrides: &AwsUriOverrides,
) -> Result<Arc<AwsContext>> {
    if overrides.is_empty() {
        return Ok(Arc::clone(base));
    }

    let key = AwsOverrideRegistryKey {
        base_ptr: Arc::as_ptr(base) as usize,
        base_generation: base.invalidations.load(Ordering::Relaxed),
        overrides: overrides.clone(),
    };

    if let Ok(guard) = override_registry().read() {
        if let Some(found) = guard.get(&key) {
            return Ok(Arc::clone(found));
        }
    }

    let mut cfg = base.config();
    cfg.enabled = true;

    if let Some(ref prof) = overrides.profile {
        cfg.profile = Some(prof.clone());
        if overrides.access_key_id.is_none() && overrides.secret_access_key.is_none() {
            cfg.access_key_id = None;
            cfg.secret_access_key = None;
            cfg.session_token = None;
        }
    }
    if let Some(ref ak) = overrides.access_key_id {
        cfg.access_key_id = Some(ak.clone());
    }
    if let Some(ref sk) = overrides.secret_access_key {
        cfg.secret_access_key = Some(sk.clone());
        cfg.session_token = None;
    }
    if let Some(ref reg) = overrides.region {
        cfg.region = reg.clone();
    }
    if let Some(ref ep) = overrides.endpoint {
        cfg.endpoint_override = Some(ep.clone());
        cfg.service_endpoints.insert("s3".to_string(), ep.clone());
        cfg.service_endpoints
            .insert("s3tables".to_string(), ep.clone());
    }
    if let Some(ref role) = overrides.role_arn {
        cfg.role_arn = Some(role.clone());
        cfg.web_identity_token_file = None;
    }
    if let Some(ps) = overrides.force_path_style {
        cfg.s3_force_path_style = ps;
    }

    let derived = Arc::new(AwsContext::new(cfg)?);
    if let Ok(mut guard) = override_registry().write() {
        if guard.len() >= 256 {
            guard.clear();
        }
        let entry = guard
            .entry(key)
            .or_insert_with(|| Arc::clone(&derived));
        return Ok(Arc::clone(entry));
    }
    Ok(derived)
}

/// Returns the process-wide centralized, TTL-cached `AwsContext` shared across all AWS URIs (`Arl`/`Arn`),
/// S3 tables, Iceberg catalogs, model sources, and inference engines.
pub fn global_aws_context() -> Arc<AwsContext> {
    Arc::clone(GLOBAL_AWS_CONTEXT.get_or_init(|| {
        Arc::new(
            AwsContext::new(AwsConfig::from_env()).unwrap_or_else(|_| {
                let fallback_client = reqwest::Client::new();
                AwsContext {
                    config: RwLock::new(AwsConfig::from_env()),
                    cached: RwLock::new(None),
                    refresh_lock: tokio::sync::Mutex::new(()),
                    providers: vec![
                        Arc::new(AssumeRoleCredentialProvider),
                        Arc::new(ExplicitCredentialProvider),
                        Arc::new(EnvCredentialProvider),
                        Arc::new(SharedProfileCredentialProvider),
                        Arc::new(SsoCredentialProvider),
                    ],
                    client: fallback_client,
                    cache_hits: AtomicU64::new(0),
                    refreshes: AtomicU64::new(0),
                    invalidations: AtomicU64::new(0),
                }
            }),
        )
    }))
}

/// Updates the process-wide centralized `AwsContext` configuration and refreshes its TTL cache.
pub fn configure_global_aws(config: AwsConfig) {
    global_aws_context().update_config(config);
    clear_aws_override_context_cache();
}

/// Parses an RFC 3339 timestamp (such as STS / ECS / IMDS `Expiration`) into 64-bit UTC nanoseconds.
pub fn parse_rfc3339_to_ns(raw: &str) -> Option<i64> {
    let dt = DateTime::parse_from_rfc3339(raw.trim()).ok()?;
    let utc = dt.with_timezone(&Utc);
    utc.timestamp_nanos_opt().or_else(|| {
        Some(
            utc.timestamp()
                .saturating_mul(AWS_NANOS_PER_SEC)
                .saturating_add(utc.timestamp_subsec_nanos() as i64),
        )
    })
}

fn parse_json_credentials_payload(
    body: &serde_json::Value,
    source: AwsCredentialSource,
    config: &AwsConfig,
) -> Result<Option<AwsCredentials>> {
    let ak = body
        .get("AccessKeyId")
        .or_else(|| body.get("access_key_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let sk = body
        .get("SecretAccessKey")
        .or_else(|| body.get("secret_access_key"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (Some(access_key_id), Some(secret_access_key)) = (ak, sk) else {
        return Ok(None);
    };
    let session_token = body
        .get("Token")
        .or_else(|| body.get("SessionToken"))
        .or_else(|| body.get("session_token"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let expiration_ns = body
        .get("Expiration")
        .or_else(|| body.get("expiration"))
        .and_then(|v| v.as_str())
        .and_then(parse_rfc3339_to_ns);

    Ok(Some(AwsCredentials::new(
        access_key_id,
        secret_access_key,
        session_token,
        expiration_ns,
        config.region.clone(),
        source,
        config,
    )))
}

/// Parses STS `<Credentials><AccessKeyId>...</AccessKeyId>...</Credentials>` XML responses.
pub fn parse_sts_xml_credentials(
    xml: &str,
    source: AwsCredentialSource,
    config: &AwsConfig,
) -> Result<Option<AwsCredentials>> {
    let extract_tag = |tag: &str| -> Option<String> {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        let start = xml.find(&open)? + open.len();
        let end = start + xml[start..].find(&close)?;
        let val = xml[start..end].trim();
        if val.is_empty() {
            None
        } else {
            Some(val.to_string())
        }
    };

    let (Some(ak), Some(sk)) = (
        extract_tag("AccessKeyId"),
        extract_tag("SecretAccessKey"),
    ) else {
        return Ok(None);
    };
    let token = extract_tag("SessionToken");
    let exp_ns = extract_tag("Expiration").and_then(|s| parse_rfc3339_to_ns(&s));
    Ok(Some(AwsCredentials::new(
        ak,
        sk,
        token,
        exp_ns,
        config.region.clone(),
        source,
        config,
    )))
}
