//! In-memory health of the configured endpoints and the probe backoff.
//!
//! Health is observational: it records `unknown`, `healthy` or `dead` and never
//! changes an endpoint's `enabled` flag.

use std::{
    collections::HashMap,
    sync::RwLock,
    time::{Duration, Instant},
};

use crate::config::EndpointConfig;

/// The last known state of an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HealthStatus {
    /// Never probed, or not an endpoint known to the state.
    #[default]
    Unknown,
    /// The last probe succeeded.
    Healthy,
    /// The last probe failed.
    Dead,
}

/// A snapshot of one endpoint's health.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EndpointHealth {
    pub status: HealthStatus,
    pub latency_ms: Option<u64>,
    pub consecutive_failures: u32,
    pub last_checked: Option<Instant>,
}

/// Health of every configured endpoint, shared by the monitor and the router.
///
/// A [`std::sync::RwLock`] is enough: the critical sections are a few field
/// updates, and no lock is ever held across an await.
pub struct HealthState {
    endpoints: RwLock<HashMap<String, EndpointHealth>>,
}

impl Default for HealthState {
    fn default() -> Self {
        Self::new(&[])
    }
}

impl HealthState {
    pub fn new(endpoints: &[EndpointConfig]) -> Self {
        let entries = endpoints
            .iter()
            .map(|endpoint| (endpoint.id.clone(), EndpointHealth::default()))
            .collect();
        Self {
            endpoints: RwLock::new(entries),
        }
    }

    /// The status of `id`; an unknown id is `Unknown`.
    pub fn status(&self, id: &str) -> HealthStatus {
        self.snapshot(id)
            .map(|health| health.status)
            .unwrap_or(HealthStatus::Unknown)
    }

    /// A copy of `id`'s health, if the id is known.
    pub fn snapshot(&self, id: &str) -> Option<EndpointHealth> {
        self.read().get(id).copied()
    }

    /// Records a successful probe and its measured latency.
    pub fn record_success(&self, id: &str, latency: Duration) {
        let mut endpoints = self.write();
        let health = endpoints.entry(id.to_string()).or_default();
        health.status = HealthStatus::Healthy;
        health.latency_ms = Some(u64::try_from(latency.as_millis()).unwrap_or(u64::MAX));
        health.consecutive_failures = 0;
        health.last_checked = Some(Instant::now());
    }

    /// Records a failed probe; the first failure already marks the endpoint dead.
    pub fn record_failure(&self, id: &str) {
        let mut endpoints = self.write();
        let health = endpoints.entry(id.to_string()).or_default();
        health.status = HealthStatus::Dead;
        health.consecutive_failures = health.consecutive_failures.saturating_add(1);
        health.last_checked = Some(Instant::now());
    }

    /// True unless the endpoint is known to be dead.
    pub fn is_usable(&self, id: &str) -> bool {
        matches!(
            self.status(id),
            HealthStatus::Unknown | HealthStatus::Healthy
        )
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, HashMap<String, EndpointHealth>> {
        self.endpoints.read().unwrap_or_else(|err| err.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, HashMap<String, EndpointHealth>> {
        self.endpoints
            .write()
            .unwrap_or_else(|err| err.into_inner())
    }
}

/// The delay before the next probe: `interval * 2^failures`, capped at ten
/// intervals.
///
/// The exponent is bounded at 4 because `2^4` already exceeds the cap; that
/// keeps the shift small and the multiplication saturating.
pub fn next_delay(interval: Duration, consecutive_failures: u32) -> Duration {
    let factor = 1u32 << consecutive_failures.min(4);
    interval
        .saturating_mul(factor)
        .min(interval.saturating_mul(10))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EndpointConfig;

    fn endpoint(id: &str) -> EndpointConfig {
        EndpointConfig {
            id: id.into(),
            ..EndpointConfig::default()
        }
    }

    #[test]
    fn backoff_doubles_until_it_caps() {
        let interval = Duration::from_secs(1);
        let delays: Vec<u64> = (0..=5)
            .map(|failures| next_delay(interval, failures).as_secs())
            .collect();
        assert_eq!(delays, [1, 2, 4, 8, 10, 10]);
    }

    #[test]
    fn a_success_resets_failures_and_records_latency() {
        let state = HealthState::new(&[endpoint("ep_a")]);
        state.record_failure("ep_a");
        state.record_failure("ep_a");
        assert_eq!(state.status("ep_a"), HealthStatus::Dead);

        state.record_success("ep_a", Duration::from_millis(42));

        assert_eq!(state.status("ep_a"), HealthStatus::Healthy);
        let health = state.snapshot("ep_a").expect("configured endpoint");
        assert_eq!(health.consecutive_failures, 0);
        assert_eq!(health.latency_ms, Some(42));
        assert!(health.last_checked.is_some());
    }

    #[test]
    fn a_failure_marks_dead_immediately_and_counts() {
        let state = HealthState::new(&[endpoint("ep_a")]);
        assert_eq!(state.status("ep_a"), HealthStatus::Unknown);

        state.record_failure("ep_a");

        let health = state.snapshot("ep_a").expect("configured endpoint");
        assert_eq!(health.status, HealthStatus::Dead);
        assert_eq!(health.consecutive_failures, 1);

        state.record_failure("ep_a");
        assert_eq!(
            state
                .snapshot("ep_a")
                .expect("configured endpoint")
                .consecutive_failures,
            2
        );
    }

    #[test]
    fn unknown_ids_are_unknown_usable_and_snapshotless() {
        let state = HealthState::new(&[]);
        assert_eq!(state.status("ep_missing"), HealthStatus::Unknown);
        assert!(state.is_usable("ep_missing"));
        assert!(state.snapshot("ep_missing").is_none());
    }

    #[test]
    fn healthy_is_usable_and_dead_is_not() {
        let state = HealthState::new(&[endpoint("ep_a")]);
        assert!(state.is_usable("ep_a"), "unknown is usable");
        state.record_success("ep_a", Duration::from_millis(1));
        assert!(state.is_usable("ep_a"));
        state.record_failure("ep_a");
        assert!(!state.is_usable("ep_a"));
    }
}
