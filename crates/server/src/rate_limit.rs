//! In-memory login rate limiting, keyed by peer address.
//!
//! Five failed logins lock an address for the rest of a one-minute window.
//! The counters live in memory only: a restart clears them, like the proxy's
//! connection state.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// Failed logins allowed per window.
pub const MAX_FAILURES: u32 = 5;
/// The failure window.
pub const WINDOW: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy)]
struct Failures {
    count: u32,
    started: Instant,
}

/// A shared failure counter with a fixed window per key.
///
/// [`RateLimiter::check`] is the gate; [`RateLimiter::record_failure`] and
/// [`RateLimiter::record_success`] update it. Clones share the same counters.
#[derive(Debug, Clone, Default)]
pub struct RateLimiter {
    failures: Arc<Mutex<HashMap<IpAddr, Failures>>>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// `Ok(())` when `key` may try again, `Err(wait)` when it is locked out.
    pub fn check(&self, key: &IpAddr, now: Instant) -> Result<(), Duration> {
        let mut failures = self.lock();
        let Some(entry) = failures.get(key) else {
            return Ok(());
        };
        let elapsed = now.saturating_duration_since(entry.started);
        if elapsed >= WINDOW {
            failures.remove(key);
            return Ok(());
        }
        if entry.count >= MAX_FAILURES {
            return Err(WINDOW - elapsed);
        }
        Ok(())
    }

    /// Counts one failed attempt, starting a window when needed.
    pub fn record_failure(&self, key: IpAddr, now: Instant) {
        let mut failures = self.lock();
        let entry = failures.entry(key).or_insert(Failures {
            count: 0,
            started: now,
        });
        if now.saturating_duration_since(entry.started) >= WINDOW {
            *entry = Failures {
                count: 1,
                started: now,
            };
        } else {
            entry.count += 1;
        }
    }

    /// Clears the failures for `key` after a successful login.
    pub fn record_success(&self, key: &IpAddr) {
        self.lock().remove(key);
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<IpAddr, Failures>> {
        self.failures.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::IpAddr,
        time::{Duration, Instant},
    };

    use super::{MAX_FAILURES, RateLimiter, WINDOW};

    fn loopback() -> IpAddr {
        "127.0.0.1".parse().expect("an address")
    }

    fn other() -> IpAddr {
        "127.0.0.2".parse().expect("an address")
    }

    #[test]
    fn five_failures_lock_the_key_for_the_rest_of_the_window() {
        let limiter = RateLimiter::new();
        let now = Instant::now();
        for _ in 0..MAX_FAILURES {
            limiter.record_failure(loopback(), now);
        }
        assert!(limiter.check(&loopback(), now).is_err());
        assert!(
            limiter
                .check(&loopback(), now + Duration::from_secs(59))
                .is_err(),
            "the window has not elapsed"
        );
        assert!(
            limiter.check(&loopback(), now + WINDOW).is_ok(),
            "the window expires"
        );
    }

    #[test]
    fn a_success_resets_the_key() {
        let limiter = RateLimiter::new();
        let now = Instant::now();
        for _ in 0..MAX_FAILURES {
            limiter.record_failure(loopback(), now);
        }
        limiter.record_success(&loopback());
        assert!(limiter.check(&loopback(), now).is_ok());
    }

    #[test]
    fn keys_are_independent() {
        let limiter = RateLimiter::new();
        let now = Instant::now();
        for _ in 0..MAX_FAILURES {
            limiter.record_failure(loopback(), now);
        }
        assert!(limiter.check(&loopback(), now).is_err());
        assert!(limiter.check(&other(), now).is_ok());
    }

    #[test]
    fn a_failure_after_the_window_starts_a_new_one() {
        let limiter = RateLimiter::new();
        let now = Instant::now();
        for _ in 0..MAX_FAILURES {
            limiter.record_failure(loopback(), now);
        }
        limiter.record_failure(loopback(), now + WINDOW);
        assert!(
            limiter.check(&loopback(), now + WINDOW).is_ok(),
            "one failure in the new window does not lock"
        );
    }
}
