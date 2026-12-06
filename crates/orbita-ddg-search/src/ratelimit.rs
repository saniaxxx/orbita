//! A token-bucket rate limiter for outgoing DuckDuckGo requests.
//!
//! The bucket starts full (`RATE_LIMIT_PER_MIN` tokens) and refills at
//! `RATE_LIMIT_PER_MIN` requests per minute. When it is empty the request is
//! refused with 429 instead of being queued: a queue would make the station
//! wait behind an already-blocked upstream, and a refused request never
//! reaches DuckDuckGo, so it cannot deepen a block.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::clock::Clock;

struct State {
    tokens: f64,
    updated_millis: u64,
}

pub struct RateLimiter {
    inner: Mutex<State>,
    capacity: f64,
    refill_per_second: f64,
    clock: Arc<dyn Clock>,
}

impl RateLimiter {
    /// `per_minute` is both the burst size and the refill rate; it must be
    /// positive.
    pub fn new(per_minute: u32, clock: Arc<dyn Clock>) -> Self {
        assert!(per_minute > 0, "rate limit must be positive");
        let capacity = f64::from(per_minute);
        let now = clock.now_millis();
        Self {
            inner: Mutex::new(State {
                tokens: capacity,
                updated_millis: now,
            }),
            capacity,
            refill_per_second: capacity / Duration::from_secs(60).as_secs_f64(),
            clock,
        }
    }

    /// Consume one token if available. Never waits.
    pub fn try_acquire(&self) -> bool {
        let mut state = self.inner.lock().expect("rate limiter mutex poisoned");
        let now = self.clock.now_millis();
        let elapsed_seconds = now.saturating_sub(state.updated_millis) as f64 / 1000.0;
        state.tokens = (state.tokens + elapsed_seconds * self.refill_per_second).min(self.capacity);
        state.updated_millis = now;
        if state.tokens >= 1.0 {
            state.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Tokens currently available, including refill since the last request
    /// (for diagnostics and tests). Does not mutate the bucket.
    pub fn available(&self) -> f64 {
        let state = self.inner.lock().expect("rate limiter mutex poisoned");
        let now = self.clock.now_millis();
        let elapsed_seconds = now.saturating_sub(state.updated_millis) as f64 / 1000.0;
        (state.tokens + elapsed_seconds * self.refill_per_second).min(self.capacity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::MockClock;

    #[test]
    fn allows_the_burst_then_refuses() {
        let clock = Arc::new(MockClock::new(0));
        let limiter = RateLimiter::new(3, clock);
        assert!(limiter.try_acquire());
        assert!(limiter.try_acquire());
        assert!(limiter.try_acquire());
        assert!(!limiter.try_acquire(), "burst exhausted");
    }

    #[test]
    fn refills_at_the_configured_rate() {
        let clock = Arc::new(MockClock::new(0));
        let limiter = RateLimiter::new(60, clock.clone()); // one per second
        for _ in 0..60 {
            assert!(limiter.try_acquire());
        }
        assert!(!limiter.try_acquire());
        clock.advance(1_000);
        assert!(limiter.try_acquire(), "one token after one second");
        assert!(!limiter.try_acquire());
    }

    #[test]
    fn never_exceeds_the_burst_capacity_while_idle() {
        let clock = Arc::new(MockClock::new(0));
        let limiter = RateLimiter::new(2, clock.clone());
        assert!(limiter.try_acquire());
        assert!(limiter.try_acquire());
        clock.advance(3_600_000); // an hour idle
        assert_eq!(limiter.available(), 2.0, "capped at capacity");
    }
}
