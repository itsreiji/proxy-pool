use std::{convert::Infallible, future::Future, net::SocketAddr, sync::Arc, time::Duration};

use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::{TokioExecutor, TokioIo},
};
use proxy_pool_core::{
    auth::{constant_time_eq, parse_basic_auth, verify_password},
    config::{Config, ProxyConfig, RelayConfig},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, watch},
    task::JoinSet,
    time::{Instant, timeout_at},
};
use tokio_rustls::TlsAcceptor;

use crate::{
    fetch::CountingBody,
    health::spawn_health_monitor,
    pool::{PoolRuntime, SharedRuntime},
};

pub(crate) type ProxyBody = BoxBody<Bytes, hyper::Error>;

const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listener {
    Http,
    Https,
    Socks5,
}

impl Listener {
    pub fn id(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Socks5 => "socks5",
        }
    }
}

pub(crate) fn detect_protocol(
    first: u8,
    http: bool,
    https: bool,
    socks5: bool,
) -> Option<Listener> {
    match first {
        0x16 => https.then_some(Listener::Https),
        0x05 => socks5.then_some(Listener::Socks5),
        _ => http.then_some(Listener::Http),
    }
}

#[derive(Clone)]
pub(crate) struct ProxyState {
    pub(crate) cfg: ProxyConfig,
    pub(crate) relay: RelayConfig,
    pub(crate) client: Client<HttpConnector, CountingBody<Incoming>>,
    pub(crate) semaphore: Arc<Semaphore>,
    pub(crate) shutdown: watch::Sender<bool>,
    pub(crate) pools: Option<Arc<PoolRuntime>>,
    /// The address of the client this request arrived from.
    pub(crate) peer: SocketAddr,
    pub listener: Listener,
    pub shared: SharedRuntime,
    pub(crate) negotiation_deadline: Option<Instant>,
}

pub struct ProxyServer {
    listener: TcpListener,
    cfg: ProxyConfig,
    relay: RelayConfig,
    pools: Option<Arc<PoolRuntime>>,
    shared: SharedRuntime,
    addr: SocketAddr,
}

impl ProxyServer {
    pub fn bind(cfg: ProxyConfig) -> std::io::Result<ProxyServer> {
        ProxyServer::bind_with_options(cfg, RelayConfig::default(), None)
    }

    pub fn bind_with_relay(cfg: ProxyConfig, relay: RelayConfig) -> std::io::Result<ProxyServer> {
        ProxyServer::bind_with_options(cfg, relay, None)
    }

    /// Binds the listener with the full routing configuration: the legacy
    /// relay and, when pools are configured, their runtime.
    pub fn bind_with_options(
        cfg: ProxyConfig,
        relay: RelayConfig,
        pools: Option<Arc<PoolRuntime>>,
    ) -> std::io::Result<ProxyServer> {
        let shared = pools.as_ref().map_or_else(
            || {
                SharedRuntime::from_config(&Config {
                    proxy: cfg.clone(),
                    relay: relay.clone(),
                    ..Config::default()
                })
            },
            |pools| pools.shared.clone(),
        );
        Self::bind_with_shared(cfg, relay, pools, shared)
    }

    pub fn bind_with_shared(
        cfg: ProxyConfig,
        relay: RelayConfig,
        pools: Option<Arc<PoolRuntime>>,
        shared: SharedRuntime,
    ) -> std::io::Result<ProxyServer> {
        if pools
            .as_ref()
            .is_some_and(|pools| !pools.shared.shares_state_with(&shared))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "pool runtime and shared runtime must share the same state",
            ));
        }
        if cfg.max_connections > Semaphore::MAX_PERMITS {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "max_connections exceeds the listener semaphore limit",
            ));
        }
        let listener = std::net::TcpListener::bind(cfg.bind)?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let listener = TcpListener::from_std(listener)?;
        Ok(ProxyServer {
            listener,
            cfg,
            relay,
            pools,
            shared,
            addr,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub async fn serve(self, shutdown: impl Future<Output = ()> + Send) -> std::io::Result<()> {
        let ProxyServer {
            listener,
            cfg,
            relay,
            pools,
            shared,
            addr,
        } = self;
        let acceptor = if cfg.https {
            let (Some(cert), Some(key)) = (&cfg.tls_cert, &cfg.tls_key) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "https listener requires both tls_cert and tls_key",
                ));
            };
            Some(crate::tls::acceptor(cert, key)?)
        } else {
            None
        };
        let max_connections = cfg.max_connections;
        let (shutdown_tx, _) = watch::channel(false);
        if let Some(pools) = &pools {
            // Detached on purpose: it observes the same shutdown channel and
            // exits on its own, so a slow probe never delays the drain.
            let registry = Arc::clone(&pools.registry);
            spawn_health_monitor(
                move || registry.endpoints().to_vec(),
                Arc::clone(&pools.health),
                shutdown_tx.subscribe(),
            );
        }
        let client = Client::builder(TokioExecutor::new()).build_http();
        let semaphore = Arc::new(Semaphore::new(max_connections));
        let state = ProxyState {
            cfg,
            relay,
            client,
            semaphore,
            shutdown: shutdown_tx.clone(),
            pools,
            peer: addr,
            listener: Listener::Http,
            shared,
            negotiation_deadline: None,
        };

        tokio::pin!(shutdown);
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = &mut shutdown => break,
                _ = connections.join_next(), if !connections.is_empty() => {},
                accepted = async {
                    // Reserve before accepting: negotiating clients count, waiters do not spawn.
                    let permit = state.semaphore.clone().acquire_owned().await
                        .map_err(|_| std::io::Error::other("listener semaphore closed"))?;
                    let (stream, peer) = listener.accept().await?;
                    Ok::<_, std::io::Error>((stream, peer, permit))
                } => {
                    let (stream, peer, permit) = accepted?;
                    if let Err(error) = stream.set_nodelay(true) {
                        tracing::debug!(%peer, %error, "failed to set TCP_NODELAY");
                    }
                    let mut state = state.clone();
                    state.peer = peer;
                    let acceptor = acceptor.clone();
                    connections.spawn(async move {
                        let _permit = permit;
                        serve_client(stream, state, acceptor).await;
                    });
                }
            }
        }

        shutdown_tx.send_replace(true);
        let drain = async { while connections.join_next().await.is_some() {} };
        if tokio::time::timeout(DRAIN_TIMEOUT, drain).await.is_err() {
            connections.abort_all();
            while connections.join_next().await.is_some() {}
        }
        Ok(())
    }
}

async fn serve_client(stream: TcpStream, mut state: ProxyState, acceptor: Option<TlsAcceptor>) {
    let peer = state.peer;
    let mut shutdown = state.shutdown.subscribe();
    if *shutdown.borrow() {
        return;
    }
    let Some(deadline) =
        Instant::now().checked_add(Duration::from_millis(state.cfg.connect_timeout_ms))
    else {
        tracing::debug!(%peer, "protocol negotiation deadline out of range");
        return;
    };
    state.negotiation_deadline = Some(deadline);
    let mut first = [0];
    let peeked = tokio::select! {
        biased;
        _ = shutdown.changed() => return,
        peeked = timeout_at(deadline, stream.peek(&mut first)) => peeked,
    };
    match peeked {
        Ok(Ok(0)) => return,
        Ok(Ok(_)) => {}
        _ => {
            tracing::debug!(%peer, "protocol detection failed or timed out");
            return;
        }
    }
    let Some(listener) =
        detect_protocol(first[0], state.cfg.http, state.cfg.https, state.cfg.socks5)
    else {
        tracing::debug!(%peer, "disabled protocol rejected");
        return;
    };
    state.listener = listener;
    match listener {
        Listener::Http => serve_http(stream, state).await,
        Listener::Https => {
            let acceptor = acceptor.expect("HTTPS detection requires a loaded TLS acceptor");
            let accepted = tokio::select! {
                biased;
                _ = shutdown.changed() => return,
                accepted = timeout_at(deadline, acceptor.accept(stream)) => accepted,
            };
            match accepted {
                Ok(Ok(stream)) => serve_http(stream, state).await,
                _ => tracing::debug!(%peer, "TLS negotiation failed or timed out"),
            }
        }
        Listener::Socks5 => {
            if crate::socks5::serve(stream, state).await.is_err() {
                tracing::debug!(%peer, "SOCKS5 connection closed with an I/O error");
            }
        }
    }
}

async fn serve_http(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    state: ProxyState,
) {
    let peer = state.peer;
    let service = service_fn(move |req| {
        let state = state.clone();
        async move { Ok::<_, Infallible>(handle(req, state).await) }
    });
    let served = http1::Builder::new()
        .keep_alive(true)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await;
    if let Err(error) = served {
        tracing::debug!(%peer, %error, "connection error");
    }
}

async fn handle(req: Request<Incoming>, state: ProxyState) -> Response<ProxyBody> {
    if let Err(challenge) = authorize(&state.cfg, &req) {
        return challenge;
    }
    if req.method() == Method::CONNECT {
        return crate::connect::handle_connect(req, state).await;
    }
    if req.uri().scheme().is_some() {
        return crate::fetch::handle(req, state).await;
    }
    text_response(
        StatusCode::BAD_REQUEST,
        "absolute-form request required (configure this as an HTTP proxy)\n",
    )
}

fn authorize(cfg: &ProxyConfig, req: &Request<Incoming>) -> Result<(), Response<ProxyBody>> {
    let Some(hash) = cfg.password_hash.as_deref() else {
        return Ok(());
    };
    let authorized = req
        .headers()
        .get(header::PROXY_AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_basic_auth)
        .is_some_and(|credentials| {
            // Both checks always run so timing does not reveal which part failed.
            let user_ok = constant_time_eq(credentials.user.as_bytes(), cfg.username.as_bytes());
            let pass_ok = matches!(verify_password(hash, &credentials.password), Ok(true));
            user_ok & pass_ok
        });
    if authorized {
        return Ok(());
    }
    Err(Response::builder()
        .status(StatusCode::PROXY_AUTHENTICATION_REQUIRED)
        .header(header::PROXY_AUTHENTICATE, "Basic realm=\"proxy-pool\"")
        .body(full_body(Bytes::new()))
        .expect("static response is valid"))
}

pub(crate) fn text_response(status: StatusCode, body: &'static str) -> Response<ProxyBody> {
    Response::builder()
        .status(status)
        .body(full_body(body))
        .expect("static response is valid")
}

pub(crate) fn full_body(bytes: impl Into<Bytes>) -> ProxyBody {
    Full::new(bytes.into()).map_err(infallible).boxed()
}

fn infallible(never: Infallible) -> hyper::Error {
    match never {}
}

#[cfg(test)]
mod tests {
    use proxy_pool_core::config::{BindingConfig, Config, PoolConfig};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::pool::SharedRuntime;

    #[test]
    fn detection_obeys_every_flag_without_protocol_fallthrough() {
        for (http, https, socks5, tls, socks, plain) in [
            (false, false, false, None, None, None),
            (true, false, false, None, None, Some(Listener::Http)),
            (false, true, false, Some(Listener::Https), None, None),
            (false, false, true, None, Some(Listener::Socks5), None),
            (
                true,
                true,
                false,
                Some(Listener::Https),
                None,
                Some(Listener::Http),
            ),
            (
                true,
                false,
                true,
                None,
                Some(Listener::Socks5),
                Some(Listener::Http),
            ),
            (
                false,
                true,
                true,
                Some(Listener::Https),
                Some(Listener::Socks5),
                None,
            ),
            (
                true,
                true,
                true,
                Some(Listener::Https),
                Some(Listener::Socks5),
                Some(Listener::Http),
            ),
        ] {
            for first in 0..=u8::MAX {
                let expected = match first {
                    0x16 => tls,
                    0x05 => socks,
                    _ => plain,
                };
                assert_eq!(
                    detect_protocol(first, http, https, socks5),
                    expected,
                    "first={first:#04x}, http={http}, https={https}, socks5={socks5}"
                );
            }
        }
    }

    #[tokio::test]
    async fn shutdown_is_retained_before_a_negotiating_task_first_subscribes() {
        let server = ProxyServer::bind(ProxyConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            ..ProxyConfig::default()
        })
        .unwrap();
        let _silent = tokio::net::TcpStream::connect(server.local_addr())
            .await
            .unwrap();
        let runtime = tokio::runtime::Handle::current();
        let initial_tasks = runtime.metrics().num_alive_tasks();
        // On this current-thread runtime, shutdown wins before the spawned client is polled.
        let shutdown = std::future::poll_fn(move |_| {
            if runtime.metrics().num_alive_tasks() > initial_tasks {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        });
        tokio::time::timeout(Duration::from_secs(2), server.serve(shutdown))
            .await
            .expect("a late subscriber must observe shutdown, not wait for drain")
            .unwrap();
    }

    #[tokio::test]
    async fn bind_with_options_reuses_the_entire_pool_runtime() {
        let config = Config {
            proxy: ProxyConfig {
                bind: ([127, 0, 0, 1], 0).into(),
                ..ProxyConfig::default()
            },
            pools: vec![PoolConfig {
                id: "pool_a".into(),
                ..PoolConfig::default()
            }],
            ..Config::default()
        };
        let pools = PoolRuntime::from_config(&config).expect("pools");
        let server =
            ProxyServer::bind_with_options(config.proxy, config.relay, Some(Arc::clone(&pools)))
                .expect("ephemeral bind");
        assert!(Arc::ptr_eq(&server.shared.health, &pools.shared.health));
        assert!(Arc::ptr_eq(&server.shared.stats, &pools.shared.stats));
        assert!(Arc::ptr_eq(&server.shared.logs, &pools.shared.logs));
        assert!(Arc::ptr_eq(
            &server.shared.connections,
            &pools.shared.connections
        ));
        assert!(Arc::ptr_eq(&server.shared.overall, &pools.shared.overall));
        assert!(Arc::ptr_eq(&server.shared.direct, &pools.shared.direct));
        assert!(Arc::ptr_eq(
            &server.shared.pool_counters("pool_a"),
            &pools.shared.pool_counters("pool_a")
        ));
    }

    #[tokio::test]
    async fn bind_with_shared_retains_observability_without_pools() {
        let config = Config {
            proxy: ProxyConfig {
                bind: ([127, 0, 0, 1], 0).into(),
                ..ProxyConfig::default()
            },
            ..Config::default()
        };
        let shared = SharedRuntime::from_config(&config);
        let server =
            ProxyServer::bind_with_shared(config.proxy, config.relay, None, shared.clone())
                .expect("ephemeral bind");
        assert!(Arc::ptr_eq(&server.shared.stats, &shared.stats));
        assert!(Arc::ptr_eq(&server.shared.connections, &shared.connections));
        assert!(Arc::ptr_eq(&server.shared.logs, &shared.logs));
        assert!(Arc::ptr_eq(&server.shared.overall, &shared.overall));
        assert!(Arc::ptr_eq(&server.shared.direct, &shared.direct));
    }

    #[tokio::test]
    async fn bind_with_shared_accepts_a_clone_of_the_pool_runtime() {
        let config = Config {
            proxy: ProxyConfig {
                bind: ([127, 0, 0, 1], 0).into(),
                ..ProxyConfig::default()
            },
            pools: vec![PoolConfig {
                id: "pool_a".into(),
                ..PoolConfig::default()
            }],
            ..Config::default()
        };
        let shared = SharedRuntime::from_config(&config);
        let pools = PoolRuntime::from_config_with_runtime(&config, &shared).expect("pools");
        let server = ProxyServer::bind_with_shared(
            config.proxy,
            config.relay,
            Some(Arc::clone(&pools)),
            shared.clone(),
        )
        .expect("the same runtime may be cloned");
        let stats = server.shared.stats.get_or_create("ep_a");
        let attempt = server.shared.attempt(Some(stats), Some("pool_a"));
        attempt.begin();
        assert_eq!(pools.stats("ep_a").expect("shared stats").in_flight(), 1);
        attempt.success(12);
        attempt.end();
        let stats = pools.stats("ep_a").expect("shared stats");
        assert_eq!(stats.attempts(), 1);
        assert_eq!(stats.latency_ms(), Some(12));
        assert_eq!(stats.in_flight(), 0);
    }

    #[tokio::test]
    async fn bind_with_shared_rejects_independent_and_partially_mixed_runtimes() {
        let config = Config {
            proxy: ProxyConfig {
                bind: ([127, 0, 0, 1], 0).into(),
                ..ProxyConfig::default()
            },
            pools: vec![PoolConfig {
                id: "pool_a".into(),
                ..PoolConfig::default()
            }],
            ..Config::default()
        };
        let pools = PoolRuntime::from_config(&config).expect("pools");
        let shared = &pools.shared;
        let other = SharedRuntime::from_config(&config);
        let mut accepted = Vec::new();
        for handle in [
            "all",
            "health",
            "stats",
            "connections",
            "logs",
            "overall",
            "direct",
            "pools",
        ] {
            let mut mixed = shared.clone();
            match handle {
                "all" => mixed = other.clone(),
                "health" => mixed.health = Arc::clone(&other.health),
                "stats" => mixed.stats = Arc::clone(&other.stats),
                "connections" => mixed.connections = Arc::clone(&other.connections),
                "logs" => mixed.logs = Arc::clone(&other.logs),
                "overall" => mixed.overall = Arc::clone(&other.overall),
                "direct" => mixed.direct = Arc::clone(&other.direct),
                "pools" => {
                    mixed = other.clone();
                    mixed.health = Arc::clone(&shared.health);
                    mixed.stats = Arc::clone(&shared.stats);
                    mixed.connections = Arc::clone(&shared.connections);
                    mixed.logs = Arc::clone(&shared.logs);
                    mixed.overall = Arc::clone(&shared.overall);
                    mixed.direct = Arc::clone(&shared.direct);
                }
                _ => unreachable!(),
            }
            let result = ProxyServer::bind_with_shared(
                config.proxy.clone(),
                config.relay.clone(),
                Some(Arc::clone(&pools)),
                mixed,
            );
            if let Err(error) = result {
                assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{handle}");
            } else {
                accepted.push(handle);
            }
        }
        assert!(
            accepted.is_empty(),
            "mismatched runtime handles accepted: {accepted:?}"
        );
    }

    #[tokio::test]
    async fn bind_with_shared_rejects_mismatched_runtimes_before_binding() {
        let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("occupied port");
        let config = Config {
            proxy: ProxyConfig {
                bind: occupied.local_addr().unwrap(),
                ..ProxyConfig::default()
            },
            pools: vec![PoolConfig {
                id: "pool_a".into(),
                ..PoolConfig::default()
            }],
            ..Config::default()
        };
        let pools = PoolRuntime::from_config(&config).expect("pools");
        let error = ProxyServer::bind_with_shared(
            config.proxy.clone(),
            config.relay.clone(),
            Some(Arc::clone(&pools)),
            pools.shared.clone(),
        )
        .err()
        .expect("the listener address is in use");
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);

        let error = ProxyServer::bind_with_shared(
            config.proxy.clone(),
            config.relay.clone(),
            Some(pools),
            SharedRuntime::from_config(&config),
        )
        .err()
        .expect("mismatched runtimes are rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[tokio::test]
    async fn bind_with_options_rejects_a_connection_limit_above_the_semaphore_maximum() {
        let over = ProxyConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            max_connections: Semaphore::MAX_PERMITS + 1,
            ..ProxyConfig::default()
        };
        let error = ProxyServer::bind_with_options(over, RelayConfig::default(), None)
            .err()
            .expect("an unrepresentable limit is rejected instead of panicking");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);

        let at_limit = ProxyConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            max_connections: Semaphore::MAX_PERMITS,
            ..ProxyConfig::default()
        };
        ProxyServer::bind_with_options(at_limit, RelayConfig::default(), None)
            .expect("the semaphore maximum itself is accepted");
    }

    #[tokio::test]
    async fn absolute_form_dispatch_uses_each_listener_binding() {
        let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let target = upstream.local_addr().unwrap();
        let upstream_task = tokio::spawn(async move {
            let (mut stream, _) = upstream.accept().await.unwrap();
            let mut buf = [0; 1024];
            let mut head = Vec::new();
            while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                let count = stream.read(&mut buf).await.unwrap();
                assert!(count > 0, "request head is complete before EOF");
                head.extend_from_slice(&buf[..count]);
                assert!(head.len() <= 8192, "bounded fixture request head");
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
        });
        let config = Config {
            pools: vec![PoolConfig {
                id: "pool_a".into(),
                ..PoolConfig::default()
            }],
            bindings: vec![BindingConfig {
                client: "https".into(),
                pool_ids: vec![],
                allow_legacy_fallback: true,
            }],
            ..Config::default()
        };
        let shared = SharedRuntime::from_config(&config);
        let pools = PoolRuntime::from_config_with_runtime(&config, &shared);
        for (listener, expected_status, expected_body) in [
            (
                Listener::Http,
                StatusCode::BAD_GATEWAY,
                "fetch relay is not available\n",
            ),
            (Listener::Https, StatusCode::OK, "ok"),
            (
                Listener::Socks5,
                StatusCode::BAD_GATEWAY,
                "fetch relay is not available\n",
            ),
        ] {
            let socket = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let addr = socket.local_addr().unwrap();
            let state = ProxyState {
                cfg: config.proxy.clone(),
                relay: config.relay.clone(),
                client: Client::builder(TokioExecutor::new()).build_http(),
                semaphore: Arc::new(Semaphore::new(1)),
                shutdown: watch::channel(false).0,
                pools: pools.clone(),
                peer: ([127, 0, 0, 1], 1).into(),
                listener,
                shared: shared.clone(),
                negotiation_deadline: None,
            };
            let serve = tokio::spawn(async move {
                let (stream, _) = socket.accept().await.unwrap();
                http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req| {
                            let state = state.clone();
                            async move { Ok::<_, Infallible>(handle(req, state).await) }
                        }),
                    )
                    .await
                    .unwrap();
            });
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(format!("GET http://{target}/ HTTP/1.1\r\nHost: {target}\r\nConnection: close\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut response = String::new();
            tokio::time::timeout(Duration::from_secs(2), stream.read_to_string(&mut response))
                .await
                .expect("response deadline")
                .unwrap();
            assert!(response.starts_with(&format!("HTTP/1.1 {}", expected_status.as_u16())));
            assert!(response.ends_with(expected_body));
            serve.await.unwrap();
        }
        upstream_task.await.unwrap();
    }
}
