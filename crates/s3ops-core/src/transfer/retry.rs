//! Request retries with exponential backoff (TRF-7). The SDK's own retries are disabled.

use std::time::Duration;

use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};

use super::Failure;
use crate::config::NetworkSettings;

const THROTTLING_CODES: [&str; 7] = [
    "SlowDown",
    "Throttling",
    "ThrottlingException",
    "RequestTimeout",
    "RequestTimeoutException",
    "InternalError",
    "ServiceUnavailable",
];

/// Server responses worth retrying: 5xx, 429 and throttling/timeout error codes.
pub fn retryable_response(status: u16, code: Option<&str>) -> bool {
    status >= 500 || status == 429 || code.is_some_and(|c| THROTTLING_CODES.contains(&c))
}

pub fn is_retryable<E: ProvideErrorMetadata>(err: &SdkError<E>) -> bool {
    match err {
        SdkError::TimeoutError(_) | SdkError::DispatchFailure(_) | SdkError::ResponseError(_) => true,
        SdkError::ServiceError(e) => retryable_response(e.raw().status().as_u16(), err.code()),
        _ => false,
    }
}

/// Upper bound of the delay before retry `attempt` (0-based): base × 2^attempt, capped.
pub fn backoff_cap(attempt: u32, base_ms: u32, max_ms: u32) -> Duration {
    let ms = u64::from(base_ms).saturating_mul(1u64 << attempt.min(32));
    Duration::from_millis(ms.min(u64::from(max_ms)))
}

/// Delay with jitter in [cap/2, cap] so parallel parts do not retry in lockstep.
pub(super) fn backoff(attempt: u32, net: &NetworkSettings) -> Duration {
    let cap = backoff_cap(attempt, net.retry_base_ms, net.retry_max_ms);
    let fraction = 0.5 + f64::from(getrandom::u32().unwrap_or(u32::MAX / 2)) / f64::from(u32::MAX) / 2.0;
    cap.mul_f64(fraction)
}

/// Runs `op` until it succeeds, fails with a non-retryable error, or `max_retries` retries are
/// used. `on_retry` runs before each retry (e.g. to roll back progress of the failed attempt).
pub(crate) async fn with_retry<T, E, Fut>(
    net: &NetworkSettings,
    op: impl FnMut() -> Fut,
    on_retry: impl FnMut(),
) -> Result<T, Failure>
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    Fut: Future<Output = Result<T, SdkError<E>>>,
{
    retry_sdk(net, op, on_retry).await.map_err(|e| Failure::sdk(*e))
}

/// `with_retry` that hands back the final SDK error, for callers that inspect it.
pub(crate) async fn retry_sdk<T, E, Fut>(
    net: &NetworkSettings,
    mut op: impl FnMut() -> Fut,
    mut on_retry: impl FnMut(),
) -> Result<T, Box<SdkError<E>>>
where
    E: ProvideErrorMetadata,
    Fut: Future<Output = Result<T, SdkError<E>>>,
{
    let mut attempt = 0;
    loop {
        match op().await {
            Ok(value) => return Ok(value),
            Err(e) if attempt < net.max_retries && is_retryable(&e) => {
                on_retry();
                tokio::time::sleep(backoff(attempt, net)).await;
                attempt += 1;
            }
            Err(e) => return Err(Box::new(e)),
        }
    }
}

/// HTTP status of a failed request, when a response arrived.
pub(crate) fn status<E>(err: &SdkError<E>) -> Option<u16> {
    err.raw_response().map(|r| r.status().as_u16())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn which_responses_retry() {
        assert!(retryable_response(500, None));
        assert!(retryable_response(503, Some("SlowDown")));
        assert!(retryable_response(429, None));
        assert!(retryable_response(400, Some("RequestTimeout")));
        assert!(!retryable_response(403, Some("AccessDenied")));
        assert!(!retryable_response(404, Some("NoSuchBucket")));
    }

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff_cap(0, 1000, 30_000), Duration::from_secs(1));
        assert_eq!(backoff_cap(3, 1000, 30_000), Duration::from_secs(8));
        assert_eq!(backoff_cap(5, 1000, 30_000), Duration::from_secs(30));
        assert_eq!(backoff_cap(60, 60_000, 300_000), Duration::from_secs(300));
    }

    #[test]
    fn jitter_stays_within_half_to_full_cap() {
        let net = NetworkSettings::default();
        for attempt in 0..6 {
            let cap = backoff_cap(attempt, net.retry_base_ms, net.retry_max_ms);
            let d = backoff(attempt, &net);
            assert!(d >= cap / 2 && d <= cap, "{d:?} vs {cap:?}");
        }
    }
}
