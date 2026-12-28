//! Global token bucket shared by every connection.

use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub struct RateLimiter {
    rate: f64,
    burst: f64,
    inner: Mutex<(f64, Instant)>, // (tokens, last refill)
}

impl RateLimiter {
    pub fn new(bytes_per_sec: u64) -> Self {
        let rate = bytes_per_sec.max(1) as f64;
        // allow ~250 ms worth of burst so small limits stay smooth
        let burst = (rate / 4.0).max(16.0 * 1024.0);
        Self {
            rate,
            burst,
            inner: Mutex::new((burst, Instant::now())),
        }
    }

    /// Wait until `n` bytes may be consumed.
    pub async fn acquire(&self, n: usize) {
        let mut need = n as f64;
        loop {
            let wait = {
                let mut g = self.inner.lock().await;
                let now = Instant::now();
                let (tokens, last) = &mut *g;
                *tokens =
                    (*tokens + now.duration_since(*last).as_secs_f64() * self.rate).min(self.burst);
                *last = now;
                let take = need.min(*tokens);
                *tokens -= take;
                need -= take;
                if need <= 0.0 {
                    return;
                }
                Duration::from_secs_f64((need.min(self.burst)) / self.rate)
            };
            tokio::time::sleep(wait).await;
        }
    }
}
