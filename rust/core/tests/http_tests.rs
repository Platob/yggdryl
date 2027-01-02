//! Isolated domain integration test suite for `yggdryl::http` (`BaseHttpSession`, `HttpSession`,
//! `HttpHeaders`, `AdaptiveRetryPolicy`, `HostHealthTracker`, `CookieJar`, cross-origin redirect
//! credential stripping, `ByteStream` / `SseEvent` / NDJSON streaming, `MediaType`, `CompressionCodec`,
//! and `URI` interop).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use arrow_array::{Array, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use bytes::Bytes;
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use yggdryl::compression::{BaseCompressor, CompressionCodec, CompressionLevel, CompressionOptions};
use yggdryl::http::{
    ARROW_IPC_FILE_CONTENT_TYPE, ARROW_IPC_STREAM_CONTENT_TYPE, AdaptiveRetryPolicy,
    BaseHttpSession, CircuitState, ContentRange, Headers, HttpHeaders, HttpProxyConfig,
    HttpRequest, HttpSession, HttpSessionConfig, HttpStatus, MAX_METADATA_BYTES,
    MAX_S3_USER_META_BYTES, MockHttpSession, MockWireResponse, RetryJitter,
    decode_arrow_stream_bytes, encode_batches_to_arrow_stream_bytes, header_keys,
    parse_http_date_ns, parse_proxy_url_credentials,
};
use yggdryl::iceberg::monotonic_now_ns;
use yggdryl::media::{MediaType, MimeType};
use yggdryl::memory::encode_batches_arrow_file;
use yggdryl::uri::{BaseURI, HttpUri, URI, collect_stream};

/// Minimal async HTTP/1.1 test helper parsing one request from a persistent or one-shot TCP socket.
async fn read_raw_http_request(
    socket: &mut tokio::net::TcpStream,
) -> Option<(String, String, Vec<(String, String)>, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = socket.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };

    let head_str = String::from_utf8_lossy(&buf[..header_end - 4]).to_string();
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();

    let mut headers = Vec::new();
    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vc = v.trim().to_string();
            if kl == "content-length" {
                content_len = vc.parse().unwrap_or(0);
            }
            headers.push((kl, vc));
        }
    }

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        let n = socket.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_len);
    Some((method, target, headers, body))
}

#[test]
fn test_http_headers_case_insensitive_multivalue_mediatype_and_redaction() {
    let mut headers = HttpHeaders::new();
    headers.append("Set-Cookie", "a=1; Path=/");
    headers.append("set-cookie", "b=2; Path=/api; Secure");
    headers.insert("Authorization", "Bearer super_secret_token_999");
    headers.insert("X-Amz-Security-Token", "sts_temp_secret");

    assert_eq!(headers.get_all("SET-COOKIE"), vec!["a=1; Path=/", "b=2; Path=/api; Secure"]);
    let dbg = format!("{headers:?}");
    assert!(!dbg.contains("super_secret_token_999"));
    assert!(!dbg.contains("sts_temp_secret"));
    assert!(dbg.contains("<REDACTED>"));

    // MediaType & CompressionCodec roundtrip
    let media = MediaType::with_compressions(
        MimeType::ApplicationXNdjson,
        vec![MimeType::ApplicationGzip],
    )
    .with_charset("utf-8");
    headers.set_media_type(&media);
    assert_eq!(
        headers.content_type(),
        Some("application/x-ndjson; charset=utf-8")
    );
    assert_eq!(headers.content_encoding_codec(), Some(CompressionCodec::Gzip));
    let parsed_media = headers.media_type();
    assert_eq!(parsed_media.encoding, MimeType::ApplicationXNdjson);
    assert_eq!(parsed_media.compressions, vec![MimeType::ApplicationGzip]);

    // Content-Range & Retry-After (delta-seconds + RFC 7231 HTTP-date)
    headers.insert("Content-Range", "bytes 128-511/2048");
    assert_eq!(
        headers.content_range(),
        Some(ContentRange {
            start: Some(128),
            end: Some(511),
            total: Some(2048),
        })
    );
    assert_eq!(headers.content_range().unwrap().span_len(), Some(384));

    let now_ns = monotonic_now_ns();
    headers.insert("Retry-After", "1.5");
    assert_eq!(headers.retry_after_delay_ns(now_ns), Some(1_500_000_000));

    let future_date = "Wed, 21 Oct 2099 07:28:00 GMT";
    let parsed_future = parse_http_date_ns(future_date).expect("valid RFC 7231 date");
    headers.insert("Retry-After", future_date);
    assert_eq!(
        headers.retry_after_delay_ns(parsed_future - 3_000_000_000),
        Some(3_000_000_000)
    );
}

#[tokio::test]
async fn test_http_session_keepalive_pooling_cookies_and_mediatype_inference() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted_connections = Arc::new(AtomicUsize::new(0));
    let conn_counter = Arc::clone(&accepted_connections);

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            conn_counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                while let Some((method, target, hdrs, body)) = read_raw_http_request(&mut sock).await
                {
                    let get_hdr = |name: &str| -> String {
                        hdrs.iter()
                            .find(|(k, _)| k == name)
                            .map(|(_, v)| v.clone())
                            .unwrap_or_default()
                    };
                    let (status_line, extra_hdrs, resp_body) = match (method.as_str(), target.as_str()) {
                        ("POST", "/login") => (
                            "200 OK",
                            "Set-Cookie: ygg_sid=tok_abc; Path=/\r\nContent-Type: application/json\r\n",
                            br#"{"authenticated":true}"#.to_vec(),
                        ),
                        ("PUT", "/upload/events.parquet") => {
                            let ct = get_hdr("content-type");
                            let out = format!(r#"{{"content_type":"{ct}","len":{}}}"#, body.len());
                            ("200 OK", "Content-Type: application/json\r\n", out.into_bytes())
                        }
                        ("GET", "/profile") => {
                            let cookie = get_hdr("cookie");
                            let out = format!(r#"{{"cookie":"{cookie}"}}"#);
                            ("200 OK", "Content-Type: application/json\r\n", out.into_bytes())
                        }
                        _ => ("404 Not Found", "", b"not found".to_vec()),
                    };

                    let frame = format!(
                        "HTTP/1.1 {status_line}\r\n{extra_hdrs}Connection: keep-alive\r\nContent-Length: {}\r\n\r\n",
                        resp_body.len()
                    );
                    if sock.write_all(frame.as_bytes()).await.is_err() {
                        break;
                    }
                    if sock.write_all(&resp_body).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let session = HttpSession::new(HttpSessionConfig::default()).unwrap();
    let base = format!("http://{addr}");

    // 1. Login receives Set-Cookie
    let login_res: serde_json::Value = session
        .post_json(format!("{base}/login"), &serde_json::json!({"user": "alice"}))
        .await
        .unwrap();
    assert_eq!(login_res["authenticated"], true);

    // 2. Subsequent PUT to `/upload/events.parquet` infers `application/vnd.apache.parquet` automatically via URI + MediaType!
    let uri = URI::parse(&format!("{base}/upload/events.parquet")).unwrap();
    let put_req = HttpRequest::put(&uri)
        .unwrap()
        .with_bytes(Bytes::from_static(b"PAR1_FAKE_PARQUET_PAR1"));
    let put_resp = session.send(put_req).await.unwrap().ensure_success().unwrap();
    let put_json: serde_json::Value = put_resp.json().unwrap();
    assert_eq!(put_json["content_type"], "application/vnd.apache.parquet");
    assert_eq!(put_json["len"], 22);

    // 3. Subsequent GET `/profile` automatically sends `Cookie: ygg_sid=tok_abc` AND reuses the exact same pooled TCP connection!
    let prof_json: serde_json::Value = session.get_json(format!("{base}/profile")).await.unwrap();
    assert_eq!(prof_json["cookie"], "ygg_sid=tok_abc");
    assert_eq!(
        accepted_connections.load(Ordering::SeqCst),
        1,
        "pooled NativeHttpSession must reuse persistent Keep-Alive TCP connection"
    );
}

#[tokio::test]
async fn test_http_adaptive_retries_retry_after_cloud_xml_and_cross_origin_redirect_stripping() {
    // Upstream CDN server (separate port -> cross-origin!) verifying Authorization & Cookie are stripped
    let cdn_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cdn_addr = cdn_listener.local_addr().unwrap();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = cdn_listener.accept().await {
            if let Some((_, _, hdrs, _)) = read_raw_http_request(&mut sock).await {
                let has_auth = hdrs.iter().any(|(k, _)| k == "authorization");
                let has_cookie = hdrs.iter().any(|(k, _)| k == "cookie");
                let payload = format!(r#"{{"leaked_auth":{has_auth},"leaked_cookie":{has_cookie}}}"#);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        }
    });

    // Primary Hub server exercising 503 -> 429 Retry-After -> 200, S3 XML 200 InternalError retry, and 302 -> CDN
    let hub_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub_addr = hub_listener.local_addr().unwrap();
    let flaky_hits = Arc::new(AtomicUsize::new(0));
    let xml_hits = Arc::new(AtomicUsize::new(0));
    let flaky_clone = Arc::clone(&flaky_hits);
    let xml_clone = Arc::clone(&xml_hits);

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = hub_listener.accept().await {
            let fc = Arc::clone(&flaky_clone);
            let xc = Arc::clone(&xml_clone);
            tokio::spawn(async move {
                while let Some((_, target, hdrs, _)) = read_raw_http_request(&mut sock).await {
                    match target.as_str() {
                        "/flaky" => {
                            let n = fc.fetch_add(1, Ordering::SeqCst);
                            let frame = if n == 0 {
                                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\nbusy"
                                    .to_string()
                            } else if n == 1 {
                                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0.02\r\nContent-Length: 4\r\n\r\nslow"
                                    .to_string()
                            } else {
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"ok\":true}"
                                    .to_string()
                            };
                            let _ = sock.write_all(frame.as_bytes()).await;
                        }
                        "/s3-complete-mpu" => {
                            let n = xc.fetch_add(1, Ordering::SeqCst);
                            let xml = if n == 0 {
                                "<?xml version=\"1.0\"?><Error><Code>InternalError</Code><Message>We encountered an internal error. Please try again.</Message></Error>"
                            } else {
                                "<?xml version=\"1.0\"?><CompleteMultipartUploadResult><ETag>\"ok-etag\"</ETag></CompleteMultipartUploadResult>"
                            };
                            let frame = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{}",
                                xml.len(),
                                xml
                            );
                            let _ = sock.write_all(frame.as_bytes()).await;
                        }
                        "/hf-model" => {
                            let auth = hdrs
                                .iter()
                                .find(|(k, _)| k == "authorization")
                                .map(|(_, v)| v.as_str())
                                .unwrap_or("");
                            let cookie = hdrs
                                .iter()
                                .find(|(k, _)| k == "cookie")
                                .map(|(_, v)| v.as_str())
                                .unwrap_or("");
                            assert_eq!(auth, "Bearer hf_secret_token");
                            assert_eq!(cookie, "hub_manual_token=secret");
                            let loc = format!("http://{cdn_addr}/cdn-blob");
                            let frame = format!(
                                "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\n\r\n"
                            );
                            let _ = sock.write_all(frame.as_bytes()).await;
                        }
                        _ => break,
                    }
                }
            });
        }
    });

    let cfg = HttpSessionConfig::default().with_retry_policy(AdaptiveRetryPolicy {
        max_attempts: 4,
        base_backoff_ns: 10_000_000, // 10 ms
        max_backoff_ns: 200_000_000,
        backoff_multiplier: 2.0,
        jitter: RetryJitter::Equal,
        ..Default::default()
    });
    let session = HttpSession::new(cfg).unwrap();

    // 1. Flaky 503 -> 429 (Retry-After) -> 200 recovery
    let resp = session
        .get(format!("http://{hub_addr}/flaky"))
        .await
        .unwrap()
        .ensure_success()
        .unwrap();
    assert_eq!(resp.status, HttpStatus::OK);
    assert_eq!(resp.metrics.attempts, 3);
    let health = session
        .host_health(&format!("http://{hub_addr}"))
        .expect("origin health tracked");
    assert_eq!(health.total_requests, 3);
    assert!(health.total_throttles >= 2);
    assert_eq!(health.circuit_state, CircuitState::Closed);

    // 2. Cloud 200 OK XML `<Error><Code>InternalError</Code>` auto-retried seamlessly!
    let mpu_resp = session
        .send(
            HttpRequest::post(format!("http://{hub_addr}/s3-complete-mpu"))
                .unwrap()
                .with_idempotent(true),
        )
        .await
        .unwrap();
    assert_eq!(mpu_resp.metrics.attempts, 2);
    assert!(mpu_resp.text().unwrap().contains("CompleteMultipartUploadResult"));

    // 3. Cross-origin redirect strips Authorization & explicit Cookie before hitting CDN!
    let redir_resp = session
        .send(
            HttpRequest::get(format!("http://{hub_addr}/hf-model"))
                .unwrap()
                .with_bearer_token("hf_secret_token")
                .with_header("Cookie", "hub_manual_token=secret"),
        )
        .await
        .unwrap()
        .ensure_success()
        .unwrap();
    assert_eq!(redir_resp.metrics.redirects, 1);
    assert_eq!(
        redir_resp.final_uri,
        HttpUri::parse(&format!("http://{cdn_addr}/cdn-blob")).unwrap()
    );
    let cdn_audit: serde_json::Value = redir_resp.json().unwrap();
    assert_eq!(cdn_audit["leaked_auth"], false);
    assert_eq!(cdn_audit["leaked_cookie"], false);

    // 4. Cross-host Set-Cookie domain isolation (`https://huggingface.co` -> `https://cdn-lfs.hf.co`)
    let cross_host_mock = MockHttpSession::new(HttpSessionConfig::default());
    cross_host_mock.enqueue(Ok(
        MockWireResponse::new(302, "")
            .with_header("Set-Cookie", "hf_session=private_123; Path=/; Secure")
            .with_header("Location", "https://cdn-lfs.hf.co/repos/weights.gguf"),
    ));
    cross_host_mock.enqueue(Ok(MockWireResponse::new(200, "GGUF_BYTES")));
    let mock_sess = HttpSession::Mock(cross_host_mock.clone());
    let _ = mock_sess
        .send(
            HttpRequest::get("https://huggingface.co/Qwen/model/resolve/main/weights.gguf")
                .unwrap()
                .with_bearer_token("hf_tok_xyz"),
        )
        .await
        .unwrap();
    let hops = cross_host_mock.recorded_requests();
    assert_eq!(hops.len(), 2);
    assert_eq!(hops[0].headers.get("authorization"), Some("Bearer hf_tok_xyz"));
    assert!(hops[1].headers.get("authorization").is_none());
    assert!(hops[1].headers.get("cookie").is_none());
}

#[tokio::test]
async fn test_http_streaming_sse_ndjson_gzip_compression_and_byte_ranges() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                if let Some((_, target, hdrs, _)) = read_raw_http_request(&mut sock).await {
                    match target.as_str() {
                        "/sse" => {
                            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                            let _ = sock.write_all(head.as_bytes()).await;
                            // Deliberately split SSE frames mid-line across multiple TCP writes!
                            let chunks = [
                                ": keepalive comment\r\nid: 101\r\nevent: token\r\ndata: Hel",
                                "lo\r\ndata: World\r\n\r\nevent: done\r\ndata: [DONE]\r\n\r\n",
                            ];
                            for c in chunks {
                                let _ = sock.write_all(c.as_bytes()).await;
                                let _ = sock.flush().await;
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                        }
                        "/ndjson" => {
                            let head = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n";
                            let _ = sock.write_all(head.as_bytes()).await;
                            let _ = sock.write_all(b"{\"seq\":1,\"msg\":\"a\"}\n{\"seq\":2,").await;
                            tokio::time::sleep(Duration::from_millis(5)).await;
                            let _ = sock.write_all(b"\"msg\":\"b\"}\n\n{\"seq\":3,\"msg\":\"c\"}\n").await;
                        }
                        "/compressed" => {
                            let raw = br#"{"engine":"yggdryl","tier":3,"status":"compressed_ok"}"#;
                            let gz = CompressionCodec::Gzip
                                .compress(raw, &CompressionOptions::gzip(CompressionLevel::Default))
                                .unwrap();
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                gz.len()
                            );
                            let _ = sock.write_all(head.as_bytes()).await;
                            let _ = sock.write_all(&gz).await;
                        }
                        "/range-blob" => {
                            // Verify Accept-Encoding was NOT injected on a Range request!
                            let has_ae = hdrs.iter().any(|(k, _)| k == "accept-encoding");
                            assert!(!has_ae, "Range requests must omit auto Accept-Encoding");
                            let range_hdr = hdrs
                                .iter()
                                .find(|(k, _)| k == "range")
                                .map(|(_, v)| v.as_str())
                                .unwrap_or("");
                            assert_eq!(range_hdr, "bytes=4-9");
                            let full = b"0123456789ABCDEF";
                            let slice = &full[4..=9];
                            let head = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-9/16\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                slice.len()
                            );
                            let _ = sock.write_all(head.as_bytes()).await;
                            let _ = sock.write_all(slice).await;
                        }
                        _ => {}
                    }
                }
            });
        }
    });

    let session = HttpSession::default();
    let base = format!("http://{addr}");

    // 1. Live SSE stream
    let mut sse = session.stream_sse(format!("{base}/sse")).await.unwrap();
    let ev1 = sse.next().await.unwrap().unwrap();
    assert_eq!(ev1.id.as_deref(), Some("101"));
    assert_eq!(ev1.event, "token");
    assert_eq!(ev1.data, "Hello\nWorld");
    let ev2 = sse.next().await.unwrap().unwrap();
    assert_eq!(ev2.event, "done");
    assert_eq!(ev2.data, "[DONE]");
    assert!(sse.next().await.is_none());

    // 2. Live NDJSON stream
    let mut ndjson = session.stream_ndjson(format!("{base}/ndjson")).await.unwrap();
    let mut seqs = Vec::new();
    while let Some(rec) = ndjson.next().await {
        seqs.push(rec.unwrap()["seq"].as_i64().unwrap());
    }
    assert_eq!(seqs, vec![1, 2, 3]);

    // 3. Transparent Gzip decompression (both buffered AND streaming!)
    let comp_resp = session.get(format!("{base}/compressed")).await.unwrap();
    assert_eq!(
        comp_resp.metrics.decompressed_codec,
        Some(CompressionCodec::Gzip)
    );
    let comp_json: serde_json::Value = comp_resp.json().unwrap();
    assert_eq!(comp_json["status"], "compressed_ok");

    let stream_gz_bytes = collect_stream(
        session
            .stream_bytes(format!("{base}/compressed"))
            .await
            .unwrap(),
        None,
    )
    .await
    .unwrap();
    let stream_gz_json: serde_json::Value = serde_json::from_slice(&stream_gz_bytes).unwrap();
    assert_eq!(stream_gz_json["engine"], "yggdryl");

    // 4. Byte-range download
    let range_resp = session
        .download_range(format!("{base}/range-blob"), 4, Some(9))
        .await
        .unwrap();
    assert_eq!(range_resp.status, HttpStatus::PARTIAL_CONTENT);
    assert_eq!(range_resp.body_bytes(), b"456789");
    assert_eq!(range_resp.headers.content_range().unwrap().total, Some(16));
}

#[tokio::test]
async fn test_mock_http_session_circuit_breaker_and_recovery() {
    let cfg = HttpSessionConfig::default()
        .with_retry_policy(AdaptiveRetryPolicy::no_retry())
        .with_circuit_breaker(3, 60_000_000); // 3 failures -> 60 ms cooldown
    let mock = MockHttpSession::new(cfg);

    mock.enqueue(Ok(MockWireResponse::new(502, "bad gateway 1")));
    mock.enqueue(Ok(MockWireResponse::new(502, "bad gateway 2")));
    mock.enqueue(Ok(MockWireResponse::new(502, "bad gateway 3")));
    mock.enqueue(Ok(MockWireResponse::new(200, "recovered!")));

    let session = HttpSession::Mock(mock.clone());

    for _ in 0..3 {
        let r = session.get("https://api.yggdryl.test/v1/ping").await.unwrap();
        assert_eq!(r.status, HttpStatus::BAD_GATEWAY);
    }

    // 4th request immediately hits OPEN circuit breaker without touching wire transport!
    let err = session
        .get("https://api.yggdryl.test/v1/ping")
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("circuit breaker OPEN"),
        "expected circuit breaker OPEN error, got: {err}"
    );
    assert_eq!(mock.recorded_requests().len(), 3);

    // Wait for 65 ms cooldown -> HalfOpen probe -> recovers to Closed!
    tokio::time::sleep(Duration::from_millis(65)).await;
    let ok_resp = session
        .get("https://api.yggdryl.test/v1/ping")
        .await
        .unwrap();
    assert_eq!(ok_resp.status, HttpStatus::OK);
    assert_eq!(ok_resp.text().unwrap(), "recovered!");
    assert_eq!(
        session
            .host_health("https://api.yggdryl.test")
            .unwrap()
            .circuit_state,
        CircuitState::Closed
    );
}

#[test]
fn test_generalized_headers_65kb_compaction_yggdryl_meta_arrow_and_s3_bounds() {
    let mut hdrs = Headers::new();

    // Core structural keys (must NEVER be dropped when bulky custom metadata overflows 65 KB)
    hdrs.insert(header_keys::CONTENT_TYPE, ARROW_IPC_STREAM_CONTENT_TYPE);
    hdrs.insert(header_keys::CONTENT_LENGTH, "1048576");
    hdrs.insert(header_keys::ETAG, "\"etag-v3-abc\"");
    hdrs.insert(header_keys::META_URI, "s3://lake/warehouse/fact_sales.parquet");
    hdrs.insert(header_keys::META_FORMAT, "parquet");
    hdrs.insert(header_keys::META_XXH3_64, "9876543210123456789");
    hdrs.insert(header_keys::META_UUID_V7, "01941234-5678-7abc-8def-0123456789ab");
    hdrs.insert(header_keys::META_UPDATED_AT_NS, "1767312000000000000");
    hdrs.insert(header_keys::META_ROWS, "250000");
    hdrs.set_yggdryl_meta("model_id", "qwen2.5-coder-7b");
    hdrs.set_yggdryl_meta("yggdryl.agent_id", "agent-architect-01");
    hdrs.insert("ARROW:extension:name", "arrow.variant");
    hdrs.insert("ARROW:extension:metadata", "{\"version\":1}");

    // Verify Yggdryl metadata normalization across canonical, x-yggdryl-*, and x-amz-meta-yggdryl-* forms
    assert_eq!(hdrs.get_yggdryl_meta("model_id"), Some("qwen2.5-coder-7b"));
    assert_eq!(
        hdrs.get_yggdryl_meta("yggdryl.model_id"),
        Some("qwen2.5-coder-7b")
    );
    assert_eq!(
        hdrs.get_yggdryl_meta("x-yggdryl-agent_id"),
        Some("agent-architect-01")
    );
    assert_eq!(hdrs.get_yggdryl_meta("stats.row_count"), Some("250000"));

    let wire_hdrs = Headers::from_pairs(hdrs.to_http_wire_headers());
    assert_eq!(
        wire_hdrs.get_yggdryl_meta("model_id"),
        Some("qwen2.5-coder-7b")
    );

    // Inject an oversized 35 KB SQL expression plus 80 bulky 1.2 KB custom attributes (> 130 KB total)
    let huge_sql = format!("SELECT {} FROM fact_sales", "col_metric_x, ".repeat(2600));
    hdrs.insert(header_keys::META_EXPR_SQL, &huge_sql);
    for idx in 0..80 {
        hdrs.insert(
            format!("custom.col_{idx:03}.wide_sample"),
            "W".repeat(1200),
        );
    }
    assert!(
        hdrs.serialized_byte_size() > 120_000,
        "pre-compaction size must exceed 65 KB"
    );

    hdrs.compact_to_max_bytes(MAX_METADATA_BYTES);
    assert!(
        hdrs.serialized_byte_size() <= MAX_METADATA_BYTES,
        "compacted size {} must be <= {}",
        hdrs.serialized_byte_size(),
        MAX_METADATA_BYTES
    );

    // Core structural keys + ARROW:extension:* must remain 100% intact!
    assert_eq!(hdrs.content_type(), Some(ARROW_IPC_STREAM_CONTENT_TYPE));
    assert_eq!(hdrs.etag(), Some("\"etag-v3-abc\""));
    assert_eq!(
        hdrs.get(header_keys::META_URI),
        Some("s3://lake/warehouse/fact_sales.parquet")
    );
    assert_eq!(hdrs.get(header_keys::META_FORMAT), Some("parquet"));
    assert_eq!(
        hdrs.get(header_keys::META_XXH3_64),
        Some("9876543210123456789")
    );
    assert_eq!(
        hdrs.get(header_keys::META_UUID_V7),
        Some("01941234-5678-7abc-8def-0123456789ab")
    );
    assert_eq!(
        hdrs.get(header_keys::META_UPDATED_AT_NS),
        Some("1767312000000000000")
    );
    assert_eq!(hdrs.get(header_keys::META_ROWS), Some("250000"));
    assert_eq!(hdrs.get_yggdryl_meta("model_id"), Some("qwen2.5-coder-7b"));
    assert_eq!(
        hdrs.get_yggdryl_meta("agent_id"),
        Some("agent-architect-01")
    );
    assert_eq!(hdrs.get("ARROW:extension:name"), Some("arrow.variant"));
    assert_eq!(
        hdrs.get("ARROW:extension:metadata"),
        Some("{\"version\":1}")
    );

    // If `yggdryl.expr.sql` was retained after truncation, verify clean `...[truncated]` suffix
    if let Some(sql_after) = hdrs.get(header_keys::META_EXPR_SQL) {
        assert!(sql_after.ends_with("...[truncated]"));
    }

    // Arrow metadata roundtrip & deterministic HashMap compaction
    let arrow_map = hdrs.to_arrow_metadata_bounded(MAX_METADATA_BYTES);
    let arrow_bytes: usize = arrow_map.iter().map(|(k, v)| k.len() + v.len()).sum();
    assert!(arrow_bytes <= MAX_METADATA_BYTES);
    let roundtripped = Headers::from_arrow_metadata(&arrow_map);
    assert_eq!(
        roundtripped.get("ARROW:extension:name"),
        Some("arrow.variant")
    );
    assert_eq!(
        roundtripped.get_yggdryl_meta("model_id"),
        Some("qwen2.5-coder-7b")
    );

    // Verify `compact_arrow_metadata_map` determinism on an oversized raw HashMap
    let mut raw_map = HashMap::new();
    raw_map.insert(header_keys::META_URI.to_string(), "mem://test/table".to_string());
    raw_map.insert("ARROW:extension:name".to_string(), "arrow.variant".to_string());
    raw_map.insert(
        "yggdryl.expr.json".to_string(),
        format!("{{\"sql\":\"{}\"}}", "X".repeat(80_000)),
    );
    let compacted_a = Headers::compact_arrow_metadata_map(&raw_map, MAX_METADATA_BYTES);
    let compacted_b = Headers::compact_arrow_metadata_map(&raw_map, MAX_METADATA_BYTES);
    assert_eq!(compacted_a, compacted_b);
    assert!(
        compacted_a
            .get("yggdryl.expr.json")
            .unwrap()
            .ends_with("...[truncated]")
    );

    // Verify S3 `x-amz-meta-*` emission strictly bounded to `<= MAX_S3_USER_META_BYTES` (2,000 bytes)
    let s3_hdrs = hdrs.to_s3_amz_meta_headers();
    let s3_total: usize = s3_hdrs.iter().map(|(k, v)| k.len() + v.len()).sum();
    assert!(
        s3_total <= MAX_S3_USER_META_BYTES,
        "S3 x-amz-meta-* size {s3_total} must be <= {MAX_S3_USER_META_BYTES}"
    );
    assert!(
        s3_hdrs
            .iter()
            .all(|(k, v)| k.starts_with("x-amz-meta-") && k.is_ascii() && v.is_ascii())
    );
    let s3_roundtrip = Headers::from_pairs(s3_hdrs);
    assert_eq!(
        s3_roundtrip.get_yggdryl_meta("model_id"),
        Some("qwen2.5-coder-7b")
    );
}

#[tokio::test]
async fn test_http_proxy_config_no_proxy_matching_credentials_and_live_forwarding() {
    let proxy_cfg = HttpProxyConfig::from_raw_values(
        Some("http://alice:p%40ss%21@proxy-http.corp:8080"),
        Some("http://proxy-https.corp:8443"),
        Some("http://proxy-all.corp:1080"),
        Some("localhost, 127.0.0.1, ::1, .example.com, corp.internal, metrics.svc:9090, *.wild.org"),
    );

    // Credential parsing & Debug secret redaction
    let (clean_url, creds) =
        parse_proxy_url_credentials("http://alice:p%40ss%21@proxy-http.corp:8080");
    assert_eq!(clean_url, "http://proxy-http.corp:8080");
    assert_eq!(
        creds,
        Some(("alice".to_string(), "p@ss!".to_string()))
    );
    let dbg = format!("{proxy_cfg:?}");
    assert!(!dbg.contains("p%40ss%21") && !dbg.contains("p@ss!"));
    assert!(dbg.contains("<REDACTED>"));

    // NO_PROXY bypass rules
    assert!(proxy_cfg.should_bypass("localhost", Some(80)));
    assert!(proxy_cfg.should_bypass("127.0.0.1", Some(3000)));
    assert!(proxy_cfg.should_bypass("::1", Some(8080)));
    assert!(proxy_cfg.should_bypass("[::1]", Some(8080)));
    assert!(!proxy_cfg.should_bypass("127.0.0.2", Some(80)));

    // Leading-dot `.example.com` and bare `corp.internal` domain suffix rules
    assert!(proxy_cfg.should_bypass("api.example.com", Some(443)));
    assert!(proxy_cfg.should_bypass("deep.api.example.com", Some(443)));
    assert!(proxy_cfg.should_bypass("example.com", Some(443)));
    assert!(!proxy_cfg.should_bypass("badexample.com", Some(443)));

    assert!(proxy_cfg.should_bypass("corp.internal", Some(80)));
    assert!(proxy_cfg.should_bypass("db.corp.internal", Some(80)));
    assert!(!proxy_cfg.should_bypass("mycorp.internal", Some(80)));

    // Strict wildcard `*.wild.org`
    assert!(proxy_cfg.should_bypass("edge.wild.org", Some(443)));
    assert!(!proxy_cfg.should_bypass("wild.org", Some(443)));

    // Port-scoped `metrics.svc:9090`
    assert!(proxy_cfg.should_bypass("metrics.svc", Some(9090)));
    assert!(!proxy_cfg.should_bypass("metrics.svc", Some(8080)));

    // Scheme proxy selection
    assert_eq!(
        proxy_cfg.proxy_for_scheme("http", "huggingface.co", None),
        Some("http://alice:p%40ss%21@proxy-http.corp:8080")
    );
    assert_eq!(
        proxy_cfg.proxy_for_scheme("https", "huggingface.co", None),
        Some("http://proxy-https.corp:8443")
    );
    assert_eq!(
        proxy_cfg.proxy_for_scheme("https", "models.example.com", None),
        None
    );

    // Wildcard `*` bypasses everything
    let star_cfg = proxy_cfg.clone().with_no_proxy(["*"]);
    assert_eq!(
        star_cfg.proxy_for_scheme("https", "huggingface.co", None),
        None
    );

    // End-to-end NativeHttpSession routing through a local HTTP proxy with inline URL basic auth!
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let proxy_hits_clone = Arc::clone(&proxy_hits);

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = proxy_listener.accept().await {
            let ph = Arc::clone(&proxy_hits_clone);
            tokio::spawn(async move {
                if let Some((method, target, hdrs, _)) = read_raw_http_request(&mut sock).await {
                    ph.fetch_add(1, Ordering::SeqCst);
                    let proxy_auth = hdrs
                        .iter()
                        .find(|(k, _)| k == "proxy-authorization")
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default();
                    let body = serde_json::json!({
                        "via_proxy": true,
                        "method": method,
                        "target": target,
                        "has_basic_auth": proxy_auth.starts_with("Basic "),
                    })
                    .to_string();
                    let frame = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(frame.as_bytes()).await;
                }
            });
        }
    });

    let live_proxy_cfg = HttpProxyConfig::new()
        .with_http_proxy(format!("http://ygg_user:ygg_pass@{proxy_addr}"))
        .with_no_proxy(["127.0.0.1"]);
    let sess = HttpSession::new(HttpSessionConfig::default().with_proxy(live_proxy_cfg)).unwrap();

    // Request to `http://proxied.yggdryl.invalid/v1/status` goes through our local proxy (no DNS lookup needed on client!)
    let proxied_json: serde_json::Value = sess
        .get_json("http://proxied.yggdryl.invalid/v1/status")
        .await
        .unwrap();
    assert_eq!(proxied_json["via_proxy"], true);
    assert_eq!(proxied_json["has_basic_auth"], true);
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_http_arrow_ipc_stream_roundtrip_and_arrow1_file_fallback() {
    let mut field_meta = HashMap::new();
    field_meta.insert("ARROW:extension:name".to_string(), "arrow.variant".to_string());
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("label", DataType::Utf8, false).with_metadata(field_meta),
    ]));

    let batch1 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![10, 20])),
            Arc::new(StringArray::from(vec!["alpha", "beta"])),
        ],
    )
    .unwrap();
    let batch2 = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![30])),
            Arc::new(StringArray::from(vec!["gamma"])),
        ],
    )
    .unwrap();

    let mut meta = Headers::new();
    meta.set_yggdryl_meta("model_id", "smollm2-135m-q4");
    meta.insert(header_keys::META_URI, "mem://hub/arrow_stream");
    meta.insert("ARROW:extension:table_tag", "yggdryl.telemetry");
    // Include 75 KB of bulky low-priority custom metadata to verify automatic `< 65 KB` compaction on wire!
    for i in 0..75 {
        meta.insert(format!("bulky.attr_{i:02}"), "Z".repeat(1024));
    }

    let stored_payload: Arc<RwLock<Bytes>> = Arc::new(RwLock::new(Bytes::new()));
    let stored_clone = Arc::clone(&stored_payload);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let store = Arc::clone(&stored_clone);
            tokio::spawn(async move {
                while let Some((method, target, hdrs, body)) = read_raw_http_request(&mut sock).await
                {
                    match (method.as_str(), target.as_str()) {
                        ("POST", "/arrow/batches") => {
                            let ct = hdrs
                                .iter()
                                .find(|(k, _)| k == "content-type")
                                .map(|(_, v)| v.as_str())
                                .unwrap_or("");
                            assert_eq!(ct, ARROW_IPC_STREAM_CONTENT_TYPE);
                            let (decoded_schema, decoded_batches, decoded_hdrs) =
                                decode_arrow_stream_bytes(&body).unwrap();
                            let schema_meta_bytes: usize = decoded_schema
                                .metadata()
                                .iter()
                                .map(|(k, v)| k.len() + v.len())
                                .sum();
                            assert!(schema_meta_bytes <= MAX_METADATA_BYTES);
                            assert_eq!(
                                decoded_hdrs.get_yggdryl_meta("model_id"),
                                Some("smollm2-135m-q4")
                            );
                            let rows: usize = decoded_batches.iter().map(RecordBatch::num_rows).sum();
                            *store.write().unwrap() = Bytes::from(body);
                            let ack = format!(r#"{{"ingested_rows":{rows}}}"#);
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                                ack.len()
                            );
                            let _ = sock.write_all(head.as_bytes()).await;
                            let _ = sock.write_all(ack.as_bytes()).await;
                        }
                        ("GET", "/arrow/batches") => {
                            let payload = store.read().unwrap().clone();
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: {ARROW_IPC_STREAM_CONTENT_TYPE}\r\nX-Yggdryl-Engine: local-arrow\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                                payload.len()
                            );
                            let _ = sock.write_all(head.as_bytes()).await;
                            let _ = sock.write_all(&payload).await;
                        }
                        _ => break,
                    }
                }
            });
        }
    });

    let session = HttpSession::new(
        HttpSessionConfig::default().with_proxy(HttpProxyConfig::disabled()),
    )
    .unwrap();
    let endpoint = format!("http://{addr}/arrow/batches");

    // 1. POST Arrow batches with `< 65 KB` compacted Headers -> Schema::metadata()
    let post_resp = session
        .post_arrow_batches(&endpoint, &[batch1.clone(), batch2.clone()], Some(&meta))
        .await
        .unwrap()
        .ensure_success()
        .unwrap();
    let post_ack: serde_json::Value = post_resp.json().unwrap();
    assert_eq!(post_ack["ingested_rows"], 3);

    // 2. Fetch Arrow batches back via GET and verify merged Headers + RecordBatch contents
    let (fetched_hdrs, fetched_batches) = session.fetch_arrow_batches(&endpoint).await.unwrap();
    assert!(fetched_hdrs.serialized_byte_size() <= MAX_METADATA_BYTES);
    assert_eq!(
        fetched_hdrs.get_yggdryl_meta("model_id"),
        Some("smollm2-135m-q4")
    );
    assert_eq!(
        fetched_hdrs.get(header_keys::META_URI),
        Some("mem://hub/arrow_stream")
    );
    assert_eq!(
        fetched_hdrs.get("ARROW:extension:table_tag"),
        Some("yggdryl.telemetry")
    );
    assert_eq!(
        fetched_hdrs.get_yggdryl_meta("engine"),
        Some("local-arrow")
    );
    assert_eq!(fetched_batches.len(), 2);
    let col0 = fetched_batches[0]
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .unwrap();
    assert_eq!(col0.value(0), 10);
    assert_eq!(col0.value(1), 20);

    // 3. Incremental streaming `RecordBatchStream` via `stream_arrow_batches`
    let mut live_arrow = session.stream_arrow_batches(&endpoint).await.unwrap();
    let mut streamed_rows = 0usize;
    while let Some(rb) = live_arrow.next().await {
        streamed_rows += rb.unwrap().num_rows();
    }
    assert_eq!(streamed_rows, 3);

    // 4. Verify `ARROW1` Arrow IPC File magic fallback in `decode_arrow_stream_bytes`
    let encoded_stream =
        encode_batches_to_arrow_stream_bytes(std::slice::from_ref(&batch1), Some(&meta)).unwrap();
    let (compact_schema, _, _) = decode_arrow_stream_bytes(&encoded_stream).unwrap();
    let arrow_file_bytes = encode_batches_arrow_file(&compact_schema, &[batch1], 1024).unwrap();
    assert_eq!(&arrow_file_bytes[..6], b"ARROW1");

    let mock = MockHttpSession::new(HttpSessionConfig::default());
    mock.enqueue(Ok(
        MockWireResponse::new(200, Bytes::from(arrow_file_bytes))
            .with_header(header_keys::CONTENT_TYPE, ARROW_IPC_FILE_CONTENT_TYPE),
    ));
    let mock_sess = HttpSession::Mock(mock);
    let (file_hdrs, file_batches) = mock_sess
        .fetch_arrow_batches("https://hub.yggdryl.test/table.arrow")
        .await
        .unwrap();
    assert_eq!(file_batches.len(), 1);
    assert_eq!(file_batches[0].num_rows(), 2);
    assert_eq!(
        file_hdrs.get_yggdryl_meta("model_id"),
        Some("smollm2-135m-q4")
    );
}

#[tokio::test]
async fn test_http_response_and_base_uri_cp1252_utf8_text_optimistic_defaults_xxh3_and_headers() {
    // Windows-1252 payload containing 0x80 (`€`), 0x93 (`“`), 0x94 (`”`), and 0xE9 (`é`)
    let cp1252_payload: &[u8] = b"Price: \x80100 \x93Caf\xE9\x94";
    let expected_utf8 = "Price: \u{20AC}100 \u{201C}Caf\u{00E9}\u{201D}";

    // 1. `HttpResponse::text()` decodes Windows-1252 (both with explicit charset and automatic fallback) & pure UTF-8
    let mock = MockHttpSession::new(HttpSessionConfig::default());
    mock.enqueue(Ok(
        MockWireResponse::new(200, Bytes::from_static(cp1252_payload))
            .with_header("content-type", "text/plain; charset=windows-1252"),
    ));
    mock.enqueue(Ok(
        MockWireResponse::new(200, Bytes::from_static(cp1252_payload))
            .with_header("content-type", "text/plain"),
    ));
    mock.enqueue(Ok(
        MockWireResponse::new(200, Bytes::from(expected_utf8.as_bytes().to_vec()))
            .with_header("content-type", "text/plain; charset=utf-8"),
    ));
    let mock_sess = HttpSession::Mock(mock);

    let r1 = mock_sess.get("https://legacy.yggdryl.test/cp1252-explicit.txt").await.unwrap();
    assert_eq!(r1.text().unwrap(), expected_utf8);

    let r2 = mock_sess.get("https://legacy.yggdryl.test/cp1252-auto.txt").await.unwrap();
    assert_eq!(r2.text().unwrap(), expected_utf8);

    let r3 = mock_sess.get("https://legacy.yggdryl.test/utf8.txt").await.unwrap();
    assert_eq!(r3.text().unwrap(), expected_utf8);

    // 2. `BaseURI::read_text()`, `xxh3_64()`, `xxh3_128()`, and `headers()` on `mem://`
    let mem_cp1252 = URI::parse("mem://http_agent2_tests/legacy_notes.txt").unwrap();
    mem_cp1252.write_bytes(cp1252_payload).await.unwrap();
    assert_eq!(mem_cp1252.read_text().await.unwrap(), expected_utf8);
    assert_eq!(
        mem_cp1252.xxh3_64().await.unwrap(),
        yggdryl::xxhash::xxh3_64(cp1252_payload)
    );
    assert_ne!(mem_cp1252.xxh3_128().await.unwrap(), 0);

    let mem_hdrs = mem_cp1252.headers().await.unwrap();
    assert_eq!(mem_hdrs.get(header_keys::META_SCHEME), Some("mem"));
    assert_eq!(
        mem_hdrs.get(header_keys::META_URI),
        Some("mem://http_agent2_tests/legacy_notes.txt")
    );
    assert!(mem_hdrs.content_type().unwrap().starts_with("text/plain"));

    // 3. Optimistic `read_text_or_default()` & `read_bytes_or_default()` on missing `mem://` and `file://` URIs
    let missing_mem = URI::parse("mem://http_agent2_tests/does_not_exist_999.txt").unwrap();
    assert_eq!(missing_mem.read_text_or_default().await.unwrap(), "");
    assert!(missing_mem.read_bytes_or_default().await.unwrap().is_empty());

    let tmp_dir = tempfile::tempdir().unwrap();
    let missing_file = URI::from_local_path(&tmp_dir.path().join("missing_config.toml"));
    assert_eq!(missing_file.read_text_or_default().await.unwrap(), "");
    assert!(missing_file.read_bytes_or_default().await.unwrap().is_empty());

    let local_cp1252 = URI::from_local_path(&tmp_dir.path().join("euro_quote.csv"));
    local_cp1252.write_bytes(cp1252_payload).await.unwrap();
    assert_eq!(local_cp1252.read_text().await.unwrap(), expected_utf8);

    // 4. `HttpUri::headers()` (and `URI::headers()` delegation!) optimistic `HEAD` request enrichment
    let head_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let head_addr = head_listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = head_listener.accept().await {
            if let Some((method, target, _, _)) = read_raw_http_request(&mut sock).await {
                assert_eq!(method, "HEAD");
                assert_eq!(target, "/datasets/sales.parquet");
                let frame = "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apache.parquet\r\nETag: \"parquet-42\"\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(frame.as_bytes()).await;
            }
        }
    });

    let http_uri = URI::parse(&format!("http://{head_addr}/datasets/sales.parquet")).unwrap();
    let enriched_hdrs = http_uri.headers().await.unwrap();
    assert_eq!(enriched_hdrs.etag(), Some("\"parquet-42\""));
    assert_eq!(enriched_hdrs.content_length(), Some(4096));
    assert_eq!(
        enriched_hdrs.content_type(),
        Some("application/vnd.apache.parquet")
    );
    assert_eq!(enriched_hdrs.get(header_keys::META_SCHEME), Some("http"));
    assert_eq!(
        enriched_hdrs.get(header_keys::META_URI),
        Some(http_uri.canonical_string().as_str())
    );
}

