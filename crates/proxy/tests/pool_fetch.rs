//! Fetch pool eligibility: capability, exact-origin approval, health, live
//! stats and selection state, without dispatching any request.

use std::{
    fmt,
    future::Future,
    io::{self, Write},
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use proxy_pool_core::{
    auth::hash_password,
    config::{
        BindingConfig, Capability, Config, EndpointAuth, EndpointConfig, PoolConfig, PoolMember,
        ProxyConfig,
    },
    fetch::{FetchTarget, OriginPolicy},
    health::HealthStatus,
    observability::{LogBuffer, LogLevel},
    pool::Resolution,
    stats::TrafficSnapshot,
    strategy::{SelectionKey, Strategy},
};
use proxy_pool_proxy::{
    observe::ConnectionRegistry,
    pool::{FetchClientFactory, PoolCapability, PoolRuntime, SharedRuntime},
    server::ProxyServer,
};
use proxy_pool_transport::{Error as TransportError, fetch::FetchClient};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, rustls};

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

// ---------------------------------------------------------------------------
// End-to-end fetch dispatch through the proxy, with an in-process TLS relay.
// ---------------------------------------------------------------------------

const CERT: &[u8] = include_bytes!("fixtures/relay-test-cert.der");
const KEY: &[u8] = include_bytes!("fixtures/relay-test-key.der");
const ROOT: &[u8] = include_bytes!("fixtures/relay-test-root.der");
const WAIT: Duration = Duration::from_secs(10);
const TARGET_PATH: &str = "/v1/messages?stream=1";

struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

impl Write for CaptureWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .expect("capture lock")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Forwards tracing events into the same buffer the application serves from.
struct BufferLayer {
    logs: Arc<LogBuffer>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for BufferLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let mut message = String::new();
        event.record(&mut MessageVisitor(&mut message));
        let level = match *event.metadata().level() {
            tracing::Level::TRACE => LogLevel::Trace,
            tracing::Level::DEBUG => LogLevel::Debug,
            tracing::Level::INFO => LogLevel::Info,
            tracing::Level::WARN => LogLevel::Warn,
            tracing::Level::ERROR => LogLevel::Error,
        };
        self.logs.push(level, event.metadata().target(), &message);
    }
}

struct MessageVisitor<'a>(&'a mut String);

impl MessageVisitor<'_> {
    fn append(&mut self, field: &tracing::field::Field, value: &str) {
        if !self.0.is_empty() {
            self.0.push(' ');
        }
        self.0.push_str(field.name());
        self.0.push('=');
        self.0.push_str(value);
    }
}

impl tracing::field::Visit for MessageVisitor<'_> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.append(field, value);
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        self.append(field, &format!("{value:?}"));
    }
}

fn roots() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from(ROOT.to_vec()))
        .expect("the test root is valid");
    roots
}

fn server_tls() -> rustls::ServerConfig {
    let cert = rustls::pki_types::CertificateDer::from(CERT.to_vec());
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
        KEY.to_vec(),
    ));
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    #[allow(deprecated)]
    rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("test protocol versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .expect("test certificate")
}

/// The pool runtime with a fetch client that trusts the local relay fixture.
fn fetch_runtime(cfg: &Config) -> Arc<PoolRuntime> {
    let mut pools = PoolRuntime::from_config(cfg).expect("pools are configured");
    let factory: Arc<FetchClientFactory> =
        Arc::new(|endpoint: &EndpointConfig, timeout: Duration| {
            FetchClient::with_root_store(endpoint, timeout, roots())
        });
    Arc::get_mut(&mut pools)
        .expect("the runtime is not shared yet")
        .set_fetch_client_factory(factory);
    pools
}

async fn start_fetch_proxy(cfg: &Config) -> (SocketAddr, Arc<PoolRuntime>) {
    let proxy_cfg = ProxyConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..cfg.proxy.clone()
    };
    start_fetch_proxy_with(cfg, proxy_cfg).await
}

async fn start_fetch_proxy_with(
    cfg: &Config,
    proxy_cfg: ProxyConfig,
) -> (SocketAddr, Arc<PoolRuntime>) {
    let pools = fetch_runtime(cfg);
    let server =
        ProxyServer::bind_with_options(proxy_cfg, cfg.relay.clone(), Some(Arc::clone(&pools)))
            .expect("proxy binds");
    let addr = server.local_addr();
    tokio::spawn(async move {
        server
            .serve(std::future::pending())
            .await
            .expect("proxy serves until the test ends");
    });
    // The fake relay's certificate is not in the system trust store, so the
    // immediate background probe would mark every endpoint dead. Wait for
    // that probe to write its result instead of racing it, then start from
    // healthy; tests that need a dead endpoint say so explicitly.
    let ids: Vec<String> = pools
        .registry
        .endpoints()
        .iter()
        .map(|endpoint| endpoint.id.clone())
        .collect();
    for id in &ids {
        let settled = timeout(WAIT, async {
            while pools.health.status(id) == HealthStatus::Unknown {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok();
        assert!(settled, "the background health probe settles for {id}");
        pools.health.record_success(id, Duration::ZERO);
    }
    (addr, pools)
}

fn endpoint_at(id: &str, addr: SocketAddr, origin: &str) -> EndpointConfig {
    EndpointConfig {
        id: id.into(),
        name: id.into(),
        endpoint: format!("https://{addr}"),
        capabilities: vec![Capability::Fetch],
        auth: EndpointAuth::Token {
            token: "synthetic".into(),
        },
        allowed_origins: vec![origin.into()],
        health_interval_s: 3600,
        timeout_ms: 2_000,
        ..EndpointConfig::default()
    }
}

fn fetch_endpoint(id: &str, relay: &Relay, origin: &str) -> EndpointConfig {
    endpoint_at(id, relay.addr, origin)
}

async fn closed_addr() -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind a throwaway port");
    let addr = listener.local_addr().expect("throwaway address");
    drop(listener);
    addr
}

type TlsStream = tokio_rustls::server::TlsStream<TcpStream>;

/// One accepted relay connection. Reading the request head counts a dispatch.
struct RelayConn {
    stream: TlsStream,
    requests: Arc<AtomicUsize>,
}

impl RelayConn {
    /// Reads one request head, answering background health probes with 204 so
    /// the monitor never marks the fake relay dead. Only a real fetch counts
    /// as a relay dispatch.
    async fn read_head(&mut self) -> Vec<u8> {
        loop {
            let mut head = Vec::new();
            let mut chunk = [0u8; 1024];
            while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                match self.stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => return head,
                    Ok(read) => head.extend_from_slice(&chunk[..read]),
                }
            }
            if head.starts_with(b"HEAD /health") {
                let _ = self
                    .stream
                    .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                continue;
            }
            self.requests.fetch_add(1, Ordering::SeqCst);
            return head;
        }
    }

    async fn write_all(&mut self, bytes: &[u8]) -> bool {
        self.stream.write_all(bytes).await.is_ok()
    }

    async fn read_body(&mut self, head: &[u8]) -> Vec<u8> {
        let end = head
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap()
            + 4;
        let headers = std::str::from_utf8(&head[..end])
            .unwrap()
            .to_ascii_lowercase();
        let length = headers.lines().find_map(|line| {
            line.strip_prefix("content-length:")
                .map(|value| value.trim().parse::<usize>().unwrap())
        });
        let mut body = head[end..].to_vec();
        loop {
            if let Some(length) = length {
                if body.len() >= length {
                    body.truncate(length);
                    return body;
                }
            } else if let Some(body) = parse_chunks(&body) {
                return body;
            }
            let mut chunk = [0; 1024];
            let read = self.stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "fixture upload ended early");
            body.extend_from_slice(&chunk[..read]);
        }
    }
}

struct Relay {
    addr: SocketAddr,
    requests: Arc<AtomicUsize>,
}

impl Relay {
    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// An HTTPS relay that accepts every connection and runs `handler` on it.
async fn start_relay<F, Fut>(handler: F) -> Relay
where
    F: Fn(usize, RelayConn) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("relay binds");
    let addr = listener.local_addr().expect("relay address");
    let acceptor = TlsAcceptor::from(Arc::new(server_tls()));
    let requests = Arc::new(AtomicUsize::new(0));
    let handler = Arc::new(handler);
    let counted = Arc::clone(&requests);
    tokio::spawn(async move {
        let mut index = 0;
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            let handler = Arc::clone(&handler);
            let requests = Arc::clone(&counted);
            let connection = index;
            index += 1;
            tokio::spawn(async move {
                let Ok(stream) = acceptor.accept(stream).await else {
                    return;
                };
                handler(connection, RelayConn { stream, requests }).await;
            });
        }
    });
    Relay { addr, requests }
}

/// A direct-egress sentinel: counts every TCP connection it accepts.
struct Sentinel {
    addr: SocketAddr,
    connections: Arc<AtomicUsize>,
}

impl Sentinel {
    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

async fn start_sentinel() -> Sentinel {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("sentinel binds");
    let addr = listener.local_addr().expect("sentinel address");
    let connections = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::clone(&connections);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            accepted.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                // Answer like a plain HTTP origin so the legacy forwarder can
                // be exercised, then drain until the client closes.
                let mut head = Vec::new();
                let mut chunk = [0u8; 1024];
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => head.extend_from_slice(&chunk[..read]),
                    }
                }
                let _ = stream
                    .write_all(&fixed_response(200, "OK", b"legacy"))
                    .await;
                while stream.read(&mut chunk).await.is_ok_and(|read| read > 0) {}
            });
        }
    });
    Sentinel { addr, connections }
}

fn fixed_response(status: u16, reason: &str, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

fn chunk(data: &[u8]) -> Vec<u8> {
    let mut out = format!("{:x}\r\n", data.len()).into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\r\n");
    out
}

fn chunked_head(status: u16, reason: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status} {reason}\r\nTransfer-Encoding: chunked\r\n\r\n").into_bytes()
}

async fn read_more(stream: &mut TcpStream, buf: &mut Vec<u8>) -> bool {
    let mut chunk = [0u8; 4096];
    match stream.read(&mut chunk).await {
        Ok(0) | Err(_) => false,
        Ok(read) => {
            buf.extend_from_slice(&chunk[..read]);
            true
        }
    }
}

fn parse_chunks(buf: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut index = 0;
    loop {
        let rest = buf.get(index..)?;
        let line_end = index + rest.windows(2).position(|window| window == b"\r\n")?;
        let size_text = std::str::from_utf8(&buf[index..line_end]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        index = line_end + 2;
        if size == 0 {
            return Some(out);
        }
        let end = index.checked_add(size)?;
        out.extend_from_slice(buf.get(index..end)?);
        index = end + 2;
    }
}

fn decode_partial_chunks(buf: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut index = 0;
    while let Some(rest) = buf.get(index..) {
        let Some(position) = rest.windows(2).position(|window| window == b"\r\n") else {
            break;
        };
        let line_end = index + position;
        let Ok(size_text) = std::str::from_utf8(&buf[index..line_end]) else {
            break;
        };
        let Ok(size) = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
        else {
            break;
        };
        index = line_end + 2;
        if size == 0 || buf.len() < index + size {
            break;
        }
        out.extend_from_slice(&buf[index..index + size]);
        index += size + 2;
    }
    out
}

/// Reads one response, stopping at EOF for a truncated stream.
async fn read_response(stream: &mut TcpStream) -> (u16, Vec<u8>) {
    let mut buf = Vec::new();
    let head_end = loop {
        if let Some(position) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        assert!(
            read_more(stream, &mut buf).await,
            "proxy closed before the response head"
        );
    };
    let head = String::from_utf8(buf[..head_end].to_vec()).expect("ascii response head");
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status code");
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    let chunked = headers.iter().any(|(name, value)| {
        name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked")
    });
    let content_length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .map(|(_, value)| value.parse::<usize>().expect("numeric content-length"));
    let mut body = buf[head_end..].to_vec();
    if chunked {
        loop {
            if let Some(decoded) = parse_chunks(&body) {
                return (status, decoded);
            }
            if !read_more(stream, &mut body).await {
                return (status, decode_partial_chunks(&body));
            }
        }
    }
    if let Some(length) = content_length {
        while body.len() < length {
            if !read_more(stream, &mut body).await {
                break;
            }
        }
        body.truncate(length);
        return (status, body);
    }
    while read_more(stream, &mut body).await {}
    (status, body)
}

/// Sends an absolute-form request through the proxy and reads the response.
async fn send_absolute(
    proxy: SocketAddr,
    method: &str,
    url: &str,
    headers: &str,
    body: &[u8],
) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(proxy).await.expect("connect to proxy");
    let authority = url
        .split_once("//")
        .and_then(|(_, rest)| rest.split('/').next())
        .expect("absolute url");
    let request = format!(
        "{method} {url} HTTP/1.1\r\nHost: {authority}\r\n{headers}Content-Length: {}\r\n\r\n",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("send request head");
    stream.write_all(body).await.expect("send request body");
    read_response(&mut stream).await
}

/// Like [`send_absolute`], but tolerates a write failure after the proxy has
/// already answered (a partial upload is exactly that case).
async fn send_absolute_tolerant(
    proxy: SocketAddr,
    method: &str,
    url: &str,
    headers: &str,
    body: &[u8],
) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(proxy).await.expect("connect to proxy");
    let authority = url
        .split_once("//")
        .and_then(|(_, rest)| rest.split('/').next())
        .expect("absolute url");
    let request = format!(
        "{method} {url} HTTP/1.1\r\nHost: {authority}\r\n{headers}Content-Length: {}\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(request.as_bytes()).await;
    let _ = stream.write_all(body).await;
    read_response(&mut stream).await
}

async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    timeout(WAIT, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

fn assert_fetch_rows(pools: &PoolRuntime, expected: TrafficSnapshot) {
    assert_eq!(pools.shared.overall.snapshot(), expected);
    assert_eq!(
        pools.shared.pool_counters("pool_fetch").snapshot(),
        expected
    );
    assert_eq!(
        pools.stats("ep_fetch").unwrap().traffic().snapshot(),
        expected
    );
    assert_eq!(pools.shared.direct.snapshot(), TrafficSnapshot::default());
    assert_eq!(pools.stats("ep_fetch").unwrap().in_flight(), 0);
    assert!(pools.shared.connections.snapshot().is_empty());
}

#[tokio::test]
async fn known_and_unknown_fetch_bodies_count_payload_and_keep_one_live_row() {
    for known in [true, false] {
        let release = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::clone(&release);
        let relay = start_relay(move |_, mut connection| {
            let gate = Arc::clone(&gate);
            async move {
                let head = connection.read_head().await;
                assert_eq!(connection.read_body(&head).await, b"upload!");
                connection.write_all(&chunked_head(200, "OK")).await;
                connection.write_all(&chunk(b"first")).await;
                gate.notified().await;
                connection.write_all(&chunk(b"second")).await;
                connection
                    .write_all(b"0\r\nx-fixture: not payload\r\n\r\n")
                    .await;
            }
        })
        .await;
        let cfg = config(
            vec![fetch_endpoint("ep_fetch", &relay, ORIGIN)],
            vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
            vec![binding("http", &["pool_fetch"], false)],
        );
        let (proxy, pools) = start_fetch_proxy(&cfg).await;
        assert_fetch_rows(&pools, TrafficSnapshot::default());
        let mut client = TcpStream::connect(proxy).await.unwrap();
        let framing = if known {
            "Content-Length: 7"
        } else {
            "Transfer-Encoding: chunked\r\nTrailer: x-fixture"
        };
        client.write_all(format!("POST {ORIGIN}/payload?not-in-row=1 HTTP/1.1\r\nHost: api.example\r\n{framing}\r\n\r\n").as_bytes()).await.unwrap();
        let payload = if known {
            b"upload!".as_slice()
        } else {
            b"2\r\nup\r\n5\r\nload!\r\n0\r\nx-fixture: not payload\r\n\r\n".as_slice()
        };
        client.write_all(payload).await.unwrap();
        let (status, _, _) = read_head(&mut client).await;
        assert_eq!(status, 200);
        wait_until("live fetch prefix", || {
            pools
                .shared
                .connections
                .snapshot()
                .first()
                .is_some_and(|row| row.down_bytes == 5)
        })
        .await;
        let rows = pools.shared.connections.snapshot();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.client, client.local_addr().unwrap().to_string());
        assert_eq!(row.target, "api.example:443");
        assert_eq!(row.listener, "http");
        assert_eq!(row.state, "active");
        assert_eq!(row.pool.as_deref(), Some("pool_fetch"));
        assert_eq!(row.endpoint.as_deref(), Some("ep_fetch"));
        assert_eq!(row.up_bytes, 7);
        assert_eq!(pools.stats("ep_fetch").unwrap().in_flight(), 1);
        release.notify_one();
        wait_until("fetch EOF", || {
            pools.shared.connections.snapshot().is_empty()
        })
        .await;
        assert_fetch_rows(
            &pools,
            TrafficSnapshot {
                attempts: 1,
                successes: 1,
                known_upload_attempts: u64::from(known),
                upload_bytes: 7,
                download_bytes: 11,
                complete_download_attempts: 1,
                ..TrafficSnapshot::default()
            },
        );
    }
}

#[tokio::test]
async fn an_empty_fetch_response_counts_complete_without_polling_payload() {
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        connection
            .write_all(&fixed_response(204, "No Content", b""))
            .await;
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, ORIGIN)],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, pools) = start_fetch_proxy(&cfg).await;
    let mut client = open_absolute(proxy, "GET", &format!("{ORIGIN}/"), "", b"").await;
    assert_eq!(read_head(&mut client).await.0, 204);
    wait_until("empty fetch cleanup", || {
        pools.stats("ep_fetch").unwrap().in_flight() == 0
    })
    .await;
    assert_fetch_rows(
        &pools,
        TrafficSnapshot {
            attempts: 1,
            successes: 1,
            known_upload_attempts: 1,
            complete_download_attempts: 1,
            ..TrafficSnapshot::default()
        },
    );
}

#[tokio::test]
async fn a_partial_upload_send_error_counts_only_submitted_body_frames() {
    let received = Arc::new(tokio::sync::Notify::new());
    let seen = Arc::clone(&received);
    let relay = start_relay(move |_, mut connection| {
        let seen = Arc::clone(&seen);
        async move {
            let mut request = connection.read_head().await;
            let end = request
                .windows(4)
                .position(|bytes| bytes == b"\r\n\r\n")
                .unwrap()
                + 4;
            while request.len() < end + 3 {
                let mut buf = [0; 128];
                let read = connection.stream.read(&mut buf).await.unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buf[..read]);
            }
            assert_eq!(&request[end..end + 3], b"abc");
            seen.notify_one();
        }
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, ORIGIN)],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, pools) = start_fetch_proxy(&cfg).await;
    let mut client = TcpStream::connect(proxy).await.unwrap();
    client
        .write_all(
            format!(
                "POST {ORIGIN}/ HTTP/1.1\r\nHost: api.example\r\nContent-Length: 100\r\n\r\nabc"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    timeout(WAIT, received.notified()).await.unwrap();
    assert_eq!(read_response(&mut client).await.0, 502);
    wait_until("send error cleanup", || {
        pools.stats("ep_fetch").unwrap().in_flight() == 0
    })
    .await;
    assert_eq!(relay.requests(), 1);
    assert_fetch_rows(
        &pools,
        TrafficSnapshot {
            attempts: 1,
            failures: 1,
            known_upload_attempts: 1,
            upload_bytes: 3,
            send_failures: 1,
            ..TrafficSnapshot::default()
        },
    );
}

#[tokio::test]
async fn registry_overflow_does_not_lose_fetch_totals() {
    let relay = start_relay(|_, mut connection| async move {
        let head = connection.read_head().await;
        assert_eq!(connection.read_body(&head).await, b"abc");
        connection
            .write_all(&fixed_response(200, "OK", b"done"))
            .await;
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, ORIGIN)],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let mut pools = fetch_runtime(&cfg);
    Arc::get_mut(&mut pools).unwrap().shared.connections = Arc::new(ConnectionRegistry::new(0));
    let server = ProxyServer::bind_with_options(
        ProxyConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            ..cfg.proxy.clone()
        },
        cfg.relay.clone(),
        Some(Arc::clone(&pools)),
    )
    .unwrap();
    let proxy = server.local_addr();
    tokio::spawn(server.serve(std::future::pending()));
    wait_until("overflow fixture health", || {
        pools.health.status("ep_fetch") != HealthStatus::Unknown
    })
    .await;
    pools.health.record_success("ep_fetch", Duration::ZERO);
    assert_eq!(
        send_absolute(proxy, "POST", &format!("{ORIGIN}/"), "", b"abc").await,
        (200, b"done".to_vec())
    );
    wait_until("overflow cleanup", || {
        pools.stats("ep_fetch").unwrap().in_flight() == 0
    })
    .await;
    assert_eq!(pools.shared.connections.dropped(), 1);
    assert_fetch_rows(
        &pools,
        TrafficSnapshot {
            attempts: 1,
            successes: 1,
            known_upload_attempts: 1,
            upload_bytes: 3,
            download_bytes: 4,
            complete_download_attempts: 1,
            ..TrafficSnapshot::default()
        },
    );
}

#[tokio::test]
async fn dropping_a_client_mid_download_records_one_cancelled_fetch() {
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        connection.write_all(&chunked_head(200, "OK")).await;
        connection.write_all(&chunk(b"first")).await;
        let mut buf = [0];
        let _ = connection.stream.read(&mut buf).await;
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, ORIGIN)],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, pools) = start_fetch_proxy(&cfg).await;
    let mut client = open_absolute(proxy, "GET", &format!("{ORIGIN}/"), "", b"").await;
    assert_eq!(read_head(&mut client).await.0, 200);
    wait_until("live download prefix", || {
        pools
            .shared
            .connections
            .snapshot()
            .first()
            .is_some_and(|row| row.down_bytes == 5)
    })
    .await;
    drop(client);
    wait_until("cancelled download cleanup", || {
        pools.stats("ep_fetch").unwrap().in_flight() == 0
    })
    .await;
    assert_fetch_rows(
        &pools,
        TrafficSnapshot {
            attempts: 1,
            successes: 1,
            known_upload_attempts: 1,
            download_bytes: 5,
            cancelled_downloads: 1,
            ..TrafficSnapshot::default()
        },
    );
}

#[tokio::test]
async fn failover_keeps_the_dispatch_row_and_only_the_successful_attempt_has_bytes() {
    let first = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let first_addr = first.local_addr().unwrap();
    let opened = Arc::new(tokio::sync::Notify::new());
    let seen = Arc::clone(&opened);
    let release_first = Arc::new(tokio::sync::Notify::new());
    let first_gate = Arc::clone(&release_first);
    tokio::spawn(async move {
        let (probe, _) = first.accept().await.unwrap();
        drop(probe);
        let (fetch, _) = first.accept().await.unwrap();
        seen.notify_one();
        first_gate.notified().await;
        drop(fetch);
    });
    let release_body = Arc::new(tokio::sync::Notify::new());
    let body_gate = Arc::clone(&release_body);
    let relay = start_relay(move |_, mut connection| {
        let body_gate = Arc::clone(&body_gate);
        async move {
            connection.read_head().await;
            connection.write_all(&chunked_head(200, "OK")).await;
            connection.write_all(&chunk(b"abc")).await;
            body_gate.notified().await;
            connection.write_all(b"0\r\n\r\n").await;
        }
    })
    .await;
    let mut first = endpoint_at("ep_first", first_addr, ORIGIN);
    first.max_retries = 0;
    let mut second = fetch_endpoint("ep_fetch", &relay, ORIGIN);
    second.max_retries = 0;
    let cfg = config(
        vec![first, second],
        vec![pool(
            "pool_fetch",
            Strategy::RoundRobin,
            &[("ep_first", 1), ("ep_fetch", 1)],
        )],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, pools) = start_fetch_proxy(&cfg).await;
    let response =
        tokio::spawn(
            async move { send_absolute(proxy, "GET", &format!("{ORIGIN}/"), "", b"").await },
        );
    timeout(WAIT, opened.notified()).await.unwrap();
    let rows = pools.shared.connections.snapshot();
    assert_eq!(rows.len(), 1);
    let id = rows[0].id;
    assert_eq!(rows[0].state, "connecting");
    assert_eq!(rows[0].endpoint.as_deref(), Some("ep_first"));
    assert_eq!(rows[0].up_bytes, 0);
    assert_eq!(rows[0].down_bytes, 0);
    release_first.notify_one();
    wait_until("second endpoint live prefix", || {
        pools
            .shared
            .connections
            .snapshot()
            .first()
            .is_some_and(|row| row.down_bytes == 3)
    })
    .await;
    let rows = pools.shared.connections.snapshot();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, id);
    assert_eq!(rows[0].state, "active");
    assert_eq!(rows[0].endpoint.as_deref(), Some("ep_fetch"));
    release_body.notify_one();
    assert_eq!(
        timeout(WAIT, response).await.unwrap().unwrap(),
        (200, b"abc".to_vec())
    );
    wait_until("failover cleanup", || {
        pools.shared.connections.snapshot().is_empty()
    })
    .await;
    let failure = TrafficSnapshot {
        attempts: 1,
        failures: 1,
        known_upload_attempts: 1,
        send_failures: 1,
        ..TrafficSnapshot::default()
    };
    let success = TrafficSnapshot {
        attempts: 1,
        successes: 1,
        known_upload_attempts: 1,
        download_bytes: 3,
        complete_download_attempts: 1,
        ..TrafficSnapshot::default()
    };
    assert_eq!(
        pools.stats("ep_first").unwrap().traffic().snapshot(),
        failure
    );
    assert_eq!(
        pools.stats("ep_fetch").unwrap().traffic().snapshot(),
        success
    );
    let expected = TrafficSnapshot {
        attempts: 2,
        successes: 1,
        failures: 1,
        known_upload_attempts: 2,
        send_failures: 1,
        download_bytes: 3,
        complete_download_attempts: 1,
        ..TrafficSnapshot::default()
    };
    assert_eq!(pools.shared.overall.snapshot(), expected);
    assert_eq!(
        pools.shared.pool_counters("pool_fetch").snapshot(),
        expected
    );
    assert_eq!(pools.shared.direct.snapshot(), TrafficSnapshot::default());
    assert_eq!(pools.stats("ep_first").unwrap().in_flight(), 0);
    assert_eq!(pools.stats("ep_fetch").unwrap().in_flight(), 0);
}

#[tokio::test]
async fn a_nonreplayable_body_is_not_retried_even_before_any_frame_is_submitted() {
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        connection
            .write_all(&fixed_response(200, "OK", b"unexpected retry"))
            .await;
    })
    .await;
    let mut refused = endpoint_at("ep_refused", closed_addr().await, ORIGIN);
    refused.max_retries = 0;
    let cfg = config(
        vec![refused, fetch_endpoint("ep_fetch", &relay, ORIGIN)],
        vec![pool(
            "pool_fetch",
            Strategy::RoundRobin,
            &[("ep_refused", 1), ("ep_fetch", 1)],
        )],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, pools) = start_fetch_proxy(&cfg).await;
    assert_eq!(
        send_absolute(proxy, "POST", &format!("{ORIGIN}/"), "", b"abc")
            .await
            .0,
        502
    );
    assert_eq!(relay.requests(), 0);
    let expected = TrafficSnapshot {
        attempts: 1,
        failures: 1,
        known_upload_attempts: 1,
        send_failures: 1,
        ..TrafficSnapshot::default()
    };
    assert_eq!(
        pools.stats("ep_refused").unwrap().traffic().snapshot(),
        expected
    );
    assert_eq!(pools.stats("ep_refused").unwrap().in_flight(), 0);
    assert_eq!(
        pools.stats("ep_fetch").unwrap().traffic().snapshot(),
        TrafficSnapshot::default()
    );
    assert_eq!(
        pools.shared.pool_counters("pool_fetch").snapshot(),
        expected
    );
    assert_eq!(pools.shared.overall.snapshot(), expected);
    assert_eq!(pools.shared.direct.snapshot(), TrafficSnapshot::default());
    assert!(pools.shared.connections.snapshot().is_empty());
}

#[tokio::test]
async fn early_empty_response_headers_release_an_unfinished_upload_once() {
    let relay = start_relay(|_, mut connection| async move {
        let request = connection.read_head().await;
        let end = request
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap()
            + 4;
        let mut prefix = request[end..].to_vec();
        while prefix.len() < 3 {
            let mut buf = [0; 128];
            let read = connection.stream.read(&mut buf).await.unwrap();
            assert!(read > 0);
            prefix.extend_from_slice(&buf[..read]);
        }
        connection
            .write_all(&fixed_response(204, "No Content", b""))
            .await;
        let mut buf = [0];
        let _ = connection.stream.read(&mut buf).await;
    })
    .await;
    let mut endpoint = fetch_endpoint("ep_fetch", &relay, ORIGIN);
    endpoint.max_concurrent = 1;
    let cfg = config(
        vec![endpoint],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, pools) = start_fetch_proxy(&cfg).await;
    for completed in 1..=2 {
        let mut client = TcpStream::connect(proxy).await.unwrap();
        client
            .write_all(
                format!(
                    "POST {ORIGIN}/ HTTP/1.1\r\nHost: api.example\r\nContent-Length: 100\r\n\r\nabc"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        assert_eq!(timeout(WAIT, read_head(&mut client)).await.unwrap().0, 204);
        wait_until("early response upload cleanup", || {
            pools.shared.connections.snapshot().is_empty()
        })
        .await;
        assert_fetch_rows(
            &pools,
            TrafficSnapshot {
                attempts: completed,
                successes: completed,
                known_upload_attempts: completed,
                upload_bytes: 3 * completed,
                complete_download_attempts: completed,
                ..TrafficSnapshot::default()
            },
        );
    }
}

#[tokio::test]
async fn cancelling_the_proxy_task_finalizes_an_in_progress_fetch() {
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        let mut buf = [0; 128];
        while connection
            .stream
            .read(&mut buf)
            .await
            .is_ok_and(|read| read > 0)
        {}
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, ORIGIN)],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let pools = fetch_runtime(&cfg);
    let server = ProxyServer::bind_with_options(
        ProxyConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            ..cfg.proxy.clone()
        },
        cfg.relay.clone(),
        Some(Arc::clone(&pools)),
    )
    .unwrap();
    let proxy = server.local_addr();
    let task = tokio::spawn(server.serve(std::future::pending()));
    wait_until("cancellation fixture health", || {
        pools.health.status("ep_fetch") != HealthStatus::Unknown
    })
    .await;
    pools.health.record_success("ep_fetch", Duration::ZERO);
    let mut client = TcpStream::connect(proxy).await.unwrap();
    client
        .write_all(
            format!(
                "POST {ORIGIN}/ HTTP/1.1\r\nHost: api.example\r\nContent-Length: 100\r\n\r\nabc"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    wait_until("submitted upload before cancellation", || {
        pools
            .shared
            .connections
            .snapshot()
            .first()
            .is_some_and(|row| row.up_bytes == 3)
    })
    .await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    wait_until("cancelled setup cleanup", || {
        pools.shared.connections.snapshot().is_empty()
    })
    .await;
    assert_fetch_rows(
        &pools,
        TrafficSnapshot {
            attempts: 1,
            failures: 1,
            known_upload_attempts: 1,
            upload_bytes: 3,
            send_failures: 1,
            ..TrafficSnapshot::default()
        },
    );
}

#[tokio::test]
async fn a_direct_upload_timeout_finalizes_its_prefix_and_row() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let upstream = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0; 1024];
        while stream.read(&mut buf).await.is_ok_and(|read| read > 0) {}
    });
    let cfg = Config::default();
    let shared = SharedRuntime::from_config(&cfg);
    let server = ProxyServer::bind_with_shared(
        ProxyConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            connect_timeout_ms: 1_000,
            ..cfg.proxy
        },
        cfg.relay,
        None,
        shared.clone(),
    )
    .unwrap();
    let proxy = server.local_addr();
    tokio::spawn(server.serve(std::future::pending()));
    let mut client = TcpStream::connect(proxy).await.unwrap();
    client.write_all(format!("POST http://{upstream}/ HTTP/1.1\r\nHost: {upstream}\r\nContent-Length: 100\r\n\r\nabc").as_bytes()).await.unwrap();
    assert_eq!(timeout(WAIT, read_head(&mut client)).await.unwrap().0, 504);
    wait_until("direct upload timeout cleanup", || {
        shared.connections.snapshot().is_empty()
    })
    .await;
    let expected = TrafficSnapshot {
        attempts: 1,
        failures: 1,
        known_upload_attempts: 1,
        upload_bytes: 3,
        send_failures: 1,
        ..TrafficSnapshot::default()
    };
    assert_eq!(shared.direct.snapshot(), expected);
    assert_eq!(shared.overall.snapshot(), expected);
}

#[tokio::test]
async fn direct_forwarding_counts_body_frames_in_direct_and_overall() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let upstream = listener.local_addr().unwrap();
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::clone(&release);
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buf = [0; 1024];
        loop {
            let read = stream.read(&mut buf).await.unwrap();
            assert!(read > 0);
            request.extend_from_slice(&buf[..read]);
            if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                && request.len() >= end + 4 + 3
            {
                assert_eq!(&request[end + 4..], b"abc");
                break;
            }
        }
        stream.write_all(&chunked_head(200, "OK")).await.unwrap();
        stream.write_all(&chunk(b"first")).await.unwrap();
        gate.notified().await;
        stream.write_all(b"0\r\n\r\n").await.unwrap();
    });
    let cfg = Config::default();
    let shared = SharedRuntime::from_config(&cfg);
    let server = ProxyServer::bind_with_shared(
        ProxyConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            ..cfg.proxy
        },
        cfg.relay,
        None,
        shared.clone(),
    )
    .unwrap();
    let proxy = server.local_addr();
    tokio::spawn(server.serve(std::future::pending()));
    let mut client = open_absolute(proxy, "POST", &format!("http://{upstream}/"), "", b"abc").await;
    assert_eq!(read_head(&mut client).await.0, 200);
    wait_until("live direct prefix", || {
        shared
            .connections
            .snapshot()
            .first()
            .is_some_and(|row| row.down_bytes == 5)
    })
    .await;
    let rows = shared.connections.snapshot();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].target, upstream.to_string());
    assert_eq!(rows[0].up_bytes, 3);
    assert_eq!(rows[0].state, "active");
    assert_eq!(rows[0].pool, None);
    assert_eq!(rows[0].endpoint, None);
    release.notify_one();
    wait_until("direct cleanup", || {
        shared.connections.snapshot().is_empty()
    })
    .await;
    let expected = TrafficSnapshot {
        attempts: 1,
        successes: 1,
        known_upload_attempts: 1,
        upload_bytes: 3,
        download_bytes: 5,
        complete_download_attempts: 1,
        ..TrafficSnapshot::default()
    };
    assert_eq!(shared.direct.snapshot(), expected);
    assert_eq!(shared.overall.snapshot(), expected);
    assert!(shared.stats.iter().is_empty());
}

#[tokio::test]
async fn explicit_https_fetch_is_carried_by_one_approved_member() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let heads: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&heads);
    let relay = start_relay(move |_, mut connection| {
        let seen = Arc::clone(&seen);
        async move {
            let head = connection.read_head().await;
            seen.lock().expect("head log").push(head);
            connection
                .write_all(&fixed_response(200, "OK", b"hello"))
                .await;
        }
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, &origin)],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, _) = start_fetch_proxy(&cfg).await;

    let (status, body) =
        send_absolute(proxy, "GET", &format!("{origin}{TARGET_PATH}"), "", b"").await;

    assert_eq!(status, 200, "the fetch member carries the request");
    assert_eq!(body, b"hello");
    assert_eq!(relay.requests(), 1, "exactly one relay dispatch");
    assert_eq!(
        direct.connections(),
        0,
        "the target origin is never dialed directly"
    );
    let head = heads
        .lock()
        .expect("head log")
        .iter()
        .find(|head| head.starts_with(b"GET "))
        .cloned()
        .expect("one fetch request");
    let head = String::from_utf8(head).expect("ascii head");
    assert!(
        head.contains(&format!("x-relay-target: {origin}")),
        "the relay request carries the approved target origin"
    );
    assert!(
        head.contains(&format!("x-relay-path: {TARGET_PATH}")),
        "the relay request carries the escaped path and query"
    );
}

#[tokio::test]
async fn absolute_form_authenticates_before_any_dispatch() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        connection
            .write_all(&fixed_response(200, "OK", b"leak"))
            .await;
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, &origin)],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let proxy_cfg = ProxyConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        username: "user".into(),
        password_hash: Some(hash_password("test-password").expect("hash")),
        ..cfg.proxy.clone()
    };
    let (proxy, _) = start_fetch_proxy_with(&cfg, proxy_cfg).await;

    let (status, body) = send_absolute(proxy, "GET", &format!("{origin}/"), "", b"").await;

    assert_eq!(status, 407, "unauthenticated absolute-form is rejected");
    assert_ne!(body, b"leak");
    assert_eq!(relay.requests(), 0, "no fetch is dispatched");
    assert_eq!(direct.connections(), 0, "no direct egress");
}

#[tokio::test]
async fn bound_http_target_is_rejected_without_egress() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        connection
            .write_all(&fixed_response(200, "OK", b"leak"))
            .await;
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, &origin)],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, _) = start_fetch_proxy(&cfg).await;

    // Same authority as the approved HTTPS origin, but plain HTTP: no rewrite.
    let (status, body) =
        send_absolute(proxy, "GET", &format!("http://{}/", direct.addr), "", b"").await;

    assert_eq!(status, 502, "bound HTTP is refused");
    assert_eq!(body, b"fetch relay is not available\n");
    assert_eq!(relay.requests(), 0, "no fetch is dispatched");
    assert_eq!(direct.connections(), 0, "no direct egress");
}

#[tokio::test]
async fn unbound_absolute_form_fails_closed_without_egress() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        connection
            .write_all(&fixed_response(200, "OK", b"leak"))
            .await;
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, &origin)],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        Vec::new(),
    );
    let (proxy, _) = start_fetch_proxy(&cfg).await;

    let (status, body) = send_absolute(proxy, "GET", &format!("{origin}/"), "", b"").await;

    assert_eq!(status, 502);
    assert_eq!(body, b"fetch relay is not available\n");
    assert_eq!(relay.requests(), 0, "no fetch is dispatched");
    assert_eq!(direct.connections(), 0, "no direct egress");
}

#[tokio::test]
async fn bound_pool_without_a_fetch_member_fails_closed_without_egress() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        connection
            .write_all(&fixed_response(200, "OK", b"leak"))
            .await;
    })
    .await;
    let mut tunnel_only = fetch_endpoint("ep_tunnel", &relay, &origin);
    tunnel_only.capabilities = vec![Capability::Tunnel];
    let cfg = config(
        vec![tunnel_only],
        vec![pool(
            "pool_tunnel",
            Strategy::RoundRobin,
            &[("ep_tunnel", 1)],
        )],
        vec![binding("http", &["pool_tunnel"], false)],
    );
    let (proxy, _) = start_fetch_proxy(&cfg).await;

    let (status, _) = send_absolute(proxy, "GET", &format!("{origin}/"), "", b"").await;

    assert_eq!(status, 502);
    assert_eq!(relay.requests(), 0, "the tunnel member carries no fetch");
    assert_eq!(direct.connections(), 0, "no direct egress");
}

#[tokio::test]
async fn a_disabled_fetch_member_is_never_dialed() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        connection
            .write_all(&fixed_response(200, "OK", b"leak"))
            .await;
    })
    .await;
    let mut disabled = fetch_endpoint("ep_fetch", &relay, &origin);
    disabled.enabled = false;
    let cfg = config(
        vec![disabled],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, _) = start_fetch_proxy(&cfg).await;

    let (status, _) = send_absolute(proxy, "GET", &format!("{origin}/"), "", b"").await;

    assert_eq!(status, 502);
    assert_eq!(relay.requests(), 0, "a disabled endpoint is not dialed");
    assert_eq!(direct.connections(), 0, "no direct egress");
}

#[tokio::test]
async fn a_dead_fetch_member_is_never_dialed() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        connection
            .write_all(&fixed_response(200, "OK", b"leak"))
            .await;
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, &origin)],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, pools) = start_fetch_proxy(&cfg).await;
    pools.health.record_failure("ep_fetch");

    let (status, _) = send_absolute(proxy, "GET", &format!("{origin}/"), "", b"").await;

    assert_eq!(status, 502);
    assert_eq!(relay.requests(), 0, "a dead endpoint is not dialed");
    assert_eq!(direct.connections(), 0, "no direct egress");
}

#[tokio::test]
async fn an_unapproved_origin_is_never_dialed() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        connection
            .write_all(&fixed_response(200, "OK", b"leak"))
            .await;
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, "https://other.example")],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, _) = start_fetch_proxy(&cfg).await;

    let (status, _) = send_absolute(proxy, "GET", &format!("{origin}/"), "", b"").await;

    assert_eq!(status, 502);
    assert_eq!(
        relay.requests(),
        0,
        "policy denies the origin before dialing"
    );
    assert_eq!(direct.connections(), 0, "no direct egress");
}

#[tokio::test]
async fn an_origin_error_status_is_passed_through_with_one_dispatch() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        connection
            .write_all(&fixed_response(503, "Service Unavailable", b"upstream"))
            .await;
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, &origin)],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, _) = start_fetch_proxy(&cfg).await;

    let (status, body) = send_absolute(proxy, "GET", &format!("{origin}/"), "", b"").await;

    assert_eq!(status, 503, "the origin status is not rewritten");
    assert_eq!(body, b"upstream");
    assert_eq!(relay.requests(), 1, "exactly one relay dispatch");
    assert_eq!(direct.connections(), 0);
}

#[tokio::test]
async fn an_ambiguous_disconnect_before_headers_is_one_dispatch() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        // Read the request, then vanish without a response.
        connection.read_head().await;
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, &origin)],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, _) = start_fetch_proxy(&cfg).await;

    let (status, _) = send_absolute(proxy, "GET", &format!("{origin}/"), "", b"").await;

    assert_eq!(status, 502);
    assert_eq!(
        relay.requests(),
        1,
        "an ambiguous failure after dispatch is never replayed"
    );
    assert_eq!(direct.connections(), 0);
}

#[tokio::test]
async fn a_partial_upload_is_one_dispatch() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        // Consume only the head, then close while the upload is incomplete.
        connection.read_head().await;
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, &origin)],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, _) = start_fetch_proxy(&cfg).await;

    let body = vec![7u8; 1 << 20];
    let (status, _) = send_absolute_tolerant(proxy, "POST", &format!("{origin}/"), "", &body).await;

    assert_eq!(status, 502);
    assert_eq!(
        relay.requests(),
        1,
        "a partially uploaded body is never replayed"
    );
    assert_eq!(direct.connections(), 0);
}

#[tokio::test]
async fn a_partial_response_is_streamed_then_terminated_once() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        connection.write_all(&chunked_head(200, "OK")).await;
        connection.write_all(&chunk(b"first")).await;
        // No terminal chunk: the response is truncated.
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, &origin)],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, pools) = start_fetch_proxy(&cfg).await;

    let (status, body) = send_absolute(proxy, "GET", &format!("{origin}/"), "", b"").await;

    assert_eq!(status, 200, "headers are already committed");
    assert_eq!(body, b"first", "the delivered prefix is not replayed");
    assert_eq!(relay.requests(), 1, "exactly one relay dispatch");
    assert_eq!(direct.connections(), 0);
    wait_until("download error cleanup", || {
        pools.stats("ep_fetch").unwrap().in_flight() == 0
    })
    .await;
    assert_fetch_rows(
        &pools,
        TrafficSnapshot {
            attempts: 1,
            successes: 1,
            known_upload_attempts: 1,
            download_bytes: 5,
            download_errors: 1,
            ..TrafficSnapshot::default()
        },
    );
}

/// Opens an absolute-form request and returns the still-open stream.
async fn open_absolute(
    proxy: SocketAddr,
    method: &str,
    url: &str,
    headers: &str,
    body: &[u8],
) -> TcpStream {
    let mut stream = TcpStream::connect(proxy).await.expect("connect to proxy");
    let authority = url
        .split_once("//")
        .and_then(|(_, rest)| rest.split('/').next())
        .expect("absolute url");
    let request = format!(
        "{method} {url} HTTP/1.1\r\nHost: {authority}\r\n{headers}Content-Length: {}\r\n\r\n",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("send request head");
    stream.write_all(body).await.expect("send request body");
    stream
}

/// Reads a response head plus whatever body bytes are already buffered.
async fn read_head(stream: &mut TcpStream) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut buf = Vec::new();
    let head_end = loop {
        if let Some(position) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        assert!(read_more(stream, &mut buf).await, "no response head");
    };
    let head = String::from_utf8(buf[..head_end].to_vec()).expect("ascii response head");
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    (status, headers, buf[head_end..].to_vec())
}

#[tokio::test]
async fn a_pre_dispatch_refusal_fails_over_to_an_approved_member() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        connection
            .write_all(&fixed_response(200, "OK", b"recovered"))
            .await;
    })
    .await;
    let mut refused = endpoint_at("ep_refused", closed_addr().await, &origin);
    refused.max_retries = 0;
    let mut approved = fetch_endpoint("ep_fetch", &relay, &origin);
    approved.max_retries = 0;
    let cfg = config(
        vec![refused, approved],
        vec![pool(
            "pool_fetch",
            Strategy::RoundRobin,
            &[("ep_refused", 1), ("ep_fetch", 1)],
        )],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, pools) = start_fetch_proxy(&cfg).await;

    let (status, body) = send_absolute(proxy, "GET", &format!("{origin}/"), "", b"").await;

    assert_eq!(status, 200, "the second member carries the request");
    assert_eq!(body, b"recovered");
    assert_eq!(relay.requests(), 1);
    assert_eq!(direct.connections(), 0);
    let refused = pools.stats("ep_refused").expect("stats");
    assert_eq!(refused.attempts(), 1, "the refusal was attempted once");
    assert_eq!(refused.in_flight(), 0, "the failed attempt is balanced");
    wait_until("retry response cleanup", || {
        pools.stats("ep_fetch").unwrap().in_flight() == 0
    })
    .await;
    let failure = TrafficSnapshot {
        attempts: 1,
        failures: 1,
        known_upload_attempts: 1,
        send_failures: 1,
        ..TrafficSnapshot::default()
    };
    let success = TrafficSnapshot {
        attempts: 1,
        successes: 1,
        known_upload_attempts: 1,
        download_bytes: 9,
        complete_download_attempts: 1,
        ..TrafficSnapshot::default()
    };
    assert_eq!(refused.traffic().snapshot(), failure);
    assert_eq!(
        pools.stats("ep_fetch").unwrap().traffic().snapshot(),
        success
    );
    let mut overall = failure;
    overall.merge(success);
    assert_eq!(pools.shared.overall.snapshot(), overall);
    assert_eq!(pools.shared.pool_counters("pool_fetch").snapshot(), overall);
    assert_eq!(pools.shared.direct.snapshot(), TrafficSnapshot::default());
    assert!(pools.shared.connections.snapshot().is_empty());
}

#[tokio::test]
async fn per_endpoint_and_global_attempt_caps_are_pinned() {
    let origin = "https://api.example".to_string();
    let mut endpoints = Vec::new();
    for index in 0..5 {
        let mut endpoint = endpoint_at(&format!("ep_{index}"), closed_addr().await, &origin);
        endpoint.max_retries = 1;
        endpoints.push(endpoint);
    }
    let ids: Vec<String> = endpoints
        .iter()
        .map(|endpoint| endpoint.id.clone())
        .collect();
    let members: Vec<(&str, u32)> = ids.iter().map(|id| (id.as_str(), 1)).collect();
    let cfg = config(
        endpoints,
        vec![pool("pool_fetch", Strategy::RoundRobin, &members)],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, pools) = start_fetch_proxy(&cfg).await;

    let (status, _) = send_absolute(proxy, "GET", &format!("{origin}/"), "", b"").await;

    assert_eq!(status, 502);
    let attempts: u64 = ids
        .iter()
        .filter_map(|id| pools.stats(id))
        .map(|stats| stats.attempts())
        .sum();
    assert_eq!(attempts, 8, "the global eight-attempt cap holds");
    for id in &ids {
        let stats = pools.stats(id).expect("stats");
        assert!(
            stats.attempts() <= 2,
            "{id} stays within 1 + max_retries: {}",
            stats.attempts()
        );
        assert_eq!(stats.in_flight(), 0, "{id} counters balance");
    }
}

#[tokio::test]
async fn concurrency_one_gates_the_second_request_until_the_first_body_ends() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let gate = Arc::new(tokio::sync::Notify::new());
    let release = Arc::clone(&gate);
    let relay = start_relay(move |_, mut connection| {
        let release = Arc::clone(&release);
        async move {
            let head = String::from_utf8_lossy(&connection.read_head().await).to_string();
            if head.contains("x-relay-path: /gate") {
                connection.write_all(&chunked_head(200, "OK")).await;
                connection.write_all(&chunk(b"first")).await;
                release.notified().await;
                connection.write_all(&chunk(b"second")).await;
                connection.write_all(b"0\r\n\r\n").await;
            } else {
                connection
                    .write_all(&fixed_response(200, "OK", b"second-request"))
                    .await;
            }
        }
    })
    .await;
    let mut endpoint = fetch_endpoint("ep_fetch", &relay, &origin);
    endpoint.max_concurrent = 1;
    let cfg = config(
        vec![endpoint],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, pools) = start_fetch_proxy(&cfg).await;

    let mut first = open_absolute(proxy, "GET", &format!("{origin}/gate"), "", b"").await;
    let (status, _, mut first_body) = read_head(&mut first).await;
    assert_eq!(status, 200);

    let mut second = tokio::spawn(async move {
        send_absolute(proxy, "GET", &format!("{origin}/plain"), "", b"").await
    });
    assert!(
        timeout(Duration::from_millis(250), &mut second)
            .await
            .is_err(),
        "concurrency one gates the second request"
    );
    assert_eq!(
        pools.stats("ep_fetch").expect("stats").in_flight(),
        1,
        "the first body still holds the permit"
    );
    let rows = pools.shared.connections.snapshot();
    assert_eq!(rows.len(), 2, "one row per dispatch, including permit wait");
    let waiting = rows.iter().find(|row| row.state == "connecting").unwrap();
    assert_eq!(waiting.pool, None);
    assert_eq!(waiting.endpoint, None);
    assert_eq!((waiting.up_bytes, waiting.down_bytes), (0, 0));

    gate.notify_waiters();
    let (status, body) = second.await.expect("second request");
    assert_eq!(status, 200);
    assert_eq!(body, b"second-request");

    while parse_chunks(&first_body).is_none() {
        assert!(
            read_more(&mut first, &mut first_body).await,
            "the first body ended early"
        );
    }
    assert_eq!(
        parse_chunks(&first_body).expect("terminal chunk"),
        b"firstsecond"
    );
    wait_until("the first body to finish", || {
        pools.stats("ep_fetch").expect("stats").in_flight() == 0
    })
    .await;
}

#[tokio::test]
async fn a_stalled_stream_deadline_releases_the_permit() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        let head = String::from_utf8_lossy(&connection.read_head().await).to_string();
        if head.contains("x-relay-path: /stall") {
            connection.write_all(&chunked_head(200, "OK")).await;
            connection.write_all(&chunk(b"first")).await;
            std::future::pending::<()>().await;
        } else {
            connection
                .write_all(&fixed_response(200, "OK", b"after"))
                .await;
        }
    })
    .await;
    let mut endpoint = fetch_endpoint("ep_fetch", &relay, &origin);
    endpoint.max_concurrent = 1;
    endpoint.timeout_ms = 1_000;
    let cfg = config(
        vec![endpoint],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, pools) = start_fetch_proxy(&cfg).await;

    // The stalled stream holds the only permit without its body ever ending.
    // Measure from before admission so slow setup can only make the elapsed
    // time larger, never smaller than the admission-anchored deadline.
    let admitted = Instant::now();
    let mut stalled = open_absolute(proxy, "GET", &format!("{origin}/stall"), "", b"").await;
    let (status, _, _) = read_head(&mut stalled).await;
    assert_eq!(status, 200);
    assert_eq!(pools.stats("ep_fetch").expect("stats").in_flight(), 1);

    wait_until("the stalled deadline to release the permit", || {
        pools.stats("ep_fetch").expect("stats").in_flight() == 0
    })
    .await;
    let elapsed = admitted.elapsed();
    assert!(
        elapsed >= Duration::from_millis(800),
        "the deadline is actually spent: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "the deadline releases the permit promptly: {elapsed:?}"
    );

    let (status, body) = send_absolute(proxy, "GET", &format!("{origin}/after"), "", b"").await;
    assert_eq!(status, 200, "the released permit lets the next request run");
    assert_eq!(body, b"after");
    let _ = &mut stalled;
}

#[tokio::test]
async fn permit_wait_is_bounded_by_the_connect_budget() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        let head = String::from_utf8_lossy(&connection.read_head().await).to_string();
        if head.contains("x-relay-path: /stall") {
            connection.write_all(&chunked_head(200, "OK")).await;
            connection.write_all(&chunk(b"first")).await;
            std::future::pending::<()>().await;
        } else {
            connection
                .write_all(&fixed_response(200, "OK", b"after"))
                .await;
        }
    })
    .await;
    let mut endpoint = fetch_endpoint("ep_fetch", &relay, &origin);
    endpoint.max_concurrent = 1;
    endpoint.timeout_ms = 5_000;
    let cfg = config(
        vec![endpoint],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let mut cfg = cfg;
    cfg.proxy.connect_timeout_ms = 1_000;
    let (proxy, _) = start_fetch_proxy(&cfg).await;

    let mut stalled = open_absolute(proxy, "GET", &format!("{origin}/stall"), "", b"").await;
    let (status, _, _) = read_head(&mut stalled).await;
    assert_eq!(status, 200);

    let started = Instant::now();
    let (status, _) = send_absolute(proxy, "GET", &format!("{origin}/after"), "", b"").await;
    let elapsed = started.elapsed();

    assert_eq!(status, 504, "permit wait is inside the connect budget");
    assert!(
        elapsed < Duration::from_millis(2_500),
        "the connect budget bounds permit wait, not the endpoint timeout: {elapsed:?}"
    );
    let _ = &mut stalled;
}

#[tokio::test]
async fn setup_is_bounded_by_the_shared_connect_budget() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    // TLS completes, but the relay never answers the request. Waiting for the
    // response head is still setup and must honor the shared connect budget.
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        std::future::pending::<()>().await;
    })
    .await;
    let mut endpoint = fetch_endpoint("ep_fetch", &relay, &origin);
    endpoint.timeout_ms = 5_000;
    let cfg = config(
        vec![endpoint],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let mut cfg = cfg;
    cfg.proxy.connect_timeout_ms = 1_000;
    let (proxy, _pools) = start_fetch_proxy(&cfg).await;

    let started = Instant::now();
    let (status, _) = send_absolute(proxy, "GET", &format!("{origin}/"), "", b"").await;
    let elapsed = started.elapsed();

    assert_eq!(status, 504);
    assert!(
        elapsed >= Duration::from_millis(800),
        "the budget is actually spent: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(2_500),
        "setup is bounded by the connect budget: {elapsed:?}"
    );
    assert_eq!(
        direct.connections(),
        0,
        "the origin is never dialed directly"
    );
}

/// A relay that stalls forever after reading the request head.
async fn start_stalling_relay() -> Relay {
    start_relay(|_, mut connection| async move {
        connection.read_head().await;
        std::future::pending::<()>().await;
    })
    .await
}

#[tokio::test]
async fn a_smaller_first_deadline_is_not_extended_by_a_larger_later_timeout() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_stalling_relay().await;
    let mut refused = endpoint_at("ep_refused", closed_addr().await, &origin);
    refused.max_retries = 0;
    refused.timeout_ms = 1_000;
    let mut stalling = fetch_endpoint("ep_fetch", &relay, &origin);
    stalling.max_retries = 0;
    stalling.timeout_ms = 5_000;
    let cfg = config(
        vec![refused, stalling],
        vec![pool(
            "pool_fetch",
            Strategy::RoundRobin,
            &[("ep_refused", 1), ("ep_fetch", 1)],
        )],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, _pools) = start_fetch_proxy(&cfg).await;

    let started = Instant::now();
    let (status, _) = send_absolute(proxy, "GET", &format!("{origin}/"), "", b"").await;
    let elapsed = started.elapsed();

    assert_eq!(status, 504);
    assert!(
        elapsed < Duration::from_millis(2_500),
        "the later 5 s timeout cannot grant a fresh budget: {elapsed:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(800),
        "the admission-anchored deadline is actually spent: {elapsed:?}"
    );
}

#[tokio::test]
async fn a_larger_first_deadline_still_honors_a_smaller_later_timeout() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_stalling_relay().await;
    let mut refused = endpoint_at("ep_refused", closed_addr().await, &origin);
    refused.max_retries = 0;
    refused.timeout_ms = 5_000;
    let mut stalling = fetch_endpoint("ep_fetch", &relay, &origin);
    stalling.max_retries = 0;
    stalling.timeout_ms = 1_000;
    let cfg = config(
        vec![refused, stalling],
        vec![pool(
            "pool_fetch",
            Strategy::RoundRobin,
            &[("ep_refused", 1), ("ep_fetch", 1)],
        )],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, _pools) = start_fetch_proxy(&cfg).await;

    let started = Instant::now();
    let (status, _) = send_absolute(proxy, "GET", &format!("{origin}/"), "", b"").await;
    let elapsed = started.elapsed();

    assert_eq!(status, 504);
    assert!(
        elapsed < Duration::from_millis(2_500),
        "the smaller later endpoint timeout still applies: {elapsed:?}"
    );
}

#[tokio::test]
async fn genuine_legacy_fallback_still_uses_the_forwarder() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        connection
            .write_all(&fixed_response(200, "OK", b"fetch"))
            .await;
    })
    .await;
    let mut disabled = pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)]);
    disabled.enabled = false;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, &origin)],
        vec![disabled],
        vec![binding("http", &["pool_fetch"], true)],
    );
    let (proxy, _) = start_fetch_proxy(&cfg).await;

    let (status, body) = send_absolute(
        proxy,
        "GET",
        &format!("http://{}/legacy", direct.addr),
        "",
        b"",
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body, b"legacy", "the legacy forwarder carried the request");
    assert_eq!(relay.requests(), 0, "no fetch member is dialed");
    assert_eq!(direct.connections(), 1, "the origin is dialed directly");
}

#[tokio::test]
async fn a_relay_generated_error_is_not_replayed() {
    let direct = start_sentinel().await;
    let origin = format!("https://{}", direct.addr);
    let relay = start_relay(|_, mut connection| async move {
        connection.read_head().await;
        connection
            .write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nx-relay-error: upstream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
    })
    .await;
    let cfg = config(
        vec![fetch_endpoint("ep_fetch", &relay, &origin)],
        vec![pool("pool_fetch", Strategy::RoundRobin, &[("ep_fetch", 1)])],
        vec![binding("http", &["pool_fetch"], false)],
    );
    let (proxy, _) = start_fetch_proxy(&cfg).await;

    let (status, body) = send_absolute(proxy, "GET", &format!("{origin}/"), "", b"").await;

    assert_eq!(status, 502);
    assert_eq!(body, b"bad gateway\n");
    assert_eq!(relay.requests(), 1, "a relay fault is never replayed");
    assert_eq!(direct.connections(), 0);
}

#[test]
fn fake_worker_fetch_detail_is_absent_from_buffer_and_formatted_events() {
    use tracing_subscriber::{Layer as _, filter::LevelFilter, layer::SubscriberExt as _};

    const MARKER: &str = "worker-fetch-detail-marker";
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime");
    let output = Arc::new(Mutex::new(Vec::new()));
    let writer_output = Arc::clone(&output);

    runtime.block_on(async {
        let relay = start_relay(|_, mut connection| async move {
            connection.read_head().await;
            let _ = connection
                .write_all(&fixed_response(204, "No Content", b""))
                .await;
        })
        .await;
        let origin = "https://api.example";
        let mut endpoint = fetch_endpoint("ep_fetch_marker", &relay, origin);
        endpoint.max_retries = 0;
        let cfg = config(
            vec![endpoint],
            vec![pool(
                "pool_fetch_marker",
                Strategy::RoundRobin,
                &[("ep_fetch_marker", 1)],
            )],
            vec![binding("http", &["pool_fetch_marker"], false)],
        );
        let mut pools = fetch_runtime(&cfg);
        let factory: Arc<FetchClientFactory> =
            Arc::new(|_, _| Err(TransportError::TargetRejected(MARKER.into())));
        Arc::get_mut(&mut pools)
            .expect("runtime is not shared")
            .set_fetch_client_factory(factory);
        let subscriber = tracing_subscriber::registry()
            .with(
                BufferLayer {
                    logs: Arc::clone(&pools.shared.logs),
                }
                .with_filter(LevelFilter::DEBUG),
            )
            .with(
                tracing_subscriber::fmt::layer()
                    .without_time()
                    .with_ansi(false)
                    .with_writer(move || CaptureWriter(Arc::clone(&writer_output)))
                    .with_filter(LevelFilter::DEBUG),
            );
        // Thread-wide for the whole block_on, so tokio-spawned proxy tasks
        // running on this current-thread runtime observe the same dispatcher.
        let _guard = tracing::dispatcher::set_default(&tracing::Dispatch::new(subscriber));

        let server = ProxyServer::bind_with_options(
            ProxyConfig {
                bind: SocketAddr::from(([127, 0, 0, 1], 0)),
                ..cfg.proxy.clone()
            },
            cfg.relay.clone(),
            Some(Arc::clone(&pools)),
        )
        .expect("proxy binds");
        let proxy = server.local_addr();
        tokio::spawn(async move {
            server
                .serve(std::future::pending())
                .await
                .expect("proxy serves");
        });
        wait_until("fake relay health probe", || {
            pools.health.status("ep_fetch_marker") != HealthStatus::Unknown
        })
        .await;
        pools
            .health
            .record_success("ep_fetch_marker", Duration::ZERO);

        let (status, body) =
            send_absolute(proxy, "GET", &format!("{origin}/v1/messages"), "", b"").await;
        assert_eq!(status, 502);
        assert!(
            !body
                .windows(MARKER.len())
                .any(|window| window == MARKER.as_bytes())
        );
        let buffer = pools.shared.logs.render_text(None);
        assert!(
            buffer.contains("fetch client setup failed"),
            "the debug event reaches the buffer: {buffer}"
        );
        assert!(
            buffer.contains("ep_fetch_marker"),
            "the endpoint context reaches the buffer: {buffer}"
        );
        assert!(
            !buffer.contains(MARKER),
            "the application log buffer omits Worker detail: {buffer}"
        );
        let formatted = String::from_utf8(output.lock().expect("capture lock").clone())
            .expect("formatted logs are UTF-8");
        assert!(
            formatted.contains("fetch client setup failed"),
            "the debug event reaches the formatted output: {formatted}"
        );
        assert!(
            !formatted.contains(MARKER),
            "the formatted event output omits Worker detail: {formatted}"
        );
    });
}
