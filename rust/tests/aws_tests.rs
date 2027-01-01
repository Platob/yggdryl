//! Isolated tests for `yggdryl::aws` (`AwsSigV4`, `AwsSource`, `AwsEngine`).

use std::sync::Arc;

use chrono::{TimeZone, Utc};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use yggdryl::aws::{Arl, AwsBackend, AwsConfig, AwsEngine, AwsSigV4, AwsSource};
use yggdryl::cache::{BaseCache, DiskCache};
use yggdryl::config::CacheConfig;
use yggdryl::engine::{BaseEngine, ExecutionTarget};
use yggdryl::llm::{ChatMessage, GenerationConfig, GenerationRequest};
use yggdryl::model::{
    BaseModel, ModelCapabilities, ModelFamily, ModelLocation, ModelPrecision, ModelPresets,
    ModelSpec,
};
use yggdryl::source::BaseSource;

#[test]
fn sigv4_signs_aws_arl_with_query_and_host_authority() {
    let signer = AwsSigV4::new("AKIAEXAMPLE", "SECRETEXAMPLE", None, "us-east-1");
    let ts = Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap();
    let arl = Arl::bedrock_converse(
        "us-east-1",
        "anthropic.claude-3-5-haiku-20241022-v1:0",
        None,
    )
    .expect("arl")
    .with_query("trace", "true");

    let headers = signer
        .sign_uri(
            "bedrock",
            "POST",
            &arl,
            br#"{"messages":[]}"#,
            ts,
            &[("content-type", "application/json")],
        )
        .expect("sign");

    let auth = headers.get("authorization").expect("authorization header");
    assert!(auth.starts_with(
        "AWS4-HMAC-SHA256 Credential=AKIAEXAMPLE/20260115/us-east-1/bedrock/aws4_request"
    ));
    assert!(auth.contains("SignedHeaders="));
    assert!(auth.contains("Signature="));
    assert_eq!(
        headers.get("x-amz-date").map(String::as_str),
        Some("20260115T120000Z")
    );
}

#[tokio::test]
async fn aws_s3_source_fetches_and_caches_with_sigv4_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.to_ascii_lowercase().contains("aws4-hmac-sha256"));
            let body = b"S3-MODEL-ARTIFACT";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.write_all(body).await;
        }
    });

    let tmp = TempDir::new().expect("tempdir");
    let mut cache_cfg = CacheConfig::default();
    cache_cfg.root_dir = tmp.path().to_path_buf();
    let cache: Arc<dyn BaseCache> = Arc::new(DiskCache::open(&cache_cfg).expect("cache"));

    let aws_cfg = AwsConfig {
        enabled: true,
        region: "us-east-1".to_string(),
        access_key_id: Some("AKIATEST".to_string()),
        secret_access_key: Some("SECRETTEST".to_string()),
        session_token: None,
        s3_bucket: Some("yggdryl-models".to_string()),
        s3_prefix: "models".to_string(),
        backend: AwsBackend::Bedrock,
        default_remote_model: "anthropic.claude-3-5-haiku-20241022-v1:0".to_string(),
        endpoint_override: Some(format!("http://{addr}")),
    };

    let source = AwsSource::new(aws_cfg, cache).expect("aws source");
    let spec = ModelSpec {
        id: "s3-model".to_string(),
        display_name: "S3 Test Model".to_string(),
        family: ModelFamily::Llama,
        precision: ModelPrecision::Q4_0,
        params_millions: 100,
        location: ModelLocation::AwsS3 {
            bucket: "yggdryl-models".to_string(),
            key: "models/test.gguf".to_string(),
            tokenizer_key: None,
        },
        cloud_fallback_id: None,
        capabilities: ModelCapabilities::default(),
    };

    let artifact = source.resolve(&spec, None).await.expect("s3 resolve");
    assert!(!artifact.from_cache);
    assert!(artifact.weights_path.expect("weights").exists());

    let cached = source.resolve(&spec, None).await.expect("cached s3 resolve");
    assert!(cached.from_cache);
}

#[tokio::test]
async fn aws_engine_invokes_bedrock_converse_endpoint() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("/converse"));
            assert!(req.to_ascii_lowercase().contains("aws4-hmac-sha256"));

            let body = r#"{"output":{"message":{"role":"assistant","content":[{"text":"Hello from AWS Bedrock!"}]}},"usage":{"inputTokens":12,"outputTokens":5}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let aws_cfg = AwsConfig {
        enabled: true,
        region: "us-east-1".to_string(),
        access_key_id: Some("AKIATEST".to_string()),
        secret_access_key: Some("SECRETTEST".to_string()),
        session_token: None,
        s3_bucket: None,
        s3_prefix: "models".to_string(),
        backend: AwsBackend::Bedrock,
        default_remote_model: "anthropic.claude-3-5-haiku-20241022-v1:0".to_string(),
        endpoint_override: Some(format!("http://{addr}")),
    };

    let engine = AwsEngine::new(aws_cfg).expect("aws engine");
    let model = ModelPresets::aws_claude_haiku();
    let req = GenerationRequest::new(vec![ChatMessage::user("Say hi")])
        .with_config(GenerationConfig::deterministic(32));

    let res = engine.generate(model.spec(), &req, None).await.expect("generate");
    assert_eq!(res.content, "Hello from AWS Bedrock!");
    assert_eq!(res.target, ExecutionTarget::AwsBedrock);
    assert_eq!(res.usage.prompt_tokens, 12);
    assert_eq!(res.usage.completion_tokens, 5);
}
