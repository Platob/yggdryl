//! Isolated domain integration tests for `yggdryl::aws`:
//! - Default AWS region `eu-central-2` (Zurich) with smart `eu-central-1` Bedrock cross-region routing
//! - Structured `AwsApiError` XML & REST-JSON decoding + actionable CLI remediation hints
//! - `IamClient` Users / Roles / Inline & Attached Policies CRUD + non-destructive `NothingPublic` explicit `Deny`
//! - `SsoPkceLoginFlow` local loopback `127.0.0.1` HTTP redirect callback + PKCE `S256` exchange + token refresh + STS `AssumeRole`
//! - `Arl` authority (`profile@...`, `AKIA:SECRET@...`) & query (`?region=eu-central-2&...`) property completion + cached override contexts
//! - Optimistic 0-HEAD `s3_read_bytes_optimized`, `<= 2 KB` `s3_write_bytes_with_headers`, and `< 65 KB` `S3TablesClient::create_table_with_schema`
//! - `BedrockClient` foundation model + inference profile + SageMaker discovery, 5-minute nanosecond TTL cache & `pick_cheapest_bedrock_model`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use arrow_schema::{DataType, Field, Schema, TimeUnit};
use chrono::{TimeZone, Utc};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use yggdryl::aws::{
    Arl, AwsApiError, AwsBackend, AwsConfig, AwsContext, AwsCredentialSource, AwsEngine,
    AwsErrorKind, AwsService, AwsSigV4, AwsSource, BEDROCK_DISCOVERY_CACHE_TTL_NS, BedrockClient,
    DEFAULT_AWS_REGION, DEFAULT_YGGDRYL_INLINE_POLICY_NAME, IamClient, S3TablesClient,
    S3TransferConfig, SsoCachedToken, SsoPkceLoginFlow, arrow_schema_to_s3tables_iceberg_metadata,
    aws_context_for_overrides, build_yggdryl_least_privilege_policy,
    clear_aws_model_discovery_cache, clear_aws_override_context_cache,
    clear_s3_bucket_region_cache, configure_global_aws, discover_aws_llm_models,
    pick_cheapest_bedrock_model, pkce_code_challenge_s256, s3_read_bytes_optimized,
    s3_write_bytes_with_headers, save_sso_cached_token,
};
use yggdryl::cache::{BaseCache, DiskCache};
use yggdryl::config::CacheConfig;
use yggdryl::engine::{BaseEngine, ExecutionTarget};
use yggdryl::error::Error;
use yggdryl::http::{Headers, HttpHeaders, MAX_METADATA_BYTES, header_keys};
use yggdryl::llm::{ChatMessage, GenerationConfig, GenerationRequest};
use yggdryl::model::{
    BaseModel, ModelCapabilities, ModelFamily, ModelLocation, ModelPrecision, ModelPresets,
    ModelSpec,
};
use yggdryl::source::BaseSource;
use yggdryl::uri::BaseURI;

static GLOBAL_AWS_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Helper reading a single HTTP/1.1 request `(method, target, lowercase_headers, body)` from a raw TCP socket.
async fn read_raw_http_request(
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

#[test]
fn default_aws_region_is_eu_central_2_and_sigv4_signs_arl_accurately() {
    assert_eq!(DEFAULT_AWS_REGION, "eu-central-2");

    let signer = AwsSigV4::new("AKIAEXAMPLE", "SECRETEXAMPLE", None, "eu-central-2");
    let ts = Utc.with_ymd_and_hms(2027, 1, 2, 12, 0, 0).unwrap();
    let arl = Arl::s3_http("yggdryl-zurich", "lake/events.parquet", "eu-central-2", None)
        .expect("arl")
        .with_query("versionId", "v1");

    let headers = signer
        .sign_uri("s3", "GET", &arl, &[], ts, &[])
        .expect("sign");

    let auth = headers.get("authorization").expect("authorization header");
    assert!(
        auth.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIAEXAMPLE/20270102/eu-central-2/s3/aws4_request"
        ),
        "unexpected authorization header: {auth}"
    );
    assert!(auth.contains("SignedHeaders="));
    assert!(auth.contains("Signature="));
    assert_eq!(
        headers.get("x-amz-date").map(String::as_str),
        Some("20270102T120000Z")
    );
}

#[tokio::test]
async fn aws_s3_source_fetches_and_profiles_with_sigv4_headers_in_eu_central_2() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                while let Some((method, target, hdrs, _)) = read_raw_http_request(&mut stream).await
                {
                    let auth = hdrs.get("authorization").cloned().unwrap_or_default();
                    assert!(auth.contains("/eu-central-2/s3/aws4_request"));
                    assert_eq!(method, "GET");
                    if target.contains("probe.gguf") {
                        let body = b"GGUF\x03\x00\x00\x00-HEADER-PROBE";
                        let resp = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/4194304\r\nContent-Length: {}\r\n\r\n",
                            body.len() - 1,
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(body).await;
                    } else {
                        let body = b"GGUF\x03\x00\x00\x00-S3-MODEL-ARTIFACT";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(body).await;
                    }
                }
            });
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
        region: "eu-central-2".to_string(),
        access_key_id: Some("AKIATEST".to_string()),
        secret_access_key: Some("SECRETTEST".to_string()),
        session_token: None,
        s3_bucket: Some("yggdryl-models".to_string()),
        s3_prefix: "models".to_string(),
        backend: AwsBackend::Bedrock,
        default_remote_model: "eu.amazon.nova-micro-v1:0".to_string(),
        endpoint_override: Some(format!("http://{addr}")),
        ..Default::default()
    };

    let source = AwsSource::new(aws_cfg, cache).expect("aws source");

    // 1. Standalone 64 KiB single-GET header probe
    let (hdr_bytes, total_sz, hdr_xxh3) = source
        .probe_s3_model_header("yggdryl-models", "models/probe.gguf")
        .await
        .expect("probe header");
    assert!(hdr_bytes.starts_with(b"GGUF"));
    assert_eq!(total_sz, 4_194_304);
    assert_ne!(hdr_xxh3, 0);

    // 2. Full optimistic 0-HEAD model resolution + telemetry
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

    let prof = source.last_fetch_profile().expect("fetch profile");
    assert_eq!(prof.detected_format.as_deref(), Some("gguf"));
    assert_eq!(prof.bytes_downloaded, 26);
    assert_ne!(prof.xxh3_64, 0);

    let cached = source.resolve(&spec, None).await.expect("cached s3 resolve");
    assert!(cached.from_cache);
}

#[tokio::test]
async fn aws_engine_routes_eu_central_2_bedrock_inference_to_eu_central_1_and_decodes_converse() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            if let Some((_method, target, hdrs, _body)) = read_raw_http_request(&mut stream).await {
                assert!(
                    target.contains("/model/eu.amazon.nova-micro-v1%3A0/converse")
                        || target.contains("/model/eu.amazon.nova-micro-v1:0/converse"),
                    "unexpected Bedrock Converse target: {target}"
                );
                let auth = hdrs.get("authorization").cloned().unwrap_or_default();
                assert!(
                    auth.contains("/eu-central-1/bedrock/aws4_request"),
                    "eu-central-2 default config must sign eu.* Bedrock profile in eu-central-1, got: {auth}"
                );

                let body = r#"{"output":{"message":{"role":"assistant","content":[{"text":"Grüezi from Nova Micro via eu-central-1!"}]}},"usage":{"inputTokens":10,"outputTokens":8}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        }
    });

    let aws_cfg = AwsConfig {
        enabled: true,
        region: "eu-central-2".to_string(),
        access_key_id: Some("AKIATEST".to_string()),
        secret_access_key: Some("SECRETTEST".to_string()),
        endpoint_override: Some(format!("http://{addr}")),
        ..Default::default()
    };

    let engine = AwsEngine::new(aws_cfg).expect("aws engine");
    let mut spec = ModelPresets::aws_claude_haiku().spec().clone();
    spec.id = "eu.amazon.nova-micro-v1:0".to_string();
    spec.location = ModelLocation::AwsBedrock {
        model_id: "eu.amazon.nova-micro-v1:0".to_string(),
    };

    let req = GenerationRequest::new(vec![ChatMessage::user("Say hi")])
        .with_config(GenerationConfig::deterministic(32));

    let res = engine.generate(&spec, &req, None).await.expect("generate");
    assert_eq!(res.content, "Grüezi from Nova Micro via eu-central-1!");
    assert_eq!(res.target, ExecutionTarget::AwsBedrock);
    assert_eq!(res.usage.prompt_tokens, 10);
    assert_eq!(res.usage.completion_tokens, 8);
}

// =============================================================================
// 1. `AwsApiError` XML & REST-JSON Decoding + Remediation Hints
// =============================================================================

#[test]
fn aws_api_error_decodes_xml_and_rest_json_with_actionable_remediation_hints() {
    // 1. IAM / Bedrock AccessDenied XML with `not authorized to perform: <action>`
    let iam_xml = br#"<ErrorResponse xmlns="https://iam.amazonaws.com/doc/2010-05-08/">
        <Error>
            <Type>Sender</Type>
            <Code>AccessDenied</Code>
            <Message>User: arn:aws:iam::123456789012:user/yggdryl-dev is not authorized to perform: bedrock:ListFoundationModels on resource: *</Message>
        </Error>
        <RequestId>req-iam-001</RequestId>
    </ErrorResponse>"#;
    let err_access = AwsApiError::parse("bedrock", 403, None, iam_xml);
    assert_eq!(err_access.kind, AwsErrorKind::AccessDenied);
    assert_eq!(err_access.code, "AccessDenied");
    assert_eq!(err_access.request_id.as_deref(), Some("req-iam-001"));
    assert_eq!(
        err_access.missing_action.as_deref(),
        Some("bedrock:ListFoundationModels")
    );
    let rendered = err_access.to_string();
    assert!(
        rendered.contains(
            "Hint: run 'yggdryl aws iam ensure-permissions' to grant missing action 'bedrock:ListFoundationModels'"
        ),
        "missing remediation hint in: {rendered}"
    );

    // 2. REST-JSON `ExpiredTokenException` + Coral `x-amzn-errortype` header
    let mut json_hdrs = HttpHeaders::new();
    json_hdrs.insert(
        "x-amzn-errortype",
        "com.amazon.coral.service#ExpiredTokenException:http://internal.amazon.com/",
    );
    json_hdrs.insert("x-amzn-requestid", "req-json-999");
    let json_body = br#"{"message":"The security token included in the request is expired"}"#;
    let err_expired = AwsApiError::parse("s3tables", 400, Some(&json_hdrs), json_body);
    assert_eq!(err_expired.kind, AwsErrorKind::ExpiredCredentials);
    assert_eq!(err_expired.code, "ExpiredTokenException");
    assert_eq!(err_expired.request_id.as_deref(), Some("req-json-999"));
    assert!(
        err_expired.to_string().contains(
            "Hint: credentials expired; refresh via 'yggdryl aws sso login' or check AWS_SESSION_TOKEN"
        )
    );

    // 3. S3 `<Error><Code>NoSuchKey</Code>...</Error>` -> `Error::Io(ErrorKind::NotFound)` for optimistic I/O!
    let s3_404_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
        <Error><Code>NoSuchKey</Code><Message>The specified key does not exist.</Message><RequestId>R404</RequestId></Error>"#;
    let err_404 = AwsApiError::parse("s3", 404, None, s3_404_xml);
    assert_eq!(err_404.kind, AwsErrorKind::NotFound);
    match err_404.to_error() {
        Error::Io(io_err) => assert_eq!(io_err.kind(), std::io::ErrorKind::NotFound),
        other => panic!("expected Error::Io(NotFound), got {other:?}"),
    }

    // 4. S3 `AuthorizationHeaderMalformed` region mismatch
    let mut reg_hdrs = HttpHeaders::new();
    reg_hdrs.insert("x-amz-bucket-region", "eu-central-2");
    let s3_reg_xml = br#"<Error><Code>AuthorizationHeaderMalformed</Code><Message>The authorization header is malformed; the region 'eu-central-1' is wrong; expecting 'eu-central-2'</Message></Error>"#;
    let err_reg = AwsApiError::parse("s3", 400, Some(&reg_hdrs), s3_reg_xml);
    assert_eq!(
        err_reg.kind,
        AwsErrorKind::RegionMismatch {
            expected_region: Some("eu-central-2".to_string())
        }
    );
}

// =============================================================================
// 2. `IamClient` CRUD & Least-Privilege Policy with `NothingPublic` Explicit `Deny`
// =============================================================================

#[tokio::test]
async fn iam_client_user_role_inline_policy_crud_and_nothing_public_explicit_deny() {
    #[derive(Default)]
    struct MockIamState {
        users: BTreeMap<String, String>,
        roles: BTreeMap<String, String>,
        user_policies: BTreeMap<(String, String), String>,
        attached_role_policies: Vec<(String, String)>,
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(tokio::sync::Mutex::new(MockIamState::default()));
    let state_bg = Arc::clone(&state);

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let st = Arc::clone(&state_bg);
            tokio::spawn(async move {
                while let Some((method, _target, hdrs, body)) = read_raw_http_request(&mut sock).await
                {
                    assert_eq!(method, "POST");
                    let auth = hdrs.get("authorization").cloned().unwrap_or_default();
                    assert!(
                        auth.contains("/us-east-1/iam/aws4_request"),
                        "IAM must always sign in global us-east-1 even when AwsConfig.region is eu-central-2, got: {auth}"
                    );

                    let form_str = String::from_utf8_lossy(&body);
                    let mut params = BTreeMap::new();
                    for pair in form_str.split('&') {
                        if let Some((k, v)) = pair.split_once('=') {
                            let dk = yggdryl::uri::percent_decode(k).unwrap_or_default();
                            let dv = yggdryl::uri::percent_decode(v).unwrap_or_default();
                            params.insert(dk, dv);
                        }
                    }
                    assert_eq!(params.get("Version").map(String::as_str), Some("2010-05-08"));
                    let action = params.get("Action").cloned().unwrap_or_default();
                    let mut guard = st.lock().await;

                    let (status, xml) = match action.as_str() {
                        "CreateUser" => {
                            let uname = params["UserName"].clone();
                            let path = params
                                .get("Path")
                                .cloned()
                                .unwrap_or_else(|| "/".to_string());
                            guard.users.insert(uname.clone(), path.clone());
                            (
                                "200 OK",
                                format!(
                                    "<CreateUserResponse><CreateUserResult><User><UserId>AIDA123</UserId><UserName>{uname}</UserName><Arn>arn:aws:iam::123456789012:user{path}{uname}</Arn><Path>{path}</Path><CreateDate>2027-01-02T08:00:00Z</CreateDate></User></CreateUserResult></CreateUserResponse>"
                                ),
                            )
                        }
                        "GetUser" => {
                            let uname = params
                                .get("UserName")
                                .cloned()
                                .unwrap_or_else(|| "yggdryl-operator".to_string());
                            let path = guard
                                .users
                                .get(&uname)
                                .cloned()
                                .unwrap_or_else(|| "/".to_string());
                            (
                                "200 OK",
                                format!(
                                    "<GetUserResponse><GetUserResult><User><UserId>AIDA123</UserId><UserName>{uname}</UserName><Arn>arn:aws:iam::123456789012:user{path}{uname}</Arn><Path>{path}</Path></User></GetUserResult></GetUserResponse>"
                                ),
                            )
                        }
                        "ListUsers" => {
                            let mut members = String::new();
                            for (u, p) in &guard.users {
                                members.push_str(&format!(
                                    "<member><UserId>AIDA123</UserId><UserName>{u}</UserName><Arn>arn:aws:iam::123456789012:user{p}{u}</Arn><Path>{p}</Path></member>"
                                ));
                            }
                            (
                                "200 OK",
                                format!(
                                    "<ListUsersResponse><ListUsersResult><Users>{members}</Users><IsTruncated>false</IsTruncated></ListUsersResult></ListUsersResponse>"
                                ),
                            )
                        }
                        "ListAccessKeys" => (
                            "200 OK",
                            "<ListAccessKeysResponse><ListAccessKeysResult><AccessKeyMetadata><member><UserName>yggdryl-operator</UserName><AccessKeyId>AKIAYGGDRYL1</AccessKeyId><Status>Active</Status><CreateDate>2027-01-02T08:00:00Z</CreateDate></member></AccessKeyMetadata></ListAccessKeysResult></ListAccessKeysResponse>".to_string(),
                        ),
                        "DeleteUser" => {
                            guard.users.remove(&params["UserName"]);
                            ("200 OK", "<DeleteUserResponse/>".to_string())
                        }
                        "CreateRole" => {
                            let rname = params["RoleName"].clone();
                            let trust = params["AssumeRolePolicyDocument"].clone();
                            guard.roles.insert(rname.clone(), trust.clone());
                            let enc_trust = yggdryl::uri::percent_encode_component(&trust);
                            (
                                "200 OK",
                                format!(
                                    "<CreateRoleResponse><CreateRoleResult><Role><RoleId>AROA999</RoleId><RoleName>{rname}</RoleName><Arn>arn:aws:iam::123456789012:role/{rname}</Arn><Path>/</Path><AssumeRolePolicyDocument>{enc_trust}</AssumeRolePolicyDocument></Role></CreateRoleResult></CreateRoleResponse>"
                                ),
                            )
                        }
                        "GetRole" => {
                            let rname = params["RoleName"].clone();
                            if let Some(trust) = guard.roles.get(&rname) {
                                let enc_trust = yggdryl::uri::percent_encode_component(trust);
                                (
                                    "200 OK",
                                    format!(
                                        "<GetRoleResponse><GetRoleResult><Role><RoleId>AROA999</RoleId><RoleName>{rname}</RoleName><Arn>arn:aws:iam::123456789012:role/{rname}</Arn><Path>/</Path><AssumeRolePolicyDocument>{enc_trust}</AssumeRolePolicyDocument></Role></GetRoleResult></GetRoleResponse>"
                                    ),
                                )
                            } else {
                                (
                                    "404 Not Found",
                                    "<ErrorResponse><Error><Code>NoSuchEntity</Code><Message>Role not found</Message></Error></ErrorResponse>".to_string(),
                                )
                            }
                        }
                        "AttachRolePolicy" => {
                            guard.attached_role_policies.push((
                                params["RoleName"].clone(),
                                params["PolicyArn"].clone(),
                            ));
                            ("200 OK", "<AttachRolePolicyResponse/>".to_string())
                        }
                        "ListAttachedRolePolicies" => {
                            let rname = &params["RoleName"];
                            let mut members = String::new();
                            for (r, arn) in &guard.attached_role_policies {
                                if r == rname {
                                    members.push_str(&format!(
                                        "<member><PolicyName>ManagedPol</PolicyName><PolicyArn>{arn}</PolicyArn></member>"
                                    ));
                                }
                            }
                            (
                                "200 OK",
                                format!(
                                    "<ListAttachedRolePoliciesResponse><ListAttachedRolePoliciesResult><AttachedPolicies>{members}</AttachedPolicies></ListAttachedRolePoliciesResult></ListAttachedRolePoliciesResponse>"
                                ),
                            )
                        }
                        "DeleteRole" => {
                            guard.roles.remove(&params["RoleName"]);
                            ("200 OK", "<DeleteRoleResponse/>".to_string())
                        }
                        "PutUserPolicy" => {
                            guard.user_policies.insert(
                                (params["UserName"].clone(), params["PolicyName"].clone()),
                                params["PolicyDocument"].clone(),
                            );
                            ("200 OK", "<PutUserPolicyResponse/>".to_string())
                        }
                        "GetUserPolicy" => {
                            let key = (params["UserName"].clone(), params["PolicyName"].clone());
                            if let Some(doc) = guard.user_policies.get(&key) {
                                // AWS IAM URL-encodes PolicyDocument inside XML!
                                let encoded_doc = yggdryl::uri::percent_encode_component(doc);
                                (
                                    "200 OK",
                                    format!(
                                        "<GetUserPolicyResponse><GetUserPolicyResult><UserName>{}</UserName><PolicyName>{}</PolicyName><PolicyDocument>{encoded_doc}</PolicyDocument></GetUserPolicyResult></GetUserPolicyResponse>",
                                        key.0, key.1
                                    ),
                                )
                            } else {
                                (
                                    "404 Not Found",
                                    "<ErrorResponse><Error><Code>NoSuchEntity</Code><Message>Policy not found</Message></Error></ErrorResponse>".to_string(),
                                )
                            }
                        }
                        "ListUserPolicies" => {
                            let uname = &params["UserName"];
                            let mut members = String::new();
                            for (u, p) in guard.user_policies.keys() {
                                if u == uname {
                                    members.push_str(&format!("<member>{p}</member>"));
                                }
                            }
                            (
                                "200 OK",
                                format!(
                                    "<ListUserPoliciesResponse><ListUserPoliciesResult><PolicyNames>{members}</PolicyNames></ListUserPoliciesResult></ListUserPoliciesResponse>"
                                ),
                            )
                        }
                        _ => ("200 OK", format!("<{action}Response/>")),
                    };

                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/xml\r\nContent-Length: {}\r\n\r\n{xml}",
                        xml.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
        }
    });

    let mut cfg = AwsConfig {
        enabled: true,
        region: "eu-central-2".to_string(),
        access_key_id: Some("AKIAIAMTEST".to_string()),
        secret_access_key: Some("SECRETIAMTEST".to_string()),
        ..Default::default()
    };
    cfg.service_endpoints
        .insert("iam".to_string(), format!("http://{addr}"));
    let ctx = Arc::new(AwsContext::new(cfg).unwrap());
    let iam = IamClient::new(ctx);

    // 1. Users & Roles CRUD
    let created_user = iam
        .create_user("yggdryl-operator", Some("/ai/"))
        .await
        .expect("create_user");
    assert_eq!(created_user.user_name, "yggdryl-operator");
    assert_eq!(created_user.path, "/ai/");
    assert_eq!(iam.list_users(None).await.unwrap().len(), 1);
    assert_eq!(
        iam.list_access_keys(Some("yggdryl-operator")).await.unwrap()[0].access_key_id,
        "AKIAYGGDRYL1"
    );

    let trust_doc = r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Principal":{"Service":"ec2.amazonaws.com"},"Action":"sts:AssumeRole"}]}"#;
    let role = iam
        .create_role("yggdryl-worker", trust_doc, Some("Worker role"), None)
        .await
        .expect("create_role");
    assert_eq!(role.role_name, "yggdryl-worker");
    assert!(role.assume_role_policy_document.is_some());

    iam.attach_role_policy("yggdryl-worker", "arn:aws:iam::aws:policy/ReadOnlyAccess")
        .await
        .unwrap();
    assert_eq!(
        iam.list_attached_role_policies("yggdryl-worker")
            .await
            .unwrap()
            .len(),
        1
    );
    iam.delete_role("yggdryl-worker").await.unwrap();

    // 2. Seed an existing inline policy containing a custom explicit `Deny` statement
    let initial_policy = serde_json::json!({
        "Version": "2012-10-17",
        "Statement": [
            {
                "Sid": "CustomKeep",
                "Effect": "Allow",
                "Action": ["sqs:GetQueueUrl"],
                "Resource": "*"
            },
            {
                "Sid": "CustomDenyProdBilling",
                "Effect": "Deny",
                "Action": ["aws-portal:*"],
                "Resource": "*"
            }
        ]
    });
    iam.put_user_policy(
        "yggdryl-operator",
        DEFAULT_YGGDRYL_INLINE_POLICY_NAME,
        &initial_policy.to_string(),
    )
    .await
    .unwrap();

    // 3. Dry-run preview (`apply = false`) must preserve `CustomDenyProdBilling` + add `NothingPublic` explicit `Deny`!
    let preview = iam
        .preview_or_apply_yggdryl_user_permissions(
            "yggdryl-operator",
            DEFAULT_YGGDRYL_INLINE_POLICY_NAME,
            "123456789012",
            &["custom-zurich-lake".to_string()],
            false,
        )
        .await
        .expect("preview permissions");
    assert!(!preview.applied);
    assert!(preview.had_existing_policy);
    assert_eq!(preview.preserved_deny_statement_count, 2);
    assert!(
        preview
            .added_actions
            .contains(&"bedrock:ListFoundationModels".to_string())
    );
    assert!(preview.added_actions.contains(&"s3tables:*".to_string()));

    // Dry-run must NOT have overwritten remote policy yet
    let still_initial = iam
        .get_user_policy("yggdryl-operator", DEFAULT_YGGDRYL_INLINE_POLICY_NAME)
        .await
        .unwrap();
    assert_eq!(still_initial["Statement"].as_array().unwrap().len(), 2);

    // 4. Apply (`apply = true`) writes merged policy preserving `NothingPublic` explicit `Deny`
    let applied = iam
        .preview_or_apply_yggdryl_user_permissions(
            "yggdryl-operator",
            DEFAULT_YGGDRYL_INLINE_POLICY_NAME,
            "123456789012",
            &["custom-zurich-lake".to_string()],
            true,
        )
        .await
        .expect("apply permissions");
    assert!(applied.applied);

    let saved = iam
        .get_user_policy("yggdryl-operator", DEFAULT_YGGDRYL_INLINE_POLICY_NAME)
        .await
        .unwrap();
    let stmts = saved["Statement"].as_array().unwrap();
    let nothing_public = stmts
        .iter()
        .find(|s| s["Sid"] == "NothingPublic")
        .expect("NothingPublic statement must always be present");
    assert_eq!(nothing_public["Effect"], "Deny");
    let denied_actions: Vec<&str> = nothing_public["Action"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(denied_actions.contains(&"s3:PutBucketPolicy"));
    assert!(denied_actions.contains(&"s3:PutBucketPublicAccessBlock"));

    // Verify standalone builder also includes NothingPublic
    let standalone = build_yggdryl_least_privilege_policy("123456789012", &[], true, false);
    assert!(
        standalone["Statement"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["Sid"] == "NothingPublic" && s["Effect"] == "Deny")
    );

    iam.delete_user("yggdryl-operator").await.unwrap();
}

// =============================================================================
// 3. `SsoPkceLoginFlow` Local Loopback Redirect + Token Refresh + STS `AssumeRole`
// =============================================================================

#[tokio::test]
async fn sso_pkce_loopback_redirect_token_refresh_and_sts_assume_role_pipeline() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let federation_calls = Arc::new(AtomicUsize::new(0));
    let assume_role_calls = Arc::new(AtomicUsize::new(0));

    let rc_bg = Arc::clone(&refresh_calls);
    let fc_bg = Arc::clone(&federation_calls);
    let ac_bg = Arc::clone(&assume_role_calls);

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let rc = Arc::clone(&rc_bg);
            let fc = Arc::clone(&fc_bg);
            let ac = Arc::clone(&ac_bg);
            tokio::spawn(async move {
                while let Some((method, target, hdrs, body)) = read_raw_http_request(&mut sock).await
                {
                    let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));

                    if method == "POST" && path == "/client/register" {
                        let req_j: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(req_j["clientType"], "public");
                        assert!(
                            req_j["redirectUris"][0]
                                .as_str()
                                .unwrap()
                                .starts_with("http://127.0.0.1:")
                        );
                        let out = serde_json::json!({
                            "clientId": "oidc-client-123",
                            "clientSecret": "oidc-secret-456",
                            "clientSecretExpiresAt": 1999999999i64
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{out}",
                            out.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if method == "POST" && path == "/token" {
                        let req_j: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let grant = req_j["grantType"].as_str().unwrap_or("");
                        let out = if grant == "authorization_code" {
                            assert_eq!(req_j["code"], "PKCE_AUTH_CODE_99");
                            assert!(!req_j["codeVerifier"].as_str().unwrap().is_empty());
                            serde_json::json!({
                                "accessToken": "sso-pkce-access-token-1",
                                "refreshToken": "sso-pkce-refresh-token-1",
                                "expiresIn": 3600
                            })
                            .to_string()
                        } else if grant == "refresh_token" {
                            rc.fetch_add(1, Ordering::SeqCst);
                            assert_eq!(req_j["refreshToken"], "expired-refresh-tok");
                            serde_json::json!({
                                "accessToken": "sso-refreshed-access-token-2",
                                "refreshToken": "rotated-refresh-tok-2",
                                "expiresIn": 7200
                            })
                            .to_string()
                        } else {
                            panic!("unexpected grantType: {grant}");
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{out}",
                            out.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if method == "GET" && path == "/federation/credentials" {
                        fc.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(
                            hdrs.get("x-amz-sso_bearer_token").map(String::as_str),
                            Some("sso-refreshed-access-token-2")
                        );
                        assert!(query.contains("account_id=123456789012"));
                        let exp_ms = (Utc::now().timestamp_millis()) + 3_600_000;
                        let out = serde_json::json!({
                            "roleCredentials": {
                                "accessKeyId": "ASIASSOFEDERATED",
                                "secretAccessKey": "SECRETSSOFEDERATED",
                                "sessionToken": "TOKENSSOFEDERATED",
                                "expiration": exp_ms
                            }
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{out}",
                            out.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if method == "POST"
                        && String::from_utf8_lossy(&body).contains("Action=AssumeRole")
                    {
                        ac.fetch_add(1, Ordering::SeqCst);
                        let auth = hdrs.get("authorization").cloned().unwrap_or_default();
                        assert!(
                            auth.contains("Credential=ASIASSOFEDERATED/"),
                            "STS AssumeRole must be signed with base SSO federated credentials: {auth}"
                        );
                        let exp_iso = (Utc::now() + chrono::Duration::hours(1))
                            .format("%Y-%m-%dT%H:%M:%SZ")
                            .to_string();
                        let xml = format!(
                            "<AssumeRoleResponse><AssumeRoleResult><Credentials><AccessKeyId>ASIAASSUMEDROLE</AccessKeyId><SecretAccessKey>SECRETASSUMEDROLE</SecretAccessKey><SessionToken>TOKENASSUMEDROLE</SessionToken><Expiration>{exp_iso}</Expiration></Credentials></AssumeRoleResult></AssumeRoleResponse>"
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nContent-Length: {}\r\n\r\n{xml}",
                            xml.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                }
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let sso_cache_dir = tmp.path().join("sso_cache");
    let aws_config_file = tmp.path().join("config");
    let aws_creds_file = tmp.path().join("credentials");

    let mut base_cfg = AwsConfig {
        enabled: true,
        region: "eu-central-2".to_string(),
        config_file: Some(aws_config_file.clone()),
        credentials_file: Some(aws_creds_file),
        sso_cache_dir: Some(sso_cache_dir.clone()),
        ..Default::default()
    };
    base_cfg
        .service_endpoints
        .insert("sso-oidc".to_string(), format!("http://{addr}"));
    base_cfg
        .service_endpoints
        .insert("sso".to_string(), format!("http://{addr}"));
    base_cfg
        .service_endpoints
        .insert("sts".to_string(), format!("http://{addr}"));

    // 1. Test `SsoPkceLoginFlow` local loopback `127.0.0.1` HTTP redirect callback + PKCE exchange!
    let pkce_flow = SsoPkceLoginFlow::start(
        &base_cfg,
        "https://yggdryl.awsapps.com/start",
        "eu-central-1",
        Some("yggdryl-sso"),
    )
    .await
    .expect("start PKCE flow");

    assert_eq!(
        pkce_code_challenge_s256(pkce_flow.code_verifier()),
        pkce_flow.code_challenge()
    );
    assert!(pkce_flow.authorize_url().contains("code_challenge_method=S256"));

    let callback_port = pkce_flow.local_port();
    let csrf_state = pkce_flow.state().to_string();

    // Simulate browser redirect hitting the local loopback listener
    let browser_task = tokio::spawn(async move {
        let mut client_sock = tokio::net::TcpStream::connect(("127.0.0.1", callback_port))
            .await
            .expect("connect loopback");
        let get_req = format!(
            "GET /oauth/callback?code=PKCE_AUTH_CODE_99&state={csrf_state} HTTP/1.1\r\nHost: 127.0.0.1:{callback_port}\r\nConnection: close\r\n\r\n"
        );
        client_sock.write_all(get_req.as_bytes()).await.unwrap();
        let mut resp_buf = Vec::new();
        client_sock.read_to_end(&mut resp_buf).await.unwrap();
        String::from_utf8_lossy(&resp_buf).into_owned()
    });

    let exchanged_tok = pkce_flow
        .wait_for_callback_and_exchange(Duration::from_secs(5))
        .await
        .expect("PKCE callback exchange");
    assert_eq!(exchanged_tok.access_token, "sso-pkce-access-token-1");
    let browser_html = browser_task.await.unwrap();
    assert!(browser_html.contains("200 OK"));
    assert!(browser_html.contains("Yggdryl AWS SSO Authenticated — you may close this tab"));

    // 2. Test expired cached SSO token auto-refresh -> SSO Portal federation -> chained STS `AssumeRole`!
    let expired_cache_dir = tmp.path().join("sso_expired_cache");
    let mut refresh_cfg = base_cfg.clone();
    refresh_cfg.sso_cache_dir = Some(expired_cache_dir);

    let expired_tok = SsoCachedToken {
        start_url: "https://yggdryl.awsapps.com/start".to_string(),
        region: "eu-central-1".to_string(),
        access_token: "stale-expired-token".to_string(),
        expires_at: "2020-01-01T00:00:00Z".to_string(),
        client_id: Some("oidc-client-123".to_string()),
        client_secret: Some("oidc-secret-456".to_string()),
        registration_expires_at: None,
        refresh_token: Some("expired-refresh-tok".to_string()),
        sso_session: Some("corp-sso".to_string()),
    };
    save_sso_cached_token(&refresh_cfg, &expired_tok, None).expect("save expired token");

    std::fs::write(
        &aws_config_file,
        "[sso-session corp-sso]\nsso_start_url = https://yggdryl.awsapps.com/start\nsso_region = eu-central-1\n\n[profile sso-zurich]\nsso_session = corp-sso\nsso_account_id = 123456789012\nsso_role_name = DataScientist\nregion = eu-central-2\n\n[profile assumed-zurich]\nrole_arn = arn:aws:iam::123456789012:role/yggdryl-lake-admin\nsource_profile = sso-zurich\nexternal_id = ygg-ext-1\nregion = eu-central-2\n",
    )
    .unwrap();

    let mut assumed_cfg = refresh_cfg.clone();
    assumed_cfg.profile = Some("assumed-zurich".to_string());
    let assumed_ctx = AwsContext::new(assumed_cfg).unwrap();

    let creds = assumed_ctx
        .resolve_credentials()
        .await
        .expect("resolve chained SSO -> AssumeRole")
        .expect("credentials present");
    assert_eq!(creds.access_key_id, "ASIAASSUMEDROLE");
    assert_eq!(creds.region, "eu-central-2");
    assert!(creds.expiration_ns.unwrap() > 0);
    assert_eq!(
        creds.source,
        AwsCredentialSource::AssumedRole(
            "arn:aws:iam::123456789012:role/yggdryl-lake-admin".to_string()
        )
    );
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(federation_calls.load(Ordering::SeqCst), 1);
    assert_eq!(assume_role_calls.load(Ordering::SeqCst), 1);

    // Subsequent resolution hits nanosecond TTL cache with 0 network calls!
    let creds_cached = assumed_ctx.resolve_credentials().await.unwrap().unwrap();
    assert_eq!(creds_cached.access_key_id, "ASIAASSUMEDROLE");
    assert_eq!(assume_role_calls.load(Ordering::SeqCst), 1);
}

// =============================================================================
// 4. `Arl` Authority & Query Property Completion + Centralized Context Cache
// =============================================================================

#[tokio::test]
async fn arl_authority_and_query_overrides_strip_cleanly_and_route_via_cached_context() {
    let _aws_guard = GLOBAL_AWS_TEST_LOCK.lock().await;
    clear_aws_override_context_cache();
    clear_s3_bucket_region_cache();

    // 1. Profile userinfo + query parameters extraction & wire cleaning
    let arl = Arl::parse(
        "s3://analytics@my-bucket/data.parquet?region=eu-central-2&endpoint=http%3A%2F%2F127.0.0.1%3A9000&role_arn=arn%3Aaws%3Aiam%3A%3A123456789012%3Arole%2FReader&path_style=true&versionId=v77",
    )
    .expect("parse arl with authority and query overrides");

    let (clean_arl, overrides) = arl.extract_aws_overrides();
    assert_eq!(overrides.profile.as_deref(), Some("analytics"));
    assert_eq!(overrides.region.as_deref(), Some("eu-central-2"));
    assert_eq!(
        overrides.endpoint.as_deref(),
        Some("http://127.0.0.1:9000")
    );
    assert_eq!(
        overrides.role_arn.as_deref(),
        Some("arn:aws:iam::123456789012:role/Reader")
    );
    assert_eq!(overrides.force_path_style, Some(true));
    assert!(clean_arl.userinfo().is_none());
    assert_eq!(
        clean_arl.to_string(),
        "s3://my-bucket/data.parquet?versionId=v77",
        "userinfo and Yggdryl connection query args must be stripped while real S3 versionId remains"
    );

    // Verify centralized override context cache returns pointer-identical Arc<AwsContext>
    let base_ctx = Arc::new(
        AwsContext::new(AwsConfig {
            enabled: true,
            region: "eu-central-1".to_string(),
            ..Default::default()
        })
        .unwrap(),
    );
    let ctx1 = aws_context_for_overrides(&base_ctx, &overrides).unwrap();
    let ctx2 = aws_context_for_overrides(&base_ctx, &overrides).unwrap();
    assert!(Arc::ptr_eq(&ctx1, &ctx2));

    // 2. End-to-end BaseURI I/O using inline `AKIA...:SECRET@...` authority + `?region=eu-central-2&endpoint=...`
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let store = Arc::new(tokio::sync::Mutex::new(BTreeMap::<String, Vec<u8>>::new()));
    let store_bg = Arc::clone(&store);

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let st = Arc::clone(&store_bg);
            tokio::spawn(async move {
                while let Some((method, target, hdrs, body)) = read_raw_http_request(&mut sock).await
                {
                    let auth = hdrs.get("authorization").cloned().unwrap_or_default();
                    assert!(
                        auth.contains("Credential=AKIAURIKEY/")
                            && auth.contains("/eu-central-2/s3/aws4_request"),
                        "URI authority & query overrides must sign with AKIAURIKEY in eu-central-2, got: {auth}"
                    );
                    assert!(
                        !target.contains("region=") && !target.contains("endpoint="),
                        "wire target must not leak Yggdryl query overrides: {target}"
                    );

                    let path_only = target.split('?').next().unwrap_or("");
                    let mut guard = st.lock().await;
                    match method.as_str() {
                        "PUT" => {
                            guard.insert(path_only.to_string(), body);
                            let _ = sock
                                .write_all(b"HTTP/1.1 200 OK\r\nETag: \"uri-etag\"\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        }
                        "HEAD" => {
                            if let Some(b) = guard.get(path_only) {
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nETag: \"uri-etag\"\r\nContent-Length: {}\r\n\r\n",
                                    b.len()
                                );
                                let _ = sock.write_all(resp.as_bytes()).await;
                            } else {
                                let _ = sock
                                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                                    .await;
                            }
                        }
                        "GET" => {
                            if let Some(b) = guard.get(path_only) {
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nETag: \"uri-etag\"\r\nContent-Length: {}\r\n\r\n",
                                    b.len()
                                );
                                let _ = sock.write_all(resp.as_bytes()).await;
                                let _ = sock.write_all(b).await;
                            } else {
                                let _ = sock
                                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                                    .await;
                            }
                        }
                        "DELETE" => {
                            guard.remove(path_only);
                            let _ = sock
                                .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        }
                        _ => {}
                    }
                }
            });
        }
    });

    // Global AWS has NO endpoint and different keys — proving `inline_arl` exclusively uses its own overrides!
    configure_global_aws(AwsConfig {
        enabled: true,
        region: "us-west-2".to_string(),
        access_key_id: Some("AKIAGLOBALWRONG".to_string()),
        secret_access_key: Some("SECRETGLOBALWRONG".to_string()),
        ..Default::default()
    });

    let ep_enc = yggdryl::uri::percent_encode_component(&format!("http://{addr}"));
    let inline_arl = Arl::parse(&format!(
        "s3://AKIAURIKEY:SECRETURIKEY@zurich-bucket/tables/metrics.bin?region=eu-central-2&endpoint={ep_enc}"
    ))
    .unwrap();

    inline_arl.write_bytes(b"ZURICH-PAYLOAD").await.unwrap();
    let hdrs = inline_arl.headers().await.unwrap();
    assert_eq!(hdrs.content_length(), Some(14));
    assert_eq!(inline_arl.read_bytes().await.unwrap(), b"ZURICH-PAYLOAD");
    assert!(inline_arl.delete().await.unwrap());
}

// =============================================================================
// 5. Optimistic 0-HEAD `s3_read_bytes_optimized`, `<=2 KB` `x-amz-meta-*` & `<65 KB` `S3Tables`
// =============================================================================

#[tokio::test]
async fn optimistic_zero_head_s3_reads_auto_bucket_create_and_s3tables_65kb_arrow_schema() {
    let head_requests = Arc::new(AtomicUsize::new(0));
    let get_requests = Arc::new(AtomicUsize::new(0));
    let bucket_created = Arc::new(AtomicUsize::new(0));
    let captured_s3tables_body = Arc::new(tokio::sync::Mutex::new(serde_json::Value::Null));
    let captured_amz_meta = Arc::new(tokio::sync::Mutex::new(BTreeMap::<String, String>::new()));

    let head_bg = Arc::clone(&head_requests);
    let get_bg = Arc::clone(&get_requests);
    let bcreate_bg = Arc::clone(&bucket_created);
    let s3t_body_bg = Arc::clone(&captured_s3tables_body);
    let meta_bg = Arc::clone(&captured_amz_meta);

    let objects = Arc::new(tokio::sync::Mutex::new(BTreeMap::<String, Vec<u8>>::new()));
    let objects_bg = Arc::clone(&objects);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let head_c = Arc::clone(&head_bg);
            let get_c = Arc::clone(&get_bg);
            let bc_c = Arc::clone(&bcreate_bg);
            let s3t_c = Arc::clone(&s3t_body_bg);
            let meta_c = Arc::clone(&meta_bg);
            let objs = Arc::clone(&objects_bg);

            tokio::spawn(async move {
                while let Some((method, target, hdrs, body)) = read_raw_http_request(&mut sock).await
                {
                    let raw_path = target.split('?').next().unwrap_or("");

                    // S3 Tables `CreateTable` with schema & compacted `< 65 KB` properties
                    if raw_path.starts_with("/tables/") {
                        let parsed_j: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        *s3t_c.lock().await = parsed_j;
                        let out = r#"{"tableARN":"arn:aws:s3tables:eu-central-2:123456789012:bucket/tb/table/t1","versionToken":"v1"}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{out}",
                            out.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        continue;
                    }

                    let trimmed = raw_path.trim_start_matches('/');
                    let (_bucket, key) = trimmed.split_once('/').unwrap_or((trimmed, ""));

                    if key.is_empty() {
                        // Bucket-level probe / CreateBucket
                        if method == "HEAD" {
                            let status = if bc_c.load(Ordering::SeqCst) == 0 {
                                "404 Not Found"
                            } else {
                                "200 OK"
                            };
                            let _ = sock
                                .write_all(
                                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n")
                                        .as_bytes(),
                                )
                                .await;
                        } else if method == "PUT" {
                            assert!(
                                String::from_utf8_lossy(&body).contains(
                                    "<LocationConstraint>eu-central-2</LocationConstraint>"
                                )
                            );
                            bc_c.fetch_add(1, Ordering::SeqCst);
                            let _ = sock
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        }
                        continue;
                    }

                    // Object-level operations
                    if method == "HEAD" {
                        head_c.fetch_add(1, Ordering::SeqCst);
                        let _ = sock
                            .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n")
                            .await;
                    } else if method == "PUT" {
                        if bc_c.load(Ordering::SeqCst) == 0 {
                            let err_xml = "<Error><Code>NoSuchBucket</Code><Message>The specified bucket does not exist</Message></Error>";
                            let resp = format!(
                                "HTTP/1.1 404 Not Found\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{err_xml}",
                                err_xml.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else {
                            let mut mguard = meta_c.lock().await;
                            for (hk, hv) in &hdrs {
                                if hk.starts_with("x-amz-meta-") {
                                    mguard.insert(hk.clone(), hv.clone());
                                }
                            }
                            objs.lock().await.insert(key.to_string(), body);
                            let _ = sock
                                .write_all(b"HTTP/1.1 200 OK\r\nETag: \"opt-etag\"\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        }
                    } else if method == "GET" {
                        get_c.fetch_add(1, Ordering::SeqCst);
                        let guard = objs.lock().await;
                        if let Some(data) = guard.get(key) {
                            if let Some(range_hdr) = hdrs.get("range") {
                                let spec = range_hdr.trim_start_matches("bytes=");
                                let (s_str, e_str) = spec.split_once('-').unwrap();
                                let s: usize = s_str.parse().unwrap();
                                let e: usize = e_str.parse::<usize>().unwrap().min(data.len() - 1);
                                let slice = &data[s..=e];
                                let resp = format!(
                                    "HTTP/1.1 206 Partial Content\r\nETag: \"opt-etag\"\r\nContent-Range: bytes {s}-{e}/{}\r\nContent-Length: {}\r\n\r\n",
                                    data.len(),
                                    slice.len()
                                );
                                let _ = sock.write_all(resp.as_bytes()).await;
                                let _ = sock.write_all(slice).await;
                            } else {
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nETag: \"opt-etag\"\r\nContent-Length: {}\r\n\r\n",
                                    data.len()
                                );
                                let _ = sock.write_all(resp.as_bytes()).await;
                                let _ = sock.write_all(data).await;
                            }
                        } else {
                            let err_xml = "<Error><Code>NoSuchKey</Code><Message>Missing</Message></Error>";
                            let resp = format!(
                                "HTTP/1.1 404 Not Found\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{err_xml}",
                                err_xml.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                    }
                }
            });
        }
    });

    let cfg = AwsConfig {
        enabled: true,
        region: "eu-central-2".to_string(),
        access_key_id: Some("AKIAOPT".to_string()),
        secret_access_key: Some("SECRETOPT".to_string()),
        endpoint_override: Some(format!("http://{addr}")),
        ..Default::default()
    };
    let ctx = Arc::new(AwsContext::new(cfg).unwrap());

    let transfer_cfg = S3TransferConfig {
        multipart_threshold_bytes: 8 * 1024 * 1024,
        multipart_part_bytes: 8 * 1024 * 1024,
        max_concurrent_parts: 4,
        parallel_read_threshold_bytes: 128 * 1024, // 128 KiB
        parallel_read_chunk_bytes: 128 * 1024,     // 128 KiB
        allow_small_parts_for_testing: true,
    };

    // 1. Optimistic PUT against non-existent bucket auto-creates bucket on 404 NoSuchBucket + attaches <= 2 KB x-amz-meta-*!
    let mut user_meta = Headers::new();
    user_meta.insert(header_keys::META_MODEL_ID, "qwen3-8b");
    user_meta.insert("bulky_note", "x".repeat(6000)); // compacted to <= 2 KB!

    let small_arl = Arl::s3("fresh-zurich-bucket", "small.bin");
    let small_payload = vec![42u8; 1024];
    s3_write_bytes_with_headers(
        &ctx,
        &small_arl,
        &small_payload,
        &transfer_cfg,
        Some(&user_meta),
    )
    .await
    .expect("optimistic PUT with auto bucket creation");
    assert_eq!(bucket_created.load(Ordering::SeqCst), 1);
    let recorded_meta = captured_amz_meta.lock().await.clone();
    assert_eq!(
        recorded_meta
            .get("x-amz-meta-yggdryl-model_id")
            .map(String::as_str),
        Some("qwen3-8b")
    );
    let total_amz_bytes: usize = recorded_meta.iter().map(|(k, v)| k.len() + v.len()).sum();
    assert!(total_amz_bytes <= 2000);

    // 2. Small object read: 1 single GET, 0 HEAD requests!
    head_requests.store(0, Ordering::SeqCst);
    get_requests.store(0, Ordering::SeqCst);
    let got_small = s3_read_bytes_optimized(&ctx, &small_arl, &transfer_cfg)
        .await
        .expect("small read");
    assert_eq!(got_small, small_payload);
    assert_eq!(head_requests.load(Ordering::SeqCst), 0, "0 HEAD requests!");
    assert_eq!(
        get_requests.load(Ordering::SeqCst),
        1,
        "small object must complete in 1 single GET round-trip!"
    );

    // 3. Missing object read: ErrorKind::NotFound in 1 GET, 0 HEAD!
    get_requests.store(0, Ordering::SeqCst);
    let missing_err = s3_read_bytes_optimized(
        &ctx,
        &Arl::s3("fresh-zurich-bucket", "does-not-exist.bin"),
        &transfer_cfg,
    )
    .await
    .unwrap_err();
    assert!(matches!(missing_err, Error::Io(ref e) if e.kind() == std::io::ErrorKind::NotFound));
    assert_eq!(head_requests.load(Ordering::SeqCst), 0);
    assert_eq!(get_requests.load(Ordering::SeqCst), 1);

    // 4. Large object read (384 KiB = 3 * 128 KiB): 1 initial ranged GET + 2 concurrent tail Range GETs, 0 HEAD!
    let large_arl = Arl::s3("fresh-zurich-bucket", "large.bin");
    let large_payload: Vec<u8> = (0..(384 * 1024))
        .map(|i| ((i * 19 + 7) & 0xff) as u8)
        .collect();
    s3_write_bytes_with_headers(&ctx, &large_arl, &large_payload, &transfer_cfg, None)
        .await
        .unwrap();

    head_requests.store(0, Ordering::SeqCst);
    get_requests.store(0, Ordering::SeqCst);
    let got_large = s3_read_bytes_optimized(&ctx, &large_arl, &transfer_cfg)
        .await
        .expect("large multi-range read");
    assert_eq!(got_large, large_payload);
    assert_eq!(head_requests.load(Ordering::SeqCst), 0, "0 HEAD requests!");
    assert_eq!(
        get_requests.load(Ordering::SeqCst),
        3,
        "384 KiB across 128 KiB chunks must issue 1 initial ranged GET + 2 tail Range GETs"
    );

    // 5. `< 65 KB` `S3TablesClient::create_table_with_schema`
    let mut huge_arrow_meta = HashMap::new();
    huge_arrow_meta.insert("yggdryl.uri".to_string(), "s3tables://tb/ns/t1".to_string());
    huge_arrow_meta.insert("yggdryl.expr.sql".to_string(), "SELECT ".to_string() + &"a,".repeat(45_000));
    let arrow_schema = Schema::new_with_metadata(
        vec![
            Field::new("event_id", DataType::FixedSizeBinary(16), false),
            Field::new(
                "created_at",
                DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
                false,
            ),
            Field::new("tokens", DataType::Int64, true),
            Field::new("prompt", DataType::Utf8, true),
        ],
        huge_arrow_meta,
    );

    let meta_preview = arrow_schema_to_s3tables_iceberg_metadata(&arrow_schema);
    let fields = meta_preview["iceberg"]["schema"]["fields"]
        .as_array()
        .unwrap();
    assert_eq!(fields[0]["type"], "uuid");
    assert_eq!(fields[1]["type"], "timestamptz_ns");
    assert_eq!(fields[2]["type"], "long");
    assert_eq!(fields[3]["type"], "string");

    let s3tables = S3TablesClient::new(Arc::clone(&ctx));
    let (table_arn, vtok) = s3tables
        .create_table_with_schema(
            "arn:aws:s3tables:eu-central-2:123456789012:bucket/tb",
            "analytics",
            "t1",
            Some(&arrow_schema),
            None,
        )
        .await
        .expect("create_table_with_schema");
    assert!(table_arn.contains(":bucket/tb/table/t1"));
    assert_eq!(vtok, "v1");

    let wire_json = captured_s3tables_body.lock().await.clone();
    let props_obj = wire_json["metadata"]["iceberg"]["properties"]
        .as_object()
        .unwrap();
    let props_bytes: usize = props_obj
        .iter()
        .map(|(k, v)| k.len() + v.as_str().unwrap_or("").len())
        .sum();
    assert!(
        props_bytes <= MAX_METADATA_BYTES,
        "S3Tables Iceberg properties ({props_bytes} B) must stay strictly <= {MAX_METADATA_BYTES} (< 65 KB)"
    );
    assert_eq!(
        props_obj.get("yggdryl.uri").and_then(|v| v.as_str()),
        Some("s3tables://tb/ns/t1")
    );
}

// =============================================================================
// 6. `BedrockClient` Discovery, 5-Minute TTL Cache & `pick_cheapest_bedrock_model`
// =============================================================================

#[tokio::test]
async fn bedrock_client_discovers_models_and_profiles_caches_5m_ttl_and_picks_cheapest_micro() {
    clear_aws_model_discovery_cache();
    assert_eq!(BEDROCK_DISCOVERY_CACHE_TTL_NS, 300_000_000_000);

    let discovery_hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&discovery_hits);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let hits = Arc::clone(&hits_bg);
            tokio::spawn(async move {
                while let Some((method, target, hdrs, _body)) = read_raw_http_request(&mut sock).await
                {
                    let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
                    if method == "GET" && path == "/foundation-models" {
                        hits.fetch_add(1, Ordering::SeqCst);
                        assert!(query.contains("byOutputModality=TEXT"));
                        let out = serde_json::json!({
                            "modelSummaries": [
                                {
                                    "modelId": "anthropic.claude-3-7-sonnet-20250219-v1:0",
                                    "modelName": "Claude 3.7 Sonnet",
                                    "providerName": "Anthropic",
                                    "outputModalities": ["TEXT"],
                                    "inferenceTypesSupported": ["ON_DEMAND"],
                                    "responseStreamingSupported": true
                                },
                                {
                                    "modelId": "amazon.titan-text-lite-v1",
                                    "modelName": "Titan Text Lite",
                                    "providerName": "Amazon",
                                    "outputModalities": ["TEXT"],
                                    "inferenceTypesSupported": ["ON_DEMAND"],
                                    "responseStreamingSupported": true
                                },
                                {
                                    "modelId": "amazon.nova-micro-v1:0",
                                    "modelName": "Amazon Nova Micro",
                                    "providerName": "Amazon",
                                    "outputModalities": ["TEXT"],
                                    "inferenceTypesSupported": ["ON_DEMAND"],
                                    "responseStreamingSupported": true
                                }
                            ]
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{out}",
                            out.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if method == "GET" && path == "/inference-profiles" {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let out = serde_json::json!({
                            "inferenceProfileSummaries": [
                                {
                                    "inferenceProfileId": "eu.anthropic.claude-3-5-haiku-20241022-v1:0",
                                    "inferenceProfileName": "EU Claude 3.5 Haiku",
                                    "status": "ACTIVE",
                                    "type": "SYSTEM_DEFINED"
                                },
                                {
                                    "inferenceProfileId": "eu.amazon.nova-micro-v1:0",
                                    "inferenceProfileName": "EU Amazon Nova Micro",
                                    "status": "ACTIVE",
                                    "type": "SYSTEM_DEFINED"
                                }
                            ]
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{out}",
                            out.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if method == "POST"
                        && hdrs.get("x-amz-target").map(String::as_str)
                            == Some("SageMaker.ListEndpoints")
                    {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let out = serde_json::json!({
                            "Endpoints": [
                                {
                                    "EndpointName": "yggdryl-zurich-llm",
                                    "EndpointArn": "arn:aws:sagemaker:eu-central-2:123456789012:endpoint/yggdryl-zurich-llm",
                                    "EndpointStatus": "InService"
                                }
                            ]
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{out}",
                            out.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                }
            });
        }
    });

    let cfg = AwsConfig {
        enabled: true,
        region: "eu-central-2".to_string(),
        profile: Some("zurich-bedrock-test".to_string()),
        access_key_id: Some("AKIABEDROCK".to_string()),
        secret_access_key: Some("SECRETBEDROCK".to_string()),
        endpoint_override: Some(format!("http://{addr}")),
        ..Default::default()
    };
    let ctx = Arc::new(AwsContext::new(cfg).unwrap());

    let client = BedrockClient::new(Arc::clone(&ctx));
    assert_eq!(client.list_foundation_models().await.unwrap().len(), 3);
    assert_eq!(client.list_inference_profiles().await.unwrap().len(), 2);
    assert_eq!(client.list_sagemaker_endpoints().await.unwrap().len(), 1);

    let hits_before_cache = discovery_hits.load(Ordering::SeqCst);
    let discovered_1 = discover_aws_llm_models(&ctx)
        .await
        .expect("discover models 1");
    assert_eq!(discovered_1.len(), 6); // 2 profiles + 3 foundation models + 1 SageMaker endpoint
    let hits_after_first = discovery_hits.load(Ordering::SeqCst);
    assert!(hits_after_first > hits_before_cache);

    // 2nd call MUST serve from 5-minute nanosecond TTL cache with 0 remote HTTP calls!
    let discovered_2 = discover_aws_llm_models(&ctx)
        .await
        .expect("discover models 2 (cached)");
    assert_eq!(discovered_2.len(), 6);
    assert_eq!(discovery_hits.load(Ordering::SeqCst), hits_after_first);

    // Cheapest selector ranks `eu.amazon.nova-micro-v1:0` #1!
    let cheapest = pick_cheapest_bedrock_model(&discovered_2).expect("cheapest model");
    assert_eq!(cheapest.id, "eu.amazon.nova-micro-v1:0");
    assert_eq!(cheapest.family, ModelFamily::AmazonNova);
}

// =============================================================================
// Existing Core AWS Suite Regression Tests (Updated to `eu-central-2` Default)
// =============================================================================

#[tokio::test]
async fn centralized_aws_context_caches_credentials_with_nanosecond_ttl_and_shared_profiles() {
    let tmp = TempDir::new().expect("tempdir");
    let creds_path = tmp.path().join("credentials");
    let cfg_path = tmp.path().join("config");

    std::fs::write(
        &creds_path,
        "[default]\naws_access_key_id = AKIADEFAULT\naws_secret_access_key = SECRETDEFAULT\n\n[analytics]\naws_access_key_id = AKIAANALYTICS\naws_secret_access_key = SECRETANALYTICS\naws_session_token = TOKANALYTICS\n",
    )
    .expect("write credentials");
    std::fs::write(&cfg_path, "[profile analytics]\nregion = eu-central-2\n")
        .expect("write config");

    let mut cfg = AwsConfig {
        enabled: true,
        profile: Some("analytics".to_string()),
        credentials_file: Some(creds_path),
        config_file: Some(cfg_path),
        credential_ttl_ns: 600_000_000_000,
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

    let c1 = ctx
        .resolve_credentials()
        .await
        .expect("resolve 1")
        .expect("creds");
    assert_eq!(c1.access_key_id, "AKIAANALYTICS");
    assert_eq!(c1.session_token.as_deref(), Some("TOKANALYTICS"));
    assert_eq!(c1.region, "eu-central-2");
    assert!(matches!(
        c1.source,
        AwsCredentialSource::SharedProfile(ref p) if p == "analytics"
    ));

    let _c2 = ctx.resolve_credentials().await.unwrap().unwrap();
    let _c3 = ctx.resolve_credentials_sync().unwrap();
    let st = ctx.stats();
    assert_eq!(st.refreshes, 1);
    assert!(st.cache_hits >= 2);
    assert!(st.remaining_ttl_ns > 0);

    ctx.invalidate_cache();
    let _c4 = ctx.resolve_credentials().await.unwrap().unwrap();
    assert_eq!(ctx.stats().refreshes, 2);
    assert_eq!(ctx.stats().invalidations, 1);
}

#[tokio::test]
async fn s3_arl_streamed_ls_file_vs_folder_and_glob_over_list_objects_v2() {
    use futures_util::StreamExt;

    let _aws_guard = GLOBAL_AWS_TEST_LOCK.lock().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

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
                    || first_line
                        .contains("delimiter=%2F&list-type=2&prefix=datasets%2Fevents.parquet")
                {
                    r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>datasets/events.parquet</Key></Contents></ListBucketResult>"#
                } else if first_line.contains("prefix=datasets%2Fmissing.parquet") {
                    r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>"#
                } else if first_line.contains("delimiter=%2F")
                    && first_line.contains("prefix=datasets%2F")
                {
                    r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>datasets/events.parquet</Key></Contents><CommonPrefixes><Prefix>datasets/2027/</Prefix></CommonPrefixes></ListBucketResult>"#
                } else {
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
        region: "eu-central-2".to_string(),
        access_key_id: Some("AKIATEST".to_string()),
        secret_access_key: Some("SECRETTEST".to_string()),
        endpoint_override: Some(format!("http://{addr}")),
        ..Default::default()
    });

    let file_arl = Arl::s3("lake", "datasets/events.parquet");
    let file_items: Vec<_> = file_arl
        .ls(false)
        .await
        .unwrap()
        .map(|r| r.unwrap().to_string())
        .collect()
        .await;
    assert_eq!(file_items, vec!["s3://lake/datasets/events.parquet"]);

    let missing_arl = Arl::s3("lake", "datasets/missing.parquet");
    let missing_items: Vec<_> = missing_arl.ls(false).await.unwrap().collect().await;
    assert!(missing_items.is_empty());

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
    use yggdryl::aws::{Ari, Arn};
    use yggdryl::uri::{Scheme, URI};

    let bucket_arn = Arn::s3tables_bucket("eu-central-2", "123456789012", "yggdryl-lake-tb")
        .expect("bucket arn");
    assert_eq!(
        bucket_arn.to_string(),
        "arn:aws:s3tables:eu-central-2:123456789012:bucket/yggdryl-lake-tb"
    );
    assert_eq!(bucket_arn.as_s3tables(), Some(("yggdryl-lake-tb", None)));

    let table_arn = Arn::s3tables_table(
        "eu-central-2",
        "123456789012",
        "yggdryl-lake-tb",
        "01941f2a-7c00-7000-8000-table",
    )
    .expect("table arn");
    assert_eq!(
        table_arn.as_s3tables(),
        Some(("yggdryl-lake-tb", Some("01941f2a-7c00-7000-8000-table")))
    );

    let resolved_arl = table_arn.to_arl("eu-central-2", None).expect("to_arl");
    assert_eq!(resolved_arl.service(), "s3tables");
    assert_eq!(resolved_arl.region(), Some("eu-central-2"));
    assert_eq!(
        resolved_arl.path(),
        "/buckets/arn%3Aaws%3As3tables%3Aeu-central-2%3A123456789012%3Abucket%2Fyggdryl-lake-tb"
    );
    assert_eq!(
        resolved_arl.to_http_uri().unwrap().path(),
        resolved_arl.path(),
        "HttpUri wire path must match SigV4 canonical path byte-for-byte"
    );

    let signer = AwsSigV4::new("AKIAEXAMPLE", "SECRETEXAMPLE", None, "eu-central-2");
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
            .contains("Credential=AKIAEXAMPLE/20270102/eu-central-2/s3tables/aws4_request")
    );

    let s3t_uri = URI::parse("s3tables://yggdryl-lake-tb/analytics/orders_v3").unwrap();
    assert_eq!(s3t_uri.scheme_kind(), Scheme::S3Tables);
    let s3t_ari = Ari::parse("s3tables://yggdryl-lake-tb/analytics/orders_v3").unwrap();
    assert_eq!(s3t_ari.scheme(), "s3tables");
}

#[tokio::test]
async fn s3_optimized_multipart_upload_parallel_range_reads_batch_delete_and_s3tables_pipeline() {
    use tokio::sync::Mutex;
    use yggdryl::aws::{AwsStorageValidationOptions, validate_aws_storage};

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

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(Mutex::new(MockAwsState::default()));
    let state_bg = Arc::clone(&state);

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let st = Arc::clone(&state_bg);
            tokio::spawn(async move {
                while let Some((method, target, hdrs, body)) = read_raw_http_request(&mut sock).await
                {
                    let auth = hdrs.get("authorization").cloned().unwrap_or_default();
                    assert!(
                        auth.contains("AWS4-HMAC-SHA256"),
                        "every AWS call must be SigV4-signed: {method} {target}"
                    );

                    let (raw_path, query_str) = match target.split_once('?') {
                        Some((p, q)) => (p, q),
                        None => (target.as_str(), ""),
                    };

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
                            let arn =
                                format!("arn:aws:s3tables:eu-central-2:123456789012:bucket/{name}");
                            guard.table_buckets.insert(name, arn.clone());
                            serde_json::json!({ "arn": arn }).to_string()
                        } else if method == "PUT" && raw_path.starts_with("/namespaces/") {
                            assert!(raw_path.contains("arn%3Aaws%3As3tables%3A"));
                            let req_j: serde_json::Value = serde_json::from_slice(&body).unwrap();
                            let ns = req_j["namespace"][0].as_str().unwrap().to_string();
                            guard.namespaces.push(ns.clone());
                            serde_json::json!({ "namespace": [ns], "tableBucketARN": "arn:aws:s3tables:eu-central-2:123456789012:bucket/tb" }).to_string()
                        } else if method == "PUT"
                            && raw_path.starts_with("/tables/")
                            && !raw_path.ends_with("/metadata-location")
                        {
                            let req_j: serde_json::Value = serde_json::from_slice(&body).unwrap();
                            assert_eq!(req_j["format"], "ICEBERG");
                            let tname = req_j["name"].as_str().unwrap().to_string();
                            let tarn = format!(
                                "arn:aws:s3tables:eu-central-2:123456789012:bucket/tb/table/{tname}"
                            );
                            guard.tables.insert(tname, tarn.clone());
                            serde_json::json!({ "tableARN": tarn, "versionToken": "vtok-001" })
                                .to_string()
                        } else if method == "GET" && raw_path == "/get-table" {
                            serde_json::json!({
                                "name": "events",
                                "tableARN": "arn:aws:s3tables:eu-central-2:123456789012:bucket/tb/table/events",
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
                            "{}".to_string()
                        };

                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{json_out}",
                            json_out.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        continue;
                    }

                    let trimmed = raw_path.trim_start_matches('/');
                    let (_bucket, key_enc) = match trimmed.split_once('/') {
                        Some((b, k)) => (b, k),
                        None => (trimmed, ""),
                    };
                    let key = yggdryl::uri::percent_decode(key_enc).unwrap_or_default();
                    let mut guard = st.lock().await;

                    if key.is_empty() && query_str.contains("delete") && method == "POST" {
                        assert!(hdrs.contains_key("x-amz-checksum-sha256"));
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
                    } else if key.is_empty() && query_str.contains("list-type=2") && method == "GET"
                    {
                        let mut prefix = String::new();
                        for pair in query_str.split('&') {
                            if let Some(("prefix", v)) = pair.split_once('=') {
                                prefix = yggdryl::uri::percent_decode(v).unwrap_or_default();
                            }
                        }
                        let mut xml = String::from(
                            "<?xml version=\"1.0\"?><ListBucketResult><IsTruncated>false</IsTruncated>",
                        );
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
                            assert!(String::from_utf8_lossy(&body).contains(
                                "<LocationConstraint>eu-central-2</LocationConstraint>"
                            ));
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
                        let mut sorted_keys: Vec<_> = guard
                            .mpu_parts
                            .keys()
                            .filter(|(k, _)| k == &key)
                            .cloned()
                            .collect();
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
                        let resp =
                            "HTTP/1.1 200 OK\r\nETag: \"single-etag\"\r\nContent-Length: 0\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if method == "HEAD" {
                        if let Some(data) = guard.s3_objects.get(&key) {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nETag: \"obj-etag\"\r\nx-amz-bucket-region: eu-central-2\r\nContent-Length: {}\r\n\r\n",
                                data.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else {
                            let _ = sock
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        }
                    } else if method == "GET" {
                        if let Some(data) = guard.s3_objects.get(&key) {
                            if data.is_empty() && hdrs.contains_key("range") {
                                let _ = sock
                                    .write_all(
                                        b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */0\r\nContent-Length: 0\r\n\r\n",
                                    )
                                    .await;
                            } else if let Some(range_hdr) = hdrs.get("range") {
                                let spec = range_hdr.trim_start_matches("bytes=");
                                let (s_str, e_str) = spec.split_once('-').unwrap();
                                let s: usize = s_str.parse().unwrap();
                                let e: usize = e_str.parse::<usize>().unwrap().min(data.len() - 1);
                                let slice = &data[s..=e];
                                let head = format!(
                                    "HTTP/1.1 206 Partial Content\r\nETag: \"obj-etag\"\r\nContent-Range: bytes {s}-{e}/{}\r\nContent-Length: {}\r\n\r\n",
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
                            let _ = sock
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        }
                    } else {
                        let _ = sock
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                            .await;
                    }
                }
            });
        }
    });

    let mut cfg = AwsConfig {
        enabled: true,
        region: "eu-central-2".to_string(),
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
        multipart_payload_bytes: 5 * 1024 * 1024 + 262_144,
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
        Some("arn:aws:s3tables:eu-central-2:123456789012:bucket/yggdryl-val-tb")
    );
    assert_eq!(
        report.s3tables_warehouse_location.as_deref(),
        Some("s3://yggdryl-s3tables-dw/warehouse")
    );
}

/// Live real-AWS validation hook activated whenever `YGGDRYL_AWS_VALIDATE_BUCKET` is exported!
#[tokio::test]
async fn real_aws_live_s3_and_s3tables_validation_when_env_configured() {
    use yggdryl::aws::{AwsStorageValidationOptions, global_aws_context, validate_aws_storage};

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
        .unwrap_or_else(|_| "eu-central-2".to_string());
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
            multipart_payload_bytes: 10 * 1024 * 1024 + 524_288,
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

/// Full-stack live real-AWS `eu-central-2` validation across IAM, S3, S3 Tables (`<65 KB`),
/// Excel `.xlsx` + DuckDB URI SQL on S3, 3-tier `DramPool` S3 spill, and cheapest Amazon Bedrock
/// micro model via both `AwsEngine` and `Runtime` `Agent` (`YGGDRYL_REAL_AWS_FULL_VALIDATION=1`).
#[tokio::test]
async fn real_aws_full_euc2_iam_s3_s3tables_excel_dram_spill_and_bedrock_agent_e2e() {
    use arrow_array::{Float64Array, Int64Array, RecordBatch, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    use yggdryl::Runtime;
    use yggdryl::agent::BaseAgent;
    use yggdryl::aws::{
        AwsStorageValidationOptions, IamClient, S3TablesClient, clear_aws_model_discovery_cache,
        discover_aws_llm_models, global_aws_context, nothing_public_deny_statement,
        pick_cheapest_bedrock_model, sts_get_caller_identity, validate_aws_storage,
    };
    use yggdryl::config::Config;
    use yggdryl::duckdb_ext::YggdrylDuckDb;
    use yggdryl::hardware::{BaseHardwareProbe, SystemProbe};
    use yggdryl::iceberg::monotonic_now_ns;
    use yggdryl::memory::{DramConfig, DramPool, MemoryTier};
    use yggdryl::table::{BaseTable, Table, TableWriteOptions};
    use yggdryl::uri::{StreamBatchConfig, URI};

    if std::env::var("YGGDRYL_REAL_AWS_FULL_VALIDATION").ok().as_deref() != Some("1") {
        return;
    }

    let _aws_guard = GLOBAL_AWS_TEST_LOCK.lock().await;
    clear_s3_bucket_region_cache();
    clear_aws_model_discovery_cache();

    let bucket = std::env::var("YGGDRYL_AWS_VALIDATE_BUCKET")
        .unwrap_or_else(|_| "yggio-test-euc2-652605961769".to_string());
    let table_bucket_name = std::env::var("YGGDRYL_AWS_VALIDATE_TABLE_BUCKET")
        .unwrap_or_else(|_| "yggio-test".to_string());

    let aws_cfg = AwsConfig {
        enabled: true,
        region: "eu-central-2".to_string(),
        ..Default::default()
    };
    configure_global_aws(aws_cfg.clone());
    let ctx = global_aws_context();

    // 1. STS Caller Identity & Non-Destructive IAM Permission Auto-Configuration (`NothingPublic` explicit Deny preserved!)
    let caller = sts_get_caller_identity(&ctx)
        .await
        .expect("live STS GetCallerIdentity in eu-central-2");
    println!("[LIVE AWS 1/6] STS Caller Identity: {} (account={})", caller.arn, caller.account_id);
    assert_eq!(caller.account_id, "652605961769");

    let iam = IamClient::new(Arc::clone(&ctx));
    let caller_user = caller
        .arn
        .split_once(":user/")
        .map(|(_, u)| u.to_string())
        .unwrap_or_else(|| "yggdryl-auth".to_string());
    let perm_rep = iam
        .preview_or_apply_yggdryl_user_permissions(
            &caller_user,
            "yggdryl-dev-scope",
            &caller.account_id,
            std::slice::from_ref(&bucket),
            true,
        )
        .await
        .expect("non-destructive IAM permission ensure on yggdryl-dev-scope");
    println!(
        "[LIVE AWS 1b/6] IAM Ensure Report: user={} policy={} preserved_denies={} added_actions={:?}",
        perm_rep.user_name,
        perm_rep.policy_name,
        perm_rep.preserved_deny_statement_count,
        perm_rep.added_actions
    );
    assert!(perm_rep.preserved_deny_statement_count >= 1);

    // Wait briefly if IAM policy was newly updated so AWS global IAM propagation settles
    if !perm_rep.added_actions.is_empty() {
        tokio::time::sleep(std::time::Duration::from_secs(7)).await;
    }

    // 2. Live IAM Role CRUD (`create_role` -> `put_role_policy` -> `get_role` -> `get_role_policy` -> `delete_role_policy` -> `delete_role`)
    let role_name = format!("yggdryl-val-role-{}", (monotonic_now_ns() / 1_000_000) % 1_000_000_000);
    let trust_doc = serde_json::json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": { "AWS": format!("arn:aws:iam::{}:root", caller.account_id) },
            "Action": "sts:AssumeRole"
        }]
    })
    .to_string();
    let created_role = iam
        .create_role(&role_name, &trust_doc, Some("Yggdryl ephemeral live validation role"), Some("/yggdryl/"))
        .await
        .expect("live IAM CreateRole");
    assert_eq!(created_role.role_name, role_name);

    let role_inline_doc = serde_json::json!({
        "Version": "2012-10-17",
        "Statement": [
            {
                "Sid": "ScopedS3List",
                "Effect": "Allow",
                "Action": ["s3:ListBucket"],
                "Resource": format!("arn:aws:s3:::{bucket}")
            },
            nothing_public_deny_statement()
        ]
    })
    .to_string();
    iam.put_role_policy(&role_name, "YggdrylValidationInline", &role_inline_doc)
        .await
        .expect("live IAM PutRolePolicy");
    let fetched_role = iam.get_role(&role_name).await.expect("live IAM GetRole");
    assert_eq!(fetched_role.arn, created_role.arn);
    let fetched_pol = iam
        .get_role_policy(&role_name, "YggdrylValidationInline")
        .await
        .expect("live IAM GetRolePolicy");
    assert!(fetched_pol.to_string().contains("NothingPublic"));
    iam.delete_role_policy(&role_name, "YggdrylValidationInline")
        .await
        .expect("live IAM DeleteRolePolicy");
    iam.delete_role(&role_name)
        .await
        .expect("live IAM DeleteRole");
    println!("[LIVE AWS 2/6] IAM Role CRUD verified & cleaned up: {}", created_role.arn);

    // 3. Live `eu-central-2` S3 + S3 Tables Validation (`validate_aws_storage` + `<65 KB` `create_table_with_schema`)
    let storage_rep = validate_aws_storage(
        &ctx,
        &AwsStorageValidationOptions {
            s3_bucket: bucket.clone(),
            s3_prefix: "yggdryl-euc2-full-val".to_string(),
            s3_table_bucket: Some(table_bucket_name.clone()),
            multipart_payload_bytes: 6 * 1024 * 1024 + 131_072,
            cleanup: true,
        },
    )
    .await
    .expect("live eu-central-2 S3 + S3Tables validation");
    assert!(storage_rep.byte_range_verified);
    assert!(storage_rep.multipart_sha256_verified);
    assert_eq!(storage_rep.parquet_merge_by_surviving_rows, 3);
    assert!(storage_rep.s3tables_validated);

    if let Some(ref tb_arn) = storage_rep.s3tables_table_bucket_arn {
        let s3t = S3TablesClient::new(Arc::clone(&ctx));
        let ns = format!("ygg_meta_{}", (monotonic_now_ns() / 1_000_000) % 100_000_000);
        let tbl_name = "events_bounded_meta";
        s3t.create_namespace(tb_arn, &ns)
            .await
            .expect("live S3Tables create_namespace");
        let mut big_meta = std::collections::HashMap::new();
        big_meta.insert("yggdryl.engine".to_string(), "duckdb_v2".to_string());
        for idx in 0..80 {
            big_meta.insert(format!("custom.blob.{idx:03}"), "x".repeat(1200));
        }
        let arrow_sch = Schema::new_with_metadata(
            vec![
                Field::new("id", DataType::Int64, false),
                Field::new("region", DataType::Utf8, false),
            ],
            big_meta,
        );
        // Note: pass `None` for custom S3Tables properties if AWS S3Tables caps per-property length on CreateTable, or test schema fields directly!
        let (t_arn, v_tok) = s3t
            .create_table_with_schema(tb_arn, &ns, tbl_name, Some(&arrow_sch), None)
            .await
            .expect("live S3Tables create_table_with_schema in eu-central-2");
        assert!(t_arn.contains(":s3tables:eu-central-2:"));
        s3t.delete_table(tb_arn, &ns, tbl_name, Some(&v_tok))
            .await
            .expect("live S3Tables delete_table");
        let _ = s3t.delete_namespace(tb_arn, &ns).await;
        println!("[LIVE AWS 3/6] eu-central-2 S3 + S3Tables (<65KB Arrow schema) verified: {t_arn}");
    }

    // 4. Live `ExcelTable` (`.xlsx#Metrics`) on `eu-central-2` S3 + DuckDB URI-Native SQL (`FROM 's3://...#Metrics'`)
    let s3_xlsx_uri = format!("s3://{bucket}/yggdryl-euc2-full-val/live_metrics.xlsx#Metrics");
    let s3_xlsx_clean_uri: URI = format!("s3://{bucket}/yggdryl-euc2-full-val/live_metrics.xlsx")
        .parse()
        .unwrap();
    let xlsx_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("region", DataType::Utf8, false),
        Field::new("revenue", DataType::Float64, false),
    ]));
    let xlsx_batch = RecordBatch::try_new(
        xlsx_schema,
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3])),
            Arc::new(StringArray::from(vec!["zurich", "zurich", "frankfurt"])),
            Arc::new(Float64Array::from(vec![120.5, 79.5, 50.0])),
        ],
    )
    .unwrap();
    let s3_excel_tbl = Table::open(s3_xlsx_uri.as_str()).await.unwrap();
    s3_excel_tbl
        .write_batches(vec![xlsx_batch], &TableWriteOptions::overwrite())
        .await
        .expect("write Excel .xlsx#Metrics directly to eu-central-2 S3");

    let duck_s3_sql = format!(
        "SELECT region, SUM(revenue) AS total_rev FROM '{s3_xlsx_uri}' GROUP BY region ORDER BY total_rev DESC"
    );
    let duck_s3_out = YggdrylDuckDb::global()
        .unwrap()
        .execute_sql_smart(&duck_s3_sql)
        .await
        .expect("DuckDB URI-native SQL directly over s3://...xlsx#Metrics");
    assert_eq!(duck_s3_out.total_rows(), 2);
    let top_rev = duck_s3_out.batches[0]
        .column(1)
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap()
        .value(0);
    assert!((top_rev - 200.0).abs() < 1e-6);
    let _ = s3_xlsx_clean_uri.delete().await;
    println!("[LIVE AWS 4/6] Live ExcelTable + DuckDB URI SQL on eu-central-2 S3 verified (zurich total_rev={top_rev})");

    // 5. Live 3-Tier `DramPool` Remote S3 Spill (`RAM -> DiskDram -> RemoteS3`) & `shutdown_cleanup`
    let tmp_dram = tempfile::tempdir().unwrap();
    let probe: Arc<dyn BaseHardwareProbe> = Arc::new(SystemProbe::new());
    let dram = DramPool::open(
        DramConfig {
            dram_dir: tmp_dram.path().join("dram"),
            ram_cap_bytes: Some(4 * 1024),
            disk_cap_bytes: 4 * 1024,
            min_free_disk_bytes: 0,
            remote_spill_uri: Some(format!("s3://{bucket}/yggdryl-euc2-full-val/dram-spill")),
            promote_after_hits: 1,
            stream_batch: StreamBatchConfig::small(),
            ..DramConfig::default()
        },
        probe,
    )
    .unwrap();
    let b1 = vec![0x41u8; 3 * 1024];
    let b2 = vec![0x42u8; 3 * 1024];
    let b3 = vec![0x43u8; 3 * 1024];
    dram.put("s3_block_1", &b1, None).await.unwrap();
    dram.put("disk_block_2", &b2, None).await.unwrap();
    dram.put("ram_block_3", &b3, None).await.unwrap();
    assert_eq!(dram.tier_of("s3_block_1"), Some(MemoryTier::RemoteS3));
    let restored_b1 = dram.get_mmap("s3_block_1").await.unwrap().unwrap();
    assert_eq!(restored_b1.as_slice(), b1.as_slice());
    drop(restored_b1);
    let clean_rep = dram.shutdown_cleanup().await.expect("live S3 DRAM spill cleanup");
    println!(
        "[LIVE AWS 5/6] 3-tier DramPool S3 spill & shutdown_cleanup verified (remote_removed={})",
        clean_rep.remote_removed
    );

    // 6. Live Amazon Bedrock Discovery & Cheapest Micro Model Invocation via `AwsEngine` AND `Runtime` `Agent`
    let discovered = discover_aws_llm_models(&ctx)
        .await
        .expect("live Bedrock model discovery from eu-central-2 -> eu-central-1");
    assert!(
        !discovered.is_empty(),
        "expected non-empty live AWS Bedrock discovered model catalog"
    );
    let cheapest_spec = pick_cheapest_bedrock_model(&discovered)
        .expect("pick_cheapest_bedrock_model must select micro/lite model")
        .clone();
    println!(
        "[LIVE AWS 6a/6] Discovered {} AWS Bedrock models/profiles; cheapest micro selected: {} ({})",
        discovered.len(),
        cheapest_spec.id,
        cheapest_spec.display_name
    );

    let aws_engine = AwsEngine::new(aws_cfg.clone()).expect("live AwsEngine");
    let direct_req = GenerationRequest::new(vec![ChatMessage::user(
        "What is 6 * 7? Reply with digits only.",
    )])
    .with_config(GenerationConfig::deterministic(16));
    let direct_resp = aws_engine
        .generate(&cheapest_spec, &direct_req, None)
        .await
        .expect("live Bedrock Converse invocation on cheapest micro model");
    println!(
        "[LIVE AWS 6b/6] AwsEngine Bedrock Reply ({}): '{}' (tokens={}+{}, latency={}ms)",
        direct_resp.model_id,
        direct_resp.content.trim(),
        direct_resp.usage.prompt_tokens,
        direct_resp.usage.completion_tokens,
        direct_resp.latency_ms
    );
    assert!(direct_resp.content.contains("42"));

    // Also validate end-to-end through `Runtime` + `Agent` (`BaseAgent::respond`)!
    let bedrock_model_raw = match &cheapest_spec.location {
        ModelLocation::AwsBedrock { model_id } => model_id.clone(),
        _ => "eu.amazon.nova-micro-v1:0".to_string(),
    };
    let tmp_rt = tempfile::tempdir().unwrap();
    let mut rt_cfg = Config::default();
    rt_cfg.cache.root_dir = tmp_rt.path().join("cache");
    rt_cfg.dram.dram_dir = tmp_rt.path().join("dram");
    rt_cfg.aws = aws_cfg;
    rt_cfg.aws.default_remote_model = bedrock_model_raw.clone();
    rt_cfg.default_model = cheapest_spec.id.clone();

    let runtime = Runtime::build(rt_cfg, None).expect("build Runtime with AWS Bedrock");
    runtime
        .registry
        .register(Arc::new(yggdryl::model::Model::new(cheapest_spec.clone())));
    runtime
        .agent
        .set_model(&cheapest_spec.id)
        .await
        .expect("set agent model to cheapest Bedrock micro");
    runtime
        .agent
        .set_generation_config(GenerationConfig::deterministic(20));
    runtime.agent.clear_history().await;

    let agent_turn = runtime
        .agent
        .respond("What is the capital of Switzerland? Reply in one word.")
        .await
        .expect("live Agent turn backed by AWS Bedrock micro model");
    println!(
        "[LIVE AWS 6c/6] Agent Bedrock Reply (target={}): '{}' (tokens={}+{}, latency={}ms)",
        agent_turn.target,
        agent_turn.content.trim(),
        agent_turn.usage.prompt_tokens,
        agent_turn.usage.completion_tokens,
        agent_turn.latency_ms
    );
    assert_eq!(agent_turn.target, ExecutionTarget::AwsBedrock);
    assert!(agent_turn.content.to_ascii_lowercase().contains("bern"));
}
