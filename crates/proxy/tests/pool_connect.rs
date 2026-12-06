//! CONNECT routing through pools, with self-contained fake Workers.
//!
//! Each fake Worker is a tokio-tungstenite server: it authenticates the
//! handshake, parses the versioned handshake, connects to the target, replies
//! `{ok:true}` and bridges binary frames to the TCP socket. Health probes
//! (`HEAD /health`) are answered on the same port, so the background monitor
//! never marks a working endpoint dead.

use std::{
    fmt,
    io::{self, Write},
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use http::Response as HttpResponse;
use proxy_pool_core::{
    config::{
        BindingConfig, Capability, Config, EndpointAuth, EndpointConfig, EndpointKind, PoolConfig,
        PoolMember, ProxyConfig, RelayConfig,
    },
    observability::{LogBuffer, LogLevel},
    stats::TrafficSnapshot,
    strategy::Strategy,
};
use proxy_pool_proxy::{pool::PoolRuntime, server::ProxyServer};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::server::{ErrorResponse, Request, Response},
    },
};

/// Test-only credential: the fake Workers expect it in `x-relay-auth`.
const TOKEN: &str = "test-token";
const WAIT: Duration = Duration::from_secs(10);

type WsStream = WebSocketStream<TcpStream>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Bridge the tunnel to the host and port named in the handshake.
    Bridge,
    /// Accept the WebSocket, then never answer the tunnel handshake.
    SilentHandshake,
    /// Return untrusted Worker detail for a rejected tunnel.
    RejectWithDetail,
    /// Refuse the tunnel with an unknown, token-shaped Worker code.
    RejectWithCode,
}

/// A running fake Worker plus the counters the tests assert on.
struct Worker {
    addr: SocketAddr,
    /// WebSocket handshake attempts (health probes are not attempts).
    attempts: Arc<AtomicUsize>,
    /// WebSockets that were accepted (a tunnel may still fail later).
    tunnels: Arc<AtomicUsize>,
}

impl Worker {
    fn attempts(&self) -> usize {
        self.attempts.load(Ordering::SeqCst)
    }

    fn tunnels(&self) -> usize {
        self.tunnels.load(Ordering::SeqCst)
    }
}

async fn start_worker(mode: Mode, health_status: u16) -> Worker {
    start_worker_expecting(mode, health_status, TOKEN).await
}

async fn start_worker_expecting(
    mode: Mode,
    health_status: u16,
    expected_token: &'static str,
) -> Worker {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("worker binds");
    let addr = listener.local_addr().expect("worker address");
    let attempts = Arc::new(AtomicUsize::new(0));
    let tunnels = Arc::new(AtomicUsize::new(0));
    let worker_attempts = Arc::clone(&attempts);
    let worker_tunnels = Arc::clone(&tunnels);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let attempts = Arc::clone(&worker_attempts);
            let tunnels = Arc::clone(&worker_tunnels);
            tokio::spawn(async move {
                let head = peek_head(&stream).await;
                if head.starts_with(b"HEAD ") {
                    serve_health(stream, head, health_status).await;
                    return;
                }
                attempts.fetch_add(1, Ordering::SeqCst);
                let check_auth = move |request: &Request,
                                       response: Response|
                      -> Result<Response, ErrorResponse> {
                    let authorized = request
                        .headers()
                        .get("x-relay-auth")
                        .and_then(|value| value.to_str().ok())
                        == Some(expected_token);
                    if authorized {
                        return Ok(response);
                    }
                    Err(HttpResponse::builder()
                        .status(401)
                        .header("x-relay-auth", "required")
                        .body(None)
                        .expect("valid auth response"))
                };
                let Ok(ws) = tokio_tungstenite::accept_hdr_async(stream, check_auth).await else {
                    return;
                };
                tunnels.fetch_add(1, Ordering::SeqCst);
                match mode {
                    Mode::Bridge => bridge_handshake(ws).await,
                    Mode::SilentHandshake => drain(ws).await,
                    Mode::RejectWithDetail => reject_with_detail(ws).await,
                    Mode::RejectWithCode => reject_with_code(ws).await,
                }
            });
        }
    });
    Worker {
        addr,
        attempts,
        tunnels,
    }
}

/// Waits until a full request head is buffered, without consuming it, so the
/// same stream can still be handed to the WebSocket handshake.
async fn peek_head(stream: &TcpStream) -> Vec<u8> {
    let mut buf = [0u8; 4096];
    loop {
        let read = stream.peek(&mut buf).await.unwrap_or(0);
        if read == 0
            || read == buf.len()
            || buf[..read].windows(4).any(|window| window == b"\r\n\r\n")
        {
            return buf[..read].to_vec();
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

async fn serve_health(mut stream: TcpStream, head: Vec<u8>, status: u16) {
    let mut consumed = vec![0u8; head.len()];
    if stream.read_exact(&mut consumed).await.is_err() {
        return;
    }
    let reason = if status == 204 {
        "No Content"
    } else {
        "Internal Server Error"
    };
    let response =
        format!("HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn bridge_handshake(mut ws: WsStream) {
    let Some(Ok(Message::Binary(bytes))) = ws.next().await else {
        return;
    };
    let Ok(handshake) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    assert_eq!(handshake["version"], 1, "protocol version");
    let host = handshake["host"]
        .as_str()
        .expect("handshake host")
        .to_owned();
    let port = handshake["port"].as_u64().expect("handshake port") as u16;
    let Ok(tcp) = TcpStream::connect((host.as_str(), port)).await else {
        let _ = ws
            .send(Message::text(r#"{"ok":false,"error":"target"}"#))
            .await;
        return;
    };
    if ws.send(Message::text(r#"{"ok":true}"#)).await.is_err() {
        return;
    }
    bridge(ws, tcp).await;
}

async fn drain(mut ws: WsStream) {
    while ws.next().await.is_some() {}
}

async fn reject_with_detail(mut ws: WsStream) {
    if !matches!(ws.next().await, Some(Ok(Message::Binary(_)))) {
        return;
    }
    let _ = ws
        .send(Message::text(
            r#"{"ok":false,"error":"target","detail":"worker-detail-marker"}"#,
        ))
        .await;
}

/// A Worker code shaped like a credential: 32 hex characters.
const UNKNOWN_CODE: &str = "0123456789abcdef0123456789abcdef";

async fn reject_with_code(mut ws: WsStream) {
    if !matches!(ws.next().await, Some(Ok(Message::Binary(_)))) {
        return;
    }
    let reply = serde_json::json!({"ok": false, "error": UNKNOWN_CODE});
    let _ = ws.send(Message::text(reply.to_string())).await;
}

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

async fn bridge(ws: WsStream, tcp: TcpStream) {
    let (mut ws_sink, mut ws_stream) = ws.split();
    let (mut tcp_read, mut tcp_write) = tokio::io::split(tcp);
    let mut buf = [0u8; 16 * 1024];
    loop {
        tokio::select! {
            message = ws_stream.next() => match message {
                Some(Ok(Message::Binary(bytes))) => {
                    if tcp_write.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => {}
                Some(Err(_)) => break,
            },
            read = tcp_read.read(&mut buf) => match read {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if ws_sink
                        .send(Message::Binary(buf[..n].to_vec().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            },
        }
    }
}

/// An echo upstream that also counts how often it was dialed.
struct Echo {
    addr: SocketAddr,
    connections: Arc<AtomicUsize>,
}

impl Echo {
    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

async fn start_echo() -> Echo {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("echo binds");
    let addr = listener.local_addr().expect("echo address");
    let connections = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::clone(&connections);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            accepted.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    Echo { addr, connections }
}

fn endpoint(id: &str, worker: &Worker, capabilities: Vec<Capability>) -> EndpointConfig {
    EndpointConfig {
        id: id.into(),
        name: id.into(),
        endpoint: format!("http://{}", worker.addr),
        capabilities,
        auth: EndpointAuth::Token {
            token: TOKEN.into(),
        },
        health_interval_s: 3600,
        ..EndpointConfig::default()
    }
}

fn pool(id: &str, strategy: Strategy, members: &[&str]) -> PoolConfig {
    PoolConfig {
        id: id.into(),
        name: id.into(),
        strategy,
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

fn binding(pool_ids: &[&str], allow_legacy_fallback: bool) -> BindingConfig {
    BindingConfig {
        client: "*".into(),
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

async fn start_proxy(cfg: &Config) -> SocketAddr {
    start_proxy_with(cfg, PoolRuntime::from_config(cfg)).await
}

async fn start_proxy_with(cfg: &Config, pools: Option<Arc<PoolRuntime>>) -> SocketAddr {
    let proxy_cfg = ProxyConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..cfg.proxy.clone()
    };
    let server =
        ProxyServer::bind_with_options(proxy_cfg, cfg.relay.clone(), pools).expect("proxy binds");
    let addr = server.local_addr();
    tokio::spawn(async move {
        server
            .serve(std::future::pending())
            .await
            .expect("proxy serves until the test ends");
    });
    addr
}

/// Like `start_proxy_with`, but the returned sender requests a graceful
/// shutdown and the handle completes once every served connection drains.
async fn start_proxy_with_stop(
    cfg: &Config,
    pools: Option<Arc<PoolRuntime>>,
) -> (
    SocketAddr,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<io::Result<()>>,
) {
    let proxy_cfg = ProxyConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..cfg.proxy.clone()
    };
    let server =
        ProxyServer::bind_with_options(proxy_cfg, cfg.relay.clone(), pools).expect("proxy binds");
    let addr = server.local_addr();
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(async move {
        server
            .serve(async move {
                let _ = stopped.await;
            })
            .await
    });
    (addr, stop, task)
}

async fn send_connect(proxy: SocketAddr, target: SocketAddr) -> TcpStream {
    let mut client = TcpStream::connect(proxy).await.expect("connect to proxy");
    client
        .write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes())
        .await
        .expect("send CONNECT");
    client
}

async fn read_status(stream: &mut TcpStream) -> u16 {
    let mut head = Vec::new();
    loop {
        if let Some(pos) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            head.truncate(pos);
            break;
        }
        let mut chunk = [0u8; 1024];
        let n = stream.read(&mut chunk).await.expect("read response head");
        assert!(n > 0, "proxy closed before sending a response head");
        head.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8(head).expect("ascii response head");
    head.split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status code")
}

async fn connect(proxy: SocketAddr, target: SocketAddr) -> (TcpStream, u16) {
    let mut client = send_connect(proxy, target).await;
    let status = read_status(&mut client).await;
    (client, status)
}

async fn exchange_ping(tunnel: &mut TcpStream) {
    tunnel
        .write_all(b"ping")
        .await
        .expect("send through tunnel");
    let mut echoed = [0u8; 4];
    timeout(WAIT, tunnel.read_exact(&mut echoed))
        .await
        .expect("read times out")
        .expect("read from tunnel");
    assert_eq!(&echoed, b"ping");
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

/// Sends an absolute-form GET and returns the status and body.
async fn get_absolute(proxy: SocketAddr, target: SocketAddr) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(proxy).await.expect("connect to proxy");
    stream
        .write_all(
            format!("GET http://{target}/hello HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes(),
        )
        .await
        .expect("send GET");
    read_response(&mut stream).await
}

async fn read_response(stream: &mut TcpStream) -> (u16, Vec<u8>) {
    let mut buf = Vec::new();
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let mut chunk = [0u8; 1024];
        let n = stream.read(&mut chunk).await.expect("read response head");
        assert!(n > 0, "proxy closed before the response head");
        buf.extend_from_slice(&chunk[..n]);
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
    let content_length = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| {
            value
                .trim()
                .parse::<usize>()
                .expect("numeric content-length")
        })
        .unwrap_or(0);
    while buf.len() < head_end + content_length {
        let mut chunk = [0u8; 1024];
        let n = stream.read(&mut chunk).await.expect("read response body");
        assert!(n > 0, "proxy closed before the response body");
        buf.extend_from_slice(&chunk[..n]);
    }
    (status, buf[head_end..head_end + content_length].to_vec())
}

fn assert_fetch_unavailable(status: u16, body: &[u8]) {
    assert_eq!(status, 502, "fetch traffic fails closed");
    assert_eq!(
        String::from_utf8_lossy(body),
        "fetch relay is not available\n",
        "the fetch relay does not exist until M4"
    );
}

#[tokio::test]
async fn fails_over_to_the_second_endpoint() {
    let echo = start_echo().await;
    // A rejects the endpoint credential; B accepts it.
    let a = start_worker_expecting(Mode::Bridge, 204, "wrong-token").await;
    let b = start_worker(Mode::Bridge, 204).await;
    let cfg = config(
        vec![
            endpoint("ep_a", &a, vec![Capability::Tunnel]),
            endpoint("ep_b", &b, vec![Capability::Tunnel]),
        ],
        vec![pool("pool_a", Strategy::RoundRobin, &["ep_a", "ep_b"])],
        vec![binding(&["pool_a"], false)],
    );
    let pools = PoolRuntime::from_config(&cfg).expect("configured pools");
    let proxy = start_proxy_with(&cfg, Some(Arc::clone(&pools))).await;

    let (mut tunnel, status) = connect(proxy, echo.addr).await;
    assert_eq!(status, 200, "CONNECT fails over past the refusing endpoint");
    exchange_ping(&mut tunnel).await;
    assert_eq!(a.attempts(), 1, "the refusing endpoint saw one attempt");
    assert_eq!(b.attempts(), 1, "the second endpoint carried the tunnel");
    let failed = pools.stats("ep_a").expect("failed endpoint stats");
    let active = pools.stats("ep_b").expect("active endpoint stats");
    assert_eq!(failed.in_flight(), 0, "failed attempts release in-flight");
    assert_eq!(active.in_flight(), 1, "the tunnel owns its in-flight count");
    assert!(active.latency_ms().is_some());
    let rows = pools.shared.connections.snapshot();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].listener, "http");
    assert_eq!(rows[0].state, "active");
    assert_eq!(rows[0].pool.as_deref(), Some("pool_a"));
    assert_eq!(rows[0].endpoint.as_deref(), Some("ep_b"));
    assert_eq!((rows[0].up_bytes, rows[0].down_bytes), (4, 4));
    let expected = TrafficSnapshot {
        attempts: 2,
        successes: 1,
        failures: 1,
        ..TrafficSnapshot::default()
    };
    assert_eq!(pools.shared.pool_counters("pool_a").snapshot(), expected);
    assert_eq!(pools.shared.overall.snapshot(), expected);
    assert_eq!(pools.shared.direct.snapshot(), TrafficSnapshot::default());
    assert_eq!(failed.attempts(), 1, "no duplicate endpoint accounting");
    assert_eq!(active.attempts(), 1, "no duplicate endpoint accounting");
    drop(tunnel);
    wait_until("successful tunnel in-flight release", || {
        active.in_flight() == 0
    })
    .await;
    let expected = TrafficSnapshot {
        upload_bytes: 4,
        download_bytes: 4,
        ..expected
    };
    assert_eq!(pools.shared.overall.snapshot(), expected);
    assert_eq!(pools.shared.pool_counters("pool_a").snapshot(), expected);
    assert_eq!(
        failed.traffic().snapshot(),
        TrafficSnapshot {
            attempts: 1,
            failures: 1,
            ..TrafficSnapshot::default()
        }
    );
    assert_eq!(
        active.traffic().snapshot(),
        TrafficSnapshot {
            attempts: 1,
            successes: 1,
            upload_bytes: 4,
            download_bytes: 4,
            ..TrafficSnapshot::default()
        }
    );
    assert!(pools.shared.connections.snapshot().is_empty());
}

#[tokio::test]
async fn all_endpoints_refusing_is_502() {
    let echo = start_echo().await;
    let a = start_worker_expecting(Mode::Bridge, 204, "wrong-token").await;
    let b = start_worker_expecting(Mode::Bridge, 204, "wrong-token").await;
    let cfg = config(
        vec![
            endpoint("ep_a", &a, vec![Capability::Tunnel]),
            endpoint("ep_b", &b, vec![Capability::Tunnel]),
        ],
        vec![pool("pool_a", Strategy::RoundRobin, &["ep_a", "ep_b"])],
        vec![binding(&["pool_a"], false)],
    );
    let pools = PoolRuntime::from_config(&cfg).expect("configured pools");
    let proxy = start_proxy_with(&cfg, Some(Arc::clone(&pools))).await;

    let mut client = send_connect(proxy, echo.addr).await;
    let (status, body) = read_response(&mut client).await;
    assert_eq!(status, 502, "no endpoint could carry the tunnel");
    assert_eq!(body, b"bad gateway\n");
    assert_eq!(
        a.attempts(),
        2,
        "each endpoint is tried 1 + max_retries times"
    );
    assert_eq!(
        b.attempts(),
        2,
        "each endpoint is tried 1 + max_retries times"
    );
    let expected = TrafficSnapshot {
        attempts: 4,
        failures: 4,
        ..TrafficSnapshot::default()
    };
    assert_eq!(pools.shared.overall.snapshot(), expected);
    assert_eq!(pools.shared.pool_counters("pool_a").snapshot(), expected);
    for id in ["ep_a", "ep_b"] {
        assert_eq!(pools.stats(id).expect("stats").in_flight(), 0);
    }
}

#[tokio::test]
async fn no_binding_with_pools_is_502_and_never_direct() {
    let echo = start_echo().await;
    let a = start_worker(Mode::Bridge, 204).await;
    let cfg = config(
        vec![endpoint("ep_a", &a, vec![Capability::Tunnel])],
        vec![pool("pool_a", Strategy::RoundRobin, &["ep_a"])],
        Vec::new(),
    );
    let proxy = start_proxy(&cfg).await;

    let mut client = send_connect(proxy, echo.addr).await;
    let (status, body) = read_response(&mut client).await;
    assert_eq!(status, 502, "an unbound client fails closed");
    assert_eq!(body, b"no usable pool for this client\n");
    assert_eq!(echo.connections(), 0, "no direct connection is made");
    assert_eq!(
        a.attempts(),
        0,
        "no endpoint is attempted without a binding"
    );
}

#[tokio::test]
async fn legacy_fallback_connects_directly() {
    let echo = start_echo().await;
    let a = start_worker(Mode::Bridge, 204).await;
    let mut disabled = pool("pool_a", Strategy::RoundRobin, &["ep_a"]);
    disabled.enabled = false;
    let cfg = config(
        vec![endpoint("ep_a", &a, vec![Capability::Tunnel])],
        vec![disabled],
        vec![binding(&["pool_a"], true)],
    );
    let proxy = start_proxy(&cfg).await;

    let (mut tunnel, status) = connect(proxy, echo.addr).await;
    assert_eq!(
        status, 200,
        "legacy fallback is allowed when no pool is usable"
    );
    exchange_ping(&mut tunnel).await;
    assert_eq!(a.attempts(), 0, "the pool path is skipped entirely");
}

#[tokio::test]
async fn vercel_only_pool_is_rejected() {
    let echo = start_echo().await;
    let a = start_worker(Mode::Bridge, 204).await;
    let mut fetch_only = endpoint("ep_v", &a, vec![Capability::Fetch]);
    fetch_only.kind = EndpointKind::Vercel;
    let cfg = config(
        vec![fetch_only],
        vec![pool("pool_a", Strategy::RoundRobin, &["ep_v"])],
        vec![binding(&["pool_a"], false)],
    );
    let proxy = start_proxy(&cfg).await;

    let mut client = send_connect(proxy, echo.addr).await;
    let (status, body) = read_response(&mut client).await;
    assert_eq!(status, 502, "a fetch-only pool cannot carry CONNECT");
    assert_eq!(body, b"no tunnel-capable endpoint in pool\n");
    assert_eq!(a.attempts(), 0, "no connection is attempted");
}

#[tokio::test]
async fn mixed_pool_connect_uses_only_tunnel_members() {
    let echo = start_echo().await;
    // The fetch-only member leads the member order, so a missing filter would
    // select it first.
    let fetch_worker = start_worker(Mode::Bridge, 204).await;
    let tunnel_worker = start_worker(Mode::Bridge, 204).await;
    let cfg = config(
        vec![
            endpoint("ep_fetch", &fetch_worker, vec![Capability::Fetch]),
            endpoint("ep_tunnel", &tunnel_worker, vec![Capability::Tunnel]),
        ],
        vec![pool(
            "pool_a",
            Strategy::RoundRobin,
            &["ep_fetch", "ep_tunnel"],
        )],
        vec![binding(&["pool_a"], false)],
    );
    let proxy = start_proxy(&cfg).await;

    let (mut tunnel, status) = connect(proxy, echo.addr).await;
    assert_eq!(status, 200, "the tunnel member carries the CONNECT");
    exchange_ping(&mut tunnel).await;
    assert_eq!(fetch_worker.attempts(), 0, "a fetch-only member is skipped");
    assert_eq!(tunnel_worker.attempts(), 1);
}

#[tokio::test]
async fn bound_pool_exhaustion_never_falls_back_to_legacy() {
    let echo = start_echo().await;
    let fetch_worker = start_worker(Mode::Bridge, 204).await;
    let cfg = config(
        vec![endpoint("ep_fetch", &fetch_worker, vec![Capability::Fetch])],
        vec![pool("pool_a", Strategy::RoundRobin, &["ep_fetch"])],
        // The pool is enabled, so it stays bound even with fallback allowed.
        vec![binding(&["pool_a"], true)],
    );
    let proxy = start_proxy(&cfg).await;

    let (_tunnel, status) = connect(proxy, echo.addr).await;
    assert_eq!(
        status, 502,
        "a bound pool with no eligible member fails closed"
    );
    assert_eq!(echo.connections(), 0, "no direct connection is made");
    assert_eq!(fetch_worker.attempts(), 0, "no fetch member is dialed");
}

#[tokio::test]
async fn dead_endpoint_is_skipped() {
    let echo = start_echo().await;
    // A's health probe fails, so the monitor keeps it dead.
    let a = start_worker(Mode::Bridge, 500).await;
    let b = start_worker(Mode::Bridge, 204).await;
    let cfg = config(
        vec![
            endpoint("ep_a", &a, vec![Capability::Tunnel]),
            endpoint("ep_b", &b, vec![Capability::Tunnel]),
        ],
        vec![pool("pool_a", Strategy::RoundRobin, &["ep_a", "ep_b"])],
        vec![binding(&["pool_a"], false)],
    );
    let pools = PoolRuntime::from_config(&cfg).expect("pools are configured");
    pools.health.record_failure("ep_a");
    let proxy = start_proxy_with(&cfg, Some(Arc::clone(&pools))).await;

    let (mut tunnel, status) = connect(proxy, echo.addr).await;
    assert_eq!(status, 200);
    exchange_ping(&mut tunnel).await;
    assert_eq!(a.attempts(), 0, "a dead endpoint is skipped");
    assert_eq!(b.attempts(), 1, "the healthy endpoint is used");
}

#[tokio::test]
async fn max_concurrent_serializes_tunnels() {
    let echo = start_echo().await;
    let worker = start_worker(Mode::Bridge, 204).await;
    let mut limited = endpoint("ep_a", &worker, vec![Capability::Tunnel]);
    limited.max_concurrent = 1;
    let cfg = config(
        vec![limited],
        vec![pool("pool_a", Strategy::RoundRobin, &["ep_a"])],
        vec![binding(&["pool_a"], false)],
    );
    let proxy = start_proxy(&cfg).await;

    let (mut first, status) = connect(proxy, echo.addr).await;
    assert_eq!(status, 200);
    exchange_ping(&mut first).await;
    wait_until("the first tunnel to be open", || worker.tunnels() == 1).await;

    // The second CONNECT blocks on the single permit. Poll the observable
    // worker state instead of sleeping a fixed time: while the first tunnel is
    // open no second WebSocket may ever be established.
    let mut second = send_connect(proxy, echo.addr).await;
    let window = Instant::now() + Duration::from_millis(500);
    while Instant::now() < window {
        assert_eq!(
            worker.tunnels(),
            1,
            "a second tunnel must not open while the single permit is held"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    drop(first);
    let status = timeout(WAIT, read_status(&mut second))
        .await
        .expect("the second CONNECT proceeds once the first closes");
    assert_eq!(status, 200);
    exchange_ping(&mut second).await;
    assert_eq!(
        worker.tunnels(),
        2,
        "the second tunnel opened after release"
    );
}

#[tokio::test]
async fn endpoint_timeout_is_504() {
    let echo = start_echo().await;
    let worker = start_worker(Mode::SilentHandshake, 204).await;
    let mut slow = endpoint("ep_a", &worker, vec![Capability::Tunnel]);
    slow.timeout_ms = 1000;
    let cfg = config(
        vec![slow],
        vec![pool("pool_a", Strategy::RoundRobin, &["ep_a"])],
        vec![binding(&["pool_a"], false)],
    );
    let pools = PoolRuntime::from_config(&cfg).expect("configured pools");
    let proxy = start_proxy_with(&cfg, Some(Arc::clone(&pools))).await;

    let started = Instant::now();
    let mut client = send_connect(proxy, echo.addr).await;
    let (status, body) = read_response(&mut client).await;
    assert_eq!(status, 504, "an unanswered handshake is a gateway timeout");
    assert_eq!(body, b"gateway timeout\n");
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "the endpoint timeout bounds the attempts, took {:?}",
        started.elapsed()
    );
    let expected = TrafficSnapshot {
        attempts: 2,
        failures: 2,
        ..TrafficSnapshot::default()
    };
    assert_eq!(pools.shared.overall.snapshot(), expected);
    assert_eq!(pools.shared.pool_counters("pool_a").snapshot(), expected);
    assert_eq!(pools.stats("ep_a").expect("stats").in_flight(), 0);
}

#[test]
fn worker_target_detail_is_absent_from_connect_buffer_and_formatted_events() {
    use tracing_subscriber::{Layer as _, filter::LevelFilter, layer::SubscriberExt as _};

    const MARKER: &str = "worker-detail-marker";
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime");
    let output = Arc::new(Mutex::new(Vec::new()));
    let writer_output = Arc::clone(&output);

    runtime.block_on(async {
        let echo = start_echo().await;
        let worker = start_worker(Mode::RejectWithDetail, 204).await;
        let mut endpoint = endpoint("ep_marker", &worker, vec![Capability::Tunnel]);
        endpoint.max_retries = 0;
        let cfg = config(
            vec![endpoint],
            vec![pool("pool_marker", Strategy::RoundRobin, &["ep_marker"])],
            vec![binding(&["pool_marker"], false)],
        );
        let pools = PoolRuntime::from_config(&cfg).expect("the test pool is valid");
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

        let proxy = start_proxy_with(&cfg, Some(Arc::clone(&pools))).await;
        let (_stream, status) = connect(proxy, echo.addr).await;

        assert_eq!(status, 502);
        let buffer = pools.shared.logs.render_text(None);
        assert!(
            buffer.contains("CONNECT attempt failed"),
            "the debug event reaches the buffer: {buffer}"
        );
        assert!(
            buffer.contains("ep_marker"),
            "the endpoint context reaches the buffer: {buffer}"
        );
        assert!(
            !buffer.contains(MARKER),
            "the application log buffer omits Worker detail: {buffer}"
        );
        let formatted = String::from_utf8(output.lock().expect("capture lock").clone())
            .expect("formatted logs are UTF-8");
        assert!(
            formatted.contains("CONNECT attempt failed"),
            "the debug event reaches the formatted output: {formatted}"
        );
        assert!(
            !formatted.contains(MARKER),
            "the formatted event output omits Worker detail: {formatted}"
        );
    });
}

#[test]
fn worker_unknown_code_is_absent_from_connect_buffer_and_formatted_events() {
    use tracing_subscriber::{Layer as _, filter::LevelFilter, layer::SubscriberExt as _};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime");
    let output = Arc::new(Mutex::new(Vec::new()));
    let writer_output = Arc::clone(&output);

    runtime.block_on(async {
        let echo = start_echo().await;
        let worker = start_worker(Mode::RejectWithCode, 204).await;
        let mut endpoint = endpoint("ep_code", &worker, vec![Capability::Tunnel]);
        endpoint.max_retries = 0;
        let cfg = config(
            vec![endpoint],
            vec![pool("pool_code", Strategy::RoundRobin, &["ep_code"])],
            vec![binding(&["pool_code"], false)],
        );
        let pools = PoolRuntime::from_config(&cfg).expect("the test pool is valid");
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
        let _guard = tracing::dispatcher::set_default(&tracing::Dispatch::new(subscriber));

        let proxy = start_proxy_with(&cfg, Some(Arc::clone(&pools))).await;
        let (_stream, status) = connect(proxy, echo.addr).await;

        assert_eq!(status, 502);
        let buffer = pools.shared.logs.render_text(None);
        assert!(
            buffer.contains("CONNECT attempt failed"),
            "the debug event reaches the buffer: {buffer}"
        );
        assert!(
            buffer.contains("worker refused the tunnel"),
            "the generic category reaches the buffer: {buffer}"
        );
        assert!(
            !buffer.contains(UNKNOWN_CODE),
            "the application log buffer omits the Worker code: {buffer}"
        );
        let formatted = String::from_utf8(output.lock().expect("capture lock").clone())
            .expect("formatted logs are UTF-8");
        assert!(
            formatted.contains("CONNECT attempt failed"),
            "the debug event reaches the formatted output: {formatted}"
        );
        assert!(
            !formatted.contains(UNKNOWN_CODE),
            "the formatted event output omits the Worker code: {formatted}"
        );
    });
}

#[tokio::test]
async fn one_shared_setup_budget_bounds_all_attempts() {
    let echo = start_echo().await;
    let a = start_worker(Mode::SilentHandshake, 204).await;
    let b = start_worker(Mode::SilentHandshake, 204).await;
    let mut ep_a = endpoint("ep_a", &a, vec![Capability::Tunnel]);
    ep_a.timeout_ms = 1000;
    ep_a.max_retries = 8;
    let mut ep_b = endpoint("ep_b", &b, vec![Capability::Tunnel]);
    ep_b.timeout_ms = 1000;
    ep_b.max_retries = 8;
    let mut cfg = config(
        vec![ep_a, ep_b],
        vec![pool("pool_a", Strategy::RoundRobin, &["ep_a", "ep_b"])],
        vec![binding(&["pool_a"], false)],
    );
    cfg.proxy.connect_timeout_ms = 2500;
    let proxy = start_proxy(&cfg).await;

    let started = Instant::now();
    let (_tunnel, status) = connect(proxy, echo.addr).await;
    let elapsed = started.elapsed();

    assert_eq!(status, 504, "the shared budget is exhausted");
    // Eight 1 s attempts would take 8 s; the shared 2.5 s budget caps them.
    assert!(
        elapsed >= Duration::from_millis(1900),
        "the budget is actually spent, not skipped: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "attempts share one 2.5 s budget, took {elapsed:?}"
    );
}

#[tokio::test]
async fn absolute_form_with_a_bound_pool_fails_closed() {
    let echo = start_echo().await;
    let worker = start_worker(Mode::Bridge, 204).await;
    let cfg = config(
        vec![endpoint("ep_a", &worker, vec![Capability::Tunnel])],
        vec![pool("pool_a", Strategy::RoundRobin, &["ep_a"])],
        vec![binding(&["pool_a"], false)],
    );
    let proxy = start_proxy(&cfg).await;

    let (status, body) = get_absolute(proxy, echo.addr).await;
    assert_fetch_unavailable(status, &body);
    assert_eq!(worker.attempts(), 0, "no tunnel is attempted for fetch");
    assert_eq!(echo.connections(), 0, "no direct connection is made");
}

#[tokio::test]
async fn absolute_form_unbound_with_pools_fails_closed() {
    let echo = start_echo().await;
    let worker = start_worker(Mode::Bridge, 204).await;
    let cfg = config(
        vec![endpoint("ep_a", &worker, vec![Capability::Tunnel])],
        vec![pool("pool_a", Strategy::RoundRobin, &["ep_a"])],
        Vec::new(),
    );
    let proxy = start_proxy(&cfg).await;

    let (status, body) = get_absolute(proxy, echo.addr).await;
    assert_fetch_unavailable(status, &body);
    assert_eq!(worker.attempts(), 0, "no tunnel is attempted for fetch");
    assert_eq!(echo.connections(), 0, "no direct connection is made");
}

#[tokio::test]
async fn global_attempt_cap_is_eight() {
    let echo = start_echo().await;
    let worker = start_worker_expecting(Mode::Bridge, 204, "wrong-token").await;
    let mut ep = endpoint("ep_a", &worker, vec![Capability::Tunnel]);
    // The per-endpoint bound alone would allow 1 + max_retries = 9 attempts.
    ep.max_retries = 8;
    ep.timeout_ms = 20_000;
    let mut cfg = config(
        vec![ep],
        vec![pool("pool_a", Strategy::RoundRobin, &["ep_a"])],
        vec![binding(&["pool_a"], false)],
    );
    // Long enough that the shared budget never cuts the attempts short.
    cfg.proxy.connect_timeout_ms = 30_000;
    let proxy = start_proxy(&cfg).await;

    let (_tunnel, status) = connect(proxy, echo.addr).await;
    assert_eq!(status, 502, "every attempt was refused");
    assert_eq!(
        worker.attempts(),
        8,
        "the global cap stops at eight attempts"
    );
}

#[tokio::test]
async fn disabled_member_is_skipped() {
    let echo = start_echo().await;
    let a = start_worker(Mode::Bridge, 204).await;
    let b = start_worker(Mode::Bridge, 204).await;
    let c = start_worker(Mode::Bridge, 204).await;
    // B is disabled at the endpoint level, C at the member level. They lead
    // the member order so a missing filter would select them first.
    let mut disabled_endpoint = endpoint("ep_b", &b, vec![Capability::Tunnel]);
    disabled_endpoint.enabled = false;
    let mut pool_cfg = pool("pool_a", Strategy::RoundRobin, &["ep_b", "ep_c", "ep_a"]);
    pool_cfg.members[1].enabled = false;
    let cfg = config(
        vec![
            endpoint("ep_a", &a, vec![Capability::Tunnel]),
            disabled_endpoint,
            endpoint("ep_c", &c, vec![Capability::Tunnel]),
        ],
        vec![pool_cfg],
        vec![binding(&["pool_a"], false)],
    );
    let proxy = start_proxy(&cfg).await;

    let (mut tunnel, status) = connect(proxy, echo.addr).await;
    assert_eq!(status, 200, "the enabled endpoint carries the tunnel");
    exchange_ping(&mut tunnel).await;
    assert_eq!(a.attempts(), 1, "the enabled endpoint was used");
    assert_eq!(b.attempts(), 0, "a disabled endpoint is skipped");
    assert_eq!(c.attempts(), 0, "a disabled member is skipped");
}

#[tokio::test]
async fn round_robin_alternates_endpoints() {
    let echo = start_echo().await;
    let a = start_worker(Mode::Bridge, 204).await;
    let b = start_worker(Mode::Bridge, 204).await;
    let cfg = config(
        vec![
            endpoint("ep_a", &a, vec![Capability::Tunnel]),
            endpoint("ep_b", &b, vec![Capability::Tunnel]),
        ],
        vec![pool("pool_a", Strategy::RoundRobin, &["ep_a", "ep_b"])],
        vec![binding(&["pool_a"], false)],
    );
    let proxy = start_proxy(&cfg).await;

    for _ in 0..2 {
        let (mut tunnel, status) = connect(proxy, echo.addr).await;
        assert_eq!(status, 200);
        exchange_ping(&mut tunnel).await;
    }
    assert_eq!(a.attempts(), 1, "the first CONNECT hit A");
    assert_eq!(b.attempts(), 1, "the second CONNECT hit B");
}

#[tokio::test]
async fn sticky_keeps_the_target_on_one_endpoint() {
    let echo = start_echo().await;
    let a = start_worker(Mode::Bridge, 204).await;
    let b = start_worker(Mode::Bridge, 204).await;
    let cfg = config(
        vec![
            endpoint("ep_a", &a, vec![Capability::Tunnel]),
            endpoint("ep_b", &b, vec![Capability::Tunnel]),
        ],
        vec![pool("pool_a", Strategy::Sticky, &["ep_a", "ep_b"])],
        vec![binding(&["pool_a"], false)],
    );
    let proxy = start_proxy(&cfg).await;

    for _ in 0..2 {
        let (mut tunnel, status) = connect(proxy, echo.addr).await;
        assert_eq!(status, 200);
        exchange_ping(&mut tunnel).await;
    }
    let used = [a.attempts(), b.attempts()];
    assert_eq!(used.iter().sum::<usize>(), 2, "two tunnels were opened");
    assert!(
        used.contains(&0),
        "the same target stayed on one endpoint: {used:?}"
    );
}

/// Waits without a sleep: the condition is an observable state, and yielding
/// lets the proxy, worker and tunnel tasks make progress.
async fn wait_until_yielded(what: &str, mut ready: impl FnMut() -> bool) {
    timeout(WAIT, async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

#[tokio::test]
async fn connect_upgrade_failure_ends_the_attempt_and_releases_the_endpoint() {
    let echo = start_echo().await;
    let worker = start_worker(Mode::Bridge, 204).await;
    let mut endpoint = endpoint("ep_a", &worker, vec![Capability::Tunnel]);
    endpoint.max_concurrent = 1;
    let cfg = config(
        vec![endpoint],
        vec![pool("pool_a", Strategy::RoundRobin, &["ep_a"])],
        vec![binding(&["pool_a"], false)],
    );
    let pools = PoolRuntime::from_config(&cfg).expect("configured pools");
    let proxy = start_proxy_with(&cfg, Some(Arc::clone(&pools))).await;
    let stats = pools.stats("ep_a").expect("endpoint stats");

    let mut client = TcpStream::connect(proxy).await.expect("connect to proxy");
    // CONNECT is always upgrade-eligible in hyper, but an HTTP/1.0 request
    // carrying an Upgrade header is parsed without an upgrade extension, so
    // `on_upgrade` resolves to an error after the upstream has opened.
    client
        .write_all(
            format!(
                "CONNECT {} HTTP/1.0\r\nHost: {}\r\nUpgrade: websocket\r\n\r\n",
                echo.addr, echo.addr
            )
            .as_bytes(),
        )
        .await
        .expect("send CONNECT");

    wait_until_yielded("the CONNECT to open its upstream", || worker.tunnels() == 1).await;
    wait_until_yielded("the failed upgrade to release everything", || {
        stats.in_flight() == 0
            && pools.available_permits("ep_a") == Some(1)
            && pools.shared.connections.snapshot().is_empty()
    })
    .await;

    assert_eq!(
        worker.tunnels(),
        1,
        "the upstream opened before the upgrade failed"
    );
    let expected = TrafficSnapshot {
        attempts: 1,
        successes: 1,
        ..TrafficSnapshot::default()
    };
    assert_eq!(stats.traffic().snapshot(), expected);
    assert_eq!(pools.shared.pool_counters("pool_a").snapshot(), expected);
    assert_eq!(pools.shared.overall.snapshot(), expected);
    assert_eq!(pools.shared.direct.snapshot(), TrafficSnapshot::default());

    assert_eq!(read_status(&mut client).await, 200);
    let mut byte = [0];
    let closed = timeout(WAIT, client.read(&mut byte))
        .await
        .expect("the client connection closes after the failed upgrade");
    assert!(
        matches!(closed, Ok(0)) || closed.is_err(),
        "expected a close, got {closed:?}"
    );
}

#[tokio::test]
async fn connect_handoff_observes_latched_shutdown_and_releases_everything() {
    let echo = start_echo().await;
    let worker = start_worker(Mode::Bridge, 204).await;
    let mut endpoint = endpoint("ep_a", &worker, vec![Capability::Tunnel]);
    endpoint.max_concurrent = 1;
    let cfg = config(
        vec![endpoint],
        vec![pool("pool_a", Strategy::RoundRobin, &["ep_a"])],
        vec![binding(&["pool_a"], false)],
    );
    let pools = PoolRuntime::from_config(&cfg).expect("configured pools");
    let (proxy, stop, serve) = start_proxy_with_stop(&cfg, Some(Arc::clone(&pools))).await;
    let stats = pools.stats("ep_a").expect("endpoint stats");

    // The holder owns the endpoint's only permit, so the CONNECT below stays
    // parked inside `open_through_pool`, before the handoff can be spawned.
    let (mut holder, status) = connect(proxy, echo.addr).await;
    assert_eq!(status, 200);
    exchange_ping(&mut holder).await;
    assert_eq!(stats.in_flight(), 1);
    assert_eq!(pools.available_permits("ep_a"), Some(0));

    let mut client = TcpStream::connect(proxy).await.expect("connect to proxy");
    client
        .write_all(
            format!(
                "CONNECT {} HTTP/1.1\r\nHost: {}\r\n\r\n",
                echo.addr, echo.addr
            )
            .as_bytes(),
        )
        .await
        .expect("send CONNECT");
    wait_until_yielded("the CONNECT to wait for the endpoint permit", || {
        pools.shared.connections.snapshot().len() == 2
    })
    .await;
    let waiting = pools
        .shared
        .connections
        .snapshot()
        .into_iter()
        .find(|row| row.state == "connecting")
        .expect("the waiting CONNECT is registered");
    assert_eq!(waiting.target, echo.addr.to_string());

    // The holder's copy selects on the same watch: its client only sees EOF
    // after shutdown has been latched, which is the receipt that the waiting
    // CONNECT's handoff will observe an already-latched watch.
    stop.send(()).expect("serve shutdown receiver");
    let mut byte = [0u8; 1];
    let closed = timeout(WAIT, holder.read(&mut byte))
        .await
        .expect("the holder closes on shutdown")
        .expect("holder read");
    assert_eq!(closed, 0, "holder EOF");

    // The released permit lets the waiting CONNECT open its upstream and
    // spawn the handoff, which must take the pre-upgrade early return.
    wait_until_yielded("the latched handoff to release everything", || {
        stats.in_flight() == 0
            && pools.available_permits("ep_a") == Some(1)
            && pools.shared.connections.snapshot().is_empty()
    })
    .await;
    timeout(WAIT, serve)
        .await
        .expect("serve drains after shutdown")
        .expect("serve task")
        .expect("serve result");

    assert_eq!(
        worker.tunnels(),
        2,
        "the upstream opened before the handoff"
    );
    let expected = TrafficSnapshot {
        attempts: 2,
        successes: 2,
        upload_bytes: 4,
        download_bytes: 4,
        ..TrafficSnapshot::default()
    };
    assert_eq!(stats.traffic().snapshot(), expected);
    assert_eq!(pools.shared.pool_counters("pool_a").snapshot(), expected);
    assert_eq!(pools.shared.overall.snapshot(), expected);

    // The 200 was written and the upgraded client was dropped by the handoff.
    assert_eq!(read_status(&mut client).await, 200);
    let mut byte = [0u8; 1];
    let closed = timeout(WAIT, client.read(&mut byte))
        .await
        .expect("the client connection closes after the handoff returns");
    assert!(
        matches!(closed, Ok(0)) || closed.is_err(),
        "expected a close, got {closed:?}"
    );
}

#[tokio::test]
async fn m2_relay_config_still_works() {
    let echo = start_echo().await;
    let worker = start_worker(Mode::Bridge, 204).await;
    let cfg = Config {
        relay: RelayConfig {
            enabled: true,
            url: format!("ws://{}", worker.addr),
            token: TOKEN.into(),
            timeout_ms: 2000,
            ..RelayConfig::default()
        },
        ..Config::default()
    };
    let proxy = start_proxy(&cfg).await;

    let (mut tunnel, status) = connect(proxy, echo.addr).await;
    assert_eq!(status, 200, "the M2 relay path still tunnels");
    exchange_ping(&mut tunnel).await;
    assert_eq!(worker.attempts(), 1);
}
