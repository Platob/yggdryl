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
    let cache_cfg = CacheConfig {
        root_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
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
        ..Default::default()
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
        ..Default::default()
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

#[tokio::test]
async fn centralized_aws_context_caches_credentials_with_nanosecond_ttl_and_shared_profiles() {
    use yggdryl::aws::{AwsContext, AwsCredentialSource, AwsService};

    let tmp = TempDir::new().expect("tempdir");
    let creds_path = tmp.path().join("credentials");
    let cfg_path = tmp.path().join("config");

    std::fs::write(
        &creds_path,
        "[default]\naws_access_key_id = AKIADEFAULT\naws_secret_access_key = SECRETDEFAULT\n\n[analytics]\naws_access_key_id = AKIAANALYTICS\naws_secret_access_key = SECRETANALYTICS\naws_session_token = TOKANALYTICS\n",
    )
    .expect("write credentials");
    std::fs::write(
        &cfg_path,
        "[profile analytics]\nregion = eu-central-1\n",
    )
    .expect("write config");

    let mut cfg = AwsConfig {
        enabled: true,
        profile: Some("analytics".to_string()),
        credentials_file: Some(creds_path),
        config_file: Some(cfg_path),
        credential_ttl_ns: 600_000_000_000, // 600s in 64-bit nanoseconds
        ..Default::default()
    };
    cfg.service_endpoints
        .insert("s3".to_string(), "http://127.0.0.1:9000".to_string());
    assert_eq!(
        cfg.endpoint_for(&AwsService::S3),
        Some("http://127.0.0.1:9000")
    );

    let ctx = AwsContext::new(cfg).expect("aws context");
    assert!(ctx.is_ready());

    // 1st lookup populates TTL cache (refreshes = 1, cache_hits = 0)
    let c1 = ctx
        .resolve_credentials()
        .await
        .expect("resolve 1")
        .expect("creds");
    assert_eq!(c1.access_key_id, "AKIAANALYTICS");
    assert_eq!(c1.session_token.as_deref(), Some("TOKANALYTICS"));
    assert_eq!(c1.region, "eu-central-1");
    assert!(matches!(
        c1.source,
        AwsCredentialSource::SharedProfile(ref p) if p == "analytics"
    ));

    // 2nd & 3rd lookups serve directly from nanosecond TTL cache!
    let _c2 = ctx.resolve_credentials().await.unwrap().unwrap();
    let _c3 = ctx.resolve_credentials_sync().unwrap();
    let st = ctx.stats();
    assert_eq!(st.refreshes, 1);
    assert!(st.cache_hits >= 2);
    assert!(st.remaining_ttl_ns > 0);

    // Explicit invalidation forces re-resolution
    ctx.invalidate_cache();
    let _c4 = ctx.resolve_credentials().await.unwrap().unwrap();
    assert_eq!(ctx.stats().refreshes, 2);
    assert_eq!(ctx.stats().invalidations, 1);
}

#[tokio::test]
async fn s3_arl_streamed_ls_file_vs_folder_and_glob_over_list_objects_v2() {
    use futures_util::StreamExt;
    use yggdryl::aws::configure_global_aws;
    use yggdryl::uri::BaseURI;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    // Multi-request mock S3 ListObjectsV2 HTTP server
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");

                let xml = if first_line.contains("prefix=datasets%2Fevents.parquet&delimiter=%2F")
                    || first_line.contains("delimiter=%2F&list-type=2&prefix=datasets%2Fevents.parquet")
                {
                    // Exact file match!
                    r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>datasets/events.parquet</Key></Contents></ListBucketResult>"#
                } else if first_line.contains("prefix=datasets%2Fmissing.parquet") {
                    // Missing file -> 0 keys!
                    r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>"#
                } else if first_line.contains("delimiter=%2F") && first_line.contains("prefix=datasets%2F") {
                    // Non-recursive folder listing
                    r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>datasets/events.parquet</Key></Contents><CommonPrefixes><Prefix>datasets/2027/</Prefix></CommonPrefixes></ListBucketResult>"#
                } else {
                    // Recursive folder listing (`datasets/`)
                    r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>datasets/events.parquet</Key></Contents><Contents><Key>datasets/2027/part-1.parquet</Key></Contents><Contents><Key>datasets/2027/notes.csv</Key></Contents></ListBucketResult>"#
                };

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}",
                    xml.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    configure_global_aws(AwsConfig {
        enabled: true,
        region: "us-east-1".to_string(),
        access_key_id: Some("AKIATEST".to_string()),
        secret_access_key: Some("SECRETTEST".to_string()),
        endpoint_override: Some(format!("http://{addr}")),
        ..Default::default()
    });

    // 1. `ls` on an existing file yields ONLY `[self]`!
    let file_arl = Arl::s3("lake", "datasets/events.parquet");
    let file_items: Vec<_> = file_arl
        .ls(false)
        .await
        .unwrap()
        .map(|r| r.unwrap().to_string())
        .collect()
        .await;
    assert_eq!(file_items, vec!["s3://lake/datasets/events.parquet"]);

    // 2. `ls` on a non-existent file yields empty stream `[]`!
    let missing_arl = Arl::s3("lake", "datasets/missing.parquet");
    let missing_items: Vec<_> = missing_arl.ls(false).await.unwrap().collect().await;
    assert!(missing_items.is_empty());

    // 3. Non-recursive vs recursive `ls` and `glob("**/*.parquet")` on folder
    let dir_arl = Arl::s3("lake", "datasets/");
    let shallow: Vec<_> = dir_arl
        .ls(false)
        .await
        .unwrap()
        .map(|r| r.unwrap().to_string())
        .collect()
        .await;
    assert_eq!(shallow.len(), 2);

    let parquet_glob: Vec<_> = dir_arl
        .glob("**/*.parquet")
        .await
        .unwrap()
        .map(|r| r.unwrap().to_string())
        .collect()
        .await;
    assert_eq!(
        parquet_glob,
        vec![
            "s3://lake/datasets/events.parquet",
            "s3://lake/datasets/2027/part-1.parquet"
        ]
    );
}

