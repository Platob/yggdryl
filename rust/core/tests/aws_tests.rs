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

static GLOBAL_AWS_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

    let _aws_guard = GLOBAL_AWS_TEST_LOCK.lock().await;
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

#[test]
fn s3tables_arn_arl_scheme_and_sigv4_canonical_uri_roundtrip() {
    use yggdryl::aws::{Ari, Arn, AwsService};
    use yggdryl::uri::{BaseURI, Scheme, URI};

    let bucket_arn =
        Arn::s3tables_bucket("eu-west-1", "123456789012", "yggdryl-lake-tb").expect("bucket arn");
    assert_eq!(
        bucket_arn.to_string(),
        "arn:aws:s3tables:eu-west-1:123456789012:bucket/yggdryl-lake-tb"
    );
    assert_eq!(bucket_arn.as_s3tables(), Some(("yggdryl-lake-tb", None)));

    let table_arn = Arn::s3tables_table(
        "eu-west-1",
        "123456789012",
        "yggdryl-lake-tb",
        "01941f2a-7c00-7000-8000-table",
    )
    .expect("table arn");
    assert_eq!(
        table_arn.as_s3tables(),
        Some(("yggdryl-lake-tb", Some("01941f2a-7c00-7000-8000-table")))
    );

    // Resolving ARN -> ARL preserves `%3A` and `%2F` in `/buckets/{encoded_arn}` for SigV4!
    let resolved_arl = table_arn.to_arl("us-east-1", None).expect("to_arl");
    assert_eq!(resolved_arl.service(), "s3tables");
    assert_eq!(resolved_arl.region(), Some("eu-west-1"));
    assert_eq!(
        resolved_arl.path(),
        "/buckets/arn%3Aaws%3As3tables%3Aeu-west-1%3A123456789012%3Abucket%2Fyggdryl-lake-tb"
    );
    assert_eq!(
        resolved_arl.to_http_uri().unwrap().path(),
        resolved_arl.path(),
        "HttpUri wire path must match SigV4 canonical path byte-for-byte"
    );

    let signer = AwsSigV4::new("AKIAEXAMPLE", "SECRETEXAMPLE", None, "eu-west-1");
    let ts = Utc.with_ymd_and_hms(2027, 1, 2, 6, 0, 0).unwrap();
    let signed = signer
        .sign_uri(
            AwsService::S3Tables.signing_name(),
            "GET",
            &resolved_arl,
            &[],
            ts,
            &[],
        )
        .expect("s3tables sign");
    assert!(
        signed["authorization"]
            .contains("Credential=AKIAEXAMPLE/20270102/eu-west-1/s3tables/aws4_request")
    );

    // `s3tables://` scheme parsing via `Ari` and `URI`
    let s3t_uri = URI::parse("s3tables://yggdryl-lake-tb/analytics/orders_v3").unwrap();
    assert_eq!(s3t_uri.scheme_kind(), Scheme::S3Tables);
    let s3t_ari = Ari::parse("s3tables://yggdryl-lake-tb/analytics/orders_v3").unwrap();
    assert_eq!(s3t_ari.scheme(), "s3tables");
}

#[tokio::test]
async fn s3_optimized_multipart_upload_parallel_range_reads_batch_delete_and_s3tables_pipeline() {
    use std::collections::BTreeMap;
    use tokio::sync::Mutex;
    use yggdryl::aws::{
        AwsContext, AwsStorageValidationOptions, clear_s3_bucket_region_cache,
        configure_global_aws, validate_aws_storage,
    };

    let _aws_guard = GLOBAL_AWS_TEST_LOCK.lock().await;
    clear_s3_bucket_region_cache();

    #[derive(Default)]
    struct MockAwsState {
        s3_objects: BTreeMap<String, Vec<u8>>,
        mpu_parts: BTreeMap<(String, usize), Vec<u8>>,
        table_buckets: BTreeMap<String, String>,
        namespaces: Vec<String>,
        tables: BTreeMap<String, String>,
    }

    async fn read_http_req(
        sock: &mut tokio::net::TcpStream,
    ) -> Option<(String, String, BTreeMap<String, String>, Vec<u8>)> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 8192];
        let hdr_end = loop {
            let n = sock.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..hdr_end - 4]).to_string();
        let mut lines = head.split("\r\n");
        let first = lines.next()?;
        let mut parts = first.split_whitespace();
        let method = parts.next()?.to_string();
        let target = parts.next()?.to_string();
        let mut headers = BTreeMap::new();
        let mut clen = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                let vc = v.trim().to_string();
                if kl == "content-length" {
                    clen = vc.parse().unwrap_or(0);
                }
                headers.insert(kl, vc);
            }
        }
        let mut body = buf[hdr_end..].to_vec();
        while body.len() < clen {
            let n = sock.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(clen);
        Some((method, target, headers, body))
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(Mutex::new(MockAwsState::default()));
    let state_bg = Arc::clone(&state);

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let st = Arc::clone(&state_bg);
            tokio::spawn(async move {
                while let Some((method, target, hdrs, body)) = read_http_req(&mut sock).await {
                    let auth = hdrs.get("authorization").cloned().unwrap_or_default();
                    assert!(
                        auth.contains("AWS4-HMAC-SHA256"),
                        "every AWS call must be SigV4-signed: {method} {target}"
                    );

                    let (raw_path, query_str) = match target.split_once('?') {
                        Some((p, q)) => (p, q),
                        None => (target.as_str(), ""),
                    };

                    // 1. Mock STS GetCallerIdentity
                    if method == "POST"
                        && String::from_utf8_lossy(&body).contains("Action=GetCallerIdentity")
                    {
                        assert!(auth.contains("/sts/aws4_request"));
                        let xml = "<GetCallerIdentityResponse><GetCallerIdentityResult><Arn>arn:aws:sts::123456789012:assumed-role/YggdrylRole/session</Arn><UserId>AROA123:session</UserId><Account>123456789012</Account></GetCallerIdentityResult></GetCallerIdentityResponse>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nContent-Length: {}\r\n\r\n{xml}",
                            xml.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        continue;
                    }

                    // 2. Mock Amazon S3 Tables (`s3tables` scope)
                    if raw_path == "/buckets"
                        || raw_path.starts_with("/buckets/")
                        || raw_path.starts_with("/namespaces/")
                        || raw_path.starts_with("/tables/")
                        || raw_path == "/get-table"
                    {
                        assert!(
                            auth.contains("/s3tables/aws4_request"),
                            "S3 Tables endpoints must sign with 's3tables' scope, got: {auth}"
                        );
                        let mut guard = st.lock().await;
                        let json_out = if method == "GET" && raw_path == "/buckets" {
                            let list: Vec<serde_json::Value> = guard
                                .table_buckets
                                .iter()
                                .map(|(name, arn)| serde_json::json!({"name": name, "arn": arn, "ownerAccountId": "123456789012"}))
                                .collect();
                            serde_json::json!({ "tableBuckets": list }).to_string()
                        } else if method == "PUT" && raw_path == "/buckets" {
                            let req_j: serde_json::Value = serde_json::from_slice(&body).unwrap();
                            let name = req_j["name"].as_str().unwrap().to_string();
                            let arn = format!("arn:aws:s3tables:eu-west-1:123456789012:bucket/{name}");
                            guard.table_buckets.insert(name, arn.clone());
                            serde_json::json!({ "arn": arn }).to_string()
                        } else if method == "PUT" && raw_path.starts_with("/namespaces/") {
                            assert!(
                                raw_path.contains("arn%3Aaws%3As3tables%3A"),
                                "tableBucketARN path segment must preserve percent-encoded colons/slashes: {raw_path}"
                            );
                            let req_j: serde_json::Value = serde_json::from_slice(&body).unwrap();
                            let ns = req_j["namespace"][0].as_str().unwrap().to_string();
                            guard.namespaces.push(ns.clone());
                            serde_json::json!({ "namespace": [ns], "tableBucketARN": "arn:aws:s3tables:eu-west-1:123456789012:bucket/tb" }).to_string()
                        } else if method == "PUT" && raw_path.starts_with("/tables/") && !raw_path.ends_with("/metadata-location") {
                            let req_j: serde_json::Value = serde_json::from_slice(&body).unwrap();
                            assert_eq!(req_j["format"], "ICEBERG");
                            let tname = req_j["name"].as_str().unwrap().to_string();
                            let tarn = format!("arn:aws:s3tables:eu-west-1:123456789012:bucket/tb/table/{tname}");
                            guard.tables.insert(tname, tarn.clone());
                            serde_json::json!({ "tableARN": tarn, "versionToken": "vtok-001" }).to_string()
                        } else if method == "GET" && raw_path == "/get-table" {
                            serde_json::json!({
                                "name": "events",
                                "tableARN": "arn:aws:s3tables:eu-west-1:123456789012:bucket/tb/table/events",
                                "namespace": ["yggdryl_val"],
                                "versionToken": "vtok-001",
                                "warehouseLocation": "s3://yggdryl-s3tables-dw/warehouse",
                                "format": "ICEBERG"
                            })
                            .to_string()
                        } else if method == "GET" && raw_path.ends_with("/metadata-location") {
                            serde_json::json!({
                                "versionToken": "vtok-001",
                                "warehouseLocation": "s3://yggdryl-s3tables-dw/warehouse",
                                "metadataLocation": "s3://yggdryl-s3tables-dw/warehouse/metadata/00001.metadata.json"
                            })
                            .to_string()
                        } else {
                            // DELETE cleanup calls
                            "{}".to_string()
                        };

                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{json_out}",
                            json_out.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        continue;
                    }

                    // 3. Mock Path-Style S3 (`/<bucket>/<key>` with Multipart, Range, ListObjectsV2, DeleteObjects)
                    let trimmed = raw_path.trim_start_matches('/');
                    let (_bucket, key_enc) = match trimmed.split_once('/') {
                        Some((b, k)) => (b, k),
                        None => (trimmed, ""),
                    };
                    let key = yggdryl::uri::percent_decode(key_enc).unwrap_or_default();
                    let mut guard = st.lock().await;

                    if key.is_empty() && query_str.contains("delete") && method == "POST" {
                        assert!(
                            hdrs.contains_key("x-amz-checksum-sha256"),
                            "S3 Batch DeleteObjects must include x-amz-checksum-sha256"
                        );
                        let xml_in = String::from_utf8_lossy(&body);
                        let mut rest = xml_in.as_ref();
                        while let Some(s) = rest.find("<Key>") {
                            let after = &rest[s + 5..];
                            if let Some(e) = after.find("</Key>") {
                                guard.s3_objects.remove(&after[..e]);
                                rest = &after[e + 6..];
                            } else {
                                break;
                            }
                        }
                        let out_xml = "<?xml version=\"1.0\"?><DeleteResult><Deleted><Key>ok</Key></Deleted></DeleteResult>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{out_xml}",
                            out_xml.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if key.is_empty() && query_str.contains("list-type=2") && method == "GET" {
                        let mut prefix = String::new();
                        for pair in query_str.split('&') {
                            if let Some(("prefix", v)) = pair.split_once('=') {
                                prefix = yggdryl::uri::percent_decode(v).unwrap_or_default();
                            }
                        }
                        let mut xml = String::from("<?xml version=\"1.0\"?><ListBucketResult><IsTruncated>false</IsTruncated>");
                        for k in guard.s3_objects.keys() {
                            if k.starts_with(&prefix) {
                                xml.push_str(&format!("<Contents><Key>{k}</Key></Contents>"));
                            }
                        }
                        xml.push_str("</ListBucketResult>");
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{xml}",
                            xml.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if key.is_empty() && (method == "HEAD" || method == "PUT") {
                        if method == "PUT" {
                            // Verify regional CreateBucket sends LocationConstraint XML for eu-west-1!
                            assert!(String::from_utf8_lossy(&body).contains("<LocationConstraint>eu-west-1</LocationConstraint>"));
                        }
                        let status = if method == "HEAD" && guard.s3_objects.is_empty() {
                            "404 Not Found"
                        } else {
                            "200 OK"
                        };
                        let resp = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if method == "POST" && query_str.contains("uploads") {
                        let xml = "<?xml version=\"1.0\"?><InitiateMultipartUploadResult><UploadId>mpu-test-1</UploadId></InitiateMultipartUploadResult>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{xml}",
                            xml.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if method == "PUT" && query_str.contains("partNumber=") {
                        let mut pnum = 1usize;
                        for pair in query_str.split('&') {
                            if let Some(("partNumber", v)) = pair.split_once('=') {
                                pnum = v.parse().unwrap_or(1);
                            }
                        }
                        guard.mpu_parts.insert((key.clone(), pnum), body);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nETag: \"etag-part-{pnum}\"\r\nContent-Length: 0\r\n\r\n"
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if method == "POST" && query_str.contains("uploadId=") {
                        let mut assembled = Vec::new();
                        let part_keys: Vec<_> = guard
                            .mpu_parts
                            .keys()
                            .filter(|(k, _)| k == &key)
                            .cloned()
                            .collect();
                        let mut sorted_keys = part_keys;
                        sorted_keys.sort_by_key(|(_, p)| *p);
                        for pk in sorted_keys {
                            if let Some(chunk) = guard.mpu_parts.remove(&pk) {
                                assembled.extend_from_slice(&chunk);
                            }
                        }
                        guard.s3_objects.insert(key, assembled);
                        let xml = "<?xml version=\"1.0\"?><CompleteMultipartUploadResult><ETag>\"mpu-final-etag\"</ETag></CompleteMultipartUploadResult>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{xml}",
                            xml.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if method == "PUT" {
                        guard.s3_objects.insert(key, body);
                        let resp = "HTTP/1.1 200 OK\r\nETag: \"single-etag\"\r\nContent-Length: 0\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if method == "HEAD" {
                        if let Some(data) = guard.s3_objects.get(&key) {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nETag: \"obj-etag\"\r\nx-amz-bucket-region: eu-west-1\r\nContent-Length: {}\r\n\r\n",
                                data.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else {
                            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n").await;
                        }
                    } else if method == "GET" {
                        if let Some(data) = guard.s3_objects.get(&key) {
                            if let Some(range_hdr) = hdrs.get("range") {
                                let spec = range_hdr.trim_start_matches("bytes=");
                                let (s_str, e_str) = spec.split_once('-').unwrap();
                                let s: usize = s_str.parse().unwrap();
                                let e: usize = e_str.parse::<usize>().unwrap().min(data.len() - 1);
                                let slice = &data[s..=e];
                                let head = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {s}-{e}/{}\r\nContent-Length: {}\r\n\r\n",
                                    data.len(),
                                    slice.len()
                                );
                                let _ = sock.write_all(head.as_bytes()).await;
                                let _ = sock.write_all(slice).await;
                            } else {
                                let head = format!(
                                    "HTTP/1.1 200 OK\r\nETag: \"obj-etag\"\r\nContent-Length: {}\r\n\r\n",
                                    data.len()
                                );
                                let _ = sock.write_all(head.as_bytes()).await;
                                let _ = sock.write_all(data).await;
                            }
                        } else {
                            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n").await;
                        }
                    } else {
                        let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
                    }
                }
            });
        }
    });

    let mut cfg = AwsConfig {
        enabled: true,
        region: "eu-west-1".to_string(),
        access_key_id: Some("AKIATESTS3".to_string()),
        secret_access_key: Some("SECRETTESTS3".to_string()),
        session_token: Some("SESSIONTOKENS3".to_string()),
        endpoint_override: Some(format!("http://{addr}")),
        ..Default::default()
    };
    cfg.service_endpoints
        .insert("s3".to_string(), format!("http://{addr}"));
    cfg.service_endpoints
        .insert("s3tables".to_string(), format!("http://{addr}"));
    cfg.service_endpoints
        .insert("sts".to_string(), format!("http://{addr}"));
    configure_global_aws(cfg.clone());
    let ctx = Arc::new(AwsContext::new(cfg).unwrap());

    let val_opts = AwsStorageValidationOptions {
        s3_bucket: "yggdryl-val-bucket".to_string(),
        s3_prefix: "ci-suite".to_string(),
        s3_table_bucket: Some("yggdryl-val-tb".to_string()),
        multipart_payload_bytes: 5 * 1024 * 1024 + 262_144, // 5.25 MiB -> triggers 2-part Multipart Upload + Parallel Range Read!
        cleanup: true,
    };

    let report = validate_aws_storage(&ctx, &val_opts)
        .await
        .expect("full S3 + S3Tables validation");

    assert_eq!(
        report.caller_identity.as_ref().unwrap().account_id,
        "123456789012"
    );
    assert!(report.s3_bucket_created);
    assert_eq!(
        report.single_put_report.content_type,
        "application/json; charset=utf-8"
    );
    assert!(report.byte_range_verified);
    assert!(report.multipart_put_report.multipart_used);
    assert_eq!(report.multipart_put_report.parts_uploaded, 2);
    assert!(report.multipart_sha256_verified);
    assert_eq!(report.parquet_merge_by_surviving_rows, 3);
    assert_eq!(report.ls_glob_parquet_matches.len(), 1);
    assert_eq!(report.batch_deleted_objects, 3);
    assert!(report.s3tables_validated);
    assert_eq!(
        report.s3tables_table_bucket_arn.as_deref(),
        Some("arn:aws:s3tables:eu-west-1:123456789012:bucket/yggdryl-val-tb")
    );
    assert_eq!(
        report.s3tables_warehouse_location.as_deref(),
        Some("s3://yggdryl-s3tables-dw/warehouse")
    );
}

/// Live real-AWS validation hook activated whenever `YGGDRYL_AWS_VALIDATE_BUCKET` is exported!
#[tokio::test]
async fn real_aws_live_s3_and_s3tables_validation_when_env_configured() {
    use yggdryl::aws::{
        AwsStorageValidationOptions, clear_s3_bucket_region_cache, configure_global_aws,
        global_aws_context, validate_aws_storage,
    };

    let Ok(bucket) = std::env::var("YGGDRYL_AWS_VALIDATE_BUCKET") else {
        return;
    };
    if bucket.trim().is_empty() {
        return;
    }

    let _aws_guard = GLOBAL_AWS_TEST_LOCK.lock().await;
    clear_s3_bucket_region_cache();
    let region = std::env::var("AWS_REGION")
        .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
        .unwrap_or_else(|_| "us-east-1".to_string());
    configure_global_aws(AwsConfig {
        enabled: true,
        region,
        ..Default::default()
    });
    let ctx = global_aws_context();
    let table_bucket = std::env::var("YGGDRYL_AWS_VALIDATE_TABLE_BUCKET")
        .ok()
        .filter(|s| !s.trim().is_empty());

    let report = validate_aws_storage(
        &ctx,
        &AwsStorageValidationOptions {
            s3_bucket: bucket,
            s3_prefix: "yggdryl-live-validation".to_string(),
            s3_table_bucket: table_bucket,
            multipart_payload_bytes: 10 * 1024 * 1024 + 524_288, // 10.5 MiB real Multipart Upload
            cleanup: true,
        },
    )
    .await
    .expect("live real-AWS S3 & S3 Tables validation succeeded");

    println!(
        "LIVE REAL-AWS VALIDATION REPORT:\n{}",
        serde_json::to_string_pretty(&report).unwrap()
    );
    assert!(report.byte_range_verified);
    assert!(report.multipart_put_report.multipart_used);
    assert!(report.multipart_sha256_verified);
    assert_eq!(report.parquet_merge_by_surviving_rows, 3);
    assert!(report.s3tables_validated);
}


