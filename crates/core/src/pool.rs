//! Read-only view of the configured endpoints, pools and bindings, and the
//! client-to-pool resolution used by the proxy.

use rand::RngExt;

use crate::config::{BindingConfig, Config, EndpointConfig, PoolConfig, PoolMember};

/// A snapshot of the validated pool configuration.
pub struct Registry {
    endpoints: Vec<EndpointConfig>,
    pools: Vec<PoolConfig>,
    bindings: Vec<BindingConfig>,
}

/// What a client resolves to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Resolution<'a> {
    /// A binding selected this enabled pool.
    Bound(&'a PoolConfig),
    /// No pools are configured, or legacy fallback is allowed and no pool was usable.
    Legacy,
    /// Pools are configured and none is usable; the caller must fail closed.
    Unbound,
}

// PoolConfig only derives PartialEq (all its fields are equality-safe: no
// floats), so the marker impl is written here instead of being derived.
impl Eq for Resolution<'_> {}

impl Registry {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            endpoints: cfg.endpoints.clone(),
            pools: cfg.pools.clone(),
            bindings: cfg.bindings.clone(),
        }
    }

    pub fn endpoints(&self) -> &[EndpointConfig] {
        &self.endpoints
    }

    pub fn pools(&self) -> &[PoolConfig] {
        &self.pools
    }

    pub fn bindings(&self) -> &[BindingConfig] {
        &self.bindings
    }

    pub fn endpoint(&self, id: &str) -> Option<&EndpointConfig> {
        self.endpoints.iter().find(|endpoint| endpoint.id == id)
    }

    pub fn pool(&self, id: &str) -> Option<&PoolConfig> {
        self.pools.iter().find(|pool| pool.id == id)
    }

    /// True when no pools are configured, so routing stays legacy.
    pub fn is_empty(&self) -> bool {
        self.pools.is_empty()
    }

    /// Resolves a client key to a pool.
    ///
    /// An exact binding wins over the `"*"` binding. Within a binding the
    /// first existing enabled pool is used. A binding with no usable pool is
    /// `Unbound` (fail closed) unless it allows the legacy fallback.
    pub fn resolve(&self, client: &str) -> Resolution<'_> {
        let binding = self
            .bindings
            .iter()
            .find(|binding| binding.client == client)
            .or_else(|| self.bindings.iter().find(|binding| binding.client == "*"));
        let Some(binding) = binding else {
            return if self.is_empty() {
                Resolution::Legacy
            } else {
                Resolution::Unbound
            };
        };
        for pool_id in &binding.pool_ids {
            if let Some(pool) = self.pool(pool_id).filter(|pool| pool.enabled) {
                return Resolution::Bound(pool);
            }
        }
        if binding.allow_legacy_fallback {
            Resolution::Legacy
        } else {
            Resolution::Unbound
        }
    }

    /// The endpoint/member pairs of a pool, in config order.
    ///
    /// A member that references a missing endpoint is skipped; validation
    /// rejects such configs, this only keeps the lookup total.
    pub fn members<'a>(
        &'a self,
        pool: &'a PoolConfig,
    ) -> Vec<(&'a EndpointConfig, &'a PoolMember)> {
        pool.members
            .iter()
            .filter_map(|member| {
                self.endpoint(&member.endpoint)
                    .map(|endpoint| (endpoint, member))
            })
            .collect()
    }

    /// A fresh endpoint id: `"ep_"` plus 16 lowercase hex chars.
    pub fn new_endpoint_id() -> String {
        format!("ep_{}", random_id())
    }

    /// A fresh pool id: `"pool_"` plus 16 lowercase hex chars.
    pub fn new_pool_id() -> String {
        format!("pool_{}", random_id())
    }
}

fn random_id() -> String {
    use std::fmt::Write;

    let mut bytes = [0u8; 8];
    rand::rng().fill(&mut bytes);
    let mut id = String::with_capacity(16);
    for byte in bytes {
        // Writing to a String cannot fail.
        let _ = write!(id, "{byte:02x}");
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Capability, EndpointAuth};

    fn test_endpoint(id: &str) -> EndpointConfig {
        EndpointConfig {
            id: id.into(),
            name: id.into(),
            endpoint: "https://relay.example".into(),
            capabilities: vec![Capability::Tunnel],
            auth: EndpointAuth::Token {
                token: "test-token".into(),
            },
            ..EndpointConfig::default()
        }
    }

    fn test_pool(id: &str, members: &[&str]) -> PoolConfig {
        PoolConfig {
            id: id.into(),
            name: id.into(),
            members: members
                .iter()
                .map(|endpoint| PoolMember {
                    endpoint: (*endpoint).into(),
                    ..PoolMember::default()
                })
                .collect(),
            ..PoolConfig::default()
        }
    }

    fn test_binding(client: &str, pool_ids: &[&str]) -> BindingConfig {
        BindingConfig {
            client: client.into(),
            pool_ids: pool_ids.iter().map(|id| (*id).into()).collect(),
            ..BindingConfig::default()
        }
    }

    fn build_registry(
        endpoints: Vec<EndpointConfig>,
        pools: Vec<PoolConfig>,
        bindings: Vec<BindingConfig>,
    ) -> Registry {
        Registry::from_config(&Config {
            endpoints,
            pools,
            bindings,
            ..Config::default()
        })
    }

    #[test]
    fn empty_registry_resolves_to_legacy() {
        let registry = build_registry(Vec::new(), Vec::new(), Vec::new());
        assert!(registry.is_empty());
        assert_eq!(registry.resolve("http"), Resolution::Legacy);
    }

    #[test]
    fn exact_binding_wins_over_wildcard() {
        let registry = build_registry(
            vec![test_endpoint("ep_a"), test_endpoint("ep_b")],
            vec![
                test_pool("pool_a", &["ep_a"]),
                test_pool("pool_b", &["ep_b"]),
            ],
            vec![
                test_binding("*", &["pool_a"]),
                test_binding("http", &["pool_b"]),
            ],
        );
        let Resolution::Bound(pool) = registry.resolve("http") else {
            panic!("the exact binding must select its pool");
        };
        assert_eq!(pool.id, "pool_b");
        let Resolution::Bound(pool) = registry.resolve("socks5") else {
            panic!("another client uses the wildcard binding");
        };
        assert_eq!(pool.id, "pool_a");
    }

    #[test]
    fn disabled_first_pool_falls_through_to_the_second() {
        let mut disabled = test_pool("pool_a", &["ep_a"]);
        disabled.enabled = false;
        let registry = build_registry(
            vec![test_endpoint("ep_a"), test_endpoint("ep_b")],
            vec![disabled, test_pool("pool_b", &["ep_b"])],
            vec![test_binding("*", &["pool_a", "pool_b"])],
        );
        let Resolution::Bound(pool) = registry.resolve("http") else {
            panic!("the second pool is enabled and must be selected");
        };
        assert_eq!(pool.id, "pool_b");
    }

    #[test]
    fn all_pools_disabled_is_unbound() {
        let mut disabled = test_pool("pool_a", &["ep_a"]);
        disabled.enabled = false;
        let registry = build_registry(
            vec![test_endpoint("ep_a")],
            vec![disabled],
            vec![test_binding("*", &["pool_a"])],
        );
        assert_eq!(registry.resolve("http"), Resolution::Unbound);
    }

    #[test]
    fn no_binding_with_pools_is_unbound() {
        let registry = build_registry(
            vec![test_endpoint("ep_a")],
            vec![test_pool("pool_a", &["ep_a"])],
            Vec::new(),
        );
        assert_eq!(registry.resolve("http"), Resolution::Unbound);
    }

    #[test]
    fn legacy_fallback_only_applies_when_no_pool_is_usable() {
        let mut fallback = test_binding("*", &["pool_a"]);
        fallback.allow_legacy_fallback = true;

        let mut disabled = test_pool("pool_a", &["ep_a"]);
        disabled.enabled = false;
        let registry = build_registry(
            vec![test_endpoint("ep_a")],
            vec![disabled],
            vec![fallback.clone()],
        );
        assert_eq!(registry.resolve("http"), Resolution::Legacy);

        let registry = build_registry(
            vec![test_endpoint("ep_a")],
            vec![test_pool("pool_a", &["ep_a"])],
            vec![fallback],
        );
        let Resolution::Bound(pool) = registry.resolve("http") else {
            panic!("a usable pool is bound even when legacy fallback is allowed");
        };
        assert_eq!(pool.id, "pool_a");
    }

    #[test]
    fn missing_pool_id_is_skipped() {
        let registry = build_registry(
            vec![test_endpoint("ep_a")],
            vec![test_pool("pool_a", &["ep_a"])],
            vec![test_binding("*", &["pool_missing", "pool_a"])],
        );
        let Resolution::Bound(pool) = registry.resolve("http") else {
            panic!("the existing pool after the missing id must be selected");
        };
        assert_eq!(pool.id, "pool_a");
    }

    #[test]
    fn members_returns_pairs_in_config_order() {
        let registry = build_registry(
            vec![test_endpoint("ep_a"), test_endpoint("ep_b")],
            vec![test_pool("pool_a", &["ep_b", "ep_a"])],
            Vec::new(),
        );
        let members = registry.members(&registry.pools()[0]);
        let ids: Vec<&str> = members
            .iter()
            .map(|(endpoint, member)| {
                assert_eq!(endpoint.id, member.endpoint);
                endpoint.id.as_str()
            })
            .collect();
        assert_eq!(ids, ["ep_b", "ep_a"]);
    }

    #[test]
    fn members_skips_unknown_endpoints() {
        let registry = build_registry(
            vec![test_endpoint("ep_a")],
            vec![test_pool("pool_a", &["ep_missing", "ep_a"])],
            Vec::new(),
        );
        let members = registry.members(&registry.pools()[0]);
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].0.id, "ep_a");
    }

    #[test]
    fn generated_ids_have_the_right_shape_and_differ() {
        let endpoint_id = Registry::new_endpoint_id();
        let hex = endpoint_id
            .strip_prefix("ep_")
            .expect("the endpoint id has the ep_ prefix");
        assert_eq!(hex.len(), 16, "16 hex chars after the prefix");
        assert!(
            hex.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "lowercase hex only"
        );
        assert_ne!(endpoint_id, Registry::new_endpoint_id());

        let pool_id = Registry::new_pool_id();
        let hex = pool_id
            .strip_prefix("pool_")
            .expect("the pool id has the pool_ prefix");
        assert_eq!(hex.len(), 16, "16 hex chars after the prefix");
        assert!(
            hex.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "lowercase hex only"
        );
        assert_ne!(pool_id, Registry::new_pool_id());
    }
}
