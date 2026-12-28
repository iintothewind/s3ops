//! Which S3 failures are retried, and the retry loop around SDK calls (TRF-7). The SDK's own
//! retries are disabled.

use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};

use super::{describe, s3_error};
use crate::config::NetworkSettings;
use crate::transfer::{Failure, RetryNote, backoff};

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

pub(super) fn sdk_failure<E>(e: SdkError<E>) -> Failure
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
{
    Failure::Error(s3_error(e).to_string())
}

/// Runs `op` until it succeeds, fails with a non-retryable error, or `max_retries` retries are
/// used. `on_retry` runs before each retry with why the attempt failed (e.g. to roll back
/// progress of the failed attempt and report it).
pub(crate) async fn with_retry<T, E, Fut>(
    net: &NetworkSettings,
    op: impl FnMut() -> Fut,
    on_retry: impl FnMut(&RetryNote),
) -> Result<T, Failure>
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    Fut: Future<Output = Result<T, SdkError<E>>>,
{
    retry_sdk(net, op, on_retry).await.map_err(|e| sdk_failure(*e))
}

/// `with_retry` that hands back the final SDK error, for callers that inspect it.
pub(crate) async fn retry_sdk<T, E, Fut>(
    net: &NetworkSettings,
    mut op: impl FnMut() -> Fut,
    mut on_retry: impl FnMut(&RetryNote),
) -> Result<T, Box<SdkError<E>>>
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    Fut: Future<Output = Result<T, SdkError<E>>>,
{
    let mut attempt = 0;
    loop {
        match op().await {
            Ok(value) => return Ok(value),
            Err(e) if attempt < net.max_retries && is_retryable(&e) => {
                let delay = backoff(attempt, net);
                on_retry(&RetryNote {
                    retry: attempt + 1,
                    max_retries: net.max_retries,
                    delay,
                    reason: reason(&e),
                });
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
            Err(e) => return Err(Box::new(e)),
        }
    }
}

/// Why an attempt failed: the S3 error, prefixed with the HTTP status when a response arrived.
fn reason<E>(err: &SdkError<E>) -> String
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
{
    let what = describe(err);
    match status(err) {
        Some(code) => format!("HTTP {code}: {what}"),
        None => what.to_string(),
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
}
