//! The runtime side of pools: registry, health, selection state and the
//! per-endpoint concurrency permits and statistics.

use std::{collections::HashMap, sync::Arc};

use proxy_pool_core::{
    config::{Config, EndpointConfig, PoolMember},
    health::HealthState,
    pool::Registry,
    stats::EndpointStats,
    strategy::{Candidate, SelectionState},
};
use tokio::sync::Semaphore;

/// Everything a CONNECT needs to route through pools.
///
/// Built once per proxy server; the maps are indexed by endpoint id and cover
/// every configured endpoint, whether or not a pool references it.
pub struct PoolRuntime {
    pub registry: Arc<Registry>,
    pub health: Arc<HealthState>,
    pub selection: SelectionState,
    stats: HashMap<String, Arc<EndpointStats>>,
    permits: HashMap<String, Arc<Semaphore>>,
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
        }))
    }

    /// The live counters for `endpoint_id`, if it is configured.
    pub fn stats(&self, endpoint_id: &str) -> Option<Arc<EndpointStats>> {
        self.stats.get(endpoint_id).cloned()
    }

    /// The concurrency semaphore for `endpoint_id`, if it is configured.
    pub(crate) fn permit(&self, endpoint_id: &str) -> Option<Arc<Semaphore>> {
        self.permits.get(endpoint_id).cloned()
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
