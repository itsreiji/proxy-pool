//! The runtime side of pools: registry, health, selection state and the
//! per-endpoint concurrency permits and statistics.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use proxy_pool_core::{
    config::{Capability, Config, EndpointConfig, PoolConfig, PoolMember},
    fetch::{FetchTarget, OriginPolicy},
    health::HealthState,
    pool::Registry,
    stats::EndpointStats,
    strategy::{Candidate, SelectionKey, SelectionState},
};
use proxy_pool_transport::{Error as TransportError, fetch::FetchClient};
use tokio::sync::Semaphore;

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
    stats: Arc<StatsMap>,
    permits: HashMap<String, Arc<Semaphore>>,
    fetch_client: Option<Arc<FetchClientFactory>>,
}

/// The live per-endpoint counters, indexed by endpoint id.
///
/// Built from the configured endpoints alone, so the web console can read
/// traffic even when no pool is configured.
pub struct StatsMap {
    stats: HashMap<String, Arc<EndpointStats>>,
}

impl StatsMap {
    /// The counters for `endpoint_id`, if it is configured.
    pub fn get(&self, endpoint_id: &str) -> Option<Arc<EndpointStats>> {
        self.stats.get(endpoint_id).cloned()
    }

    /// Every configured endpoint's counters, in unspecified order.
    pub fn iter(&self) -> Vec<(String, Arc<EndpointStats>)> {
        self.stats
            .iter()
            .map(|(id, stats)| (id.clone(), Arc::clone(stats)))
            .collect()
    }
}

/// Health and statistics for every configured endpoint, independent of pools.
///
/// Built once and shared by the pool runtime, the health monitor and the web
/// console, so all of them observe the same state even with zero pools.
pub struct SharedRuntime {
    pub health: Arc<HealthState>,
    pub stats: Arc<StatsMap>,
}

impl SharedRuntime {
    pub fn from_config(cfg: &Config) -> Self {
        let stats = cfg
            .endpoints
            .iter()
            .map(|endpoint| (endpoint.id.clone(), Arc::new(EndpointStats::new())))
            .collect();
        Self {
            health: Arc::new(HealthState::new(&cfg.endpoints)),
            stats: Arc::new(StatsMap { stats }),
        }
    }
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
        if cfg.pools.is_empty() {
            return None;
        }
        let registry = Arc::new(Registry::from_config(cfg));
        let permits = registry
            .endpoints()
            .iter()
            .map(|endpoint| {
                (
                    endpoint.id.clone(),
                    Arc::new(Semaphore::new(endpoint.max_concurrent)),
                )
            })
            .collect();
        Some(Arc::new(Self {
            registry,
            health: Arc::clone(&shared.health),
            selection: SelectionState::new(),
            stats: Arc::clone(&shared.stats),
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
        self.stats.get(endpoint_id)
    }

    /// The concurrency semaphore for `endpoint_id`, if it is configured.
    pub(crate) fn permit(&self, endpoint_id: &str) -> Option<Arc<Semaphore>> {
        self.permits.get(endpoint_id).cloned()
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
    };

    fn endpoint(id: &str) -> EndpointConfig {
        EndpointConfig {
            id: id.into(),
            name: id.into(),
            ..EndpointConfig::default()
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
    }
}
