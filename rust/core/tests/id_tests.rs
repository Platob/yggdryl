//! Isolated tests for `yggdryl::uri` (`Scheme`, `BaseURI`/`URI`, `BaseURL`/`URL`,
//! `BaseURN`/`URN`, Disk `Lri`/`Lrl`/`Lrn`, Memory `Mri`/`Mrl`/`Mrn`, `HttpUri`, `RfcUrn`,
//! `RawUri`) and `yggdryl::aws::uri` (`Ari`/`Arl`/`Arn`), including getters/setters/`with_*`,
//! `Clone`, and full `URI`/`URL`/`URN` interops.

use std::sync::Arc;

use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use yggdryl::aws::{Ari, Arn};
use yggdryl::model::ModelLocation;
use yggdryl::uri::{
    Authority, BaseURI, BaseURL, BaseURN, HttpUri, Lri, Lrl, Lrn, Mri, Mrl, Mrn, RawUri, RfcUrn,
    Scheme, URI, URL, URN,
};

#[test]
fn shared_scheme_enum_redirects_multi_alias_schemes() {
    // Multi-alias parsing -> canonical Scheme variants
    assert_eq!(Scheme::parse("file").unwrap(), Scheme::Local);
    assert_eq!(Scheme::parse("local").unwrap(), Scheme::Local);
    assert_eq!(Scheme::parse("FS").unwrap(), Scheme::Local);
    assert_eq!(Scheme::Local.aliases(), &["file", "local", "fs"]);
    assert!(Scheme::Local.matches("LOCAL"));

    assert_eq!(Scheme::parse("mem").unwrap(), Scheme::Memory);
    assert_eq!(Scheme::parse("ram").unwrap(), Scheme::Memory);
    assert_eq!(Scheme::parse("memory").unwrap(), Scheme::Memory);
    assert_eq!(Scheme::Memory.aliases(), &["mem", "ram", "memory"]);

    assert_eq!(Scheme::parse("s3").unwrap(), Scheme::S3);
    assert_eq!(Scheme::parse("s3a").unwrap(), Scheme::S3);
    assert_eq!(Scheme::parse("s3n").unwrap(), Scheme::S3);
    assert_eq!(Scheme::S3.aliases(), &["s3", "s3a", "s3n"]);

    assert_eq!(Scheme::parse("hf").unwrap(), Scheme::Hf);
    assert_eq!(Scheme::parse("huggingface").unwrap(), Scheme::Hf);

    assert_eq!(Scheme::Http.default_port(), Some(80));
    assert_eq!(Scheme::Https.default_port(), Some(443));
    assert_eq!(Scheme::Ws.default_port(), Some(80));
    assert_eq!(Scheme::Wss.default_port(), Some(443));

    // Scheme::redirect_uri / redirect_url / redirect_urn dispatch identically across aliases
    let s3 = URI::parse("s3://my-bucket/models/smol.gguf").unwrap();
    let s3a = URI::parse("s3a://my-bucket/models/smol.gguf").unwrap();
    let s3n = URI::parse("s3n://my-bucket/models/smol.gguf").unwrap();
    assert_eq!(s3, s3a);
    assert_eq!(s3, s3n);
    assert!(matches!(s3, URI::Url(URL::Arl(_))));
    assert_eq!(s3.scheme_kind(), Scheme::S3);
    assert_eq!(s3.to_string(), "s3://my-bucket/models/smol.gguf");

    let f1 = URL::parse("file:///var/cache/model.gguf").unwrap();
    let f2 = URL::parse("local:///var/cache/model.gguf").unwrap();
    let f3 = URL::parse("fs:///var/cache/model.gguf").unwrap();
    let f4 = URL::parse("/var/cache/model.gguf").unwrap();
    assert_eq!(f1, f2);
    assert_eq!(f1, f3);
    assert_eq!(f1, f4);
    assert!(matches!(f1, URL::Lrl(_)));

    let m1 = URL::parse("mem://kv/session/1").unwrap();
    let m2 = URL::parse("ram://KV/session/1").unwrap();
    let m3 = URL::parse("memory://kv/./session/1").unwrap();
    assert_eq!(m1, m2);
    assert_eq!(m1, m3);
    assert!(matches!(m1, URL::Mrl(_)));

    let hf1 = URL::parse("hf://bartowski/SmolLM2/model.gguf?revision=main").unwrap();
    let hf2 = URL::parse("huggingface://BARTOWSKI/SmolLM2/model.gguf?revision=main").unwrap();
    assert_eq!(hf1, hf2);
    assert!(matches!(hf1, URL::Http(_)));
    assert_eq!(hf1.scheme_kind(), Scheme::Hf);

    // Custom unknown scheme falls back to URI::Raw
    let custom = URI::parse("grpc://127.0.0.1:50051/yggdryl.Infer/Generate").unwrap();
    assert!(matches!(custom, URI::Raw(_)));
    assert_eq!(custom.scheme_kind(), Scheme::Custom("grpc".to_string()));
}

#[tokio::test]
async fn dedicated_disk_lri_lrl_lrn_cross_platform_and_byte_io() {
    // 1. Cross-platform Windows, UNC, POSIX, local://, fs://, and percent-encoded normalization
    let a = Lrl::parse(r"C:\models\my dir\café.gguf").unwrap();
    let b = Lrl::parse("c:/models/./sub/../my dir/café.gguf").unwrap();
    let c = Lrl::parse("file:///C:/models/my%20dir/caf%C3%A9.gguf").unwrap();
    let d = Lrl::parse("local:///c%3A/models/my%20dir/caf%C3%A9.gguf").unwrap();
    let e = Lrl::parse("fs://localhost/C:/models/my%20dir/caf%C3%A9.gguf").unwrap();
    let f = Lrl::parse(r"\\?\C:\models\my dir\café.gguf").unwrap();

    for variant in [&b, &c, &d, &e, &f] {
        assert_eq!(&a, variant);
        assert_eq!(a.canonical_string(), variant.canonical_string());
    }
    assert_eq!(a.to_string(), "file:///C:/models/my%20dir/caf%C3%A9.gguf");
    assert_eq!(a.to_posix_path().unwrap(), "C:/models/my dir/café.gguf");
    assert_eq!(a.to_windows_path().unwrap(), r"C:\models\my dir\café.gguf");
    assert_eq!(a.file_name().as_deref(), Some("café.gguf"));
    assert_eq!(a.extension().as_deref(), Some("gguf"));
    assert_eq!(
        a.parent().unwrap().to_posix_path().unwrap(),
        "C:/models/my dir"
    );

    // UNC paths
    let unc_a = Lrl::parse(r"\\nas01\models\my pack\smol.gguf").unwrap();
    let unc_b = Lrl::parse("file://nas01/models/my%20pack/smol.gguf").unwrap();
    let unc_c = Lrl::parse(r"\\?\UNC\nas01\models\my pack\smol.gguf").unwrap();
    assert_eq!(unc_a, unc_b);
    assert_eq!(unc_a, unc_c);
    assert_eq!(unc_a.to_posix_path().unwrap(), "//nas01/models/my pack/smol.gguf");
    assert_eq!(
        unc_a.to_windows_path().unwrap(),
        r"\\nas01\models\my pack\smol.gguf"
    );

    // Disk atomic read/write/exists/delete via URI/Lri/Lrl
    let tmp = TempDir::new().unwrap();
    let disk_path = tmp.path().join("nested").join("weights.bin");
    let disk_lrl = Lrl::from_path(&disk_path);
    assert_eq!(disk_lrl.to_path().unwrap(), disk_path);

    let disk_uri: URI = disk_lrl.into();
    assert!(!disk_uri.exists().await.unwrap());
    disk_uri.write_bytes(b"disk-payload-42").await.unwrap();
    assert!(disk_uri.exists().await.unwrap());
    assert_eq!(disk_uri.read_bytes().await.unwrap(), b"disk-payload-42");
    assert!(disk_uri.delete().await.unwrap());
    assert!(!disk_uri.exists().await.unwrap());

    // Disk LRN (`lrn:<ns>:<name>` and backward-compatible `lrn:disk:<ns>:<name>`)
    let lrn_a = Lrn::parse("lrn:unit_test:blob_disk.bin").unwrap();
    let lrn_b = Lrn::parse("lrn:disk:unit_test:sub/../blob_disk.bin").unwrap();
    let lrn_c = Lrn::parse("lrn:local:UNIT_TEST:blob_disk.bin").unwrap();
    assert_eq!(lrn_a, lrn_b);
    assert_eq!(lrn_a, lrn_c);
    lrn_a.write_bytes(b"lrn-disk-ok").await.unwrap();
    assert_eq!(lrn_a.read_bytes().await.unwrap(), b"lrn-disk-ok");
    assert!(lrn_a.delete().await.unwrap());

    // LRI rejects memory schemes (strict disk separation)
    assert!(Lri::parse("mem://kv/test").is_err());
    assert!(Lri::parse("mrn:kv:test").is_err());
}

#[tokio::test]
async fn dedicated_memory_mri_mrl_mrn_full_ram_handling() {
    // Multi-scheme parsing: mem://, ram://, memory://, mrn:...
    let m1 = Mrl::parse("mem://kv/session/alpha").unwrap();
    let m2 = Mrl::parse("ram://KV/./session/alpha").unwrap();
    let m3 = Mrl::parse("memory://kv/x/../session/alpha").unwrap();
    assert_eq!(m1, m2);
    assert_eq!(m1, m3);
    assert_eq!(m1.namespace(), "kv");
    assert_eq!(m1.key().unwrap(), "session/alpha");

    // Zero-copy shared write & read + BaseURI async I/O
    let uri: URI = m1.clone().into();
    assert!(matches!(uri, URI::Url(URL::Mrl(_))));
    assert!(uri.as_mri().is_some());
    assert!(uri.as_lri().is_none());

    m1.write_shared(Arc::new(b"zero-copy-kv-tensor".to_vec()))
        .unwrap();
    assert!(uri.exists().await.unwrap());
    let shared = m1.read_shared().expect("shared arc");
    assert_eq!(shared.as_slice(), b"zero-copy-kv-tensor");
    assert_eq!(uri.read_bytes().await.unwrap(), b"zero-copy-kv-tensor");

    // Lossless MRL <-> MRN roundtrip sharing the exact same RamStore entry!
    let mrn = m1.to_mrn().unwrap();
    assert_eq!(mrn.to_string(), "mrn:kv:session/alpha");
    assert_eq!(mrn.read_bytes().await.unwrap(), b"zero-copy-kv-tensor");
    assert_eq!(mrn.to_mrl(), m1);

    // MRN parses with or without legacy `ram:`/`mem:` prefix
    let mrn_legacy = Mrn::parse("mrn:ram:KV:session/alpha").unwrap();
    assert_eq!(mrn, mrn_legacy);

    // MRI unified parse and delete
    let mri = Mri::parse("mrn:kv:session/alpha").unwrap();
    assert!(matches!(mri, Mri::Mrn(_)));
    assert_eq!(mri.namespace(), "kv");
    assert!(mri.delete().await.unwrap());
    assert!(!m1.exists().await.unwrap());

    // MRI rejects disk schemes (strict RAM separation)
    assert!(Mri::parse("file:///tmp/a").is_err());
    assert!(Mri::parse("lrn:cache:a").is_err());
}

#[tokio::test]
async fn full_http_uri_features_and_live_http_io() {
    // Default port stripping, origin, TLS/WS upgrades, path helpers
    let h = HttpUri::parse("HTTP://Example.COM:80/api/v1/../v2/models/smol.gguf?limit=10#top")
        .unwrap();
    assert_eq!(h.scheme_kind(), Scheme::Http);
    assert_eq!(h.host(), Some("example.com"));
    assert_eq!(h.port(), None); // :80 stripped as default
    assert_eq!(h.effective_port(), Some(80));
    assert_eq!(h.origin(), "http://example.com");
    assert_eq!(h.path(), "/api/v2/models/smol.gguf");
    assert_eq!(h.file_name().as_deref(), Some("smol.gguf"));
    assert_eq!(h.extension().as_deref(), Some("gguf"));
    assert!(!h.is_tls());

    let tls = h.upgrade_tls();
    assert_eq!(tls.scheme_kind(), Scheme::Https);
    assert_eq!(tls.effective_port(), Some(443));
    assert_eq!(tls.origin(), "https://example.com");
    assert!(tls.is_tls());

    let wss = tls.to_websocket();
    assert_eq!(wss.scheme_kind(), Scheme::Wss);
    assert!(wss.is_websocket());
    assert!(wss.is_tls());
    assert_eq!(wss.downgrade_tls().scheme_kind(), Scheme::Ws);

    // HuggingFace builders
    let hf_resolve = URL::hf_resolve(
        "https://huggingface.co",
        "bartowski/SmolLM2-135M-Instruct-GGUF",
        "main",
        "SmolLM2-135M-Instruct-Q4_0.gguf",
    )
    .unwrap();
    assert_eq!(
        hf_resolve.to_string(),
        "https://huggingface.co/bartowski/SmolLM2-135M-Instruct-GGUF/resolve/main/SmolLM2-135M-Instruct-Q4_0.gguf"
    );
    let hf_search = URL::hf_search("https://huggingface.co", "smollm 135m", 10, Some("gguf"))
        .unwrap();
    assert_eq!(hf_search.query_param("search"), Some("smollm 135m"));
    assert_eq!(hf_search.query_param("limit"), Some("10"));
    assert_eq!(hf_search.query_param("filter"), Some("gguf"));

    // Live local HTTP server exercising GET (with custom header), HEAD, POST, PUT, DELETE
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        for _ in 0..4 {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("HEAD ") {
                    let resp = "HTTP/1.1 200 OK\r\nX-Yggdryl: ok\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes()).await;
                } else if req.starts_with("POST ") {
                    let body = b"post-ack";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                } else if req.starts_with("PUT ") {
                    let resp = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes()).await;
                } else {
                    assert!(req.to_ascii_lowercase().contains("x-token: secret"));
                    let body = b"http-live-bytes";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                }
            }
        }
    });

    let http_uri = HttpUri::parse(&format!("http://{addr}/blob.bin")).unwrap();
    assert_eq!(
        http_uri
            .get_with_headers(&[("X-Token", "secret")])
            .await
            .unwrap(),
        b"http-live-bytes"
    );
    let headers = http_uri.head_headers().await.unwrap();
    assert_eq!(headers.get("x-yggdryl").map(String::as_str), Some("ok"));
    assert_eq!(
        http_uri
            .post_bytes(b"hello", Some("text/plain"))
            .await
            .unwrap(),
        b"post-ack"
    );
    http_uri.write_bytes(b"put-payload").await.unwrap();
}

#[test]
fn getters_setters_generic_with_builders_and_clone_work_across_all_uri_types() {
    // Generic fluent with_* inherited directly from BaseURI on HttpUri, URI, URL, Mrl, Arn
    let http = HttpUri::http("api.yggdryl.dev")
        .unwrap()
        .with_scheme(Scheme::Https)
        .unwrap()
        .with_port(Some(8443))
        .unwrap()
        .with_userinfo(Some("agent:token"))
        .unwrap()
        .with_path("/v1/infer")
        .unwrap()
        .with_query_param("model", "smollm2")
        .unwrap()
        .with_added_query("tag", "fast")
        .unwrap()
        .with_added_query("tag", "local")
        .unwrap()
        .with_fragment(Some("stream"))
        .unwrap();

    assert_eq!(http.scheme(), "https");
    assert_eq!(http.host(), Some("api.yggdryl.dev"));
    assert_eq!(http.port(), Some(8443));
    assert_eq!(http.userinfo(), Some("agent:token"));
    assert_eq!(http.path(), "/v1/infer");
    assert_eq!(http.query_param("model"), Some("smollm2"));
    assert_eq!(http.query_params("tag"), vec!["fast", "local"]);
    assert_eq!(http.fragment(), Some("stream"));

    // In-place setters (&mut self)
    let mut uri: URI = http.clone().into();
    uri.set_query_param("model", "qwen2.5").unwrap();
    assert!(uri.remove_query_param("tag").unwrap());
    uri.set_fragment(None).unwrap();
    assert_eq!(uri.query_param("model"), Some("qwen2.5"));
    assert!(uri.query_params("tag").is_empty());
    assert_eq!(uri.fragment(), None);

    // Generic BaseURL::with_joined_path
    let joined_url = URL::from(http)
        .with_joined_path("chat")
        .unwrap()
        .without_query_param("tag")
        .unwrap();
    assert_eq!(joined_url.path(), "/v1/infer/chat");

    // Generic BaseURN setters + with_*
    let mrn = Mrn::new("kv", "slot1")
        .unwrap()
        .with_namespace("tensors")
        .unwrap()
        .with_specific("layer0/q_proj")
        .unwrap();
    assert_eq!(mrn.to_string(), "mrn:tensors:layer0/q_proj");

    let arn = Arn::bedrock_model("us-east-1", "anthropic.claude-3-5-haiku-20241022-v1:0")
        .unwrap()
        .with_region("eu-west-1");
    assert_eq!(arn.region(), "eu-west-1");

    // Polymorphic Box<dyn BaseURI> cloning
    let boxed: Box<dyn BaseURI> = Box::new(uri.clone());
    let cloned_box = boxed.clone();
    assert_eq!(boxed.canonical_string(), cloned_box.canonical_string());
    assert_eq!(boxed.scheme_kind(), cloned_box.scheme_kind());

    // Authority getters/setters/with_*
    let mut auth = Authority::new("localhost", Some(8080)).with_userinfo("dev");
    assert_eq!(auth.host(), "localhost");
    assert_eq!(auth.port(), Some(8080));
    assert_eq!(auth.userinfo(), Some("dev"));
    auth.set_host("127.0.0.1");
    auth.set_port(Some(9000));
    auth.set_userinfo(None);
    assert_eq!(auth.to_string(), "127.0.0.1:9000");

    // RawUri clone & query parsing
    let raw = RawUri::parse("https://user:pass@[::1]:8443/v1/chat?b=2&a=1#frag").unwrap();
    assert_eq!(raw.clone(), raw);
    assert_eq!(raw.canonical_query(), "a=1&b=2");
}

#[test]
fn full_uri_url_urn_and_aws_interops() {
    // 1. URL <-> URN <-> URI for Memory (`Mrl` <-> `Mrn`)
    let mem_uri = URI::parse("ram://kv/weights/head").unwrap();
    let mem_url: URL = mem_uri.clone().try_into().unwrap();
    let mem_urn: URN = mem_url.clone().try_into().unwrap();
    assert_eq!(mem_urn.to_string(), "mrn:kv:weights/head");
    let resolved_mem_url: URL = mem_urn.try_into().unwrap();
    assert_eq!(resolved_mem_url, mem_url);

    // 2. URL <-> URN <-> URI for AWS S3 (`s3a://` -> `Arl` <-> `Arn`)
    let s3_uri = URI::parse("s3a://my-models/gguf/smol.gguf").unwrap();
    let s3_url: URL = s3_uri.clone().into_url().unwrap();
    let s3_urn: URN = s3_url.to_urn().unwrap();
    assert_eq!(s3_urn.to_string(), "arn:aws:s3:::my-models/gguf/smol.gguf");
    let resolved_s3_url: URL = s3_urn.resolve_url().unwrap();
    assert!(matches!(resolved_s3_url, URL::Arl(_)));
    assert!(resolved_s3_url.to_string().contains("my-models.s3."));

    // 3. AWS Bedrock ARN <-> ARL <-> URI
    let bedrock_arn =
        Arn::bedrock_model("us-west-2", "anthropic.claude-3-5-haiku-20241022-v1:0").unwrap();
    let bedrock_arl = bedrock_arn.to_arl("us-east-1", None).unwrap();
    assert_eq!(bedrock_arl.to_arn().unwrap(), bedrock_arn);
    let ari = Ari::parse(&bedrock_arn.to_string()).unwrap();
    assert_eq!(ari.to_arn().unwrap(), bedrock_arn);

    // 4. HttpUri <-> RfcUrn roundtrip via URL <-> URN
    let http_url = URL::parse("https://huggingface.co/bartowski/SmolLM2#readme").unwrap();
    let http_urn = http_url.to_urn().unwrap();
    assert_eq!(
        http_urn.to_string(),
        "urn:yggdryl:https:huggingface.co/bartowski/SmolLM2#readme"
    );
    let back_to_http = http_urn.resolve_url().unwrap();
    assert_eq!(back_to_http, http_url);

    // 5. Disk LRL -> LRN -> URI interop
    let disk_uri = URI::parse("/var/cache/yggdryl/model.gguf").unwrap();
    let disk_urn = disk_uri.to_urn().unwrap();
    assert_eq!(disk_urn.to_string(), "lrn:fs:var/cache/yggdryl/model.gguf");

    // 6. ModelLocation roundtrip with s3a://, hf://, and Bedrock ARN
    let loc_s3a = ModelLocation::from_uri("s3a://ygg-bucket/models/a.gguf").unwrap();
    assert!(matches!(loc_s3a, ModelLocation::AwsS3 { .. }));
    let loc_hf = ModelLocation::from_uri(
        "huggingface://bartowski/SmolLM2-135M-Instruct-GGUF/SmolLM2-135M-Instruct-Q4_0.gguf?revision=main",
    )
    .unwrap();
    assert!(matches!(loc_hf, ModelLocation::Hf { .. }));
    let loc_arn = ModelLocation::from_uri(&bedrock_arn.to_string()).unwrap();
    assert!(matches!(loc_arn, ModelLocation::AwsBedrock { .. }));
    assert!(matches!(
        loc_arn.to_uri("us-west-2").unwrap(),
        URI::Urn(URN::Arn(_))
    ));
    let _ = RfcUrn::model("smollm", "smollm2-135m-q4");
}

#[tokio::test]
async fn best_effort_create_and_delete_across_base_uri_url_urn() {
    // 1. Disk URL (`Lrl`): idempotent create, ensure, create_with_bytes, delete (file + missing)
    let tmp = TempDir::new().unwrap();
    let file_path = tmp.path().join("deep").join("created.txt");
    let disk_url = URL::from_local_path(&file_path);

    assert!(disk_url.create_url().await.unwrap()); // newly created
    assert!(!disk_url.create_url().await.unwrap()); // already exists -> Ok(false), never fails
    disk_url.ensure().await.unwrap();
    assert!(disk_url.exists().await.unwrap());
    assert!(disk_url.delete_url().await.unwrap()); // deleted
    assert!(!disk_url.delete_url().await.unwrap()); // already gone -> Ok(false), never fails

    assert!(disk_url.create_with_bytes(b"hello-disk").await.unwrap());
    assert!(!disk_url.create_with_bytes(b"overwrite-skipped").await.unwrap());
    assert_eq!(disk_url.read_bytes().await.unwrap(), b"hello-disk");
    assert!(disk_url.delete().await.unwrap());

    // 2. Memory URN (`Mrn`) & URI: create_urn / delete_urn idempotency
    let mem_urn = URN::parse("mrn:lifecycle:slot_a").unwrap();
    assert!(mem_urn.create_urn().await.unwrap());
    assert!(!mem_urn.create_urn().await.unwrap());
    assert!(mem_urn.exists().await.unwrap());
    assert!(mem_urn.delete_urn().await.unwrap());
    assert!(!mem_urn.delete_urn().await.unwrap());

    // 3. Logical-only RFC URN & RawUri & non-HTTP WebSocket URI: best-effort Ok(false), never fail!
    let model_urn = URN::model("smollm", "smollm2-135m-q4");
    assert!(!model_urn.create_urn().await.unwrap());
    assert!(!model_urn.delete_urn().await.unwrap());
    model_urn.ensure().await.unwrap();

    let raw_uri = URI::parse("grpc://127.0.0.1:50051/infer").unwrap();
    assert!(!raw_uri.create().await.unwrap());
    assert!(!raw_uri.delete().await.unwrap());

    let ws_uri = URI::parse("wss://stream.example.com/chat").unwrap();
    assert!(!ws_uri.create().await.unwrap());
    assert!(!ws_uri.delete().await.unwrap());
}

#[test]
fn permissive_incoming_inputs_normalize_safely_project_wide() {
    use yggdryl::config::OptimizationGoal;
    use yggdryl::llm::GenerationConfig;
    use yggdryl::model::ModelRegistry;

    // 1. Literal '%' in filenames does not fail percent_decode
    let pct = Lrl::parse(r"C:\models\smol_50%_quant.gguf").unwrap();
    assert_eq!(pct.file_name().as_deref(), Some("smol_50%_quant.gguf"));

    // 2. Bare relative paths without scheme permissively resolve to Scheme::Local (`Lrl`)
    let rel = URI::parse("models/smollm2/weights.gguf").unwrap();
    assert_eq!(rel.scheme_kind(), Scheme::Local);
    assert!(matches!(rel, URI::Url(URL::Lrl(_))));

    // 3. Omitted namespaces in MRL / MRN / LRN permissively default to "default"
    let mrl_def = Mrl::parse("mem:///ephemeral_slot").unwrap();
    assert_eq!(mrl_def.namespace(), "default");
    assert_eq!(mrl_def.key().unwrap(), "ephemeral_slot");

    let mrn_def = Mrn::parse("mrn:single_slot").unwrap();
    assert_eq!(mrn_def.namespace(), "default");
    assert_eq!(mrn_def.specific(), "single_slot");

    let lrn_def = Lrn::parse("lrn:single_blob").unwrap();
    assert_eq!(lrn_def.namespace(), "default");
    assert_eq!(lrn_def.specific(), "single_blob");

    // 4. Permissive OptimizationGoal aliases & spacing
    assert_eq!("low latency".parse::<OptimizationGoal>().unwrap(), OptimizationGoal::LowLatency);
    assert_eq!("CHEAP".parse::<OptimizationGoal>().unwrap(), OptimizationGoal::LowCost);
    assert_eq!("".parse::<OptimizationGoal>().unwrap(), OptimizationGoal::Balanced);

    // 5. Case-insensitive & trimmed ModelRegistry lookup
    let reg = ModelRegistry::with_presets();
    assert_eq!(reg.get("  SmolLM2-135M-Q4  ").unwrap().id(), "smollm2-135m-q4");

    // 6. GenerationConfig::sanitized safely clamps extreme/NaN values
    let dirty = GenerationConfig {
        max_tokens: 0,
        temperature: f64::NAN,
        top_p: 5.0,
        repeat_penalty: -3.0,
        ..Default::default()
    };
    let clean = dirty.sanitized();
    assert_eq!(clean.max_tokens, 1);
    assert!((clean.temperature - 0.7).abs() < 1e-6);
    assert!((clean.top_p - 1.0).abs() < 1e-6);
    assert!((clean.repeat_penalty - 0.5).abs() < 1e-6);
}

#[tokio::test]
async fn generic_path_ops_trailing_slash_dedup_and_filename_mutations() {
    // 1. Trailing `/` preservation, deduplication (`///` -> `/`), and directory creation on Disk
    let dir_uri = URI::parse("file:///var///cache/./yggdryl/models///").unwrap();
    assert_eq!(dir_uri.to_string(), "file:///var/cache/yggdryl/models/");
    assert!(dir_uri.has_trailing_slash());
    assert!(dir_uri.is_dir_like());
    assert_eq!(dir_uri.file_name(), None);
    assert_eq!(dir_uri.path_parts(), vec!["var", "cache", "yggdryl", "models"]);
    assert_eq!(dir_uri.depth(), 4);

    let stripped = dir_uri.clone().without_trailing_slash().unwrap();
    assert_eq!(stripped.to_string(), "file:///var/cache/yggdryl/models");
    assert!(!stripped.has_trailing_slash());
    assert_eq!(stripped.file_name().as_deref(), Some("models"));

    let re_slashed = stripped.clone().with_trailing_slash().unwrap();
    assert_eq!(re_slashed, dir_uri);

    // 2. Generic `join`, `join_all`, `pop_segment`, `parent_uri`, `relative_to`, `starts_with_path`, `ends_with_path`
    let joined = dir_uri
        .join_all(&["gguf//sub", "../v2", "smol.gguf"])
        .unwrap();
    assert_eq!(joined.to_string(), "file:///var/cache/yggdryl/models/gguf/v2/smol.gguf");
    assert!(joined.starts_with_path("/var/cache/yggdryl"));
    assert!(!joined.starts_with_path("/var/cac")); // segment-aware!
    assert!(joined.ends_with_path("v2/smol.gguf"));
    assert_eq!(joined.relative_to(&dir_uri).as_deref(), Some("gguf/v2/smol.gguf"));

    let parent = joined.parent_uri().unwrap().expect("has parent");
    assert_eq!(parent.to_string(), "file:///var/cache/yggdryl/models/gguf/v2");

    // 3. Filename, stem, extension, suffix-before-ext mutations uniformly on URL & URN!
    assert_eq!(joined.file_name().as_deref(), Some("smol.gguf"));
    assert_eq!(joined.file_stem().as_deref(), Some("smol"));
    assert_eq!(joined.extension().as_deref(), Some("gguf"));

    let refined = joined
        .clone()
        .with_suffix_before_ext("-refined")
        .unwrap()
        .with_extension(Some(".arrow")) // permissive leading dot stripped
        .unwrap();
    assert_eq!(
        refined.to_string(),
        "file:///var/cache/yggdryl/models/gguf/v2/smol-refined.arrow"
    );

    let renamed = refined
        .with_file_stem("tiny")
        .unwrap()
        .with_extension(None)
        .unwrap();
    assert_eq!(renamed.file_name().as_deref(), Some("tiny"));

    let replaced = renamed.with_file_name("final.bin").unwrap();
    assert_eq!(replaced.file_name().as_deref(), Some("final.bin"));

    // Works identically on AWS ARN, S3 ARL, Memory MRN, and HTTP!
    let arn = URI::parse("arn:aws:s3:::my-bucket/models/base.gguf").unwrap();
    let arn_refined = arn
        .with_suffix_before_ext("-q4")
        .unwrap()
        .with_extension(Some("arrow"))
        .unwrap();
    assert_eq!(arn_refined.to_string(), "arn:aws:s3:::my-bucket/models/base-q4.arrow");
    assert_eq!(arn_refined.file_name().as_deref(), Some("base-q4.arrow"));
    assert_eq!(arn_refined.extension().as_deref(), Some("arrow"));

    let mrn = URI::parse("mrn:tensors:layer0/attn.bin").unwrap();
    let mrn_joined = mrn.parent_uri().unwrap().unwrap().join("ffn.arrow").unwrap();
    assert_eq!(mrn_joined.to_string(), "mrn:tensors:layer0/ffn.arrow");

    // 4. Query deduplication + normalized()
    let mut http = URI::parse("https://api.example.com/v1///chat?a=1&b=2&a=9").unwrap();
    let removed = http.dedup_query().unwrap();
    assert_eq!(removed, 1);
    assert_eq!(http.query_param("a"), Some("9"));
    assert_eq!(http.query_param("b"), Some("2"));
    assert_eq!(http.normalized().unwrap().path(), "/v1/chat");

    // 5. Disk directory creation via trailing `/` Lrl
    let tmp = TempDir::new().unwrap();
    let dir_lrl = Lrl::from_path(&tmp.path().join("auto_dir")).with_trailing_slash().unwrap();
    assert!(dir_lrl.create().await.unwrap());
    assert!(dir_lrl.to_path().unwrap().is_dir());
    assert!(dir_lrl.delete().await.unwrap());
    assert!(!dir_lrl.exists().await.unwrap());
}

#[tokio::test]
async fn generic_uri_merging_relative_resolution_and_deterministic_hashing() {
    // 1. URI merging (`merge`): joins paths, deduplicates/overrides query, overrides fragment
    let base = URI::parse("https://hub.example.com/org/repo/?rev=v1&fmt=gguf#old").unwrap();
    let overlay = URI::parse("https://hub.example.com/weights/smol.gguf?rev=v2&quant=q4#new").unwrap();
    let merged = base.merge(&overlay).unwrap();
    assert_eq!(merged.path(), "/org/repo/weights/smol.gguf");
    assert_eq!(merged.query_param("rev"), Some("v2"));
    assert_eq!(merged.query_param("fmt"), Some("gguf"));
    assert_eq!(merged.query_param("quant"), Some("q4"));
    assert_eq!(merged.fragment(), Some("new"));

    // 2. RFC 3986 relative reference resolution (`resolve_ref`)
    let doc = URI::parse("https://docs.yggdryl.dev/v1/guide/intro.html?lang=en#top").unwrap();
    assert_eq!(
        doc.resolve_ref("../api/uri.html?v=2#ops").unwrap().to_string(),
        "https://docs.yggdryl.dev/v1/api/uri.html?v=2#ops"
    );
    assert_eq!(
        doc.resolve_ref("/root/index.html").unwrap().to_string(),
        "https://docs.yggdryl.dev/root/index.html"
    );
    assert_eq!(
        doc.resolve_ref("#bottom").unwrap().to_string(),
        "https://docs.yggdryl.dev/v1/guide/intro.html?lang=en#bottom"
    );
    assert_eq!(
        doc.resolve_ref("//cdn.yggdryl.dev/assets/logo.png").unwrap().to_string(),
        "https://cdn.yggdryl.dev/assets/logo.png"
    );
    assert_eq!(
        doc.resolve_ref("s3a://bucket/models/a.gguf").unwrap().to_string(),
        "s3://bucket/models/a.gguf"
    );

    // 3. Deterministic hashing (`hash_sha256`, `hash_short`, `hash_u64`, `shard_path`, `content_sha256`)
    // Equivalent representations with reordered query params or different aliases produce IDENTICAL hashes!
    let u1 = URI::parse("s3://my-bucket/models/smol.gguf?b=2&a=1#frag1").unwrap();
    let u2 = URI::parse("s3a://my-bucket/models/smol.gguf?a=1&b=2#frag2").unwrap();
    assert_eq!(u1.hash_sha256(), u2.hash_sha256());
    assert_eq!(u1.hash_sha256().len(), 64);
    assert_eq!(u1.hash_short().len(), 16);
    assert_eq!(u1.hash_u64(), u2.hash_u64());
    assert_eq!(u1.shard_path(2), u2.shard_path(2));

    // Streaming `content_sha256` on RAM `Mrl`
    let mem_uri = URI::from(Mrl::new("hash_test", "blob.bin").unwrap());
    mem_uri.write_bytes(b"yggdryl-content-hash").await.unwrap();
    let digest = mem_uri.content_sha256().await.unwrap();
    assert_eq!(digest.len(), 64);
    assert_eq!(digest, yggdryl::cache::DiskCache::sha256_bytes(b"yggdryl-content-hash"));
    assert!(mem_uri.delete().await.unwrap());
}

#[tokio::test]
async fn generic_parents_iterators_and_optimistic_streamed_ls_and_glob_across_local_and_mem() {
    use futures_util::StreamExt;
    use yggdryl::aws::Arl;

    // 1. Generic `parents()` returning typed `Iterator<Item = Self>` across URI, URL, URN, Arl, Mrl, Arn
    let arl = Arl::s3("warehouse", "ns/tbl/hour=2027-01-01-12/part-1.arrow");
    let arl_parents: Vec<String> = arl.parents().map(|p| p.to_string()).collect();
    assert_eq!(
        arl_parents,
        vec![
            "s3://warehouse/ns/tbl/hour=2027-01-01-12",
            "s3://warehouse/ns/tbl",
            "s3://warehouse/ns",
            "s3://warehouse/",
        ]
    );

    let urn = URN::parse("arn:aws:s3:::warehouse/ns/tbl/part.arrow").unwrap();
    let urn_parents: Vec<String> = urn.parents().map(|p| p.to_string()).collect();
    assert_eq!(
        urn_parents,
        vec![
            "arn:aws:s3:::warehouse/ns/tbl",
            "arn:aws:s3:::warehouse/ns",
            "arn:aws:s3:::warehouse",
        ]
    );

    let generic_uri = URI::parse("mem://pool/a/b/c.bin").unwrap();
    let uri_parents: Vec<String> = generic_uri.parents().map(|p| p.to_string()).collect();
    assert_eq!(
        uri_parents,
        vec!["mem://pool/a/b", "mem://pool/a", "mem://pool/"]
    );

    // 2. Local `Lrl`: optimistic write auto-creates deep parents; `ls` on file yields `[self]` iff exists!
    let tmp = TempDir::new().expect("tempdir");
    let deep_file = Lrl::from_path(&tmp.path().join("deep/a/b/item1.parquet"));
    let missing_file = Lrl::from_path(&tmp.path().join("deep/a/b/does_not_exist.parquet"));

    // Before creation: `ls` on missing file yields 0 items!
    let before_ls: Vec<_> = missing_file.ls(false).await.unwrap().collect().await;
    assert!(before_ls.is_empty());
    assert!(!missing_file.exists().await.unwrap());

    // Optimistic write creates `deep/a/b/` automatically on `NotFound` without preflight `exists()`!
    deep_file.write_bytes(b"parquet-bytes-1").await.unwrap();
    assert!(deep_file.exists().await.unwrap());

    // `ls(false)` and `ls(true)` on an existing file yield `[self]`!
    let single_ls: Vec<URI> = deep_file
        .ls(false)
        .await
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
        .await;
    assert_eq!(single_ls.len(), 1);
    assert_eq!(single_ls[0], deep_file.to_uri().unwrap());

    // Populate sibling & nested files for `ls(false)`, `ls(true)`, `glob()`, and `URI::glob_pattern`
    Lrl::from_path(&tmp.path().join("deep/a/b/item2.csv"))
        .write_bytes(b"id\n1\n")
        .await
        .unwrap();
    Lrl::from_path(&tmp.path().join("deep/a/sub/item3.parquet"))
        .write_bytes(b"parquet-bytes-3")
        .await
        .unwrap();
    Lrl::from_path(&tmp.path().join("deep/top.json"))
        .write_bytes(b"[]")
        .await
        .unwrap();

    let root_lrl = Lrl::from_path(&tmp.path().join("deep"));
    let non_rec: Vec<URI> = root_lrl
        .ls(false)
        .await
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
        .await;
    assert_eq!(non_rec.len(), 2); // `a` and `top.json`

    let rec_all: Vec<URI> = root_lrl
        .ls(true)
        .await
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
        .await;
    assert_eq!(rec_all.len(), 4);

    let globbed: Vec<URI> = root_lrl
        .glob("**/*.{parquet,json}")
        .await
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
        .await;
    assert_eq!(globbed.len(), 3);

    // Static prefix pushdown via `URI::glob_pattern`
    let pat_uri_str = format!(
        "{}/a/**/*.parquet",
        root_lrl.to_uri().unwrap()
    );
    let pushed_glob: Vec<URI> = URI::glob_pattern(&pat_uri_str)
        .await
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
        .await;
    assert_eq!(pushed_glob.len(), 2);

    // 3. Memory `Mrl`: `ls` on file vs missing file vs recursive folder + `glob`
    let ns = "ls_glob_suite";
    let m_missing = Mrl::new(ns, "missing.arrow").unwrap();
    assert_eq!(
        m_missing.ls(false).await.unwrap().count().await,
        0
    );

    let m1 = Mrl::new(ns, "dir/p1.arrow").unwrap();
    let m2 = Mrl::new(ns, "dir/nested/p2.arrow").unwrap();
    let m3 = Mrl::new(ns, "dir/nested/readme.txt").unwrap();
    m1.write_bytes(b"1").await.unwrap();
    m2.write_bytes(b"2").await.unwrap();
    m3.write_bytes(b"3").await.unwrap();

    // `ls` on existing RAM file yields `[m1]`!
    let m1_ls: Vec<URI> = m1.ls(false).await.unwrap().map(|r| r.unwrap()).collect().await;
    assert_eq!(m1_ls, vec![m1.to_uri().unwrap()]);

    let m_dir = Mrl::new(ns, "dir").unwrap();
    let m_arrows: Vec<URI> = m_dir
        .glob("**/*.arrow")
        .await
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
        .await;
    assert_eq!(m_arrows.len(), 2);
}



