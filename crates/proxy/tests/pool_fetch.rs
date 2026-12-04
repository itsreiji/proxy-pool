//! Fetch pool eligibility: capability, exact-origin approval, health, live
//! stats and selection state, without dispatching any request.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use proxy_pool_core::{
    config::{
        BindingConfig, Capability, Config, EndpointAuth, EndpointConfig, PoolConfig, PoolMember,
    },
    fetch::{FetchTarget, OriginPolicy},
    pool::Resolution,
    strategy::{SelectionKey, Strategy},
};
use proxy_pool_proxy::pool::{PoolCapability, PoolRuntime};

const ORIGIN: &str = "https://api.example";

fn endpoint(id: &str, capabilities: &[Capability], origins: &[&str]) -> EndpointConfig {
    EndpointConfig {
        id: id.into(),
        name: id.into(),
        endpoint: "https://relay.example".into(),
        capabilities: capabilities.to_vec(),
        auth: EndpointAuth::Token {
            token: "synthetic".into(),
        },
        allowed_origins: origins.iter().map(|origin| (*origin).into()).collect(),
        health_interval_s: 3600,
        ..EndpointConfig::default()
    }
}

fn pool(id: &str, strategy: Strategy, members: &[(&str, u32)]) -> PoolConfig {
    PoolConfig {
        id: id.into(),
        name: id.into(),
        strategy,
        members: members
            .iter()
            .map(|(endpoint, weight)| PoolMember {
                endpoint: (*endpoint).into(),
                weight: *weight,
                ..PoolMember::default()
            })
            .collect(),
        ..PoolConfig::default()
    }
}

fn binding(client: &str, pool_ids: &[&str], allow_legacy_fallback: bool) -> BindingConfig {
    BindingConfig {
        client: client.into(),
        pool_ids: pool_ids.iter().map(|id| (*id).into()).collect(),
        allow_legacy_fallback,
    }
}

fn config(
    endpoints: Vec<EndpointConfig>,
    pools: Vec<PoolConfig>,
    bindings: Vec<BindingConfig>,
) -> Config {
    Config {
        endpoints,
        pools,
        bindings,
        ..Config::default()
    }
}

fn runtime(cfg: &Config) -> Arc<PoolRuntime> {
    PoolRuntime::from_config(cfg).expect("pools are configured")
}

fn target(origin: &str) -> FetchTarget {
    FetchTarget::from_wire(&[origin], &["/v1/messages"]).expect("synthetic target is valid")
}

fn ids(pairs: &[(&EndpointConfig, &PoolMember)]) -> Vec<String> {
    pairs
        .iter()
        .map(|(endpoint, _)| endpoint.id.clone())
        .collect()
}

fn bound_for<'a>(runtime: &'a PoolRuntime, client: &str) -> &'a PoolConfig {
    match runtime.registry.resolve(client) {
        Resolution::Bound(pool) => pool,
        other => panic!("expected a bound pool for {client}, got {other:?}"),
    }
}

fn key() -> SelectionKey<'static> {
    SelectionKey {
        target: "api.example",
        client: "127.0.0.1:4000",
    }
}

#[test]
fn mixed_pool_filters_members_by_capability() {
    let cfg = config(
        vec![
            endpoint("ep_fetch", &[Capability::Fetch], &[ORIGIN]),
            endpoint("ep_tunnel", &[Capability::Tunnel], &[]),
        ],
        vec![pool(
            "pool_mixed",
            Strategy::RoundRobin,
            &[("ep_fetch", 1), ("ep_tunnel", 1)],
        )],
        vec![binding("*", &["pool_mixed"], false)],
    );
    let pools = runtime(&cfg);
    let pool = bound_for(&pools, "http");
    let target = target(ORIGIN);

    assert_eq!(
        ids(&pools.eligible(pool, PoolCapability::Tunnel)),
        ["ep_tunnel"],
        "a fetch-only member never carries a CONNECT"
    );
    assert_eq!(
        ids(&pools.eligible(pool, PoolCapability::Fetch(&target))),
        ["ep_fetch"],
        "a tunnel-only member never carries a fetch"
    );
}

#[test]
fn fetch_only_and_tunnel_only_pools_have_disjoint_eligibility() {
    let cfg = config(
        vec![
            endpoint("ep_fetch", &[Capability::Fetch], &[ORIGIN]),
            endpoint("ep_tunnel", &[Capability::Tunnel], &[]),
        ],
        vec![
            pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)]),
            pool("pool_tunnel", Strategy::RoundRobin, &[("ep_tunnel", 1)]),
        ],
        Vec::new(),
    );
    let pools = runtime(&cfg);
    let fetch_pool = pools.registry.pool("pool_fetch").expect("configured pool");
    let tunnel_pool = pools.registry.pool("pool_tunnel").expect("configured pool");
    let target = target(ORIGIN);

    assert_eq!(
        ids(&pools.eligible(fetch_pool, PoolCapability::Fetch(&target))),
        ["ep_fetch"]
    );
    assert!(
        pools
            .eligible(fetch_pool, PoolCapability::Tunnel)
            .is_empty(),
        "a fetch-only pool has no CONNECT candidate"
    );
    assert_eq!(
        ids(&pools.eligible(tunnel_pool, PoolCapability::Tunnel)),
        ["ep_tunnel"]
    );
    assert!(
        pools
            .eligible(tunnel_pool, PoolCapability::Fetch(&target))
            .is_empty(),
        "a tunnel-only pool has no fetch candidate"
    );
}

#[test]
fn disabled_member_and_endpoint_are_excluded_from_both_capabilities() {
    let mut endpoint_disabled = endpoint(
        "ep_endpoint_off",
        &[Capability::Tunnel, Capability::Fetch],
        &[ORIGIN],
    );
    endpoint_disabled.enabled = false;
    let mut pool_cfg = pool(
        "pool_a",
        Strategy::RoundRobin,
        &[("ep_member_off", 1), ("ep_endpoint_off", 1), ("ep_ok", 1)],
    );
    pool_cfg.members[0].enabled = false;
    let cfg = config(
        vec![
            endpoint(
                "ep_member_off",
                &[Capability::Tunnel, Capability::Fetch],
                &[ORIGIN],
            ),
            endpoint_disabled,
            endpoint("ep_ok", &[Capability::Tunnel, Capability::Fetch], &[ORIGIN]),
        ],
        vec![pool_cfg],
        Vec::new(),
    );
    let pools = runtime(&cfg);
    let pool = &pools.registry.pools()[0];
    let target = target(ORIGIN);

    assert_eq!(
        ids(&pools.eligible(pool, PoolCapability::Tunnel)),
        ["ep_ok"]
    );
    assert_eq!(
        ids(&pools.eligible(pool, PoolCapability::Fetch(&target))),
        ["ep_ok"]
    );
}

#[test]
fn dead_health_is_excluded_while_unknown_is_usable() {
    let cfg = config(
        vec![
            endpoint("ep_dead", &[Capability::Fetch], &[ORIGIN]),
            endpoint("ep_unknown", &[Capability::Fetch], &[ORIGIN]),
        ],
        vec![pool(
            "pool_a",
            Strategy::RoundRobin,
            &[("ep_dead", 1), ("ep_unknown", 1)],
        )],
        Vec::new(),
    );
    let pools = runtime(&cfg);
    let pool = &pools.registry.pools()[0];
    let target = target(ORIGIN);

    assert_eq!(
        ids(&pools.eligible(pool, PoolCapability::Fetch(&target))),
        ["ep_dead", "ep_unknown"],
        "unknown health is usable"
    );
    pools.health.record_failure("ep_dead");
    assert_eq!(
        ids(&pools.eligible(pool, PoolCapability::Fetch(&target))),
        ["ep_unknown"],
        "dead health is skipped"
    );
    pools
        .health
        .record_success("ep_dead", Duration::from_millis(5));
    assert_eq!(
        ids(&pools.eligible(pool, PoolCapability::Fetch(&target))),
        ["ep_dead", "ep_unknown"],
        "a recovered endpoint returns"
    );
}

#[test]
fn fetch_origin_is_approved_per_endpoint_exactly() {
    let cfg = config(
        vec![
            endpoint("ep_a", &[Capability::Fetch], &[ORIGIN]),
            endpoint("ep_b", &[Capability::Fetch], &["https://other.example"]),
            endpoint("ep_none", &[Capability::Fetch], &[]),
        ],
        vec![pool(
            "pool_a",
            Strategy::RoundRobin,
            &[("ep_a", 1), ("ep_b", 1), ("ep_none", 1)],
        )],
        Vec::new(),
    );
    let pools = runtime(&cfg);
    let pool = &pools.registry.pools()[0];
    let api = target(ORIGIN);
    let other = target("https://other.example");
    let unrelated = target("https://third.example");

    assert_eq!(
        ids(&pools.eligible(pool, PoolCapability::Fetch(&api))),
        ["ep_a"],
        "only the endpoint approving this origin is eligible"
    );
    assert_eq!(
        ids(&pools.eligible(pool, PoolCapability::Fetch(&other))),
        ["ep_b"],
        "approval is per exact origin, not a shared pool list"
    );
    assert!(
        pools
            .eligible(pool, PoolCapability::Fetch(&unrelated))
            .is_empty(),
        "an unapproved origin has no candidate"
    );
}

#[test]
fn one_invalid_origin_entry_fails_closed_without_echoing_it() {
    // Config validation rejects this entry at load; the runtime is built
    // directly so the eligibility path itself must fail closed.
    let invalid = "https://api.example/v1";
    let cfg = config(
        vec![endpoint(
            "ep_invalid",
            &[Capability::Fetch],
            &[ORIGIN, invalid],
        )],
        vec![pool("pool_a", Strategy::RoundRobin, &[("ep_invalid", 1)])],
        Vec::new(),
    );
    let pools = runtime(&cfg);
    let pool = &pools.registry.pools()[0];
    let target = target(ORIGIN);

    let available = pools.eligible(pool, PoolCapability::Fetch(&target));
    assert!(
        available.is_empty(),
        "one invalid approval rejects the whole policy, even for an approved origin"
    );
    assert!(
        pools
            .select(pool, &available, &key(), Instant::now())
            .is_none(),
        "no candidate is selected"
    );

    let error = match OriginPolicy::new(&[invalid.to_string()]) {
        Err(error) => error,
        Ok(_) => panic!("an invalid approval entry must be rejected"),
    };
    let rendered = format!("{error} {error:?}");
    assert!(
        !rendered.contains(invalid),
        "the invalid entry is never echoed"
    );
}

#[test]
fn selection_never_uses_a_filtered_out_member() {
    let cfg = config(
        vec![
            endpoint("ep_approved", &[Capability::Fetch], &[ORIGIN]),
            endpoint(
                "ep_denied",
                &[Capability::Fetch],
                &["https://other.example"],
            ),
        ],
        // The denied member's huge weight must not matter once it is filtered.
        vec![pool(
            "pool_a",
            Strategy::Weighted,
            &[("ep_approved", 1), ("ep_denied", 1000)],
        )],
        Vec::new(),
    );
    let pools = runtime(&cfg);
    let pool = &pools.registry.pools()[0];
    let target = target(ORIGIN);
    let available = pools.eligible(pool, PoolCapability::Fetch(&target));
    assert_eq!(ids(&available), ["ep_approved"]);

    for _ in 0..200 {
        let index = pools
            .select(pool, &available, &key(), Instant::now())
            .expect("one eligible candidate");
        assert_eq!(
            available[index].0.id, "ep_approved",
            "selection runs on the filtered candidates"
        );
    }
}

#[test]
fn weighted_selection_honors_member_weights() {
    let cfg = config(
        vec![
            endpoint("ep_light", &[Capability::Fetch], &[ORIGIN]),
            endpoint("ep_heavy", &[Capability::Fetch], &[ORIGIN]),
        ],
        vec![pool(
            "pool_a",
            Strategy::Weighted,
            &[("ep_light", 1), ("ep_heavy", 9)],
        )],
        Vec::new(),
    );
    let pools = runtime(&cfg);
    let pool = &pools.registry.pools()[0];
    let target = target(ORIGIN);
    let available = pools.eligible(pool, PoolCapability::Fetch(&target));
    let now = Instant::now();
    let mut light = 0;
    let mut heavy = 0;
    for _ in 0..1000 {
        let index = pools
            .select(pool, &available, &key(), now)
            .expect("two eligible candidates");
        match available[index].0.id.as_str() {
            "ep_light" => light += 1,
            "ep_heavy" => heavy += 1,
            other => panic!("unexpected endpoint {other}"),
        }
    }
    assert!(light > 0, "the light weight can still be picked: {light}");
    assert!(
        heavy > light,
        "the heavier member dominates: {light} vs {heavy}"
    );
}

#[test]
fn least_used_selection_reads_live_endpoint_stats() {
    let cfg = config(
        vec![
            endpoint("ep_a", &[Capability::Fetch], &[ORIGIN]),
            endpoint("ep_b", &[Capability::Fetch], &[ORIGIN]),
        ],
        vec![pool(
            "pool_a",
            Strategy::LeastUsed,
            &[("ep_a", 1), ("ep_b", 1)],
        )],
        Vec::new(),
    );
    let pools = runtime(&cfg);
    let pool = &pools.registry.pools()[0];
    let target = target(ORIGIN);
    let now = Instant::now();
    let busy = pools.stats("ep_b").expect("configured endpoint stats");
    busy.begin();
    let available = pools.eligible(pool, PoolCapability::Fetch(&target));
    for _ in 0..20 {
        let index = pools
            .select(pool, &available, &key(), now)
            .expect("candidates");
        assert_eq!(
            available[index].0.id, "ep_a",
            "the in-flight endpoint is avoided"
        );
    }
    busy.end();
    pools
        .stats("ep_a")
        .expect("configured endpoint stats")
        .begin();
    let available = pools.eligible(pool, PoolCapability::Fetch(&target));
    let index = pools
        .select(pool, &available, &key(), now)
        .expect("candidates");
    assert_eq!(
        available[index].0.id, "ep_b",
        "the free endpoint wins once the other is busy"
    );
}

#[test]
fn selection_state_survives_candidate_changes() {
    let cfg = config(
        vec![
            endpoint("ep_a", &[Capability::Fetch], &[ORIGIN]),
            endpoint("ep_b", &[Capability::Fetch], &[ORIGIN]),
        ],
        vec![pool(
            "pool_a",
            Strategy::Sticky,
            &[("ep_a", 1), ("ep_b", 1)],
        )],
        Vec::new(),
    );
    let pools = runtime(&cfg);
    let pool = &pools.registry.pools()[0];
    let target = target(ORIGIN);
    let now = Instant::now();
    let key = key();

    let available = pools.eligible(pool, PoolCapability::Fetch(&target));
    let index = pools
        .select(pool, &available, &key, now)
        .expect("candidates");
    let first = available[index].0.id.clone();

    pools.health.record_failure(&first);
    let available = pools.eligible(pool, PoolCapability::Fetch(&target));
    assert!(
        !available.iter().any(|(endpoint, _)| endpoint.id == first),
        "the failed endpoint is filtered"
    );
    let index = pools
        .select(pool, &available, &key, now)
        .expect("candidates");
    let second = available[index].0.id.clone();
    assert_ne!(first, second);

    pools
        .health
        .record_success(&first, Duration::from_millis(1));
    let available = pools.eligible(pool, PoolCapability::Fetch(&target));
    let index = pools
        .select(pool, &available, &key, now)
        .expect("candidates");
    assert_eq!(
        available[index].0.id, second,
        "the sticky binding survived the candidate change"
    );
}

#[test]
fn bound_pool_with_no_eligible_member_still_resolves_bound() {
    let cfg = config(
        vec![endpoint(
            "ep_fetch",
            &[Capability::Fetch],
            &["https://other.example"],
        )],
        vec![pool("pool_a", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        // The explicit legacy fallback must not apply to a bound pool.
        vec![binding("http", &["pool_a"], true)],
    );
    let pools = runtime(&cfg);
    let pool = bound_for(&pools, "http");
    let target = target(ORIGIN);

    let available = pools.eligible(pool, PoolCapability::Fetch(&target));
    assert!(available.is_empty(), "the origin is not approved");
    assert!(
        pools
            .select(pool, &available, &key(), Instant::now())
            .is_none()
    );
    assert!(
        pools.eligible(pool, PoolCapability::Tunnel).is_empty(),
        "no member can tunnel either"
    );
}

#[test]
fn exact_binding_wins_over_wildcard_for_fetch() {
    let cfg = config(
        vec![
            endpoint("ep_exact", &[Capability::Fetch], &[ORIGIN]),
            endpoint(
                "ep_wildcard",
                &[Capability::Fetch],
                &["https://other.example"],
            ),
        ],
        vec![
            pool("pool_exact", Strategy::RoundRobin, &[("ep_exact", 1)]),
            pool("pool_wildcard", Strategy::RoundRobin, &[("ep_wildcard", 1)]),
        ],
        vec![
            binding("*", &["pool_wildcard"], false),
            binding("http", &["pool_exact"], false),
        ],
    );
    let pools = runtime(&cfg);
    let target = target(ORIGIN);

    let exact = bound_for(&pools, "http");
    assert_eq!(exact.id, "pool_exact");
    assert_eq!(
        ids(&pools.eligible(exact, PoolCapability::Fetch(&target))),
        ["ep_exact"]
    );

    let wildcard = bound_for(&pools, "socks5");
    assert_eq!(wildcard.id, "pool_wildcard");
    assert!(
        pools
            .eligible(wildcard, PoolCapability::Fetch(&target))
            .is_empty(),
        "the wildcard pool does not approve this origin"
    );
}

#[test]
fn genuine_legacy_paths_are_preserved() {
    assert!(
        PoolRuntime::from_config(&Config::default()).is_none(),
        "no pools means the legacy path"
    );
    let no_pools = config(
        vec![endpoint("ep_a", &[Capability::Fetch], &[ORIGIN])],
        Vec::new(),
        Vec::new(),
    );
    assert!(PoolRuntime::from_config(&no_pools).is_none());

    let mut disabled = pool("pool_a", Strategy::RoundRobin, &[("ep_a", 1)]);
    disabled.enabled = false;
    let cfg = config(
        vec![endpoint("ep_a", &[Capability::Fetch], &[ORIGIN])],
        vec![disabled],
        vec![binding("http", &["pool_a"], true)],
    );
    let pools = runtime(&cfg);
    assert_eq!(
        pools.registry.resolve("http"),
        Resolution::Legacy,
        "the explicit fallback still applies when no pool is usable"
    );
}
