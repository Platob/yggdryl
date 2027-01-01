//! Configuration for AWS cloud storage (S3) and remote inference (Bedrock / SageMaker).

use serde::{Deserialize, Serialize};

/// Execution backend for remote AWS inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AwsBackend {
    /// AWS Bedrock Runtime Converse API.
    #[default]
    Bedrock,
    /// AWS SageMaker Runtime InvokeEndpoint API.
    SageMaker,
}

/// Settings for AWS credentials, region, S3 artifacts, and remote endpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AwsConfig {
    /// Whether AWS cloud extension is enabled.
    pub enabled: bool,
    /// AWS region (e.g. `"us-east-1"`).
    pub region: String,
    /// AWS access key ID (`AWS_ACCESS_KEY_ID`).
    pub access_key_id: Option<String>,
    /// AWS secret access key (`AWS_SECRET_ACCESS_KEY`).
    pub secret_access_key: Option<String>,
    /// Optional AWS session token (`AWS_SESSION_TOKEN`).
    pub session_token: Option<String>,
    /// Optional S3 bucket hosting private model artifacts.
    pub s3_bucket: Option<String>,
    /// Optional S3 object prefix (e.g. `"models"`).
    pub s3_prefix: String,
    /// Preferred remote inference backend.
    pub backend: AwsBackend,
    /// Default Bedrock model ID or SageMaker endpoint name used when offloading.
    pub default_remote_model: String,
    /// Optional custom endpoint override (LocalStack, VPC endpoints, or mock tests).
    pub endpoint_override: Option<String>,
}

impl Default for AwsConfig {
    fn default() -> Self {
        let access_key_id = std::env::var("AWS_ACCESS_KEY_ID")
            .ok()
            .filter(|v| !v.is_empty());
        let secret_access_key = std::env::var("AWS_SECRET_ACCESS_KEY")
            .ok()
            .filter(|v| !v.is_empty());
        let session_token = std::env::var("AWS_SESSION_TOKEN")
            .ok()
            .filter(|v| !v.is_empty());
        let region = std::env::var("AWS_REGION")
            .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|_| "us-east-1".to_string());
        let enabled = access_key_id.is_some() && secret_access_key.is_some();

        Self {
            enabled,
            region,
            access_key_id,
            secret_access_key,
            session_token,
            s3_bucket: std::env::var("YGGDRYL_AWS_S3_BUCKET").ok(),
            s3_prefix: "models".to_string(),
            backend: AwsBackend::Bedrock,
            default_remote_model: "anthropic.claude-3-5-haiku-20241022-v1:0".to_string(),
            endpoint_override: std::env::var("YGGDRYL_AWS_ENDPOINT").ok(),
        }
    }
}

impl AwsConfig {
    /// Returns `true` if AWS is enabled and has credentials or an endpoint override.
    pub fn is_ready(&self) -> bool {
        self.enabled
            && ((self.access_key_id.is_some() && self.secret_access_key.is_some())
                || self.endpoint_override.is_some())
    }
}
