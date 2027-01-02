//! Isolated domain integration test suite for `yggdryl::http` (`BaseHttpSession`, `HttpSession`,
//! `HttpHeaders`, `AdaptiveRetryPolicy`, `HostHealthTracker`, `CookieJar`, cross-origin redirect
//! credential stripping, `ByteStream` / `SseEvent` / NDJSON streaming, `MediaType`, `CompressionCodec`,
//! and `URI` interop).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use yggdryl::compression::{BaseCompressor, CompressionCodec, CompressionLevel, CompressionOptions};
use yggdryl::http::{
    AdaptiveRetryPolicy, BaseHttpSession, CircuitState, ContentRange, HttpHeaders,
    HttpRequest, HttpSession, HttpSessionConfig, HttpStatus, MockHttpSession, MockWireResponse,
    RetryJitter, parse_http_date_ns,
};
use yggdryl::iceberg::monotonic_now_ns;
use yggdryl::media::{MediaType, MimeType};
use yggdryl::uri::{HttpUri, URI, collect_stream};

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
