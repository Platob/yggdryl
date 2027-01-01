//! Remote AWS `BaseEngine` executing via Bedrock Converse or SageMaker Runtime with SigV4 signing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};

use crate::aws::{Arl, Arn, AwsBackend, AwsConfig, AwsSigV4};
use crate::engine::{
    BaseEngine, EngineKind, EngineMetrics, EngineStatus, ExecutionTarget, LoadedModel,
    StreamCallback,
};
use crate::error::{Error, Result};
use crate::llm::{
    FinishReason, GenerationRequest, GenerationResponse, Role, StreamChunk, TokenUsage,
};
use crate::model::{ModelArtifact, ModelLocation, ModelSpec};

/// Remote cloud inference engine backed by AWS Bedrock Runtime or SageMaker Runtime.
pub struct AwsEngine {
    config: AwsConfig,
    client: reqwest::Client,
    bound_models: tokio::sync::RwLock<HashMap<String, LoadedModel>>,
    total_requests: AtomicU64,
    total_tokens_generated: AtomicU64,
}

impl AwsEngine {
    /// Creates a new `AwsEngine` from `AwsConfig`.
    pub fn new(config: AwsConfig) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self {
            config,
            client,
            bound_models: tokio::sync::RwLock::new(HashMap::new()),
            total_requests: AtomicU64::new(0),
            total_tokens_generated: AtomicU64::new(0),
        })
    }

    /// Builds an AWS Bedrock Converse API JSON payload from a `GenerationRequest`.
    pub fn build_bedrock_payload(request: &GenerationRequest) -> Value {
        let mut system_blocks = Vec::new();
        let mut messages = Vec::new();

        for msg in &request.messages {
            match msg.role {
                Role::System => system_blocks.push(json!({ "text": msg.content })),
                Role::User | Role::Tool => messages.push(json!({
                    "role": "user",
                    "content": [{ "text": msg.content }]
                })),
                Role::Assistant => messages.push(json!({
                    "role": "assistant",
                    "content": [{ "text": msg.content }]
                })),
            }
        }

        let mut body = json!({
            "messages": messages,
            "inferenceConfig": {
                "maxTokens": request.config.max_tokens,
                "temperature": request.config.temperature,
                "topP": request.config.top_p,
            }
        });

        if !system_blocks.is_empty() {
            body["system"] = Value::Array(system_blocks);
        }
        body
    }

    /// Builds an AWS SageMaker Runtime JSON payload from a `GenerationRequest`.
    pub fn build_sagemaker_payload(request: &GenerationRequest) -> Value {
        let messages: Vec<Value> = request
            .messages
            .iter()
            .map(|m| json!({ "role": m.role.to_string(), "content": m.content }))
            .collect();
        json!({
            "messages": messages,
            "parameters": {
                "max_new_tokens": request.config.max_tokens,
                "temperature": request.config.temperature.max(0.01),
                "top_p": request.config.top_p,
            }
        })
    }

    /// Parses generated text and token usage from Bedrock Converse or SageMaker JSON responses.
    pub fn parse_response(json_body: &Value) -> Result<(String, TokenUsage)> {
        if let Some(text) = json_body
            .pointer("/output/message/content/0/text")
            .and_then(|v| v.as_str())
        {
            let prompt_tokens = json_body
                .pointer("/usage/inputTokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let completion_tokens = json_body
                .pointer("/usage/outputTokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            return Ok((
                text.to_string(),
                TokenUsage::new(prompt_tokens, completion_tokens),
            ));
        }

        if let Some(text) = json_body
            .get("generated_text")
            .and_then(|v| v.as_str())
            .or_else(|| {
                json_body
                    .pointer("/choices/0/message/content")
                    .and_then(|v| v.as_str())
            })
            .or_else(|| {
                json_body
                    .pointer("/0/generated_text")
                    .and_then(|v| v.as_str())
            })
        {
            let est_out = (text.len() / 4).max(1);
            return Ok((text.to_string(), TokenUsage::new(0, est_out)));
        }

        Err(Error::Engine(format!(
            "unrecognized AWS inference response payload: {json_body}"
        )))
    }

    fn resolve_endpoint(&self, spec: &ModelSpec) -> Result<(ExecutionTarget, &'static str, Arl)> {
        let ep_override = self.config.endpoint_override.as_deref();
        match &spec.location {
            ModelLocation::AwsSageMaker { endpoint_name } => {
                let arl = if endpoint_name.starts_with("arn:") {
                    Arn::parse(endpoint_name)?.to_arl(&self.config.region, ep_override)?
                } else {
                    Arl::sagemaker_invoke(&self.config.region, endpoint_name, ep_override)?
                };
                Ok((ExecutionTarget::AwsSageMaker, "sagemaker", arl))
            }
            ModelLocation::AwsBedrock { model_id } => {
                let arl = if model_id.starts_with("arn:") {
                    Arn::parse(model_id)?.to_arl(&self.config.region, ep_override)?
                } else {
                    Arl::bedrock_converse(&self.config.region, model_id, ep_override)?
                };
                Ok((ExecutionTarget::AwsBedrock, "bedrock", arl))
            }
            _ => match self.config.backend {
                AwsBackend::SageMaker => Ok((
                    ExecutionTarget::AwsSageMaker,
                    "sagemaker",
                    Arl::sagemaker_invoke(
                        &self.config.region,
                        &self.config.default_remote_model,
                        ep_override,
                    )?,
                )),
                AwsBackend::Bedrock => Ok((
                    ExecutionTarget::AwsBedrock,
                    "bedrock",
                    Arl::bedrock_converse(
                        &self.config.region,
                        &self.config.default_remote_model,
                        ep_override,
                    )?,
                )),
            },
        }
    }
}

#[async_trait]
impl BaseEngine for AwsEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::Aws
    }

    fn name(&self) -> &str {
        "aws"
    }

    fn status(&self) -> EngineStatus {
        if self.config.is_ready() {
            EngineStatus::Ready
        } else {
            EngineStatus::Unavailable("AWS credentials or endpoint override not configured".to_string())
        }
    }

    fn supports_model(&self, _spec: &ModelSpec) -> bool {
        self.config.is_ready()
    }

    async fn load_model(&self, artifact: &ModelArtifact) -> Result<LoadedModel> {
        if !self.config.is_ready() {
            return Err(Error::Config(
                "AWS engine is not configured (set AWS_ACCESS_KEY_ID & AWS_SECRET_ACCESS_KEY)"
                    .to_string(),
            ));
        }
        let (target, _, _) = self.resolve_endpoint(&artifact.spec)?;
        let handle = LoadedModel {
            model_id: artifact.spec.id.clone(),
            target,
            memory_bytes: 0,
            threads: 0,
        };
        self.bound_models
            .write()
            .await
            .insert(artifact.spec.id.clone(), handle.clone());
        Ok(handle)
    }

    async fn unload_model(&self, model_id: &str) -> Result<()> {
        self.bound_models.write().await.remove(model_id);
        Ok(())
    }

    async fn loaded_models(&self) -> Vec<LoadedModel> {
        self.bound_models.read().await.values().cloned().collect()
    }

    async fn generate(
        &self,
        spec: &ModelSpec,
        request: &GenerationRequest,
        on_chunk: Option<StreamCallback>,
    ) -> Result<GenerationResponse> {
        if !self.config.is_ready() {
            return Err(Error::Config(
                "AWS engine is not enabled or missing credentials".to_string(),
            ));
        }

        let started = Instant::now();
        let (target, signing_service, arl) = self.resolve_endpoint(spec)?;
        let payload_json = match target {
            ExecutionTarget::AwsSageMaker => Self::build_sagemaker_payload(request),
            _ => Self::build_bedrock_payload(request),
        };
        let payload_bytes = serde_json::to_vec(&payload_json)?;

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        if let Some(signer) = AwsSigV4::from_config(&self.config) {
            let signed = signer.sign_uri(
                signing_service,
                "POST",
                &arl,
                &payload_bytes,
                Utc::now(),
                &[("content-type", "application/json")],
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

        let resp = self
            .client
            .post(arl.to_string())
            .headers(headers)
            .body(payload_bytes)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let err_body = resp.text().await.unwrap_or_default();
            return Err(Error::Engine(format!("AWS {target} HTTP {status}: {err_body}")));
        }

        let json_body: Value = resp.json().await?;
        let (content, usage) = Self::parse_response(&json_body)?;

        if let Some(cb) = &on_chunk {
            cb(StreamChunk {
                delta: content.clone(),
                token_index: 0,
                is_final: false,
            });
            cb(StreamChunk {
                delta: String::new(),
                token_index: 1,
                is_final: true,
            });
        }

        let latency_ms = started.elapsed().as_millis() as u64;
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        self.total_tokens_generated
            .fetch_add(usage.completion_tokens as u64, Ordering::Relaxed);

        Ok(GenerationResponse {
            content,
            model_id: spec.id.clone(),
            target,
            finish_reason: FinishReason::Stop,
            usage,
            latency_ms,
            cached: false,
        })
    }

    fn metrics(&self) -> EngineMetrics {
        let total = self.total_requests.load(Ordering::Relaxed);
        EngineMetrics {
            total_requests: total,
            local_requests: 0,
            remote_requests: total,
            cache_hits: 0,
            total_tokens_generated: self.total_tokens_generated.load(Ordering::Relaxed),
        }
    }
}
