//! Request bodies that report progress per 64 KiB frame and honour a shared bandwidth limit
//! (TRF-8, `network.upload_limit_kibps`).

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::time::Instant;

use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use tokio::time::Sleep;

const FRAME: usize = 64 * 1024;

/// Token bucket without burst: each reservation is scheduled after the previous one at
/// `bytes_per_sec`, so the long-run rate never exceeds the limit across all users.
pub struct RateLimiter {
    bytes_per_sec: f64,
    next_free: Mutex<Instant>,
}

impl RateLimiter {
    /// `None` for 0 (= unlimited).
    pub fn new(kib_per_sec: u32) -> Option<Arc<Self>> {
        (kib_per_sec > 0).then(|| {
            Arc::new(Self {
                bytes_per_sec: f64::from(kib_per_sec) * 1024.0,
                next_free: Mutex::new(Instant::now()),
            })
        })
    }

    /// Reserves `bytes`; returns how long to wait before sending them.
    pub fn reserve(&self, bytes: usize) -> Duration {
        let now = Instant::now();
        let mut next_free = self.next_free.lock().expect("rate limiter poisoned");
        let start = (*next_free).max(now);
        *next_free = start + Duration::from_secs_f64(bytes as f64 / self.bytes_per_sec);
        start - now
    }
}

/// In-memory body sent in 64 KiB frames. Each frame adds to `progress` (task total) and
/// `attempt` (this request only, so a failed attempt can be rolled back).
pub struct ProgressBody {
    data: Bytes,
    pos: usize,
    progress: Arc<AtomicU64>,
    attempt: Arc<AtomicU64>,
    limiter: Option<Arc<RateLimiter>>,
    wait: Option<Pin<Box<Sleep>>>,
}

impl ProgressBody {
    pub fn new(
        data: Bytes,
        progress: Arc<AtomicU64>,
        attempt: Arc<AtomicU64>,
        limiter: Option<Arc<RateLimiter>>,
    ) -> Self {
        Self {
            data,
            pos: 0,
            progress,
            attempt,
            limiter,
            wait: None,
        }
    }
}

impl Body for ProgressBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let this = &mut *self;
        if this.pos >= this.data.len() {
            return Poll::Ready(None);
        }
        let len = FRAME.min(this.data.len() - this.pos);
        if this.wait.is_none()
            && let Some(limiter) = &this.limiter
        {
            let delay = limiter.reserve(len);
            if !delay.is_zero() {
                this.wait = Some(Box::pin(tokio::time::sleep(delay)));
            }
        }
        if let Some(wait) = this.wait.as_mut() {
            if wait.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            this.wait = None;
        }
        let frame = this.data.slice(this.pos..this.pos + len);
        this.pos += len;
        this.progress.fetch_add(len as u64, Ordering::Relaxed);
        this.attempt.fetch_add(len as u64, Ordering::Relaxed);
        Poll::Ready(Some(Ok(Frame::data(frame))))
    }

    fn is_end_stream(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact((self.data.len() - self.pos) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_spaces_reservations() {
        let limiter = RateLimiter::new(1).unwrap(); // 1024 B/s
        assert!(limiter.reserve(1024) < Duration::from_millis(5));
        let second = limiter.reserve(512);
        assert!(second > Duration::from_millis(950) && second <= Duration::from_secs(1));
        let third = limiter.reserve(1);
        assert!(third > Duration::from_millis(1450));
        assert!(RateLimiter::new(0).is_none());
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn body_reports_progress_per_frame_and_throttles() {
        let progress = Arc::new(AtomicU64::new(0));
        let attempt = Arc::new(AtomicU64::new(0));
        let data = Bytes::from(vec![7u8; 3 * FRAME + 10]);
        // 64 KiB/s: four frames need about three seconds after the first.
        let limiter = RateLimiter::new(64);
        let mut body = ProgressBody::new(data, progress.clone(), attempt.clone(), limiter);
        assert_eq!(body.size_hint().exact(), Some((3 * FRAME + 10) as u64));

        let start = tokio::time::Instant::now();
        let mut total = 0;
        while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
            total += frame.unwrap().into_data().unwrap().len();
            assert_eq!(progress.load(Ordering::Relaxed), total as u64);
        }
        assert_eq!(total, 3 * FRAME + 10);
        assert_eq!(attempt.load(Ordering::Relaxed), total as u64);
        assert!(start.elapsed() >= Duration::from_secs(3));
        assert!(body.is_end_stream());
    }
}
