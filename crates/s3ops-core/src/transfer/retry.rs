//! Exponential backoff between request retries (TRF-7).

use std::time::Duration;

use crate::config::NetworkSettings;

/// Upper bound of the delay before retry `attempt` (0-based): base × 2^attempt, capped.
pub fn backoff_cap(attempt: u32, base_ms: u32, max_ms: u32) -> Duration {
    let ms = u64::from(base_ms).saturating_mul(1u64 << attempt.min(32));
    Duration::from_millis(ms.min(u64::from(max_ms)))
}

/// Delay with jitter in [cap/2, cap] so parallel parts do not retry in lockstep.
pub(crate) fn backoff(attempt: u32, net: &NetworkSettings) -> Duration {
    let cap = backoff_cap(attempt, net.retry_base_ms, net.retry_max_ms);
    let fraction = 0.5 + f64::from(getrandom::u32().unwrap_or(u32::MAX / 2)) / f64::from(u32::MAX) / 2.0;
    cap.mul_f64(fraction)
}

/// A failed attempt about to be retried, handed to `on_retry`.
#[derive(Debug)]
pub(crate) struct RetryNote {
    /// 1-based number of the retry that follows.
    pub retry: u32,
    pub max_retries: u32,
    pub delay: Duration,
    pub reason: String,
}

impl std::fmt::Display for RetryNote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}; retry {}/{} in {:.1}s",
            self.reason,
            self.retry,
            self.max_retries,
            self.delay.as_secs_f64()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff_cap(0, 1000, 30_000), Duration::from_secs(1));
        assert_eq!(backoff_cap(3, 1000, 30_000), Duration::from_secs(8));
        assert_eq!(backoff_cap(5, 1000, 30_000), Duration::from_secs(30));
        assert_eq!(backoff_cap(60, 60_000, 300_000), Duration::from_secs(300));
    }

    #[test]
    fn retry_note_reads_well() {
        let note = RetryNote {
            retry: 2,
            max_retries: 5,
            delay: Duration::from_millis(1500),
            reason: "HTTP 400: RequestTimeout".into(),
        };
        assert_eq!(note.to_string(), "HTTP 400: RequestTimeout; retry 2/5 in 1.5s");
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
