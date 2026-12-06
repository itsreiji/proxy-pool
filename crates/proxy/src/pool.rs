//! The runtime side of pools: registry, health, selection state and the
//! per-endpoint concurrency permits and statistics.

use std::{
    collections::HashMap,
    sync::{Arc, PoisonError, RwLock},
    time::{Duration, Instant},
};

use proxy_pool_core::{
    config::{Capability, Config, EndpointConfig, MAX_ENDPOINT_CONCURRENT, PoolConfig, PoolMember},
    fetch::{FetchTarget, OriginPolicy},
    health::HealthState,
    observability::LogBuffer,
    pool::Registry,
    stats::{EndpointStats, TrafficCounters},
    strategy::{Candidate, SelectionKey, SelectionState},
};
use proxy_pool_transport::{Error as TransportError, fetch::FetchClient};
use tokio::sync::Semaphore;

use crate::observe::{CONNECTION_CAPACITY, ConnectionRegistry};

/// Builds the fetch client for one endpoint attempt.
///
/// Production uses the default webpki roots. Tests inject a trust root for the
/// in-process relay fixture; the proxy never exposes this through the CLI.
pub type FetchClientFactory =
    dyn Fn(&EndpointConfig, Duration) -> Result<FetchClient, TransportError> + Send + Sync;

/// What a request asks a pool endpoint to carry.
#[derive(Debug, Clone, Copy)]
pub enum PoolCapability<'a> {
    /// A CONNECT tunnel.
    Tunnel,
    /// An explicit HTTPS fetch to `target`.
    Fetch(&'a FetchTarget),
}

/// Everything a pooled request needs to route: registry, health, selection
/// state and the per-endpoint permits and statistics.
///
/// Built once per proxy server; the maps are indexed by endpoint id and cover
/// every configured endpoint, whether or not a pool references it.
pub struct PoolRuntime {
    pub registry: Arc<Registry>,
    pub health: Arc<HealthState>,
    pub selection: SelectionState,
    pub shared: SharedRuntime,
    permits: HashMap<String, Arc<Semaphore>>,
    fetch_client: Option<Arc<FetchClientFactory>>,
}

/// The live per-endpoint counters, indexed by endpoint id.
///
/// Starts with configured endpoints; on-demand entries survive config removal.
pub struct StatsMap {
    stats: RwLock<HashMap<String, Arc<EndpointStats>>>,
}

impl StatsMap {
    /// The counters for `endpoint_id`, if it has a row.
    pub fn get(&self, endpoint_id: &str) -> Option<Arc<EndpointStats>> {
        self.stats
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(endpoint_id)
            .cloned()
    }

    pub fn get_or_create(&self, id: &str) -> Arc<EndpointStats> {
        if let Some(stats) = self.get(id) {
            return stats;
        }
        Arc::clone(
            self.stats
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(id.to_owned())
                .or_insert_with(|| Arc::new(EndpointStats::new())),
        )
    }

    /// All retained endpoint rows, in unspecified order.
    pub fn iter(&self) -> Vec<(String, Arc<EndpointStats>)> {
        self.stats
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(id, stats)| (id.clone(), Arc::clone(stats)))
            .collect()
    }
}

/// Health, traffic and observability shared independently of pool routing.
///
/// Built once and shared by the pool runtime, the health monitor and the web
/// console, so all of them observe the same state even with zero pools.
#[derive(Clone)]
pub struct SharedRuntime {
    pub health: Arc<HealthState>,
    pub stats: Arc<StatsMap>,
    pub connections: Arc<ConnectionRegistry>,
    pub logs: Arc<LogBuffer>,
    pub overall: Arc<TrafficCounters>,
    pub direct: Arc<TrafficCounters>,
    pools: Arc<RwLock<HashMap<String, Arc<TrafficCounters>>>>,
}

impl SharedRuntime {
    pub(crate) fn shares_state_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.health, &other.health)
            && Arc::ptr_eq(&self.stats, &other.stats)
            && Arc::ptr_eq(&self.connections, &other.connections)
            && Arc::ptr_eq(&self.logs, &other.logs)
            && Arc::ptr_eq(&self.overall, &other.overall)
            && Arc::ptr_eq(&self.direct, &other.direct)
            && Arc::ptr_eq(&self.pools, &other.pools)
    }

    pub fn from_config(cfg: &Config) -> Self {
        Self::with_logs(cfg, Arc::new(LogBuffer::new()))
    }

    pub fn with_logs(cfg: &Config, logs: Arc<LogBuffer>) -> Self {
        logs.register_config_secrets(cfg);
        let stats = cfg
            .endpoints
            .iter()
            .map(|endpoint| (endpoint.id.clone(), Arc::new(EndpointStats::new())))
            .collect();
        let pools = cfg
            .pools
            .iter()
            .map(|pool| (pool.id.clone(), Arc::new(TrafficCounters::new())))
            .collect();
        Self {
            health: Arc::new(HealthState::new(&cfg.endpoints)),
            stats: Arc::new(StatsMap {
                stats: RwLock::new(stats),
            }),
            connections: Arc::new(ConnectionRegistry::new(CONNECTION_CAPACITY)),
            logs,
            overall: Arc::new(TrafficCounters::new()),
            direct: Arc::new(TrafficCounters::new()),
            pools: Arc::new(RwLock::new(pools)),
        }
    }

    pub fn pool_counters(&self, pool_id: &str) -> Arc<TrafficCounters> {
        if let Some(counters) = self
            .pools
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(pool_id)
            .cloned()
        {
            return counters;
        }
        Arc::clone(
            self.pools
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(pool_id.to_owned())
                .or_insert_with(|| Arc::new(TrafficCounters::new())),
        )
    }

    /// Retained pool rows, including idle or removed pools, in unspecified order.
    /// Overall equals direct plus these rows only after writers quiesce.
    pub fn pool_snapshots(&self) -> Vec<(String, Arc<TrafficCounters>)> {
        self.pools
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(id, counters)| (id.clone(), Arc::clone(counters)))
            .collect()
    }

    pub fn attempt(
        &self,
        endpoint: Option<Arc<EndpointStats>>,
        pool: Option<&str>,
    ) -> AttemptCounters {
        AttemptCounters {
            endpoint,
            route: pool.map_or_else(|| Arc::clone(&self.direct), |id| self.pool_counters(id)),
            overall: Arc::clone(&self.overall),
        }
    }
}

/// One endpoint cut and one route cut; ending only releases endpoint in-flight.
#[derive(Clone)]
pub struct AttemptCounters {
    endpoint: Option<Arc<EndpointStats>>,
    route: Arc<TrafficCounters>,
    overall: Arc<TrafficCounters>,
}

impl AttemptCounters {
    pub fn begin(&self) {
        if let Some(endpoint) = &self.endpoint {
            endpoint.begin();
        }
        self.route.begin_attempt();
        self.overall.begin_attempt();
    }

    pub fn success(&self, latency_ms: u64) {
        if let Some(endpoint) = &self.endpoint {
            endpoint.record_success(latency_ms);
        }
        self.route.record_success();
        self.overall.record_success();
    }

    pub fn failure(&self) {
        if let Some(endpoint) = &self.endpoint {
            endpoint.record_failure();
        }
        self.route.record_failure();
        self.overall.record_failure();
    }

    pub fn end(&self) {
        if let Some(endpoint) = &self.endpoint {
            endpoint.end();
        }
    }

    pub fn add_upload(&self, bytes: u64) {
        self.update_traffic(|counters| counters.add_upload(bytes));
    }

    pub fn add_download(&self, bytes: u64) {
        self.update_traffic(|counters| counters.add_download(bytes));
    }

    pub fn record_known_upload(&self) {
        self.update_traffic(TrafficCounters::record_known_upload);
    }

    pub fn record_complete_download(&self) {
        self.update_traffic(TrafficCounters::record_complete_download);
    }

    pub fn record_send_failure(&self) {
        self.update_traffic(TrafficCounters::record_send_failure);
    }

    pub fn record_cancelled_download(&self) {
        self.update_traffic(TrafficCounters::record_cancelled_download);
    }

    pub fn record_download_error(&self) {
        self.update_traffic(TrafficCounters::record_download_error);
    }

    fn update_traffic(&self, update: impl Fn(&TrafficCounters)) {
        if let Some(endpoint) = &self.endpoint {
            update(endpoint.traffic());
        }
        update(&self.route);
        update(&self.overall);
    }
}

/// The concurrency semaphore for one endpoint, or `None` when the stored
/// limit is outside the range [`Config::validate`] accepts.
///
/// Validation rejects such a config at every boundary (load, save, API), so
/// this only guards a hand-edited or legacy file: an out-of-range limit must
/// never reach [`Semaphore::new`], which panics above its maximum permits.
fn endpoint_permits(max_concurrent: usize) -> Option<Arc<Semaphore>> {
    (1..=MAX_ENDPOINT_CONCURRENT)
        .contains(&max_concurrent)
        .then(|| Arc::new(Semaphore::new(max_concurrent)))
}

impl PoolRuntime {
    /// Builds the runtime, or `None` when no pools are configured so routing
    /// stays on the legacy `[relay]` path.
    pub fn from_config(cfg: &Config) -> Option<Arc<Self>> {
        if cfg.pools.is_empty() {
            return None;
        }
        Self::from_config_with_runtime(cfg, &SharedRuntime::from_config(cfg))
    }

    /// Builds the runtime over an existing [`SharedRuntime`], or `None` when no
    /// pools are configured.
    ///
    /// The health and statistics handles are shared with every other consumer
    /// (the health monitor, the web console), so they all see one state.
    pub fn from_config_with_runtime(cfg: &Config, shared: &SharedRuntime) -> Option<Arc<Self>> {
        for pool in &cfg.pools {
            shared.pool_counters(&pool.id);
        }
        if cfg.pools.is_empty() {
            return None;
        }
        let registry = Arc::new(Registry::from_config(cfg));
        let permits = registry
            .endpoints()
            .iter()
            .filter_map(|endpoint| {
                endpoint_permits(endpoint.max_concurrent)
                    .map(|semaphore| (endpoint.id.clone(), semaphore))
            })
            .collect();
        Some(Arc::new(Self {
            registry,
            health: Arc::clone(&shared.health),
            selection: SelectionState::new(),
            shared: shared.clone(),
            permits,
            fetch_client: None,
        }))
    }

    /// Overrides how fetch clients are built.
    ///
    /// This exists for tests that trust a local relay certificate; the
    /// production path leaves it unset and uses the system webpki roots.
    #[doc(hidden)]
    pub fn set_fetch_client_factory(&mut self, factory: Arc<FetchClientFactory>) {
        self.fetch_client = Some(factory);
    }

    /// The fetch client for one endpoint attempt, or a typed setup failure.
    pub(crate) fn fetch_client(
        &self,
        endpoint: &EndpointConfig,
        timeout: Duration,
    ) -> Result<FetchClient, TransportError> {
        match &self.fetch_client {
            Some(factory) => factory(endpoint, timeout),
            None => FetchClient::new(endpoint, timeout),
        }
    }

    /// The live counters for `endpoint_id`, if it is configured.
    pub fn stats(&self, endpoint_id: &str) -> Option<Arc<EndpointStats>> {
        self.shared.stats.get(endpoint_id)
    }

    /// The concurrency semaphore for `endpoint_id`, if it is configured.
    pub(crate) fn permit(&self, endpoint_id: &str) -> Option<Arc<Semaphore>> {
        self.permits.get(endpoint_id).cloned()
    }

    /// Free concurrency permits for `endpoint_id`, if it is configured.
    ///
    /// Exposed read-only so integration tests can assert that a tunnel
    /// handoff released its endpoint permit.
    #[doc(hidden)]
    pub fn available_permits(&self, endpoint_id: &str) -> Option<usize> {
        self.permit(endpoint_id)
            .map(|permit| permit.available_permits())
    }

    /// The members of `pool` that can carry `capability` right now, in config
    /// order.
    ///
    /// A member is eligible when it and its endpoint are enabled, the endpoint
    /// declares the capability (with exact-origin approval for a fetch), and
    /// its health is usable. Unknown health is usable; only dead is skipped.
    pub fn eligible<'a>(
        &'a self,
        pool: &'a PoolConfig,
        capability: PoolCapability<'_>,
    ) -> Vec<(&'a EndpointConfig, &'a PoolMember)> {
        self.registry
            .members(pool)
            .into_iter()
            .filter(|(endpoint, member)| {
                member.enabled
                    && endpoint.enabled
                    && self.health.is_usable(&endpoint.id)
                    && endpoint_capable(endpoint, capability)
            })
            .collect()
    }

    /// Picks an index into `available` with the pool strategy and live stats.
    pub fn select(
        &self,
        pool: &PoolConfig,
        available: &[(&EndpointConfig, &PoolMember)],
        key: &SelectionKey<'_>,
        now: Instant,
    ) -> Option<usize> {
        let candidates: Vec<Candidate<'_>> = available
            .iter()
            .map(|(endpoint, member)| self.candidate(endpoint, member))
            .collect();
        self.selection.select(pool, &candidates, key, now)
    }

    /// One selection candidate with its live in-flight and latency values.
    pub(crate) fn candidate<'a>(
        &self,
        endpoint: &'a EndpointConfig,
        member: &'a PoolMember,
    ) -> Candidate<'a> {
        let stats = self.stats(&endpoint.id);
        Candidate {
            endpoint,
            member,
            in_flight: stats.as_ref().map_or(0, |stats| stats.in_flight()),
            latency_ms: stats.as_ref().and_then(|stats| stats.latency_ms()),
        }
    }
}

/// True when `endpoint` declares `capability`.
///
/// A fetch also needs the target origin approved by this endpoint's exact
/// origin policy; an empty approval list authorizes nothing.
fn endpoint_capable(endpoint: &EndpointConfig, capability: PoolCapability<'_>) -> bool {
    match capability {
        PoolCapability::Tunnel => endpoint.capabilities.contains(&Capability::Tunnel),
        PoolCapability::Fetch(target) => {
            endpoint.capabilities.contains(&Capability::Fetch)
                && OriginPolicy::new(&endpoint.allowed_origins)
                    .is_ok_and(|policy| policy.allows(target))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_pool_core::{
        config::{PoolConfig, PoolMember},
        health::HealthStatus,
        observability::{LogBuffer, LogLevel},
        stats::TrafficSnapshot,
    };

    fn endpoint(id: &str) -> EndpointConfig {
        EndpointConfig {
            id: id.into(),
            name: id.into(),
            ..EndpointConfig::default()
        }
    }

    #[test]
    fn a_rejected_concurrency_never_reaches_semaphore_new() {
        assert!(
            endpoint_permits(MAX_ENDPOINT_CONCURRENT).is_some(),
            "the last accepted value builds a semaphore"
        );
        for rejected in [0, MAX_ENDPOINT_CONCURRENT + 1, usize::MAX] {
            assert!(
                endpoint_permits(rejected).is_none(),
                "{rejected} must never reach Semaphore::new"
            );
        }

        let mut cfg = Config {
            endpoints: vec![endpoint("ep_a")],
            pools: vec![PoolConfig {
                id: "pool_a".into(),
                members: vec![PoolMember {
                    endpoint: "ep_a".into(),
                    ..PoolMember::default()
                }],
                ..PoolConfig::default()
            }],
            ..Config::default()
        };
        cfg.endpoints[0].max_concurrent = MAX_ENDPOINT_CONCURRENT + 1;
        assert!(cfg.validate().is_err(), "the config boundary rejects it");
        let runtime = PoolRuntime::from_config(&cfg).expect("pools are configured");
        assert_eq!(
            runtime.available_permits("ep_a"),
            None,
            "the rejected endpoint has no semaphore"
        );
    }

    #[test]
    fn aggregate_rows_move_with_each_attempt() {
        let cfg = Config {
            endpoints: vec![endpoint("ep_a")],
            pools: vec![PoolConfig {
                id: "pool_a".into(),
                members: vec![PoolMember {
                    endpoint: "ep_a".into(),
                    ..PoolMember::default()
                }],
                ..PoolConfig::default()
            }],
            ..Config::default()
        };
        let shared = SharedRuntime::from_config(&cfg);
        let stats = shared.stats.get_or_create("ep_a");
        let attempt = shared.attempt(Some(Arc::clone(&stats)), Some("pool_a"));
        attempt.begin();
        assert_eq!(stats.in_flight(), 1);
        attempt.success(12);
        attempt.add_upload(7);
        attempt.add_download(9);
        attempt.end();

        let expected = TrafficSnapshot {
            attempts: 1,
            successes: 1,
            upload_bytes: 7,
            download_bytes: 9,
            ..TrafficSnapshot::default()
        };
        assert_eq!(stats.traffic().snapshot(), expected);
        assert_eq!(shared.pool_counters("pool_a").snapshot(), expected);
        assert_eq!(shared.overall.snapshot(), expected);
        assert_eq!(shared.direct.snapshot(), TrafficSnapshot::default());
        assert_eq!(stats.in_flight(), 0);
        assert_eq!(stats.latency_ms(), Some(12));
    }

    #[test]
    fn a_legacy_attempt_lands_in_direct() {
        let shared = SharedRuntime::from_config(&Config::default());
        let attempt = shared.attempt(None, None);
        attempt.begin();
        attempt.failure();
        attempt.end();
        let expected = TrafficSnapshot {
            attempts: 1,
            failures: 1,
            ..TrafficSnapshot::default()
        };
        assert_eq!(shared.direct.snapshot(), expected);
        assert_eq!(shared.overall.snapshot(), expected);
        assert!(shared.pool_snapshots().is_empty());
        assert!(shared.stats.iter().is_empty());
    }

    #[test]
    fn stats_for_an_endpoint_added_at_runtime_are_created_on_demand() {
        let shared = SharedRuntime::from_config(&Config::default());
        assert!(shared.stats.get("ep_new").is_none());
        let stats = shared.stats.get_or_create("ep_new");
        stats.begin();
        let same = shared.stats.get("ep_new").expect("new endpoint stats");
        assert!(Arc::ptr_eq(&stats, &same));
        assert_eq!(same.attempts(), 1);
        stats.end();
        assert!(shared.stats.get("ep_removed").is_none());
        let entries = shared.stats.iter();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "ep_new");
        assert!(Arc::ptr_eq(&entries[0].1, &stats));
    }

    #[test]
    fn attempt_body_counters_reach_endpoint_route_and_overall() {
        let shared = SharedRuntime::from_config(&Config::default());
        let stats = shared.stats.get_or_create("ep_new");
        let attempt = shared.attempt(Some(Arc::clone(&stats)), Some("pool_new"));
        let body = attempt.clone();
        attempt.begin();
        attempt.success(100);
        body.add_upload(7);
        body.add_upload(0);
        body.add_download(9);
        body.add_download(0);
        let assert_rows = |expected| {
            assert_eq!(stats.traffic().snapshot(), expected);
            assert_eq!(shared.pool_counters("pool_new").snapshot(), expected);
            assert_eq!(shared.overall.snapshot(), expected);
        };
        let mut expected = TrafficSnapshot {
            attempts: 1,
            successes: 1,
            upload_bytes: 7,
            download_bytes: 9,
            ..TrafficSnapshot::default()
        };
        assert_rows(expected);
        body.record_known_upload();
        expected.known_upload_attempts = 1;
        assert_rows(expected);
        body.record_complete_download();
        expected.complete_download_attempts = 1;
        assert_rows(expected);
        body.record_send_failure();
        expected.send_failures = 1;
        assert_rows(expected);
        body.record_cancelled_download();
        expected.cancelled_downloads = 1;
        assert_rows(expected);
        body.record_download_error();
        expected.download_errors = 1;
        assert_rows(expected);
        body.end();
        body.end();
        assert_eq!(stats.in_flight(), 0);
        assert_rows(expected);

        attempt.begin();
        attempt.success(200);
        assert_eq!(stats.in_flight(), 1);
        assert_eq!(stats.latency_ms(), Some(125));
        attempt.end();
        attempt.begin();
        attempt.failure();
        assert_eq!(stats.latency_ms(), Some(125));
        attempt.end();
        let expected = TrafficSnapshot {
            attempts: 3,
            successes: 2,
            failures: 1,
            ..expected
        };
        assert_eq!(stats.in_flight(), 0);
        assert_rows(expected);
    }

    #[test]
    fn attempts_without_endpoints_keep_every_traffic_column() {
        let shared = SharedRuntime::from_config(&Config::default());
        for pool in [None, Some("pool_new")] {
            let attempt = shared.attempt(None, pool);
            attempt.begin();
            attempt.success(12);
            attempt.failure();
            attempt.add_upload(7);
            attempt.add_download(9);
            attempt.record_known_upload();
            attempt.record_complete_download();
            attempt.record_send_failure();
            attempt.record_cancelled_download();
            attempt.record_download_error();
            attempt.end();
        }
        let expected = TrafficSnapshot {
            attempts: 1,
            successes: 1,
            failures: 1,
            upload_bytes: 7,
            download_bytes: 9,
            known_upload_attempts: 1,
            complete_download_attempts: 1,
            send_failures: 1,
            cancelled_downloads: 1,
            download_errors: 1,
        };
        assert_eq!(shared.direct.snapshot(), expected);
        assert_eq!(shared.pool_counters("pool_new").snapshot(), expected);
        assert_eq!(
            shared.overall.snapshot(),
            TrafficSnapshot {
                attempts: 2,
                successes: 2,
                failures: 2,
                upload_bytes: 14,
                download_bytes: 18,
                known_upload_attempts: 2,
                complete_download_attempts: 2,
                send_failures: 2,
                cancelled_downloads: 2,
                download_errors: 2,
            }
        );
    }

    #[test]
    fn configured_idle_pools_and_removed_rows_keep_their_counters() {
        let mut cfg = Config {
            endpoints: vec![endpoint("ep_old")],
            pools: ["pool_old", "pool_idle"]
                .map(|id| PoolConfig {
                    id: id.into(),
                    ..PoolConfig::default()
                })
                .into(),
            ..Config::default()
        };
        let shared = SharedRuntime::from_config(&cfg);
        let mut rows = shared.pool_snapshots();
        rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "pool_idle");
        assert_eq!(rows[1].0, "pool_old");
        assert!(
            rows.iter()
                .all(|(_, row)| row.snapshot() == TrafficSnapshot::default())
        );
        let old_endpoint = shared.stats.get_or_create("ep_old");
        let old_pool = shared.pool_counters("pool_old");
        let attempt = shared.attempt(Some(Arc::clone(&old_endpoint)), Some("pool_old"));
        attempt.begin();
        attempt.failure();
        attempt.end();

        cfg.endpoints = vec![endpoint("ep_new")];
        cfg.pools = vec![PoolConfig {
            id: "pool_new".into(),
            ..PoolConfig::default()
        }];
        let _rebuilt = PoolRuntime::from_config_with_runtime(&cfg, &shared).unwrap();
        let rows = shared.pool_snapshots();
        assert_eq!(rows.len(), 3);
        assert!(
            rows.iter()
                .any(|(id, row)| id == "pool_new" && row.snapshot() == TrafficSnapshot::default())
        );
        assert!(Arc::ptr_eq(&old_pool, &shared.pool_counters("pool_old")));
        assert_eq!(old_pool.snapshot().attempts, 1);
        let entries = shared.stats.iter();
        assert!(entries.iter().any(|(id, row)| id == "ep_old"
            && Arc::ptr_eq(row, &old_endpoint)
            && row.failures() == 1));
    }

    #[test]
    fn concurrent_routes_share_on_demand_rows_and_balance_after_quiescence() {
        let shared = SharedRuntime::from_config(&Config::default());
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let shared = &shared;
                scope.spawn(move || {
                    for pool in [Some("pool_a"), Some("pool_b"), None] {
                        let stats = shared.stats.get_or_create("ep_shared");
                        let attempt = shared.attempt(Some(stats), pool);
                        attempt.begin();
                        attempt.failure();
                        attempt.add_upload(7);
                        attempt.add_download(9);
                        attempt.record_known_upload();
                        attempt.record_complete_download();
                        attempt.record_send_failure();
                        attempt.record_cancelled_download();
                        attempt.record_download_error();
                        attempt.end();
                    }
                });
            }
        });
        let route = TrafficSnapshot {
            attempts: 8,
            failures: 8,
            upload_bytes: 56,
            download_bytes: 72,
            known_upload_attempts: 8,
            complete_download_attempts: 8,
            send_failures: 8,
            cancelled_downloads: 8,
            download_errors: 8,
            ..TrafficSnapshot::default()
        };
        assert_eq!(shared.direct.snapshot(), route);
        let mut sum = shared.direct.snapshot();
        let pools = shared.pool_snapshots();
        assert_eq!(pools.len(), 2);
        for (_, counters) in pools {
            assert_eq!(counters.snapshot(), route);
            sum.merge(counters.snapshot());
        }
        let overall = TrafficSnapshot {
            attempts: 24,
            failures: 24,
            upload_bytes: 168,
            download_bytes: 216,
            known_upload_attempts: 24,
            complete_download_attempts: 24,
            send_failures: 24,
            cancelled_downloads: 24,
            download_errors: 24,
            ..TrafficSnapshot::default()
        };
        assert_eq!(shared.overall.snapshot(), overall);
        assert_eq!(sum, overall);
        assert_eq!(shared.stats.iter().len(), 1);
        let stats = shared.stats.get("ep_shared").unwrap();
        assert_eq!(stats.traffic().snapshot(), overall);
        assert_eq!(stats.in_flight(), 0);
    }

    #[test]
    fn shared_runtime_clones_share_all_live_state() {
        let shared = SharedRuntime::from_config(&Config::default());
        let cloned = shared.clone();
        assert!(Arc::ptr_eq(&shared.health, &cloned.health));
        assert!(Arc::ptr_eq(&shared.stats, &cloned.stats));
        assert!(Arc::ptr_eq(&shared.connections, &cloned.connections));
        assert!(Arc::ptr_eq(&shared.logs, &cloned.logs));
        assert!(Arc::ptr_eq(&shared.overall, &cloned.overall));
        assert!(Arc::ptr_eq(&shared.direct, &cloned.direct));
        let stats = cloned.stats.get_or_create("ep_new");
        let attempt = cloned.attempt(Some(stats), Some("pool_new"));
        attempt.begin();
        attempt.failure();
        attempt.end();
        assert_eq!(shared.stats.get("ep_new").unwrap().failures(), 1);
        assert_eq!(shared.pool_counters("pool_new").snapshot().failures, 1);
        assert_eq!(shared.overall.snapshot().failures, 1);
        let connection = cloned
            .connections
            .register("127.0.0.1:1234".into(), "http", "example.com:443".into())
            .unwrap();
        assert_eq!(shared.connections.snapshot().len(), 1);
        drop(connection);
        assert!(shared.connections.snapshot().is_empty());
        cloned.logs.push(LogLevel::Info, "test", "shared entry");
        assert_eq!(shared.logs.snapshot(None, 1)[0].message, "shared entry");
    }

    #[test]
    fn runtime_constructors_register_startup_secrets_in_the_supplied_or_fresh_log() {
        let mut cfg = Config::default();
        cfg.relay.token = "relay-token".repeat(2);
        cfg.relay.password = "relay-password".repeat(2);
        let mut token = endpoint("ep_token");
        token.auth = proxy_pool_core::config::EndpointAuth::Token {
            token: "endpoint-token".repeat(2),
        };
        let mut basic = endpoint("ep_basic");
        basic.auth = proxy_pool_core::config::EndpointAuth::Basic {
            user: "operator".into(),
            pass: "endpoint-password".repeat(2),
        };
        cfg.endpoints = vec![token, basic];
        cfg.web.jwt_secret = Some("jwt-secret".repeat(4));
        let logs = Arc::new(LogBuffer::new());
        logs.push(LogLevel::Info, "test", "before startup");
        let shared = SharedRuntime::with_logs(&cfg, Arc::clone(&logs));
        assert!(Arc::ptr_eq(&logs, &shared.logs));
        assert_eq!(logs.snapshot(None, 1)[0].message, "before startup");
        let fresh = SharedRuntime::from_config(&cfg);
        assert!(!Arc::ptr_eq(&fresh.logs, &logs));
        assert!(fresh.logs.snapshot(None, 1).is_empty());
        for logs in [&shared.logs, &fresh.logs] {
            for secret in [
                cfg.relay.token.as_str(),
                cfg.relay.password.as_str(),
                "endpoint-tokenendpoint-token",
                "endpoint-passwordendpoint-password",
                cfg.web.jwt_secret.as_deref().unwrap(),
            ] {
                logs.push(LogLevel::Info, secret, &format!("auth {secret}"));
                let entries = logs.snapshot(None, 1);
                assert!(
                    entries[0].target == "[redacted]",
                    "startup target must be masked"
                );
                assert!(
                    entries[0].message == "auth [redacted]",
                    "startup message must be masked"
                );
                assert!(
                    !logs.render_text(None).contains(secret),
                    "download must be masked"
                );
            }
        }
    }

    #[test]
    fn shared_runtime_covers_endpoints_without_pools() {
        let cfg = Config {
            endpoints: vec![endpoint("ep_a"), endpoint("ep_b")],
            ..Config::default()
        };

        let shared = SharedRuntime::from_config(&cfg);

        for id in ["ep_a", "ep_b"] {
            assert!(shared.stats.get(id).is_some(), "stats exist for {id}");
            assert_eq!(shared.health.status(id), HealthStatus::Unknown);
            assert!(shared.health.is_usable(id), "health is usable for {id}");
        }
        assert!(shared.stats.get("ep_missing").is_none());

        let mut ids: Vec<String> = shared.stats.iter().into_iter().map(|(id, _)| id).collect();
        ids.sort();
        assert_eq!(ids, ["ep_a", "ep_b"]);

        assert!(
            PoolRuntime::from_config(&cfg).is_none(),
            "no pools keeps the legacy path"
        );
    }

    #[test]
    fn shared_runtime_hands_the_same_stats_and_health_to_the_pool_runtime() {
        let cfg = Config {
            endpoints: vec![endpoint("ep_a")],
            pools: vec![PoolConfig {
                id: "pool_a".into(),
                name: "pool_a".into(),
                members: vec![PoolMember {
                    endpoint: "ep_a".into(),
                    ..PoolMember::default()
                }],
                ..PoolConfig::default()
            }],
            ..Config::default()
        };

        let shared = SharedRuntime::from_config(&cfg);
        let runtime =
            PoolRuntime::from_config_with_runtime(&cfg, &shared).expect("pools are configured");

        assert!(Arc::ptr_eq(&runtime.health, &shared.health));
        let from_pool = runtime.stats("ep_a").expect("endpoint stats");
        let from_shared = shared.stats.get("ep_a").expect("endpoint stats");
        assert!(Arc::ptr_eq(&from_pool, &from_shared));
        assert!(Arc::ptr_eq(
            &runtime.shared.connections,
            &shared.connections
        ));
        assert!(Arc::ptr_eq(&runtime.shared.logs, &shared.logs));
        assert!(Arc::ptr_eq(&runtime.shared.overall, &shared.overall));
        assert!(Arc::ptr_eq(&runtime.shared.direct, &shared.direct));
        let attempt = runtime.shared.attempt(Some(from_pool), Some("pool_a"));
        attempt.begin();
        attempt.success(12);
        attempt.end();
        assert_eq!(shared.pool_counters("pool_a").snapshot().successes, 1);
        assert_eq!(shared.overall.snapshot().successes, 1);
    }
}
