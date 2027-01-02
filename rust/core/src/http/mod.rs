//! Full Auto-Adaptive HTTP Session, Request/Response, Streaming (`ByteStream`, `SseEvent`, NDJSON),
//! RFC 9110 Multi-Value Headers, Cookie Jar, Cross-Origin Redirect Security, AIMD Concurrency,
//! EWMA Latency/Throughput Telemetry, and Best-Effort Retry Engine (`BaseHttpSession` / `HttpSession`).
//!
//! Tightly integrated with Yggdryl's generic domain primitives:
//! - **`uri`**: Accepts any `URI`, `URL`, `HttpUri`, `Arl`, `Arn`, or `&str` (`IntoHttpTarget`) and streams `ByteStream` batches.
//! - **`media`**: Infers and parses `MediaType<MimeType, MimeType>` (`Content-Type` + `Content-Encoding` + magic-byte sniffing).
//! - **`compression`**: Auto-negotiates `Accept-Encoding` (skipping `Range` requests) and transparently decompresses Gzip/Zstd/Deflate/LZ4.
//! - **`aws`**: Signs requests dynamically with `AwsSigV4` via centralized TTL-cached `AwsContext`.
//! - **64-bit Nanosecond Timestamps**: Uses `i64` UTC nanoseconds (`monotonic_now_ns()`) across metrics, `Retry-After`, cookies, and circuit breakers.

pub mod headers;
pub mod retry;
pub mod session;
pub mod types;

pub use headers::{
    ContentRange, HttpHeaders, RateLimitInfo, parse_http_date_ns, parse_retry_after_delay_ns,
};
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
