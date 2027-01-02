//! Full Auto-Adaptive HTTP Session, Request/Response, Streaming (`ByteStream`, `SseEvent`, NDJSON,
//! Apache Arrow IPC `RecordBatchStream`), Generalized `< 65 KB` RFC 9110 `Headers` (`HttpHeaders`),
//! HTTP/HTTPS Proxies (`HttpProxyConfig`), Cookie Jar, Cross-Origin Redirect Security, AIMD
//! Concurrency, EWMA Latency/Throughput Telemetry, and Best-Effort Retry Engine (`BaseHttpSession` / `HttpSession`).
//!
//! Tightly integrated with Yggdryl's generic domain primitives:
//! - **`uri`**: Accepts any `URI`, `URL`, `HttpUri`, `Arl`, `Arn`, or `&str` (`IntoHttpTarget`) and streams `ByteStream` batches.
//! - **`media`**: Infers and parses `MediaType<MimeType, MimeType>` (`Content-Type` + `Content-Encoding` + magic-byte sniffing + UTF-8/CP1252 charset decoding).
//! - **`compression`**: Auto-negotiates `Accept-Encoding` (skipping `Range` requests) and transparently decompresses Gzip/Zstd/Deflate/LZ4.
//! - **`aws`**: Signs requests dynamically with `AwsSigV4` via centralized TTL-cached `AwsContext` and bounds `x-amz-meta-*` headers to `<= 2 KB`.
//! - **Apache Arrow IPC**: Streams `RecordBatch`es (`application/vnd.apache.arrow.stream`) preserving `< 65 KB` `Headers` <-> `Schema::metadata()`.
//! - **64-bit Nanosecond Timestamps**: Uses `i64` UTC nanoseconds (`monotonic_now_ns()`) across metrics, `Retry-After`, cookies, and circuit breakers.

pub mod arrow_stream;
pub mod headers;
pub mod proxy;
pub mod retry;
pub mod session;
pub mod types;

pub use arrow_stream::{
    ARROW_IPC_FILE_CONTENT_TYPE, ARROW_IPC_STREAM_CONTENT_TYPE, decode_arrow_stream_bytes,
    decode_byte_stream_to_arrow_stream, encode_batches_to_arrow_stream_bytes,
    stream_response_to_arrow_batches,
};
pub use headers::{
    ContentRange, Headers, HttpHeaders, MAX_METADATA_BYTES, MAX_S3_USER_META_BYTES, RateLimitInfo,
    compact_arrow_metadata_map, header_keys, parse_http_date_ns, parse_retry_after_delay_ns,
};
pub use proxy::{HttpProxyConfig, parse_proxy_url_credentials};
pub use retry::{
    AdaptiveRetryPolicy, CircuitState, HostHealthSnapshot, HostHealthTracker, RetryJitter,
};
#[cfg(not(target_arch = "wasm32"))]
pub use session::NativeHttpSession;
pub use session::{
    BaseHttpSession, CookieJar, HttpSession, HttpSessionConfig, MockHttpSession,
    MockIncomingRequest, MockWireResponse, global_http_session,
};
pub use types::{
    HttpAuth, HttpBody, HttpMethod, HttpMetrics, HttpRequest, HttpResponse, HttpStatus,
    HttpStreamResponse, IntoHttpTarget, NdjsonStream, ResolvedHttpTarget, SseEvent, SseStream,
    parse_ndjson_stream, parse_sse_stream,
};
