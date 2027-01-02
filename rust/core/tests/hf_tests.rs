//! Isolated tests for `yggdryl::hf` (`HfConfig`, `HfSource`) with mock HTTP server and cache hits.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use yggdryl::cache::{BaseCache, DiskCache};
use yggdryl::config::CacheConfig;
use yggdryl::hf::{HfConfig, HfSource};
use yggdryl::model::{ModelCapabilities, ModelFamily, ModelLocation, ModelPrecision, ModelSpec};
use yggdryl::source::BaseSource;

async fn spawn_mock_hf_server(hit_counter: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let counter = Arc::clone(&hit_counter);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                counter.fetch_add(1, Ordering::SeqCst);

                let body: &[u8] = if req_str.contains("tokenizer.json") {
                    br#"{"version":"1.0","model":{}}"#
                } else if req_str.contains("weights.gguf") {
                    b"GGUF-MOCK-WEIGHTS-DATA"
                } else {
                    b"not found"
                };

                let status =
                    if req_str.contains("tokenizer.json") || req_str.contains("weights.gguf") {
                        "200 OK"
                    } else {
                        "404 Not Found"
                    };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"mock-etag\"\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(body).await;
            });
        }
    });

    format!("http://{addr}")
}

#[tokio::test]
async fn hf_source_downloads_then_serves_from_disk_cache() {
    let tmp = TempDir::new().expect("tempdir");
    let cache_cfg = CacheConfig {
        root_dir: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let cache: Arc<dyn BaseCache> = Arc::new(DiskCache::open(&cache_cfg).expect("cache"));

    let hits = Arc::new(AtomicUsize::new(0));
    let endpoint = spawn_mock_hf_server(Arc::clone(&hits)).await;

    let hf_cfg = HfConfig {
        endpoint,
        token: None,
        default_revision: "main".to_string(),
        request_timeout_secs: 10,
    };
    let source = HfSource::new(hf_cfg, Arc::clone(&cache)).expect("hf source");

    let spec = ModelSpec {
        id: "mock-hf".to_string(),
        display_name: "Mock HF".to_string(),
        family: ModelFamily::SmolLm,
        precision: ModelPrecision::Q4_0,
        params_millions: 10,
        location: ModelLocation::Hf {
            repo_id: "test/mock-gguf".to_string(),
            filename: "weights.gguf".to_string(),
            revision: "main".to_string(),
            tokenizer_repo_id: Some("test/mock-base".to_string()),
            tokenizer_filename: Some("tokenizer.json".to_string()),
        },
        cloud_fallback_id: None,
        capabilities: ModelCapabilities::default(),
    };

    assert!(source.supports(&spec));

    let first = source.resolve(&spec, None).await.expect("first resolve");
    assert!(!first.from_cache);
    assert!(first.weights_path.as_ref().expect("weights").exists());
    assert!(first.tokenizer_path.as_ref().expect("tokenizer").exists());
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    let second = source.resolve(&spec, None).await.expect("second resolve");
    assert!(second.from_cache);
    assert_eq!(second.weights_path, first.weights_path);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}
