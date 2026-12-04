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
    stats: HashMap<String, Arc<EndpointStats>>,
    permits: HashMap<String, Arc<Semaphore>>,
    fetch_client: Option<Arc<FetchClientFactory>>,
}

impl PoolRuntime {
    /// Builds the runtime, or `None` when no pools are configured so routing
    /// stays on the legacy `[relay]` path.
    pub fn from_config(cfg: &Config) -> Option<Arc<Self>> {
        if cfg.pools.is_empty() {
            return None;
        }
        let registry = Arc::new(Registry::from_config(cfg));
        let health = Arc::new(HealthState::new(registry.endpoints()));
        let stats = registry
            .endpoints()
            .iter()
            .map(|endpoint| (endpoint.id.clone(), Arc::new(EndpointStats::new())))
            .collect();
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
            health,
            selection: SelectionState::new(),
            stats,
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
        self.stats.get(endpoint_id).cloned()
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
