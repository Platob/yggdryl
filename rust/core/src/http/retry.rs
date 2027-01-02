//! Auto-Adaptive HTTP Retry Policy, Jittered Backoff, AIMD Concurrency Control,
//! EWMA Latency/Throughput Telemetry, and Per-Origin Circuit Breaker (`HostHealthTracker`).

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::{Error, Result};
use crate::http::headers::HttpHeaders;
use crate::iceberg::monotonic_now_ns;

/// Jitter strategy applied to exponential retry backoffs to prevent thundering herds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RetryJitter {
    /// Deterministic exponential backoff without jitter (useful for unit tests).
    None,
    /// Uniform jitter in `[0.5 * exp_delay, 1.0 * exp_delay]` using fast splitmix64 PRNG.
    #[default]
    Equal,
    /// AWS-style full jitter in `[0, exp_delay]`.
    Full,
}

/// Auto-adaptive best-effort retry policy for transient network, HTTP `429`/`5xx`, and cloud XML errors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdaptiveRetryPolicy {
    /// Maximum total attempts (`1` = no retries; default `4` = 1 initial + up to 3 retries).
    pub max_attempts: usize,
    /// Initial backoff delay in nanoseconds (default: `80 ms`).
    pub base_backoff_ns: i64,
    /// Maximum capped backoff delay in nanoseconds (default: `10 s`).
    pub max_backoff_ns: i64,
    /// Exponential growth factor per retry attempt (default: `2.0`).
    pub backoff_multiplier: f64,
    /// Jitter algorithm preventing synchronized retry bursts.
    pub jitter: RetryJitter,
    /// HTTP status codes treated as transient and eligible for automatic retry.
    pub retryable_statuses: Vec<u16>,
    /// Whether non-idempotent methods (`POST`, `PATCH`) without an `Idempotency-Key` header
    /// may also be retried on `429` / `503` / connection failure before commit.
    pub retry_non_idempotent_on_throttle: bool,
    /// Inspect `200 OK` / `5xx` XML/JSON error payloads for cloud transient markers
    /// (such as AWS S3 `SlowDown`, `InternalError`, `ServiceUnavailable`, `RequestTimeout`).
    pub inspect_cloud_transient_bodies: bool,
}

impl Default for AdaptiveRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            base_backoff_ns: 80_000_000,      // 80 ms
            max_backoff_ns: 10_000_000_000,   // 10 s
            backoff_multiplier: 2.0,
            jitter: RetryJitter::Equal,
            retryable_statuses: vec![408, 425, 429, 500, 502, 503, 504],
            retry_non_idempotent_on_throttle: true,
            inspect_cloud_transient_bodies: true,
        }
    }
}

impl AdaptiveRetryPolicy {
    /// Disabled retry policy (single attempt only).
    pub fn no_retry() -> Self {
        Self {
            max_attempts: 1,
            ..Default::default()
        }
    }

    /// Aggressive low-latency retry policy for local/mock services and fast tests.
    pub fn fast(max_attempts: usize, base_backoff_ms: u64) -> Self {
        Self {
            max_attempts: max_attempts.max(1),
            base_backoff_ns: (base_backoff_ms as i64).saturating_mul(1_000_000),
            max_backoff_ns: 2_000_000_000,
            jitter: RetryJitter::Equal,
            ..Default::default()
        }
    }

    /// Returns `true` if `status` is configured as a transient retryable HTTP status.
    pub fn is_retryable_status(&self, status: u16) -> bool {
        self.retryable_statuses.contains(&status)
    }

    /// Detects best-effort cloud transient errors embedded in response bodies
    /// (e.g., AWS S3 `SlowDown`, `InternalError`, `RequestTimeout` XML payloads).
    pub fn is_transient_cloud_body(&self, status: u16, body_sample: &[u8]) -> bool {
        if !self.inspect_cloud_transient_bodies || body_sample.is_empty() {
            return false;
        }
        // Only inspect error statuses OR suspicious small XML responses (e.g. S3 CompleteMultipartUpload 200 Error)
        if status >= 400 || (status == 200 && body_sample.len() <= 4096 && body_sample.starts_with(b"<")) {
            let sample_str = String::from_utf8_lossy(&body_sample[..body_sample.len().min(2048)]);
            if sample_str.contains("<Error>") || status >= 400 {
                return sample_str.contains("<Code>SlowDown</Code>")
                    || sample_str.contains("<Code>InternalError</Code>")
                    || sample_str.contains("<Code>ServiceUnavailable</Code>")
                    || sample_str.contains("<Code>RequestTimeout</Code>")
                    || sample_str.contains("\"TooManyRequestsException\"")
                    || sample_str.contains("\"ThrottlingException\"");
            }
        }
        false
    }

    /// Decides whether another attempt should be made for `attempt` (`1`-indexed) and returns
    /// the computed sleep duration in nanoseconds (`Some(delay_ns)`).
    pub fn next_backoff_ns(
        &self,
        attempt: usize,
        is_idempotent: bool,
        status: Option<u16>,
        response_headers: Option<&HttpHeaders>,
        body_sample: Option<&[u8]>,
        now_ns: i64,
    ) -> Option<i64> {
        if attempt >= self.max_attempts {
            return None;
        }

        let should_retry = match status {
            Some(code) => {
                let status_transient = self.is_retryable_status(code);
                let cloud_transient = body_sample
                    .map(|b| self.is_transient_cloud_body(code, b))
                    .unwrap_or(false);
                if !status_transient && !cloud_transient {
                    false
                } else if is_idempotent {
                    true
                } else {
                    self.retry_non_idempotent_on_throttle && matches!(code, 408 | 425 | 429 | 503)
                }
            }
            // Network / connect / timeout failure before HTTP status was received
            None => is_idempotent || self.retry_non_idempotent_on_throttle,
        };

        if !should_retry {
            return None;
        }

        // 1. Honor explicit server `Retry-After` or `x-ratelimit-reset` header if provided!
        if let Some(hdrs) = response_headers {
            if let Some(ra_ns) = hdrs.retry_after_delay_ns(now_ns) {
                return Some(ra_ns.clamp(0, self.max_backoff_ns.max(1_000_000)));
            }
            let rl = hdrs.rate_limit_info(now_ns);
            if rl.remaining == Some(0) {
                if let Some(reset_ns) = rl.reset_at_ns {
                    let delta = (reset_ns - now_ns).max(0);
                    if delta > 0 {
                        return Some(delta.min(self.max_backoff_ns));
                    }
                }
            }
        }

        // 2. Compute exponential backoff with jitter
        let exp = self
            .backoff_multiplier
            .powi((attempt.saturating_sub(1)) as i32);
        let raw_ns = ((self.base_backoff_ns.max(1) as f64) * exp)
            .min(self.max_backoff_ns.max(1) as f64) as i64;

        let jittered = match self.jitter {
            RetryJitter::None => raw_ns,
            RetryJitter::Equal => {
                let half = raw_ns / 2;
                let rand_frac = pseudo_random_u64(
                    (now_ns as u64) ^ (attempt as u64).wrapping_mul(0x9e3779b97f4a7c15),
                );
                half.saturating_add((rand_frac % ((half.max(1)) as u64)) as i64)
            }
            RetryJitter::Full => {
                let rand_frac = pseudo_random_u64(
                    (now_ns as u64) ^ (attempt as u64).wrapping_mul(0xbf58476d1ce4e5b9),
                );
                (rand_frac % ((raw_ns.max(1)) as u64)) as i64
            }
        };

        Some(jittered.clamp(0, self.max_backoff_ns))
    }
}

fn pseudo_random_u64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e3779b97f4a7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

/// Circuit-breaker state for an upstream HTTP origin (`scheme://host[:port]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CircuitState {
    /// Normal operation.
    Closed,
    /// Tripped after consecutive failures until `open_until_ns` (64-bit UTC nanoseconds).
    Open { open_until_ns: i64 },
    /// Probe mode allowing a single trial request after cool-down to verify recovery.
    HalfOpen,
}

/// Point-in-time adaptive health telemetry snapshot for an upstream origin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostHealthSnapshot {
    pub origin: String,
    pub circuit_state: CircuitState,
    /// Exponentially weighted moving average Time-To-First-Byte in nanoseconds.
    pub ewma_ttfb_ns: i64,
    /// Exponentially weighted moving average payload throughput in bytes/sec.
    pub ewma_bytes_per_sec: f64,
    /// Current AIMD concurrency limit for this origin.
    pub aimd_concurrency_limit: usize,
    /// Auto-adapted request timeout in nanoseconds derived from EWMA TTFB.
    pub recommended_timeout_ns: i64,
    pub total_requests: u64,
    pub total_failures: u64,
    pub total_throttles: u64,
    pub consecutive_failures: u32,
    pub last_updated_ns: i64,
}

struct OriginState {
    snapshot: HostHealthSnapshot,
    success_streak: u32,
    min_concurrency: usize,
    max_concurrency: usize,
    semaphore: Arc<Semaphore>,
    semaphore_capacity: usize,
}

/// Auto-adaptive per-origin health, EWMA latency, AIMD concurrency limiter, and circuit breaker.
#[derive(Clone)]
pub struct HostHealthTracker {
    origins: Arc<RwLock<HashMap<String, OriginState>>>,
    failure_threshold: u32,
    cooldown_ns: i64,
    initial_concurrency: usize,
    min_concurrency: usize,
    max_concurrency: usize,
    min_timeout_ns: i64,
    max_timeout_ns: i64,
}

impl Default for HostHealthTracker {
    fn default() -> Self {
        Self::new(6, 5_000_000_000, 16, 2, 64)
    }
}

impl HostHealthTracker {
    /// Creates a new `HostHealthTracker` with configurable circuit-breaker & AIMD concurrency bounds.
    pub fn new(
        failure_threshold: u32,
        cooldown_ns: i64,
        initial_concurrency: usize,
        min_concurrency: usize,
        max_concurrency: usize,
    ) -> Self {
        let min_c = min_concurrency.max(1);
        let max_c = max_concurrency.max(min_c);
        let init_c = initial_concurrency.clamp(min_c, max_c);
        Self {
            origins: Arc::new(RwLock::new(HashMap::new())),
            failure_threshold: failure_threshold.max(2),
            cooldown_ns: cooldown_ns.max(10_000_000),
            initial_concurrency: init_c,
            min_concurrency: min_c,
            max_concurrency: max_c,
            min_timeout_ns: 2_000_000_000,   // 2 s floor
            max_timeout_ns: 120_000_000_000, // 120 s ceiling
        }
    }

    /// Checks circuit-breaker health for `origin` and acquires an AIMD-controlled concurrency permit.
    pub async fn acquire_origin_permit(&self, origin: &str) -> Result<OwnedSemaphorePermit> {
        let now_ns = monotonic_now_ns();
        let sem = {
            let mut guard = self
                .origins
                .write()
                .map_err(|_| Error::Network("HostHealthTracker lock poisoned".to_string()))?;
            let state = guard.entry(origin.to_string()).or_insert_with(|| {
                let cap = self.initial_concurrency;
                OriginState {
                    snapshot: HostHealthSnapshot {
                        origin: origin.to_string(),
                        circuit_state: CircuitState::Closed,
                        ewma_ttfb_ns: 150_000_000, // 150 ms initial prior
                        ewma_bytes_per_sec: 0.0,
                        aimd_concurrency_limit: cap,
                        recommended_timeout_ns: 30_000_000_000,
                        total_requests: 0,
                        total_failures: 0,
                        total_throttles: 0,
                        consecutive_failures: 0,
                        last_updated_ns: now_ns,
                    },
                    success_streak: 0,
                    min_concurrency: self.min_concurrency,
                    max_concurrency: self.max_concurrency,
                    semaphore: Arc::new(Semaphore::new(cap)),
                    semaphore_capacity: cap,
                }
            });

            match state.snapshot.circuit_state {
                CircuitState::Open { open_until_ns } => {
                    if now_ns < open_until_ns {
                        let remaining_ms = (open_until_ns - now_ns) / 1_000_000;
                        return Err(Error::Network(format!(
                            "HTTP circuit breaker OPEN for origin '{origin}' ({remaining_ms} ms cooldown remaining)"
                        )));
                    }
                    // Cooldown elapsed -> transition to HalfOpen probe
                    state.snapshot.circuit_state = CircuitState::HalfOpen;
                }
                CircuitState::Closed | CircuitState::HalfOpen => {}
            }

            Arc::clone(&state.semaphore)
        };

        sem.acquire_owned()
            .await
            .map_err(|_| Error::Network(format!("semaphore closed for origin '{origin}'")))
    }

    /// Records a completed HTTP exchange and updates EWMA TTFB, throughput, AIMD concurrency, and circuit state.
    pub fn record_outcome(
        &self,
        origin: &str,
        status: Option<u16>,
        ttfb_ns: i64,
        elapsed_ns: i64,
        bytes_transferred: usize,
    ) {
        let now_ns = monotonic_now_ns();
        let Ok(mut guard) = self.origins.write() else {
            return;
        };
        let Some(state) = guard.get_mut(origin) else {
            return;
        };

        state.snapshot.total_requests += 1;
        state.snapshot.last_updated_ns = now_ns;

        let is_throttle = matches!(status, Some(429 | 503));
        let is_server_or_net_fail = match status {
            Some(code) => code == 408 || code == 429 || code >= 500,
            None => true,
        };

        if !is_server_or_net_fail {
            // Healthy response (2xx / 3xx / non-transient 4xx like 404 NotFound)
            state.snapshot.consecutive_failures = 0;
            state.snapshot.circuit_state = CircuitState::Closed;
            state.success_streak = state.success_streak.saturating_add(1);

            // Update EWMA TTFB (alpha = 0.25)
            if ttfb_ns > 0 {
                state.snapshot.ewma_ttfb_ns = if state.snapshot.total_requests <= 1 {
                    ttfb_ns
                } else {
                    ((state.snapshot.ewma_ttfb_ns as f64) * 0.75 + (ttfb_ns as f64) * 0.25) as i64
                };
                state.snapshot.recommended_timeout_ns = (state.snapshot.ewma_ttfb_ns.saturating_mul(6))
                    .clamp(self.min_timeout_ns, self.max_timeout_ns);
            }

            // Update EWMA throughput
            if bytes_transferred > 0 && elapsed_ns > 0 {
                let inst_bps = (bytes_transferred as f64) / ((elapsed_ns as f64) / 1_000_000_000.0);
                state.snapshot.ewma_bytes_per_sec = if state.snapshot.ewma_bytes_per_sec <= 0.0 {
                    inst_bps
                } else {
                    state.snapshot.ewma_bytes_per_sec * 0.75 + inst_bps * 0.25
                };
            }

            // AIMD Additive Increase: every 4 consecutive healthy requests, step concurrency up by +1
            if state.success_streak >= 4 && state.snapshot.aimd_concurrency_limit < state.max_concurrency {
                state.success_streak = 0;
                let next_limit = (state.snapshot.aimd_concurrency_limit + 1).min(state.max_concurrency);
                state.snapshot.aimd_concurrency_limit = next_limit;
                if next_limit > state.semaphore_capacity {
                    state.semaphore.add_permits(next_limit - state.semaphore_capacity);
                    state.semaphore_capacity = next_limit;
                }
            }
        } else {
            // Failure or throttle
            state.success_streak = 0;
            state.snapshot.total_failures += 1;
            if is_throttle {
                state.snapshot.total_throttles += 1;
            }
            state.snapshot.consecutive_failures = state.snapshot.consecutive_failures.saturating_add(1);

            // AIMD Multiplicative Decrease on 429 / 503 / network failure
            let halved = (state.snapshot.aimd_concurrency_limit / 2).max(state.min_concurrency);
            if halved < state.snapshot.aimd_concurrency_limit {
                state.snapshot.aimd_concurrency_limit = halved;
                // Replace semaphore for future callers so new concurrency cap takes effect cleanly
                state.semaphore = Arc::new(Semaphore::new(halved));
                state.semaphore_capacity = halved;
            }

            // Trip circuit breaker if consecutive failures reach threshold (or HalfOpen probe fails)
            if matches!(state.snapshot.circuit_state, CircuitState::HalfOpen)
                || state.snapshot.consecutive_failures >= self.failure_threshold
            {
                state.snapshot.circuit_state = CircuitState::Open {
                    open_until_ns: now_ns.saturating_add(self.cooldown_ns),
                };
            }
        }
    }

    /// Returns the current health snapshot for `origin`, if tracked.
    pub fn snapshot(&self, origin: &str) -> Option<HostHealthSnapshot> {
        self.origins
            .read()
            .ok()?
            .get(origin)
            .map(|s| s.snapshot.clone())
    }

    /// Returns snapshots for all tracked origins.
    pub fn all_snapshots(&self) -> Vec<HostHealthSnapshot> {
        self.origins
            .read()
            .map(|g| g.values().map(|s| s.snapshot.clone()).collect())
            .unwrap_or_default()
    }
}
