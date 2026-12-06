//! Live per-endpoint counters and a smoothed latency estimate.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Sentinel for "no latency sample yet" in the packed EWMA cell.
const NO_SAMPLE: u64 = u64::MAX;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrafficSnapshot {
    pub attempts: u64,
    pub successes: u64,
    pub failures: u64,
    pub upload_bytes: u64,
    pub download_bytes: u64,
    pub known_upload_attempts: u64,
    pub complete_download_attempts: u64,
    pub send_failures: u64,
    pub cancelled_downloads: u64,
    pub download_errors: u64,
}

impl TrafficSnapshot {
    pub fn merge(&mut self, other: TrafficSnapshot) {
        self.attempts = self.attempts.saturating_add(other.attempts);
        self.successes = self.successes.saturating_add(other.successes);
        self.failures = self.failures.saturating_add(other.failures);
        self.upload_bytes = self.upload_bytes.saturating_add(other.upload_bytes);
        self.download_bytes = self.download_bytes.saturating_add(other.download_bytes);
        self.known_upload_attempts = self
            .known_upload_attempts
            .saturating_add(other.known_upload_attempts);
        self.complete_download_attempts = self
            .complete_download_attempts
            .saturating_add(other.complete_download_attempts);
        self.send_failures = self.send_failures.saturating_add(other.send_failures);
        self.cancelled_downloads = self
            .cancelled_downloads
            .saturating_add(other.cancelled_downloads);
        self.download_errors = self.download_errors.saturating_add(other.download_errors);
    }
}

/// Independent counters; snapshots are not synchronized across columns.
#[derive(Debug, Default)]
pub struct TrafficCounters {
    attempts: AtomicU64,
    successes: AtomicU64,
    failures: AtomicU64,
    upload_bytes: AtomicU64,
    download_bytes: AtomicU64,
    known_upload_attempts: AtomicU64,
    complete_download_attempts: AtomicU64,
    send_failures: AtomicU64,
    cancelled_downloads: AtomicU64,
    download_errors: AtomicU64,
}

impl TrafficCounters {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_attempt(&self) {
        self.attempts.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_success(&self) {
        self.successes.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_failure(&self) {
        self.failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_upload(&self, bytes: u64) {
        self.upload_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn add_download(&self, bytes: u64) {
        self.download_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn record_known_upload(&self) {
        self.known_upload_attempts.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_complete_download(&self) {
        self.complete_download_attempts
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_send_failure(&self) {
        self.send_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_cancelled_download(&self) {
        self.cancelled_downloads.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_download_error(&self) {
        self.download_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> TrafficSnapshot {
        TrafficSnapshot {
            attempts: self.attempts.load(Ordering::Relaxed),
            successes: self.successes.load(Ordering::Relaxed),
            failures: self.failures.load(Ordering::Relaxed),
            upload_bytes: self.upload_bytes.load(Ordering::Relaxed),
            download_bytes: self.download_bytes.load(Ordering::Relaxed),
            known_upload_attempts: self.known_upload_attempts.load(Ordering::Relaxed),
            complete_download_attempts: self.complete_download_attempts.load(Ordering::Relaxed),
            send_failures: self.send_failures.load(Ordering::Relaxed),
            cancelled_downloads: self.cancelled_downloads.load(Ordering::Relaxed),
            download_errors: self.download_errors.load(Ordering::Relaxed),
        }
    }
}

/// Counters for one endpoint, shared across the tasks that use it.
///
/// Relaxed atomics track independent statistics without blocking a tunnel.
#[derive(Debug)]
pub struct EndpointStats {
    in_flight: AtomicUsize,
    traffic: TrafficCounters,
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
            traffic: TrafficCounters::new(),
            latency_ms: AtomicU64::new(NO_SAMPLE),
        }
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Relaxed)
    }

    pub fn traffic(&self) -> &TrafficCounters {
        &self.traffic
    }

    /// Starts an attempt: `in_flight` and `attempts` increment.
    pub fn begin(&self) {
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        self.traffic.begin_attempt();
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
        self.traffic.record_success();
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
        self.traffic.record_failure();
    }

    pub fn attempts(&self) -> u64 {
        self.traffic.attempts.load(Ordering::Relaxed)
    }

    pub fn successes(&self) -> u64 {
        self.traffic.successes.load(Ordering::Relaxed)
    }

    pub fn failures(&self) -> u64 {
        self.traffic.failures.load(Ordering::Relaxed)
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
    fn traffic_counters_track_each_column_independently() {
        let counters = TrafficCounters::new();
        let mut expected = TrafficSnapshot::default();
        assert_eq!(counters.snapshot(), expected);

        counters.begin_attempt();
        expected.attempts = 1;
        assert_eq!(counters.snapshot(), expected);

        counters.add_upload(120);
        expected.upload_bytes = 120;
        assert_eq!(counters.snapshot(), expected);

        counters.add_download(340);
        expected.download_bytes = 340;
        assert_eq!(counters.snapshot(), expected);

        counters.record_known_upload();
        expected.known_upload_attempts = 1;
        assert_eq!(counters.snapshot(), expected);

        counters.record_complete_download();
        expected.complete_download_attempts = 1;
        assert_eq!(counters.snapshot(), expected);

        counters.record_success();
        expected.successes = 1;
        assert_eq!(counters.snapshot(), expected);

        counters.record_failure();
        expected.failures = 1;
        assert_eq!(counters.snapshot(), expected);

        counters.record_send_failure();
        expected.send_failures = 1;
        assert_eq!(counters.snapshot(), expected);

        counters.record_cancelled_download();
        expected.cancelled_downloads = 1;
        assert_eq!(counters.snapshot(), expected);

        counters.record_download_error();
        expected.download_errors = 1;
        assert_eq!(counters.snapshot(), expected);
    }

    #[test]
    fn traffic_counters_accumulate_concurrent_updates() {
        let counters = TrafficCounters::new();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..1000 {
                        counters.begin_attempt();
                        counters.record_success();
                        counters.record_failure();
                        counters.add_upload(120);
                        counters.add_download(340);
                        counters.record_known_upload();
                        counters.record_complete_download();
                        counters.record_send_failure();
                        counters.record_cancelled_download();
                        counters.record_download_error();
                    }
                });
            }
        });
        counters.add_upload(0);
        counters.add_download(0);
        assert_eq!(
            counters.snapshot(),
            TrafficSnapshot {
                attempts: 4000,
                successes: 4000,
                failures: 4000,
                upload_bytes: 480_000,
                download_bytes: 1_360_000,
                known_upload_attempts: 4000,
                complete_download_attempts: 4000,
                send_failures: 4000,
                cancelled_downloads: 4000,
                download_errors: 4000,
            }
        );
    }

    #[test]
    fn traffic_snapshot_merge_adds_each_column() {
        let mut a = TrafficSnapshot {
            attempts: 1,
            successes: 2,
            failures: 3,
            upload_bytes: 4,
            download_bytes: 5,
            known_upload_attempts: 6,
            complete_download_attempts: 7,
            send_failures: 8,
            cancelled_downloads: 9,
            download_errors: 10,
        };
        a.merge(TrafficSnapshot {
            attempts: 11,
            successes: 12,
            failures: 13,
            upload_bytes: 14,
            download_bytes: 15,
            known_upload_attempts: 16,
            complete_download_attempts: 17,
            send_failures: 18,
            cancelled_downloads: 19,
            download_errors: 20,
        });
        a.merge(TrafficSnapshot::default());
        assert_eq!(
            a,
            TrafficSnapshot {
                attempts: 12,
                successes: 14,
                failures: 16,
                upload_bytes: 18,
                download_bytes: 20,
                known_upload_attempts: 22,
                complete_download_attempts: 24,
                send_failures: 26,
                cancelled_downloads: 28,
                download_errors: 30,
            }
        );
    }

    #[test]
    fn traffic_snapshot_merge_saturates() {
        let mut a = TrafficSnapshot {
            attempts: u64::MAX,
            successes: u64::MAX,
            failures: u64::MAX,
            upload_bytes: u64::MAX,
            download_bytes: u64::MAX,
            known_upload_attempts: u64::MAX,
            complete_download_attempts: u64::MAX,
            send_failures: u64::MAX,
            cancelled_downloads: u64::MAX,
            download_errors: u64::MAX,
        };
        let expected = a;
        a.merge(TrafficSnapshot {
            attempts: 2,
            successes: 2,
            failures: 2,
            upload_bytes: 2,
            download_bytes: 2,
            known_upload_attempts: 2,
            complete_download_attempts: 2,
            send_failures: 2,
            cancelled_downloads: 2,
            download_errors: 2,
        });
        assert_eq!(a, expected);
    }

    #[test]
    fn endpoint_stats_delegate_attempts_to_its_traffic_counters() {
        let stats = EndpointStats::new();
        stats.begin();
        stats.record_failure();
        assert_eq!(stats.traffic().snapshot().attempts, 1);
        assert_eq!(stats.attempts(), 1);
        assert_eq!(stats.failures(), 1);

        stats.record_success(100);
        stats.end();
        assert_eq!(
            stats.traffic().snapshot(),
            TrafficSnapshot {
                attempts: 1,
                successes: 1,
                failures: 1,
                ..TrafficSnapshot::default()
            }
        );
        assert_eq!(stats.successes(), 1);
        assert_eq!(stats.latency_ms(), Some(100));
        assert_eq!(stats.in_flight(), 0);
    }

    #[test]
    fn endpoint_stats_traffic_updates_are_visible_through_legacy_getters() {
        let stats = EndpointStats::new();
        stats.traffic().begin_attempt();
        stats.traffic().record_success();
        stats.traffic().record_failure();
        assert_eq!(stats.attempts(), 1);
        assert_eq!(stats.successes(), 1);
        assert_eq!(stats.failures(), 1);
        assert_eq!(stats.in_flight(), 0);
        assert_eq!(stats.latency_ms(), None);
    }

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
