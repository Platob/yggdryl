//! Live Amazon Bedrock (`ListFoundationModels`, `ListInferenceProfiles`) & Amazon SageMaker
//! (`ListEndpoints`) catalog discovery with smart regional fallback (`eu-central-2` -> `eu-central-1`),
//! 5-minute 64-bit nanosecond TTL caching, and cheapest micro/lite model ranking.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, OnceLock, RwLock};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::aws::error::AwsApiError;
use crate::aws::s3::aws_http_session;
use crate::aws::{Arl, Arn, AwsContext, AwsService};
use crate::error::Result;
use crate::http::{BaseHttpSession, HttpMethod, HttpRequest};
use crate::iceberg::monotonic_now_ns;
use crate::model::{
    ModelCapabilities, ModelFamily, ModelLocation, ModelPrecision, ModelSpec,
};
use crate::uri::{BaseURI, HttpUri};

/// 5-minute discovery cache TTL in 64-bit nanoseconds (`300_000_000_000` ns).
pub const BEDROCK_DISCOVERY_CACHE_TTL_NS: i64 = 300_000_000_000;

/// Foundation model entry returned by `GET /foundation-models`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BedrockFoundationModel {
    pub model_id: String,
    #[serde(default)]
    pub model_arn: Option<String>,
    #[serde(default)]
    pub model_name: Option<String>,
    #[serde(default)]
    pub provider_name: Option<String>,
    #[serde(default)]
    pub input_modalities: Vec<String>,
    #[serde(default)]
    pub output_modalities: Vec<String>,
    #[serde(default)]
    pub response_streaming_supported: Option<bool>,
    #[serde(default)]
    pub inference_types_supported: Vec<String>,
    #[serde(default)]
    pub lifecycle_status: Option<String>,
}

/// Target foundation model reference inside a [`BedrockInferenceProfile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BedrockInferenceProfileModel {
    #[serde(default)]
    pub model_arn: Option<String>,
}

/// Cross-region or application inference profile returned by `GET /inference-profiles`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BedrockInferenceProfile {
    pub inference_profile_id: String,
    #[serde(default)]
    pub inference_profile_name: Option<String>,
    #[serde(default)]
    pub inference_profile_arn: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(rename = "type", default)]
    pub profile_type: Option<String>,
    #[serde(default)]
    pub models: Vec<BedrockInferenceProfileModel>,
}

/// In-service SageMaker endpoint summary returned by `SageMaker.ListEndpoints`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SageMakerEndpointSummary {
    pub endpoint_name: String,
    #[serde(default)]
    pub endpoint_arn: Option<String>,
    #[serde(default)]
    pub endpoint_status: Option<String>,
}

/// SigV4-authenticated Amazon Bedrock & SageMaker control-plane discovery client.
#[derive(Clone)]
pub struct BedrockClient {
    ctx: Arc<AwsContext>,
    region_override: Option<String>,
}

impl BedrockClient {
    /// Creates a `BedrockClient` sharing centralized `ctx`.
    pub fn new(ctx: Arc<AwsContext>) -> Self {
        Self {
            ctx,
            region_override: None,
        }
    }

    /// Creates a `BedrockClient` bound to `global_aws_context()`.
    pub fn from_global() -> Self {
        Self::new(crate::aws::global_aws_context())
    }

    /// Overrides the target AWS region for Bedrock / SageMaker catalog queries.
    pub fn with_region(mut self, region: impl Into<String>) -> Self {
        self.region_override = Some(region.into());
        self
    }

    /// Effective region used for control-plane calls and SigV4 signing.
    pub fn effective_region(&self) -> String {
        if let Some(ov) = self.region_override.as_ref().filter(|r| !r.trim().is_empty()) {
            return ov.clone();
        }
        self.ctx.config().region
    }

    /// Base HTTPS (or mock override) endpoint for Amazon Bedrock control-plane REST calls.
    pub fn bedrock_base_endpoint(&self) -> String {
        let cfg = self.ctx.config();
        if let Some(ep) = cfg.endpoint_for(&AwsService::Bedrock) {
            return ep.trim_end_matches('/').to_string();
        }
        format!("https://bedrock.{}.amazonaws.com", self.effective_region())
    }

    /// Base HTTPS (or mock override) endpoint for Amazon SageMaker control-plane JSON-RPC calls.
    pub fn sagemaker_base_endpoint(&self) -> String {
        let cfg = self.ctx.config();
        if let Some(ep) = cfg.endpoint_for(&AwsService::SageMaker) {
            return ep.trim_end_matches('/').to_string();
        }
        format!(
            "https://api.sagemaker.{}.amazonaws.com",
            self.effective_region()
        )
    }

    /// Lists text-capable foundation models (`GET /foundation-models?byOutputModality=TEXT`).
    pub async fn list_foundation_models(&self) -> Result<Vec<BedrockFoundationModel>> {
        let val = self
            .bedrock_get_json("/foundation-models", &[("byOutputModality", "TEXT")])
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = val.get("modelSummaries").and_then(|v| v.as_array()) {
            for item in arr {
                let lifecycle = item
                    .pointer("/modelLifecycle/status")
                    .or_else(|| item.get("lifecycleStatus"))
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                if let Ok(mut fm) = serde_json::from_value::<BedrockFoundationModel>(item.clone()) {
                    if fm.lifecycle_status.is_none() {
                        fm.lifecycle_status = lifecycle;
                    }
                    out.push(fm);
                }
            }
        }
        Ok(out)
    }

    /// Lists cross-region and application inference profiles (`GET /inference-profiles`).
    pub async fn list_inference_profiles(&self) -> Result<Vec<BedrockInferenceProfile>> {
        let mut profiles = Vec::new();
        let mut next_token: Option<String> = None;

        loop {
            let mut query = Vec::new();
            if let Some(ref nt) = next_token {
                query.push(("nextToken", nt.as_str()));
            }
            let val = self
                .bedrock_get_json("/inference-profiles", &query)
                .await?;
            if let Some(arr) = val
                .get("inferenceProfileSummaries")
                .and_then(|v| v.as_array())
            {
                for item in arr {
                    if let Ok(prof) =
                        serde_json::from_value::<BedrockInferenceProfile>(item.clone())
                    {
                        profiles.push(prof);
                    }
                }
            }
            next_token = val
                .get("nextToken")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            if next_token.is_none() {
                break;
            }
        }
        Ok(profiles)
    }

    /// Lists `InService` Amazon SageMaker endpoints (`POST /` with `X-Amz-Target: SageMaker.ListEndpoints`).
    pub async fn list_sagemaker_endpoints(&self) -> Result<Vec<SageMakerEndpointSummary>> {
        let region = self.effective_region();
        let base = HttpUri::parse(&self.sagemaker_base_endpoint())?;
        let mut raw = base.as_raw().clone();
        if raw.path.is_empty() {
            raw.path = "/".to_string();
        }
        raw.query.clear();

        let arl = Arl::from_raw_service(raw, "sagemaker", Some(&region))?;
        let target_uri = arl.to_http_uri()?;
        let payload = Bytes::from(serde_json::to_vec(&json!({
            "StatusEquals": "InService"
        }))?);
        let extra_hdrs: &[(&str, &str)] = &[
            ("content-type", "application/x-amz-json-1.1"),
            ("x-amz-target", "SageMaker.ListEndpoints"),
        ];

        let mut req = HttpRequest::new(HttpMethod::Post, target_uri)?
            .with_bytes(payload.clone())
            .with_follow_redirects(false)
            .with_auto_decompress(true)
            .with_idempotent(true);
        for (k, v) in extra_hdrs {
            req = req.with_header(*k, *v);
        }

        if let Some(signed_map) = self
            .ctx
            .sign_uri_headers(
                &AwsService::SageMaker,
                "POST",
                &arl,
                Some(&region),
                &payload,
                extra_hdrs,
            )
            .await?
        {
            for (k, v) in signed_map.iter() {
                if k.as_str() != "host" {
                    if let Ok(vs) = v.to_str() {
                        req = req.with_header(k.as_str(), vs);
                    }
                }
            }
        }

        let resp = aws_http_session().send(req).await?;
        if !resp.is_success() {
            return Err(AwsApiError::from_http_response("sagemaker", &resp).to_error());
        }
        let val: Value = resp.json()?;
        let mut out = Vec::new();
        if let Some(arr) = val.get("Endpoints").and_then(|v| v.as_array()) {
            for item in arr {
                if let Ok(ep) = serde_json::from_value::<SageMakerEndpointSummary>(item.clone()) {
                    out.push(ep);
                }
            }
        }
        Ok(out)
    }

    async fn bedrock_get_json(&self, path: &str, query_pairs: &[(&str, &str)]) -> Result<Value> {
        let region = self.effective_region();
        let base = HttpUri::parse(&self.bedrock_base_endpoint())?;
        let base_prefix = base.path().trim_end_matches('/');
        let mut raw = base.as_raw().clone();
        raw.path = if base_prefix.is_empty() || base_prefix == "/" {
            path.to_string()
        } else {
            format!("{base_prefix}{path}")
        };
        raw.query = query_pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();

        let arl = Arl::from_raw_service(raw, "bedrock", Some(&region))?;
        let target_uri = arl.to_http_uri()?;
        let extra_hdrs: &[(&str, &str)] = &[("accept", "application/json")];

        let mut req = HttpRequest::new(HttpMethod::Get, target_uri)?
            .with_follow_redirects(false)
            .with_auto_decompress(true)
            .with_idempotent(true);
        for (k, v) in extra_hdrs {
            req = req.with_header(*k, *v);
        }

        if let Some(signed_map) = self
            .ctx
            .sign_uri_headers(
                &AwsService::Bedrock,
                "GET",
                &arl,
                Some(&region),
                &[],
                extra_hdrs,
            )
            .await?
        {
            for (k, v) in signed_map.iter() {
                if k.as_str() != "host" {
                    if let Ok(vs) = v.to_str() {
                        req = req.with_header(k.as_str(), vs);
                    }
                }
            }
        }

        let resp = aws_http_session().send(req).await?;
        if !resp.is_success() {
            return Err(AwsApiError::from_http_response("bedrock", &resp).to_error());
        }
        resp.json()
    }
}

// =============================================================================
// Smart Regional Fallback, 5-Minute TTL Cache & Cheapest Model Selector
// =============================================================================

type DiscoveryCacheMap = HashMap<(String, String), (i64, Vec<ModelSpec>)>;

static AWS_LLM_DISCOVERY_CACHE: OnceLock<RwLock<DiscoveryCacheMap>> = OnceLock::new();

fn discovery_cache() -> &'static RwLock<DiscoveryCacheMap> {
    AWS_LLM_DISCOVERY_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Clears the 5-minute AWS LLM discovery cache.
pub fn clear_aws_model_discovery_cache() {
    if let Ok(mut guard) = discovery_cache().write() {
        guard.clear();
    }
}

/// Computes the nearest Bedrock-capable fallback region when a region (such as `eu-central-2` Zurich)
/// does not host native Bedrock endpoints directly (`eu-*` -> `"eu-central-1"`, otherwise `"us-east-1"`).
pub fn fallback_bedrock_region_for(region: &str) -> &'static str {
    let lower = region.trim().to_ascii_lowercase();
    if lower.starts_with("eu-") {
        "eu-central-1"
    } else if lower.starts_with("ap-") {
        "ap-northeast-1"
    } else {
        "us-east-1"
    }
}

/// Resolves `(signing_region, wire_model_id)` for a Bedrock model identifier, inference profile
/// (`eu.amazon.nova-micro-v1:0`, `us.amazon.nova-micro-v1:0`), `<region>::<model_id>` tag, or ARN,
/// automatically routing `eu-central-2` (Zurich) Bedrock requests to `eu-central-1` (Frankfurt)!
pub fn resolve_bedrock_region_and_model_id(
    configured_region: &str,
    raw_model_id: &str,
) -> (String, String) {
    let trimmed = raw_model_id.trim();
    if trimmed.starts_with("arn:") {
        if let Ok(arn) = Arn::parse(trimmed) {
            let model_id = arn
                .as_bedrock_model_id()
                .unwrap_or(trimmed)
                .to_string();
            let reg = if !arn.region().is_empty() {
                arn.region().to_string()
            } else {
                infer_bedrock_runtime_region(configured_region, &model_id)
            };
            return (reg, model_id);
        }
    }

    if let Some((reg_prefix, rest_id)) = trimmed.split_once("::") {
        if looks_like_aws_region(reg_prefix) && !rest_id.trim().is_empty() {
            return (reg_prefix.trim().to_string(), rest_id.trim().to_string());
        }
    }

    let region = infer_bedrock_runtime_region(configured_region, trimmed);
    (region, trimmed.to_string())
}

fn infer_bedrock_runtime_region(configured_region: &str, model_id: &str) -> String {
    let cfg_reg = configured_region.trim().to_ascii_lowercase();
    let mid = model_id.trim().to_ascii_lowercase();

    // Regions where Bedrock control/runtime is not natively deployed route to their geographic hub:
    let cfg_is_unsupported_eu = matches!(cfg_reg.as_str(), "eu-central-2" | "eu-south-1" | "eu-south-2");

    if mid.starts_with("eu.") {
        if cfg_reg.starts_with("eu-") && !cfg_is_unsupported_eu {
            return cfg_reg;
        }
        return "eu-central-1".to_string();
    }
    if mid.starts_with("us.") {
        if cfg_reg.starts_with("us-") {
            return cfg_reg;
        }
        return "us-east-1".to_string();
    }
    if mid.starts_with("apac.") {
        if cfg_reg.starts_with("ap-") {
            return cfg_reg;
        }
        return "ap-northeast-1".to_string();
    }

    if cfg_is_unsupported_eu {
        return "eu-central-1".to_string();
    }
    if cfg_reg.is_empty() {
        return "eu-central-1".to_string();
    }
    cfg_reg
}

fn looks_like_aws_region(s: &str) -> bool {
    let parts: Vec<&str> = s.trim().split('-').collect();
    parts.len() >= 3
        && parts[0].len() >= 2
        && parts[0].chars().all(|c| c.is_ascii_lowercase())
        && parts.last().is_some_and(|p| p.chars().all(|c| c.is_ascii_digit()))
}

/// Discovers live Bedrock inference profiles, Bedrock foundation models, and `InService` SageMaker
/// endpoints using `ctx`, automatically falling back from `eu-central-2` to `eu-central-1` (or `us-east-1`)
/// when regional Bedrock endpoints are unavailable, and caching results for 5 minutes (`300_000_000_000` ns)
/// keyed by `(profile, region)`.
pub async fn discover_aws_llm_models(ctx: &Arc<AwsContext>) -> Result<Vec<ModelSpec>> {
    let cfg = ctx.config();
    let profile_key = cfg.effective_profile().to_string();
    let ep_tag = cfg
        .endpoint_for(&AwsService::Bedrock)
        .unwrap_or("")
        .to_string();
    let region_key = if ep_tag.is_empty() {
        cfg.region.clone()
    } else {
        format!("{}@{ep_tag}", cfg.region)
    };
    let cache_key = (profile_key, region_key);

    let now_ns = monotonic_now_ns();
    if let Ok(guard) = discovery_cache().read() {
        if let Some((expires_at_ns, specs)) = guard.get(&cache_key) {
            if now_ns < *expires_at_ns {
                return Ok(specs.clone());
            }
        }
    }

    let primary_region = cfg.region.clone();
    let has_custom_bedrock_ep = cfg.endpoint_for(&AwsService::Bedrock).is_some();
    let primary_client = BedrockClient::new(Arc::clone(ctx)).with_region(&primary_region);

    // Collect `(bedrock_region, Vec<BedrockFoundationModel>, Vec<BedrockInferenceProfile>)` slices.
    // When running against real AWS from a spoke region (such as `eu-central-2` Zurich) whose local
    // Bedrock catalog lacks full cross-region Nova/Titan profiles, concurrently query the regional
    // Bedrock hub (`eu-central-1` Frankfurt) and merge both catalogs cleanly!
    let fb_reg = fallback_bedrock_region_for(&primary_region).to_string();
    let regional_catalogs: Vec<(String, Vec<BedrockFoundationModel>, Vec<BedrockInferenceProfile>)> =
        if !has_custom_bedrock_ep && fb_reg != primary_region {
            let fb_client = BedrockClient::new(Arc::clone(ctx)).with_region(&fb_reg);
            let (pri_res, fb_res) = tokio::join!(
                fetch_bedrock_catalog_for_client(&primary_client),
                fetch_bedrock_catalog_for_client(&fb_client)
            );
            match (pri_res, fb_res) {
                (Ok((pf, pp)), Ok((ff, fp))) => {
                    // Put regional hub (`eu-central-1`) first so cross-region profiles (`eu.amazon.nova-micro-v1:0`)
                    // bind directly to the hub runtime endpoint where all EU profiles are hosted.
                    vec![(fb_reg, ff, fp), (primary_region.clone(), pf, pp)]
                }
                (Ok((pf, pp)), Err(_)) => vec![(primary_region.clone(), pf, pp)],
                (Err(_), Ok((ff, fp))) => vec![(fb_reg, ff, fp)],
                (Err(e), Err(_)) => return Err(e),
            }
        } else {
            let (pf, pp) = fetch_bedrock_catalog_for_client(&primary_client).await?;
            vec![(primary_region.clone(), pf, pp)]
        };

    let mut seen_ids = BTreeSet::new();
    let mut specs = Vec::new();

    // 1. Inference profiles first (cross-region `eu.*` / `us.*` / `global.*` profiles work for all profile-routed models!)
    for (cat_region, _fms, profiles) in &regional_catalogs {
        for prof in profiles {
            if !prof
                .status
                .as_deref()
                .is_none_or(|st| st.eq_ignore_ascii_case("ACTIVE"))
            {
                continue;
            }
            let id = prof.inference_profile_id.trim();
            if id.is_empty() || !seen_ids.insert(id.to_string()) {
                continue;
            }
            let family = infer_model_family_from_id(id);
            let name = prof
                .inference_profile_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            let arn_str = format!("arn:aws:bedrock:{cat_region}::inference-profile/{id}");
            specs.push(ModelSpec {
                id: id.to_string(),
                display_name: format!("{name} [{cat_region}]"),
                family,
                precision: ModelPrecision::CloudManaged,
                params_millions: 0,
                location: ModelLocation::AwsBedrock { model_id: arn_str },
                cloud_fallback_id: None,
                capabilities: ModelCapabilities {
                    chat: true,
                    streaming: true,
                    tool_calling: true,
                    context_length: infer_bedrock_context_length(id),
                },
            });
        }
    }

    // 2. Direct ON_DEMAND foundation models (models with ONLY `INFERENCE_PROFILE` or `PROVISIONED`
    // cannot be invoked on-demand by bare model ID and are already covered by step 1 inference profiles).
    for (cat_region, fms, _profiles) in &regional_catalogs {
        for fm in fms {
            if !fm.lifecycle_status.as_deref().is_none_or(|st| {
                st.eq_ignore_ascii_case("ACTIVE") || st.eq_ignore_ascii_case("LEGACY")
            }) {
                continue;
            }
            let id = fm.model_id.trim();
            if id.is_empty() {
                continue;
            }
            let supports_on_demand = fm.inference_types_supported.is_empty()
                || fm
                    .inference_types_supported
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case("ON_DEMAND"));
            if !supports_on_demand || !seen_ids.insert(id.to_string()) {
                continue;
            }
            let family = infer_model_family_from_id(id);
            let name = fm
                .model_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            let arn_str = format!("arn:aws:bedrock:{cat_region}::foundation-model/{id}");
            specs.push(ModelSpec {
                id: id.to_string(),
                display_name: format!("{name} [{cat_region}]"),
                family,
                precision: ModelPrecision::CloudManaged,
                params_millions: 0,
                location: ModelLocation::AwsBedrock { model_id: arn_str },
                cloud_fallback_id: None,
                capabilities: ModelCapabilities {
                    chat: true,
                    streaming: fm.response_streaming_supported.unwrap_or(true),
                    tool_calling: true,
                    context_length: infer_bedrock_context_length(id),
                },
            });
        }
    }

    // 3. Best-effort InService SageMaker endpoints in primary region
    if let Ok(endpoints) = primary_client.list_sagemaker_endpoints().await {
        for ep in endpoints {
            let ep_name = ep.endpoint_name.trim();
            if ep_name.is_empty() {
                continue;
            }
            let spec_id = format!("sagemaker:{ep_name}");
            if !seen_ids.insert(spec_id.clone()) {
                continue;
            }
            let loc_id = ep
                .endpoint_arn
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| ep_name.to_string());
            specs.push(ModelSpec {
                id: spec_id,
                display_name: format!("SageMaker {ep_name} [{primary_region}]"),
                family: ModelFamily::Custom("sagemaker".to_string()),
                precision: ModelPrecision::CloudManaged,
                params_millions: 0,
                location: ModelLocation::AwsSageMaker {
                    endpoint_name: loc_id,
                },
                cloud_fallback_id: None,
                capabilities: ModelCapabilities {
                    chat: true,
                    streaming: false,
                    tool_calling: false,
                    context_length: 8192,
                },
            });
        }
    }

    if let Ok(mut guard) = discovery_cache().write() {
        guard.insert(
            cache_key,
            (
                now_ns.saturating_add(BEDROCK_DISCOVERY_CACHE_TTL_NS),
                specs.clone(),
            ),
        );
    }

    Ok(specs)
}

async fn fetch_bedrock_catalog_for_client(
    client: &BedrockClient,
) -> Result<(Vec<BedrockFoundationModel>, Vec<BedrockInferenceProfile>)> {
    let (fms_res, profs_res) = tokio::join!(
        client.list_foundation_models(),
        client.list_inference_profiles()
    );
    match (fms_res, profs_res) {
        (Ok(fms), Ok(profs)) => Ok((fms, profs)),
        (Ok(fms), Err(_)) => Ok((fms, Vec::new())),
        (Err(_), Ok(profs)) => Ok((Vec::new(), profs)),
        (Err(e), Err(_)) => Err(e),
    }
}

/// Ranks discovered AWS Bedrock models cheapest-first, preferring micro/lite tiers:
/// 1. `eu.amazon.nova-micro-v1:0`
/// 2. `amazon.nova-micro-v1:0`
/// 3. `us.amazon.nova-micro-v1:0`
/// 4. `amazon.titan-text-lite-v1`
/// 5. `eu.amazon.nova-lite-v1:0` / `amazon.nova-lite-v1:0`
/// 6. `eu.anthropic.claude-3-5-haiku-*`
/// 7. `anthropic.claude-3-haiku-*` / `anthropic.claude-3-5-haiku-*`
/// 8. Any remaining `micro` / `lite` / `mini` / `haiku` / `small` Bedrock model.
pub fn pick_cheapest_bedrock_model(models: &[ModelSpec]) -> Option<ModelSpec> {
    models
        .iter()
        .filter(|m| matches!(m.location, ModelLocation::AwsBedrock { .. }))
        .min_by_key(|m| bedrock_cost_rank(&m.id, &m.location))
        .cloned()
}

fn bedrock_cost_rank(spec_id: &str, location: &ModelLocation) -> (u16, String) {
    let raw_id = match location {
        ModelLocation::AwsBedrock { model_id } => {
            let (_, clean) = resolve_bedrock_region_and_model_id("", model_id);
            if clean.is_empty() {
                spec_id.to_ascii_lowercase()
            } else {
                clean.to_ascii_lowercase()
            }
        }
        _ => spec_id.to_ascii_lowercase(),
    };
    let id = spec_id.to_ascii_lowercase();
    let probe = if !id.is_empty() { &id } else { &raw_id };

    let tier = if probe == "eu.amazon.nova-micro-v1:0" || raw_id == "eu.amazon.nova-micro-v1:0" {
        1
    } else if probe == "amazon.nova-micro-v1:0" || raw_id == "amazon.nova-micro-v1:0" {
        2
    } else if probe == "us.amazon.nova-micro-v1:0" || raw_id == "us.amazon.nova-micro-v1:0" {
        3
    } else if probe.contains("nova-micro") || raw_id.contains("nova-micro") {
        4
    } else if probe == "amazon.titan-text-lite-v1" || probe.contains("titan-text-lite") {
        5
    } else if probe.contains("nova-lite") || raw_id.contains("nova-lite") {
        6
    } else if probe.starts_with("eu.anthropic.claude-3-5-haiku")
        || raw_id.starts_with("eu.anthropic.claude-3-5-haiku")
    {
        7
    } else if probe.starts_with("anthropic.claude-3-haiku")
        || probe.starts_with("eu.anthropic.claude-3-haiku")
        || raw_id.starts_with("anthropic.claude-3-haiku")
    {
        8
    } else if probe.contains("claude-3-5-haiku") || probe.contains("haiku") {
        9
    } else if probe.contains("micro") || probe.contains("lite") || probe.contains("mini") {
        10
    } else if probe.contains("1b") || probe.contains("3b") || probe.contains("8b") {
        11
    } else {
        50
    };

    (tier, probe.to_string())
}

fn infer_model_family_from_id(id: &str) -> ModelFamily {
    let lower = id.to_ascii_lowercase();
    if lower.contains("claude") {
        ModelFamily::Claude
    } else if lower.contains("nova") || lower.contains("titan") {
        ModelFamily::AmazonNova
    } else if lower.contains("llama") {
        ModelFamily::Llama
    } else if lower.contains("mixtral") {
        ModelFamily::Mixtral
    } else if lower.contains("mistral") {
        ModelFamily::Mistral
    } else if lower.contains("deepseek") {
        ModelFamily::DeepSeek
    } else if lower.contains("qwen") {
        ModelFamily::Qwen3
    } else if lower.contains("gemma") {
        ModelFamily::Gemma
    } else {
        ModelFamily::Custom("bedrock".to_string())
    }
}

fn infer_bedrock_context_length(id: &str) -> usize {
    let lower = id.to_ascii_lowercase();
    if lower.contains("nova-micro") {
        128_000
    } else if lower.contains("nova-lite") || lower.contains("nova-pro") {
        300_000
    } else if lower.contains("claude-3") || lower.contains("claude-4") {
        200_000
    } else if lower.contains("llama3") {
        128_000
    } else if lower.contains("titan-text-lite") {
        4_096
    } else {
        32_768
    }
}
