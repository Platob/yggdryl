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
    let mut dirty = GenerationConfig::default();
    dirty.max_tokens = 0;
    dirty.temperature = f64::NAN;
    dirty.top_p = 5.0;
    dirty.repeat_penalty = -3.0;
    let clean = dirty.sanitized();
    assert_eq!(clean.max_tokens, 1);
    assert!((clean.temperature - 0.7).abs() < 1e-6);
    assert!((clean.top_p - 1.0).abs() < 1e-6);
    assert!((clean.repeat_penalty - 0.5).abs() < 1e-6);
}

