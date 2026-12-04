//! Live per-endpoint counters and a smoothed latency estimate.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Sentinel for "no latency sample yet" in the packed EWMA cell.
const NO_SAMPLE: u64 = u64::MAX;

/// Counters for one endpoint, shared across the tasks that use it.
///
/// Every field is an atomic so readers never block a tunnel. Relaxed ordering
/// is enough: these are independent statistics, not synchronization.
#[derive(Debug)]
pub struct EndpointStats {
    in_flight: AtomicUsize,
    attempts: AtomicU64,
    successes: AtomicU64,
    failures: AtomicU64,
    /// Exponentially weighted latency in milliseconds, or [`NO_SAMPLE`].
    latency_ms: AtomicU64,
}

impl Default for EndpointStats {
    fn default() -> Self {
        Self::new()
    }
}

impl EndpointStats {
    pub fn new() -> Self {
        Self {
            in_flight: AtomicUsize::new(0),
            attempts: AtomicU64::new(0),
            successes: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            latency_ms: AtomicU64::new(NO_SAMPLE),
        }
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Relaxed)
    }

    /// Starts an attempt: `in_flight` and `attempts` increment.
    pub fn begin(&self) {
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        self.attempts.fetch_add(1, Ordering::Relaxed);
    }

    /// Marks the end of an attempt. Saturates at zero.
    pub fn end(&self) {
        let mut current = self.in_flight.load(Ordering::Relaxed);
        while current > 0 {
            match self.in_flight.compare_exchange_weak(
                current,
                current - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    /// Records a successful attempt and folds its latency into the EWMA:
    /// `next = (prev * 3 + sample) / 4`, seeded by the first sample.
    pub fn record_success(&self, latency_ms: u64) {
        self.successes.fetch_add(1, Ordering::Relaxed);
        let mut previous = self.latency_ms.load(Ordering::Relaxed);
        loop {
            let next = if previous == NO_SAMPLE {
                latency_ms
            } else {
                previous.saturating_mul(3).saturating_add(latency_ms) / 4
            };
            match self.latency_ms.compare_exchange_weak(
                previous,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => previous = actual,
            }
        }
    }

    pub fn record_failure(&self) {
        self.failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn attempts(&self) -> u64 {
        self.attempts.load(Ordering::Relaxed)
    }

    pub fn successes(&self) -> u64 {
        self.successes.load(Ordering::Relaxed)
    }

    pub fn failures(&self) -> u64 {
        self.failures.load(Ordering::Relaxed)
    }

    /// The smoothed latency, `None` until the first successful sample.
    pub fn latency_ms(&self) -> Option<u64> {
        match self.latency_ms.load(Ordering::Relaxed) {
            NO_SAMPLE => None,
            sample => Some(sample),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_is_none_before_any_sample() {
        assert_eq!(EndpointStats::new().latency_ms(), None);
    }

    #[test]
    fn first_sample_seeds_the_ewma() {
        let stats = EndpointStats::new();
        stats.record_success(100);
        assert_eq!(stats.latency_ms(), Some(100));
    }

    #[test]
    fn later_samples_fold_into_the_ewma() {
        let stats = EndpointStats::new();
        stats.record_success(100);
        stats.record_success(200);
        // (100 * 3 + 200) / 4
        assert_eq!(stats.latency_ms(), Some(125));
        stats.record_success(0);
        // (125 * 3 + 0) / 4 = 93.75, truncated
        assert_eq!(stats.latency_ms(), Some(93));
    }

    #[test]
    fn in_flight_increments_on_begin_and_saturates_at_zero() {
        let stats = EndpointStats::new();
        assert_eq!(stats.in_flight(), 0);
        stats.begin();
        stats.begin();
        assert_eq!(stats.in_flight(), 2);
        stats.end();
        assert_eq!(stats.in_flight(), 1);
        stats.end();
        assert_eq!(stats.in_flight(), 0);
        stats.end();
        assert_eq!(stats.in_flight(), 0, "an extra end must not underflow");
    }

    #[test]
    fn attempts_increment_on_begin() {
        let stats = EndpointStats::new();
        assert_eq!(stats.attempts(), 0);
        stats.begin();
        assert_eq!(stats.attempts(), 1);
        stats.begin();
        assert_eq!(stats.attempts(), 2);
        stats.end();
        assert_eq!(stats.attempts(), 2, "end does not change the attempt count");
    }

    #[test]
    fn successes_and_failures_are_counted() {
        let stats = EndpointStats::new();
        stats.record_success(10);
        stats.record_success(20);
        stats.record_failure();
        assert_eq!(stats.successes(), 2);
        assert_eq!(stats.failures(), 1);
    }
}
