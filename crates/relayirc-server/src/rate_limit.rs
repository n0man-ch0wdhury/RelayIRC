//! Token-bucket flood protection.

use std::time::Duration;

use tokio::time::Instant;

/// Allows `burst` messages at once and `rate` per second after that.
#[derive(Debug)]
pub struct TokenBucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    updated: Instant,
}

impl TokenBucket {
    pub fn new(rate: f64, burst: f64, now: Instant) -> Self {
        let burst = burst.max(1.0);
        Self {
            rate: rate.max(0.001),
            burst,
            tokens: burst,
            updated: now,
        }
    }

    /// Takes one token, returning how long the caller must wait before acting
    /// on it. The caller is expected to wait, so the debt never exceeds one
    /// message.
    pub fn take(&mut self, now: Instant) -> Duration {
        self.take_part(now, 1.0)
    }

    /// The same for a fraction of a token.
    pub fn take_part(&mut self, now: Instant, tokens: f64) -> Duration {
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        self.updated = now;
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst) - tokens;
        Duration::from_secs_f64((-self.tokens).max(0.0) / self.rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_then_sustained_rate() {
        let mut now = Instant::now();
        let start = now;
        let mut bucket = TokenBucket::new(5.0, 10.0, now);
        for _ in 0..10 {
            assert_eq!(bucket.take(now), Duration::ZERO);
        }
        for _ in 0..50 {
            now += bucket.take(now);
        }
        let elapsed = (now - start).as_secs_f64();
        assert!((elapsed - 10.0).abs() < 0.01, "50 messages took {elapsed}s");
    }

    #[test]
    fn refill_is_capped_at_burst() {
        let now = Instant::now();
        let mut bucket = TokenBucket::new(5.0, 3.0, now);
        let later = now + Duration::from_secs(3600);
        for _ in 0..3 {
            assert_eq!(bucket.take(later), Duration::ZERO);
        }
        assert!(bucket.take(later) > Duration::ZERO);
    }
}
