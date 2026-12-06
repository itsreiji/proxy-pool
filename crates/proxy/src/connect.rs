use std::{
    collections::HashMap,
    convert::Infallible,
    sync::Arc,
    time::{Duration, Instant},
};

use http_body_util::{BodyExt, Empty};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
};
use hyper_util::rt::TokioIo;
use proxy_pool_core::{
    config::{PoolConfig, relay_for_endpoint},
    pool::Resolution,
    strategy::SelectionKey,
};
use proxy_pool_transport::{Error as TunnelError, WsTunnel};
use tokio::{
    io::{AsyncRead, AsyncWrite, copy_bidirectional},
    net::TcpStream,
    sync::OwnedSemaphorePermit,
};

use crate::{
    observe::{ConnectionCounters, ConnectionHandle, CountingIo},
    pool::{AttemptCounters, PoolCapability, PoolRuntime},
    server::{ProxyBody, ProxyState, text_response},
};

/// At most this many endpoint attempts per CONNECT or fetch, across all
/// endpoints.
pub(crate) const MAX_ATTEMPTS: usize = 8;

/// Anything a CONNECT tunnel can be copied to: a direct TCP stream or a relay
/// tunnel. A blanket impl covers every `AsyncRead + AsyncWrite` stream.
pub trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T> AsyncReadWrite for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

/// Holds the permit and in-flight count through upgrade/reply and copying.
pub(crate) struct OpenedUpstream {
    pub(crate) stream: Box<dyn AsyncReadWrite>,
    pub(crate) permit: Option<OwnedSemaphorePermit>,
    pub(crate) traffic: Option<AttemptCounters>,
    pub(crate) pool: Option<String>,
    pub(crate) endpoint: Option<String>,
}

impl Drop for OpenedUpstream {
    fn drop(&mut self) {
        if let Some(traffic) = &self.traffic {
            traffic.end();
        }
        drop(self.permit.take());
    }
}

/// Finalizes payload before ending the attempt and removing the live row.
pub(crate) struct TunnelAccounting {
    pub(crate) upstream: OpenedUpstream,
    pub(crate) counters: Arc<ConnectionCounters>,
    pub(crate) connection: Option<ConnectionHandle>,
}

impl TunnelAccounting {
    pub(crate) fn new(upstream: OpenedUpstream, connection: Option<ConnectionHandle>) -> Self {
        let counters = connection.as_ref().map_or_else(
            || Arc::new(ConnectionCounters::default()),
            ConnectionHandle::counters,
        );
        Self {
            upstream,
            counters,
            connection,
        }
    }
}

impl Drop for TunnelAccounting {
    fn drop(&mut self) {
        if let Some(traffic) = &self.upstream.traffic {
            traffic.add_upload(self.counters.up());
            traffic.add_download(self.counters.down());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpstreamFailure {
    NoPool,
    NoTunnelEndpoint,
    Timeout,
    Error,
}

// A cancelled opening future must release in-flight just like a failed open.
struct OpeningAttempt(Option<AttemptCounters>);

impl Drop for OpeningAttempt {
    fn drop(&mut self) {
        if let Some(traffic) = &self.0 {
            traffic.end();
        }
    }
}

pub(crate) async fn handle_connect(
    req: Request<Incoming>,
    state: ProxyState,
) -> Response<ProxyBody> {
    let authority = req
        .uri()
        .authority()
        .map(|authority| authority.as_str())
        .unwrap_or_else(|| req.uri().path());
    let Some((host, port)) = parse_authority(authority) else {
        tracing::debug!("CONNECT with a malformed authority");
        return text_response(StatusCode::BAD_REQUEST, "malformed CONNECT authority\n");
    };

    let target = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let connection =
        state
            .shared
            .connections
            .register(state.peer.to_string(), state.listener.id(), target);
    match open_upstream(&state, &host, port).await {
        Ok(upstream) => spawn_tunnel(req, state, upstream, connection),
        Err(UpstreamFailure::NoPool) => {
            text_response(StatusCode::BAD_GATEWAY, "no usable pool for this client\n")
        }
        Err(UpstreamFailure::NoTunnelEndpoint) => text_response(
            StatusCode::BAD_GATEWAY,
            "no tunnel-capable endpoint in pool\n",
        ),
        Err(UpstreamFailure::Timeout) => {
            text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n")
        }
        Err(UpstreamFailure::Error) => text_response(StatusCode::BAD_GATEWAY, "bad gateway\n"),
    }
}

pub(crate) async fn open_upstream(
    state: &ProxyState,
    host: &str,
    port: u16,
) -> Result<OpenedUpstream, UpstreamFailure> {
    let Some(pools) = &state.pools else {
        return open_legacy(state, host, port).await;
    };
    match pools.registry.resolve(state.listener.id()) {
        Resolution::Legacy => open_legacy(state, host, port).await,
        Resolution::Unbound => {
            tracing::debug!(%host, port, transport = "pool", "CONNECT has no usable pool");
            Err(UpstreamFailure::NoPool)
        }
        Resolution::Bound(pool) => open_through_pool(state, pools, pool, host, port).await,
    }
}

/// The M2 path: the legacy relay when enabled, otherwise a direct TCP stream.
async fn open_legacy(
    state: &ProxyState,
    host: &str,
    port: u16,
) -> Result<OpenedUpstream, UpstreamFailure> {
    // The relay handshake has its own budget; the smaller of the two caps the
    // whole CONNECT setup so neither timeout can be exceeded.
    let timeout_ms = if state.relay.enabled {
        state.cfg.connect_timeout_ms.min(state.relay.timeout_ms)
    } else {
        state.cfg.connect_timeout_ms
    };
    let connect_timeout = Duration::from_millis(timeout_ms);
    let traffic = state.shared.attempt(None, None);
    traffic.begin();
    let mut attempt = OpeningAttempt(Some(traffic.clone()));
    let started = Instant::now();

    let upstream: Box<dyn AsyncReadWrite> = if state.relay.enabled {
        tracing::debug!(%host, port, transport = "relay", "CONNECT");
        match tokio::time::timeout(connect_timeout, WsTunnel::open(&state.relay, host, port)).await
        {
            Ok(Ok(tunnel)) => Box::new(tunnel),
            Ok(Err(error)) => {
                let timed_out = matches!(error, TunnelError::Timeout);
                tracing::debug!(%host, port, %error, "CONNECT relay failed");
                traffic.failure();
                return Err(if timed_out {
                    UpstreamFailure::Timeout
                } else {
                    UpstreamFailure::Error
                });
            }
            Err(_) => {
                tracing::debug!(%host, port, "CONNECT relay timed out");
                traffic.failure();
                return Err(UpstreamFailure::Timeout);
            }
        }
    } else {
        tracing::debug!(%host, port, transport = "direct", "CONNECT");
        match tokio::time::timeout(connect_timeout, TcpStream::connect((host, port))).await {
            Ok(Ok(stream)) => Box::new(stream),
            Ok(Err(error)) => {
                tracing::debug!(%host, port, %error, "CONNECT upstream failed");
                traffic.failure();
                return Err(UpstreamFailure::Error);
            }
            Err(_) => {
                tracing::debug!(%host, port, "CONNECT upstream timed out");
                traffic.failure();
                return Err(UpstreamFailure::Timeout);
            }
        }
    };

    traffic.success(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
    Ok(OpenedUpstream {
        stream: upstream,
        permit: None,
        traffic: attempt.0.take(),
        pool: None,
        endpoint: None,
    })
}

/// Routes one CONNECT through a bound pool with bounded failover.
async fn open_through_pool(
    state: &ProxyState,
    pools: &PoolRuntime,
    pool: &PoolConfig,
    host: &str,
    port: u16,
) -> Result<OpenedUpstream, UpstreamFailure> {
    let candidates = pools.eligible(pool, PoolCapability::Tunnel);
    if candidates.is_empty() {
        tracing::debug!(%host, port, pool = %pool.name, "CONNECT has no tunnel-capable endpoint");
        return Err(UpstreamFailure::NoTunnelEndpoint);
    }

    // The whole CONNECT setup shares one connect_timeout_ms budget: a slow
    // attempt must not restart the clock for the next endpoint. An absurd
    // operator value overflows the deadline and fails closed as a timeout.
    let Some(deadline) = setup_deadline(
        Instant::now(),
        Duration::from_millis(state.cfg.connect_timeout_ms),
    ) else {
        return Err(UpstreamFailure::Timeout);
    };
    let peer = state.peer.to_string();
    let mut tries: HashMap<String, u32> = HashMap::new();
    let mut last_timed_out = false;

    loop {
        let attempted: usize = tries.values().map(|count| *count as usize).sum();
        if attempted >= MAX_ATTEMPTS {
            break;
        }
        // An endpoint is tried at most 1 + max_retries times.
        let available: Vec<_> = candidates
            .iter()
            .filter(|(endpoint, _)| {
                tries.get(&endpoint.id).copied().unwrap_or(0)
                    < endpoint.max_retries.saturating_add(1)
            })
            .copied()
            .collect();
        if available.is_empty() {
            break;
        }

        let key = SelectionKey {
            target: host,
            client: &peer,
        };
        let Some(index) = pools.select(pool, &available, &key, Instant::now()) else {
            break;
        };
        let (endpoint, _member) = available[index];

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            last_timed_out = true;
            break;
        }
        let Some(semaphore) = pools.permit(&endpoint.id) else {
            // Impossible for a configured endpoint; count it as a failed try.
            *tries.entry(endpoint.id.clone()).or_insert(0) += 1;
            continue;
        };
        let permit = match tokio::time::timeout(remaining, semaphore.acquire_owned()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => {
                *tries.entry(endpoint.id.clone()).or_insert(0) += 1;
                continue;
            }
            Err(_) => {
                last_timed_out = true;
                break;
            }
        };

        let budget = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(endpoint.timeout_ms));
        if budget.is_zero() {
            last_timed_out = true;
            drop(permit);
            break;
        }

        let traffic = state.shared.attempt(
            Some(state.shared.stats.get_or_create(&endpoint.id)),
            Some(&pool.id),
        );
        traffic.begin();
        let mut attempt = OpeningAttempt(Some(traffic.clone()));
        let relay = relay_for_endpoint(endpoint);
        tracing::debug!(
            %host,
            port,
            pool = %pool.name,
            endpoint = %endpoint.id,
            transport = "tunnel",
            "CONNECT"
        );
        let started = Instant::now();
        let opened = tokio::time::timeout(budget, WsTunnel::open(&relay, host, port)).await;
        let error = match opened {
            Ok(Ok(tunnel)) => {
                let latency = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                traffic.success(latency);
                let upstream: Box<dyn AsyncReadWrite> = Box::new(tunnel);
                return Ok(OpenedUpstream {
                    stream: upstream,
                    permit: Some(permit),
                    traffic: attempt.0.take(),
                    pool: Some(pool.id.clone()),
                    endpoint: Some(endpoint.id.clone()),
                });
            }
            Ok(Err(error)) => error,
            Err(_) => TunnelError::Timeout,
        };
        // Only pre-egress failures reach here: WsTunnel::open returns after the
        // Worker confirmed the target, so a success is never replayed.
        last_timed_out = matches!(error, TunnelError::Timeout);
        traffic.failure();
        drop(attempt);
        drop(permit);
        *tries.entry(endpoint.id.clone()).or_insert(0) += 1;
        tracing::debug!(%host, port, endpoint = %endpoint.id, %error, "CONNECT attempt failed");
    }

    if last_timed_out {
        Err(UpstreamFailure::Timeout)
    } else {
        Err(UpstreamFailure::Error)
    }
}

/// Spawns the task that owns the upgraded client and the upstream stream.
///
/// The endpoint permit and the in-flight counter live exactly as long as the
/// tunnel: both are released when this task ends.
fn spawn_tunnel(
    req: Request<Incoming>,
    state: ProxyState,
    upstream: OpenedUpstream,
    connection: Option<ConnectionHandle>,
) -> Response<ProxyBody> {
    if let Some(connection) = &connection {
        connection.set_route(upstream.pool.clone(), upstream.endpoint.clone());
    }
    let tunnel = TunnelAccounting::new(upstream, connection);
    let on_upgrade = hyper::upgrade::on(req);
    let mut shutdown = state.shutdown.subscribe();
    tokio::spawn(async move {
        let mut tunnel = tunnel;
        if *shutdown.borrow() {
            return;
        }

        let upgraded = tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            upgraded = on_upgrade => upgraded,
        };
        let upgraded = match upgraded {
            Ok(upgraded) => upgraded,
            Err(error) => {
                tracing::debug!(%error, "CONNECT upgrade failed");
                return;
            }
        };
        if let Some(connection) = &tunnel.connection {
            connection.set_active();
        }
        let mut upstream =
            CountingIo::new(&mut tunnel.upstream.stream, Arc::clone(&tunnel.counters));
        let mut client = TokioIo::new(upgraded);
        tokio::select! {
            copied = copy_bidirectional(&mut upstream, &mut client) => {
                match copied {
                    Ok((upstream_to_client, client_to_upstream)) => {
                        tracing::debug!(upstream_to_client, client_to_upstream, "CONNECT tunnel closed");
                    }
                    Err(error) => tracing::debug!(%error, "CONNECT tunnel error"),
                }
            }
            changed = shutdown.changed() => {
                if changed.is_ok() && *shutdown.borrow() {
                    tracing::debug!("CONNECT tunnel closed by shutdown");
                }
            }
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .body(Empty::<Bytes>::new().map_err(infallible).boxed())
        .expect("static response is valid")
}

/// Parses a CONNECT authority (`host:port`) into its host and port.
///
/// IPv6 literals must be bracketed (`[::1]:443`). The host must be a DNS
/// reg-name, an IPv4 literal or a bracketed IPv6 literal; userinfo and other
/// URI delimiters are rejected. The port must be in `1..=65535`.
pub fn parse_authority(authority: &str) -> Option<(String, u16)> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, rest) = rest.split_once(']')?;
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        (host, rest.strip_prefix(':')?)
    } else {
        if authority.contains(['[', ']']) {
            return None;
        }
        let (host, port) = authority.rsplit_once(':')?;
        if host.contains(':') || !valid_host(host) {
            return None;
        }
        (host, port)
    };

    let port: u16 = port.parse().ok()?;
    if port == 0 {
        return None;
    }
    Some((host.to_string(), port))
}

/// Accepts an IPv4 literal or an LDH DNS name (one trailing dot allowed).
fn valid_host(host: &str) -> bool {
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    if name.is_empty() {
        return false;
    }
    name.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label.as_bytes()[0].is_ascii_alphanumeric()
            && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

/// A setup deadline, or `None` when the budget overflows `Instant`.
pub(crate) fn setup_deadline(now: Instant, budget: Duration) -> Option<Instant> {
    now.checked_add(budget)
}

fn infallible(never: Infallible) -> hyper::Error {
    match never {}
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use futures_util::{SinkExt, StreamExt};
    use hyper_util::{client::legacy::Client, rt::TokioExecutor};
    use proxy_pool_core::{
        config::{
            BindingConfig, Capability, Config, EndpointAuth, EndpointConfig, PoolConfig, PoolMember,
        },
        stats::TrafficSnapshot,
    };
    use tokio::{
        net::TcpListener,
        sync::{Semaphore, watch},
    };
    use tokio_tungstenite::tungstenite::Message;

    use super::{UpstreamFailure, open_upstream, parse_authority, setup_deadline};
    use crate::{
        pool::{PoolRuntime, SharedRuntime},
        server::{Listener, ProxyState},
    };

    fn state(config: Config, listener: Listener) -> ProxyState {
        let shared = SharedRuntime::from_config(&config);
        let pools = PoolRuntime::from_config_with_runtime(&config, &shared);
        ProxyState {
            cfg: config.proxy,
            relay: config.relay,
            client: Client::builder(TokioExecutor::new()).build_http(),
            semaphore: Arc::new(Semaphore::new(1)),
            shutdown: watch::channel(false).0,
            pools,
            peer: ([127, 0, 0, 1], 1).into(),
            listener,
            shared,
            negotiation_deadline: None,
        }
    }

    fn pooled_config(addr: std::net::SocketAddr) -> Config {
        Config {
            endpoints: vec![EndpointConfig {
                id: "ep_a".into(),
                endpoint: format!("http://{addr}"),
                capabilities: vec![Capability::Tunnel],
                auth: EndpointAuth::Token {
                    token: ["task", "five", "fixture"].join("-"),
                },
                max_concurrent: 1,
                ..EndpointConfig::default()
            }],
            pools: vec![PoolConfig {
                id: "pool_a".into(),
                members: vec![PoolMember {
                    endpoint: "ep_a".into(),
                    ..PoolMember::default()
                }],
                ..PoolConfig::default()
            }],
            bindings: vec![BindingConfig {
                client: "*".into(),
                pool_ids: vec!["pool_a".into()],
                allow_legacy_fallback: false,
            }],
            ..Config::default()
        }
    }

    #[tokio::test]
    async fn opening_uses_listener_bindings_and_returns_typed_route_failures() {
        let target = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = target.local_addr().unwrap();
        let config = Config {
            pools: vec![PoolConfig {
                id: "pool_a".into(),
                ..PoolConfig::default()
            }],
            bindings: vec![
                BindingConfig {
                    client: "http".into(),
                    pool_ids: vec!["pool_a".into()],
                    allow_legacy_fallback: true,
                },
                BindingConfig {
                    client: "https".into(),
                    pool_ids: vec![],
                    allow_legacy_fallback: true,
                },
            ],
            ..Config::default()
        };
        let mut state = state(config, Listener::Http);
        assert_eq!(state.listener.id(), "http");
        assert!(matches!(
            open_upstream(&state, "127.0.0.1", addr.port()).await,
            Err(UpstreamFailure::NoTunnelEndpoint)
        ));
        state.listener = Listener::Socks5;
        assert_eq!(state.listener.id(), "socks5");
        assert!(matches!(
            open_upstream(&state, "127.0.0.1", addr.port()).await,
            Err(UpstreamFailure::NoPool)
        ));
        assert_eq!(state.shared.overall.snapshot(), TrafficSnapshot::default());
        state.listener = Listener::Https;
        assert_eq!(state.listener.id(), "https");
        let opened = open_upstream(&state, "127.0.0.1", addr.port())
            .await
            .expect("legacy fallback");
        assert!(opened.permit.is_none());
        assert!(opened.traffic.is_some());
        drop(opened);
        let expected = TrafficSnapshot {
            attempts: 1,
            successes: 1,
            ..TrafficSnapshot::default()
        };
        assert_eq!(state.shared.direct.snapshot(), expected);
        assert_eq!(state.shared.overall.snapshot(), expected);
    }

    #[tokio::test]
    async fn a_refused_direct_open_is_one_failed_legacy_attempt() {
        let target = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = target.local_addr().unwrap().port();
        drop(target);
        let state = state(Config::default(), Listener::Http);
        assert!(matches!(
            open_upstream(&state, "127.0.0.1", port).await,
            Err(UpstreamFailure::Error)
        ));
        let expected = TrafficSnapshot {
            attempts: 1,
            failures: 1,
            ..TrafficSnapshot::default()
        };
        assert_eq!(state.shared.direct.snapshot(), expected);
        assert_eq!(state.shared.overall.snapshot(), expected);
    }

    #[tokio::test]
    async fn dropping_an_opened_upstream_releases_inflight_and_the_endpoint_permit() {
        let worker = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let state = state(pooled_config(worker.local_addr().unwrap()), Listener::Http);
        let worker_task = tokio::spawn(async move {
            let (stream, _) = worker.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            assert!(matches!(ws.next().await, Some(Ok(Message::Binary(_)))));
            ws.send(Message::text(r#"{"ok":true}"#)).await.unwrap();
            while ws.next().await.is_some() {}
        });
        let pools = state.pools.as_ref().unwrap();
        let stats = pools.stats("ep_a").unwrap();
        let semaphore = pools.permit("ep_a").unwrap();
        let opened = open_upstream(&state, "opaque.example", 443)
            .await
            .expect("fixture tunnel");
        assert!(opened.permit.is_some());
        assert!(opened.traffic.is_some());
        assert_eq!(stats.in_flight(), 1);
        assert_eq!(semaphore.available_permits(), 0);
        assert!(stats.latency_ms().is_some());
        let expected = TrafficSnapshot {
            attempts: 1,
            successes: 1,
            ..TrafficSnapshot::default()
        };
        assert_eq!(stats.traffic().snapshot(), expected);
        assert_eq!(state.shared.pool_counters("pool_a").snapshot(), expected);
        assert_eq!(state.shared.overall.snapshot(), expected);
        drop(opened);
        assert_eq!(stats.in_flight(), 0);
        assert_eq!(semaphore.available_permits(), 1);
        worker_task.abort();
        let _ = worker_task.await;
    }

    #[tokio::test]
    async fn cancelling_an_open_releases_inflight_and_the_endpoint_permit() {
        let worker = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let state = state(pooled_config(worker.local_addr().unwrap()), Listener::Http);
        let pools = state.pools.as_ref().unwrap();
        let stats = pools.stats("ep_a").unwrap();
        let semaphore = pools.permit("ep_a").unwrap();
        let task = tokio::spawn(async move { open_upstream(&state, "opaque.example", 443).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while stats.in_flight() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("attempt begins");
        assert_eq!(semaphore.available_permits(), 0);
        task.abort();
        assert!(task.await.is_err_and(|error| error.is_cancelled()));
        assert_eq!(stats.in_flight(), 0);
        assert_eq!(semaphore.available_permits(), 1);
    }

    #[tokio::test]
    async fn permit_wait_timeout_does_not_begin_an_endpoint_attempt() {
        let worker = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let mut config = pooled_config(worker.local_addr().unwrap());
        config.proxy.connect_timeout_ms = 20;
        let state = state(config, Listener::Http);
        let pools = state.pools.as_ref().unwrap();
        let semaphore = pools.permit("ep_a").unwrap();
        let _held = semaphore.acquire_owned().await.unwrap();
        assert!(matches!(
            open_upstream(&state, "opaque.example", 443).await,
            Err(UpstreamFailure::Timeout)
        ));
        assert_eq!(pools.stats("ep_a").unwrap().in_flight(), 0);
        assert_eq!(state.shared.overall.snapshot(), TrafficSnapshot::default());
    }

    #[test]
    fn an_overflowing_setup_budget_is_a_timeout_not_a_panic() {
        let now = Instant::now();
        assert!(setup_deadline(now, Duration::from_secs(1)).is_some());
        assert_eq!(
            setup_deadline(now, Duration::MAX),
            None,
            "an unrepresentable deadline must fall back to a timeout"
        );
    }

    #[test]
    fn parses_host_and_port() {
        assert_eq!(
            parse_authority("example.com:443"),
            Some(("example.com".to_string(), 443))
        );
        assert_eq!(
            parse_authority("[::1]:8080"),
            Some(("::1".to_string(), 8080))
        );
        assert_eq!(
            parse_authority("[2001:db8::1]:443"),
            Some(("2001:db8::1".to_string(), 443))
        );
        assert_eq!(
            parse_authority("EXAMPLE.com.:443"),
            Some(("EXAMPLE.com.".to_string(), 443))
        );
        assert_eq!(
            parse_authority("192.0.2.1:80"),
            Some(("192.0.2.1".to_string(), 80))
        );
    }

    #[test]
    fn rejects_malformed_authorities() {
        for authority in [
            "example.com",
            "example.com:0",
            ":443",
            "[::1]",
            "exa mple.com:80",
        ] {
            assert_eq!(
                parse_authority(authority),
                None,
                "malformed authority rejected"
            );
        }
    }

    #[test]
    fn rejects_userinfo_uri_delimiters_and_non_ip_brackets() {
        for authority in [
            "worker-detail-marker@relay.example:443",
            "relay%2eexample:443",
            "relay.example?:443",
            "relay.example#:443",
            "relay.example/path:443",
            "relay.example\\path:443",
            "relay.example:443:extra",
            "[relay.example]:443",
            "[2001:db8::1]junk:443",
            "[2001:db8::1]:0",
            "[2001:db8:::1]:443",
            "2001:db8::1:443",
            "-invalid.example:443",
            "invalid_.example:443",
        ] {
            assert_eq!(parse_authority(authority), None, "invalid syntax rejected");
        }
    }
}
