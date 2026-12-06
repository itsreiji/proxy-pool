use std::{io, net::SocketAddr, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use proxy_pool_core::{
    auth::hash_password,
    config::{
        BindingConfig, Capability, Config, EndpointAuth, EndpointConfig, PoolConfig, PoolMember,
        ProxyConfig,
    },
    stats::TrafficSnapshot,
};
use proxy_pool_proxy::{
    observe::ConnectionRegistry,
    pool::{PoolRuntime, SharedRuntime},
    server::ProxyServer,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tokio_tungstenite::tungstenite::Message;

const WAIT: Duration = Duration::from_secs(5);

fn socks5_config(password: Option<&str>) -> Config {
    Config {
        proxy: ProxyConfig {
            bind: ([127, 0, 0, 1], 0).into(),
            http: false,
            socks5: true,
            password_hash: password.map(|password| hash_password(password).expect("fixture hash")),
            ..ProxyConfig::default()
        },
        ..Config::default()
    }
}

struct Proxy {
    addr: SocketAddr,
    shared: SharedRuntime,
    pools: Option<Arc<PoolRuntime>>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<io::Result<()>>,
}

impl Proxy {
    fn start(config: Config) -> Self {
        let shared = SharedRuntime::from_config(&config);
        Self::with_shared(config, shared)
    }

    fn with_shared(config: Config, shared: SharedRuntime) -> Self {
        let pools = PoolRuntime::from_config_with_runtime(&config, &shared);
        let server = ProxyServer::bind_with_shared(
            config.proxy,
            config.relay,
            pools.clone(),
            shared.clone(),
        )
        .expect("local proxy bind");
        let addr = server.local_addr();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.serve(async {
            let _ = stopped.await;
        }));
        Self {
            addr,
            shared,
            pools,
            stop: Some(stop),
            task,
        }
    }

    async fn client(&self) -> TcpStream {
        TcpStream::connect(self.addr)
            .await
            .expect("local proxy client")
    }

    async fn stop(&mut self) {
        self.stop
            .take()
            .expect("running proxy")
            .send(())
            .expect("shutdown receiver");
        timeout(WAIT, &mut self.task)
            .await
            .expect("bounded shutdown")
            .expect("proxy task")
            .expect("proxy shutdown");
        wait_until(|| self.shared.connections.snapshot().is_empty()).await;
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    timeout(WAIT, async {
        while !condition() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fixture state deadline");
}

async fn read<const N: usize>(stream: &mut TcpStream) -> [u8; N] {
    let mut bytes = [0; N];
    timeout(WAIT, stream.read_exact(&mut bytes))
        .await
        .expect("protocol response deadline")
        .expect("protocol response");
    bytes
}

async fn method(stream: &mut TcpStream, methods: &[u8]) -> [u8; 2] {
    let mut greeting = vec![5, u8::try_from(methods.len()).unwrap()];
    greeting.extend_from_slice(methods);
    stream.write_all(&greeting).await.expect("greeting write");
    read(stream).await
}

async fn no_auth(proxy: &Proxy) -> TcpStream {
    let mut stream = proxy.client().await;
    assert_eq!(method(&mut stream, &[0]).await, [5, 0]);
    stream
}

async fn auth(stream: &mut TcpStream, user: &[u8], password: &[u8]) -> [u8; 2] {
    let mut frame = vec![1, u8::try_from(user.len()).unwrap()];
    frame.extend_from_slice(user);
    frame.push(u8::try_from(password.len()).unwrap());
    frame.extend_from_slice(password);
    stream
        .write_all(&frame)
        .await
        .expect("authentication write");
    read(stream).await
}

fn request(target: SocketAddr) -> Vec<u8> {
    let mut frame = vec![5, 1, 0];
    match target.ip() {
        std::net::IpAddr::V4(ip) => {
            frame.push(1);
            frame.extend_from_slice(&ip.octets());
        }
        std::net::IpAddr::V6(ip) => {
            frame.push(4);
            frame.extend_from_slice(&ip.octets());
        }
    }
    frame.extend_from_slice(&target.port().to_be_bytes());
    frame
}

fn domain_request(host: &[u8], port: u16) -> Vec<u8> {
    let mut frame = vec![5, 1, 0, 3, u8::try_from(host.len()).unwrap()];
    frame.extend_from_slice(host);
    frame.extend_from_slice(&port.to_be_bytes());
    frame
}

async fn reply(stream: &mut TcpStream, status: u8) {
    assert_eq!(
        read::<10>(stream).await,
        [5, status, 0, 1, 0, 0, 0, 0, 0, 0]
    );
}

async fn closed(stream: &mut TcpStream) {
    let mut byte = [0];
    let result = timeout(WAIT, stream.read(&mut byte))
        .await
        .expect("bounded close");
    assert!(
        matches!(result, Ok(0))
            || result.is_err_and(|error| matches!(
                error.kind(),
                io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
            )),
        "connection must close without more protocol data"
    );
}

async fn ping(stream: &mut TcpStream) {
    stream.write_all(b"ping").await.expect("tunnel write");
    assert_eq!(&read::<4>(stream).await, b"ping");
}

async fn echo(ip: &str) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind((ip, 0)).await.expect("local echo bind");
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (mut stream, _) = accepted.expect("echo accept");
                    clients.spawn(async move {
                        let (mut read, mut write) = stream.split();
                        let _ = tokio::io::copy(&mut read, &mut write).await;
                    });
                }
                _ = clients.join_next(), if !clients.is_empty() => {}
            }
        }
    });
    (addr, task)
}

struct Opening {
    host: String,
    port: u16,
    answer: oneshot::Sender<bool>,
}

struct Worker {
    addr: SocketAddr,
    openings: mpsc::Receiver<Opening>,
    task: JoinHandle<()>,
}

impl Worker {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (sent, openings) = mpsc::channel(16);
        let task = tokio::spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (mut stream, _) = accepted.unwrap();
                        let sent = sent.clone();
                        clients.spawn(async move {
                            let mut first = [0; 4];
                            loop {
                                match stream.peek(&mut first).await {
                                    Ok(0) | Err(_) => return,
                                    Ok(4) => break,
                                    _ => tokio::task::yield_now().await,
                                }
                            }
                            if &first == b"HEAD" {
                                let mut head = Vec::new();
                                while !head.ends_with(b"\r\n\r\n") && head.len() < 8192 {
                                    let Ok(byte) = stream.read_u8().await else { return; };
                                    head.push(byte);
                                }
                                let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").await;
                                return;
                            }
                            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else { return; };
                            let Some(Ok(Message::Binary(bytes))) = ws.next().await else { return; };
                            let handshake: serde_json::Value = serde_json::from_slice(&bytes).expect("fixture handshake shape");
                            let host = handshake["host"].as_str().expect("fixture host").to_owned();
                            let port = u16::try_from(handshake["port"].as_u64().expect("fixture port")).unwrap();
                            let (answer, answered) = oneshot::channel();
                            if sent.send(Opening { host, port, answer }).await.is_err() { return; }
                            if !answered.await.unwrap_or(false) {
                                let _ = ws.send(Message::text(r#"{"ok":false,"error":"target"}"#)).await;
                                return;
                            }
                            if ws.send(Message::text(r#"{"ok":true}"#)).await.is_err() { return; }
                            while let Some(Ok(message)) = ws.next().await {
                                match message {
                                    Message::Binary(bytes) => if ws.send(Message::Binary(bytes)).await.is_err() { break; },
                                    Message::Close(_) => break,
                                    _ => {}
                                }
                            }
                        });
                    }
                    _ = clients.join_next(), if !clients.is_empty() => {}
                }
            }
        });
        Self {
            addr,
            openings,
            task,
        }
    }

    async fn opening(&mut self) -> Opening {
        timeout(WAIT, self.openings.recv())
            .await
            .expect("Worker request deadline")
            .expect("Worker request")
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn pooled(workers: &[&Worker]) -> Config {
    let mut config = socks5_config(None);
    config.endpoints = workers
        .iter()
        .enumerate()
        .map(|(index, worker)| EndpointConfig {
            id: format!("ep_{index}"),
            endpoint: format!("http://{}", worker.addr),
            capabilities: vec![Capability::Tunnel],
            auth: EndpointAuth::Token {
                token: ["local", "socks", "fixture"].join("-"),
            },
            max_concurrent: 2,
            timeout_ms: 3000,
            health_interval_s: 3600,
            ..EndpointConfig::default()
        })
        .collect();
    config.pools = vec![PoolConfig {
        id: "pool_socks".into(),
        members: config
            .endpoints
            .iter()
            .map(|endpoint| PoolMember {
                endpoint: endpoint.id.clone(),
                ..PoolMember::default()
            })
            .collect(),
        ..PoolConfig::default()
    }];
    config.bindings = vec![
        BindingConfig {
            client: "http".into(),
            pool_ids: vec![],
            allow_legacy_fallback: true,
        },
        BindingConfig {
            client: "socks5".into(),
            pool_ids: vec!["pool_socks".into()],
            allow_legacy_fallback: false,
        },
    ];
    config
}

#[tokio::test]
async fn connect_tunnels_bytes_with_no_auth() {
    let (target, echo) = echo("127.0.0.1").await;
    let mut proxy = Proxy::start(socks5_config(None));
    let mut stream = no_auth(&proxy).await;
    // Pipelined payload must survive request parsing byte-for-byte.
    let mut frame = request(target);
    frame.extend_from_slice(b"ping");
    stream.write_all(&frame).await.unwrap();
    reply(&mut stream, 0).await;
    assert_eq!(&read::<4>(&mut stream).await, b"ping");
    ping(&mut stream).await;
    let rows = proxy.shared.connections.snapshot();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].up_bytes, rows[0].down_bytes), (8, 8));
    assert_eq!(proxy.shared.overall.snapshot().upload_bytes, 0);
    proxy.stop().await;
    let expected = TrafficSnapshot {
        attempts: 1,
        successes: 1,
        upload_bytes: 8,
        download_bytes: 8,
        ..TrafficSnapshot::default()
    };
    assert_eq!(proxy.shared.overall.snapshot(), expected);
    assert_eq!(proxy.shared.direct.snapshot(), expected);
    closed(&mut stream).await;
    echo.abort();
}

#[tokio::test]
async fn ipv6_connect_and_half_close_keep_the_reverse_direction_open() {
    let listener = TcpListener::bind(("::1", 0))
        .await
        .expect("local IPv6 bind");
    let target = listener.local_addr().unwrap();
    let upstream = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut payload = Vec::new();
        stream.read_to_end(&mut payload).await.unwrap();
        assert_eq!(&payload, b"ping");
        stream.write_all(b"finished").await.unwrap();
    });
    let mut proxy = Proxy::start(socks5_config(None));
    let mut stream = no_auth(&proxy).await;
    stream.write_all(&request(target)).await.unwrap();
    reply(&mut stream, 0).await;
    stream.write_all(b"ping").await.unwrap();
    stream.shutdown().await.unwrap();
    assert_eq!(&read::<8>(&mut stream).await, b"finished");
    closed(&mut stream).await;
    timeout(WAIT, upstream).await.unwrap().unwrap();
    proxy.stop().await;
    let expected = TrafficSnapshot {
        attempts: 1,
        successes: 1,
        upload_bytes: 4,
        download_bytes: 8,
        ..TrafficSnapshot::default()
    };
    assert_eq!(proxy.shared.overall.snapshot(), expected);
    assert_eq!(proxy.shared.direct.snapshot(), expected);
}

#[tokio::test]
async fn method_selection_never_downgrades_configured_auth() {
    for configured in [false, true] {
        let config = socks5_config(configured.then_some("fixture-password"));
        let mut proxy = Proxy::start(config);
        for (methods, expected) in [
            (vec![0], if configured { 255 } else { 0 }),
            (vec![2], if configured { 2 } else { 255 }),
            (vec![0, 2], if configured { 2 } else { 0 }),
            (vec![2, 0], if configured { 2 } else { 0 }),
            (vec![1], 255),
            (vec![], 255),
        ] {
            let mut stream = proxy.client().await;
            assert_eq!(method(&mut stream, &methods).await, [5, expected]);
            if expected == 255 {
                closed(&mut stream).await;
            }
        }
        proxy.stop().await;
    }
}

#[tokio::test]
async fn rfc1929_checks_both_credentials_and_accepts_only_the_matching_pair() {
    let (target, echo) = echo("127.0.0.1").await;
    let mut proxy = Proxy::start(socks5_config(Some("fixture-password")));
    for (user, password, accepted) in [
        (b"proxy".as_slice(), b"fixture-password".as_slice(), true),
        (b"proxy".as_slice(), b"incorrect".as_slice(), false),
        (b"other".as_slice(), b"fixture-password".as_slice(), false),
        (b"other".as_slice(), b"incorrect".as_slice(), false),
        (b"proxy".as_slice(), &[255][..], false),
    ] {
        let mut stream = proxy.client().await;
        assert_eq!(method(&mut stream, &[0, 2]).await, [5, 2]);
        assert!(
            auth(&mut stream, user, password).await == [1, u8::from(!accepted)],
            "authentication status must match the fixture outcome"
        );
        if accepted {
            stream.write_all(&request(target)).await.unwrap();
            reply(&mut stream, 0).await;
            ping(&mut stream).await;
        } else {
            closed(&mut stream).await;
        }
    }
    proxy.stop().await;
    echo.abort();
}

#[tokio::test]
async fn malformed_auth_fields_and_invalid_hash_fail_closed() {
    let config = socks5_config(Some("fixture-password"));
    let mut proxy = Proxy::start(config.clone());
    for frame in [vec![2, 1, b'x', 1, b'y'], vec![1, 0], vec![1, 1, b'x', 0]] {
        let mut stream = proxy.client().await;
        assert_eq!(method(&mut stream, &[2]).await, [5, 2]);
        stream
            .write_all(&frame)
            .await
            .expect("malformed fixture write");
        assert!(
            read::<2>(&mut stream).await == [1, 1],
            "malformed authentication is refused"
        );
        closed(&mut stream).await;
    }
    proxy.stop().await;
    let mut config = config;
    config.proxy.password_hash = Some("invalid-fixture-hash".into());
    let mut proxy = Proxy::start(config);
    let mut stream = proxy.client().await;
    assert_eq!(method(&mut stream, &[0, 2]).await, [5, 2]);
    assert!(
        auth(&mut stream, b"proxy", b"fixture-password").await == [1, 1],
        "invalid configuration cannot authorize a client"
    );
    closed(&mut stream).await;
    proxy.stop().await;
}

#[tokio::test]
async fn bind_and_udp_and_unknown_commands_are_refused() {
    let mut proxy = Proxy::start(socks5_config(None));
    for command in [2, 3, 255] {
        let mut stream = no_auth(&proxy).await;
        stream.write_all(&[5, command, 0, 1]).await.unwrap();
        reply(&mut stream, 7).await;
        closed(&mut stream).await;
    }
    assert!(proxy.shared.connections.snapshot().is_empty());
    assert_eq!(proxy.shared.overall.snapshot(), TrafficSnapshot::default());
    proxy.stop().await;
}

#[tokio::test]
async fn malformed_requests_have_safe_bounded_replies_without_dispatch() {
    let mut proxy = Proxy::start(socks5_config(None));
    let mut cases = vec![
        (vec![4, 1, 0, 1], 1),
        (vec![5, 1, 1, 1], 1),
        (vec![5, 1, 0, 255], 8),
        (domain_request(b"", 443), 1),
        (request(([127, 0, 0, 1], 0).into()), 1),
    ];
    for host in [
        b"bad host".as_slice(),
        b"bad/host",
        b"a@b",
        b"a:443",
        b"a\0b",
        &[255],
    ] {
        cases.push((domain_request(host, 443), 1));
    }
    for (frame, status) in cases {
        let mut stream = no_auth(&proxy).await;
        stream
            .write_all(&frame)
            .await
            .expect("request fixture write");
        reply(&mut stream, status).await;
        closed(&mut stream).await;
    }
    assert!(proxy.shared.connections.snapshot().is_empty());
    assert_eq!(proxy.shared.overall.snapshot(), TrafficSnapshot::default());
    proxy.stop().await;
}

#[tokio::test]
async fn eof_at_every_handshake_frame_boundary_closes_without_dispatch() {
    let mut proxy = Proxy::start(socks5_config(None));
    let greeting = [5, 2, 0, 2];
    let frames = [
        request(([127, 0, 0, 1], 443).into()),
        request("[::1]:443".parse().unwrap()),
        domain_request(b"Example.invalid", 443),
    ];
    for prefix in 0..greeting.len() {
        let mut stream = proxy.client().await;
        stream.write_all(&greeting[..prefix]).await.unwrap();
        stream.shutdown().await.unwrap();
        let mut response = Vec::new();
        let result = timeout(WAIT, stream.read_to_end(&mut response))
            .await
            .expect("greeting EOF is bounded");
        assert!(
            result.is_ok()
                || result.is_err_and(|error| error.kind() == io::ErrorKind::ConnectionReset)
        );
        assert!(response.len() <= 2, "only a greeting reply may be emitted");
    }
    for frame in frames {
        for prefix in 0..frame.len() {
            let mut stream = no_auth(&proxy).await;
            stream.write_all(&frame[..prefix]).await.unwrap();
            stream.shutdown().await.unwrap();
            let mut response = Vec::new();
            timeout(WAIT, stream.read_to_end(&mut response))
                .await
                .expect("request EOF is bounded")
                .expect("request EOF close");
            assert!(
                response.is_empty() || response == [5, 1, 0, 1, 0, 0, 0, 0, 0, 0],
                "truncation emits no untrusted data"
            );
        }
    }
    assert_eq!(proxy.shared.overall.snapshot(), TrafficSnapshot::default());
    proxy.stop().await;
    let mut proxy = Proxy::start(socks5_config(Some("fixture-password")));
    let frame = [1, 3, b'a', b'b', b'c', 3, b'd', b'e', b'f'];
    for prefix in 0..frame.len() {
        let mut stream = proxy.client().await;
        assert_eq!(method(&mut stream, &[2]).await, [5, 2]);
        stream
            .write_all(&frame[..prefix])
            .await
            .expect("partial authentication write");
        stream.shutdown().await.unwrap();
        let mut response = Vec::new();
        timeout(WAIT, stream.read_to_end(&mut response))
            .await
            .expect("authentication EOF is bounded")
            .expect("authentication EOF close");
        assert!(
            response.is_empty() || response == [1, 1],
            "truncated authentication emits no credential data"
        );
    }
    proxy.stop().await;
}

#[tokio::test]
async fn domains_reach_the_worker_unchanged_with_one_connecting_then_active_row() {
    let mut worker = Worker::start().await;
    let mut proxy = Proxy::start(pooled(&[&worker]));
    let mut stream = no_auth(&proxy).await;
    assert!(proxy.shared.connections.snapshot().is_empty());
    stream
        .write_all(&domain_request(b"MiXeD.Example.invalid.", 443))
        .await
        .unwrap();
    let opening = worker.opening().await;
    assert_eq!(opening.host, "MiXeD.Example.invalid.");
    assert_eq!(opening.port, 443);
    let rows = proxy.shared.connections.snapshot();
    assert_eq!(rows.len(), 1);
    let id = rows[0].id;
    assert_eq!(rows[0].listener, "socks5");
    assert_eq!(rows[0].client, stream.local_addr().unwrap().to_string());
    assert_eq!(rows[0].target, "MiXeD.Example.invalid.:443");
    assert_eq!(rows[0].state, "connecting");
    assert!(rows[0].pool.is_none() && rows[0].endpoint.is_none());
    opening.answer.send(true).unwrap();
    reply(&mut stream, 0).await;
    wait_until(|| {
        proxy
            .shared
            .connections
            .snapshot()
            .first()
            .is_some_and(|row| row.state == "active")
    })
    .await;
    let rows = proxy.shared.connections.snapshot();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, id);
    assert_eq!(rows[0].pool.as_deref(), Some("pool_socks"));
    assert_eq!(rows[0].endpoint.as_deref(), Some("ep_0"));
    ping(&mut stream).await;
    proxy.stop().await;
    closed(&mut stream).await;
}

#[tokio::test]
async fn route_failures_never_fall_back_to_a_reachable_direct_target() {
    let target = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    for bound in [false, true] {
        let mut config = pooled(&[]);
        if !bound {
            config.bindings.retain(|binding| binding.client != "socks5");
        }
        let mut proxy = Proxy::start(config);
        let mut stream = no_auth(&proxy).await;
        stream
            .write_all(&request(target.local_addr().unwrap()))
            .await
            .unwrap();
        reply(&mut stream, 1).await;
        closed(&mut stream).await;
        assert!(
            timeout(Duration::from_millis(30), target.accept())
                .await
                .is_err(),
            "fail-closed routing never dials the direct target"
        );
        assert_eq!(proxy.shared.overall.snapshot(), TrafficSnapshot::default());
        proxy.stop().await;
    }
}

#[tokio::test]
async fn setup_timeout_maps_to_ttl_expired_and_cleans_the_pending_row() {
    let mut worker = Worker::start().await;
    let mut config = pooled(&[&worker]);
    config.proxy.connect_timeout_ms = 200;
    let mut proxy = Proxy::start(config);
    let mut stream = no_auth(&proxy).await;
    stream
        .write_all(&domain_request(b"local.invalid", 443))
        .await
        .unwrap();
    let _unanswered = worker.opening().await;
    reply(&mut stream, 6).await;
    closed(&mut stream).await;
    wait_until(|| proxy.shared.connections.snapshot().is_empty()).await;
    assert_eq!(
        proxy
            .pools
            .as_ref()
            .unwrap()
            .stats("ep_0")
            .unwrap()
            .in_flight(),
        0
    );
    assert_eq!(proxy.shared.overall.snapshot().failures, 1);
    proxy.stop().await;
}

#[tokio::test]
async fn shared_opener_retries_without_replacing_the_dispatch_row() {
    let mut first = Worker::start().await;
    let mut second = Worker::start().await;
    let mut proxy = Proxy::start(pooled(&[&first, &second]));
    let mut stream = no_auth(&proxy).await;
    stream
        .write_all(&domain_request(b"local.invalid", 443))
        .await
        .unwrap();
    let opening = first.opening().await;
    let id = proxy.shared.connections.snapshot()[0].id;
    opening.answer.send(false).unwrap();
    let opening = second.opening().await;
    assert_eq!(proxy.shared.connections.snapshot().len(), 1);
    assert_eq!(proxy.shared.connections.snapshot()[0].id, id);
    assert_eq!(proxy.shared.connections.snapshot()[0].state, "connecting");
    opening.answer.send(true).unwrap();
    reply(&mut stream, 0).await;
    ping(&mut stream).await;
    let rows = proxy.shared.connections.snapshot();
    assert_eq!((rows[0].up_bytes, rows[0].down_bytes), (4, 4));
    assert_eq!(
        proxy.shared.connections.snapshot()[0].endpoint.as_deref(),
        Some("ep_1")
    );
    let traffic = proxy.shared.overall.snapshot();
    assert_eq!(
        (traffic.attempts, traffic.failures, traffic.successes),
        (2, 1, 1)
    );
    proxy.stop().await;
    let expected = TrafficSnapshot {
        attempts: 2,
        failures: 1,
        successes: 1,
        upload_bytes: 4,
        download_bytes: 4,
        ..TrafficSnapshot::default()
    };
    assert_eq!(proxy.shared.overall.snapshot(), expected);
    assert_eq!(
        proxy.shared.pool_counters("pool_socks").snapshot(),
        expected
    );
    assert_eq!(proxy.shared.direct.snapshot(), TrafficSnapshot::default());
    assert_eq!(
        proxy.shared.stats.get("ep_0").unwrap().traffic().snapshot(),
        TrafficSnapshot {
            attempts: 1,
            failures: 1,
            ..TrafficSnapshot::default()
        }
    );
    assert_eq!(
        proxy.shared.stats.get("ep_1").unwrap().traffic().snapshot(),
        TrafficSnapshot {
            attempts: 1,
            successes: 1,
            upload_bytes: 4,
            download_bytes: 4,
            ..TrafficSnapshot::default()
        }
    );
}

#[tokio::test]
async fn listener_admission_spans_handshake_setup_and_reply_but_not_detached_copy() {
    let mut worker = Worker::start().await;
    let mut config = pooled(&[&worker]);
    config.proxy.max_connections = 1;
    let mut proxy = Proxy::start(config);
    let mut first = no_auth(&proxy).await;
    let mut next = proxy.client().await;
    next.write_all(&[5, 1, 0]).await.unwrap();
    assert!(
        timeout(Duration::from_millis(30), next.read_u8())
            .await
            .is_err(),
        "an unfinished handshake retains admission"
    );
    first
        .write_all(&domain_request(b"local.invalid", 443))
        .await
        .unwrap();
    let opening = worker.opening().await;
    assert!(
        timeout(Duration::from_millis(30), next.read_u8())
            .await
            .is_err(),
        "pending setup retains admission"
    );
    opening.answer.send(true).unwrap();
    reply(&mut first, 0).await;
    assert_eq!(read::<2>(&mut next).await, [5, 0]);
    ping(&mut first).await;
    next.write_all(&domain_request(b"local.invalid", 443))
        .await
        .unwrap();
    worker.opening().await.answer.send(true).unwrap();
    reply(&mut next, 0).await;
    let stats = proxy.pools.as_ref().unwrap().stats("ep_0").unwrap();
    assert_eq!(
        stats.in_flight(),
        2,
        "both detached owners retain their attempts"
    );
    drop(first);
    wait_until(|| proxy.shared.connections.snapshot().len() == 1).await;
    assert_eq!(
        stats.in_flight(),
        1,
        "ending one tunnel must not double-end another attempt"
    );
    ping(&mut next).await;
    proxy.stop().await;
    closed(&mut next).await;
    assert_eq!(stats.in_flight(), 0);
}

#[tokio::test]
async fn endpoint_permit_lives_until_the_detached_owner_is_dropped() {
    let mut worker = Worker::start().await;
    let mut config = pooled(&[&worker]);
    config.endpoints[0].max_concurrent = 1;
    config.proxy.connect_timeout_ms = 200;
    let mut proxy = Proxy::start(config);
    let mut first = no_auth(&proxy).await;
    first
        .write_all(&domain_request(b"local.invalid", 443))
        .await
        .unwrap();
    worker.opening().await.answer.send(true).unwrap();
    reply(&mut first, 0).await;
    let mut blocked = no_auth(&proxy).await;
    blocked
        .write_all(&domain_request(b"local.invalid", 443))
        .await
        .unwrap();
    reply(&mut blocked, 6).await;
    assert_eq!(
        proxy.shared.overall.snapshot().attempts,
        1,
        "permit timeout does not begin an attempt"
    );
    drop(first);
    wait_until(|| proxy.shared.connections.snapshot().is_empty()).await;
    let mut next = no_auth(&proxy).await;
    next.write_all(&domain_request(b"local.invalid", 443))
        .await
        .unwrap();
    worker.opening().await.answer.send(true).unwrap();
    reply(&mut next, 0).await;
    ping(&mut next).await;
    proxy.stop().await;
}

#[tokio::test]
async fn shutdown_cancels_pending_handshake_and_upstream_setup() {
    let mut worker = Worker::start().await;
    let mut proxy = Proxy::start(pooled(&[&worker]));
    let mut handshake = proxy.client().await;
    handshake.write_all(&[5]).await.unwrap();
    let mut setup = no_auth(&proxy).await;
    setup
        .write_all(&domain_request(b"local.invalid", 443))
        .await
        .unwrap();
    let _unanswered = worker.opening().await;
    let stats = proxy.pools.as_ref().unwrap().stats("ep_0").unwrap();
    assert_eq!(stats.in_flight(), 1);
    proxy.stop().await;
    closed(&mut handshake).await;
    closed(&mut setup).await;
    assert_eq!(stats.in_flight(), 0);
}

#[tokio::test]
async fn stalled_handshake_stages_timeout_and_release_listener_admission() {
    let mut config = socks5_config(None);
    config.proxy.max_connections = 1;
    config.proxy.connect_timeout_ms = 120;
    let mut proxy = Proxy::start(config);
    for stage in [0, 1, 2] {
        let mut stalled = proxy.client().await;
        match stage {
            0 => stalled.write_all(&[5]).await.unwrap(),
            1 => stalled.write_all(&[5, 2, 0]).await.unwrap(),
            _ => {
                assert_eq!(method(&mut stalled, &[0]).await, [5, 0]);
                stalled.write_all(&[5, 1, 0, 3, 10, b'a']).await.unwrap();
            }
        }
        closed(&mut stalled).await;
        let mut next = no_auth(&proxy).await;
        next.shutdown().await.unwrap();
    }
    proxy.stop().await;
    let mut config = socks5_config(Some("fixture-password"));
    config.proxy.connect_timeout_ms = 120;
    let mut proxy = Proxy::start(config);
    let mut stream = proxy.client().await;
    assert_eq!(method(&mut stream, &[2]).await, [5, 2]);
    stream.write_all(&[1, 5, b'p']).await.unwrap();
    closed(&mut stream).await;
    proxy.stop().await;
}

#[tokio::test]
async fn registry_capacity_never_blocks_a_valid_tunnel() {
    let (target, echo) = echo("127.0.0.1").await;
    let config = socks5_config(None);
    let mut shared = SharedRuntime::from_config(&config);
    shared.connections = Arc::new(ConnectionRegistry::new(0));
    let mut proxy = Proxy::with_shared(config, shared);
    let mut stream = no_auth(&proxy).await;
    stream.write_all(&request(target)).await.unwrap();
    reply(&mut stream, 0).await;
    ping(&mut stream).await;
    assert_eq!(proxy.shared.connections.dropped(), 1);
    assert_eq!(proxy.shared.overall.snapshot().successes, 1);
    proxy.stop().await;
    let expected = TrafficSnapshot {
        attempts: 1,
        successes: 1,
        upload_bytes: 4,
        download_bytes: 4,
        ..TrafficSnapshot::default()
    };
    assert_eq!(proxy.shared.overall.snapshot(), expected);
    assert_eq!(proxy.shared.direct.snapshot(), expected);
    closed(&mut stream).await;
    echo.abort();
}

async fn http_head(stream: &mut TcpStream) -> Vec<u8> {
    timeout(WAIT, async {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
            assert!(head.len() < 8192);
        }
        head
    })
    .await
    .expect("HTTP response deadline")
}

#[tokio::test]
async fn http_dispatch_keeps_one_connecting_row_across_failover() {
    let mut first = Worker::start().await;
    let mut second = Worker::start().await;
    let mut config = pooled(&[&first, &second]);
    config.proxy.http = true;
    config.bindings[0].pool_ids = vec!["pool_socks".into()];
    config.bindings[0].allow_legacy_fallback = false;
    let mut proxy = Proxy::start(config);
    let mut stream = proxy.client().await;
    stream
        .write_all(b"CONNECT local.invalid:443 HTTP/1.1\r\nHost: local.invalid:443\r\n\r\n")
        .await
        .unwrap();
    let opening = first.opening().await;
    let rows = proxy.shared.connections.snapshot();
    assert_eq!(rows.len(), 1);
    let id = rows[0].id;
    assert_eq!(rows[0].state, "connecting");
    assert_eq!(rows[0].listener, "http");
    assert_eq!(rows[0].client, stream.local_addr().unwrap().to_string());
    assert_eq!(rows[0].target, "local.invalid:443");
    assert!(rows[0].pool.is_none() && rows[0].endpoint.is_none());
    opening.answer.send(false).unwrap();
    let opening = second.opening().await;
    let rows = proxy.shared.connections.snapshot();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, id);
    assert_eq!(rows[0].state, "connecting");
    assert_eq!((rows[0].up_bytes, rows[0].down_bytes), (0, 0));
    opening.answer.send(true).unwrap();
    assert!(http_head(&mut stream).await.starts_with(b"HTTP/1.1 200"));
    ping(&mut stream).await;
    let rows = proxy.shared.connections.snapshot();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, id);
    assert_eq!(rows[0].state, "active");
    assert_eq!(rows[0].endpoint.as_deref(), Some("ep_1"));
    assert_eq!((rows[0].up_bytes, rows[0].down_bytes), (4, 4));
    drop(stream);
    wait_until(|| proxy.shared.connections.snapshot().is_empty()).await;
    assert_eq!(proxy.shared.overall.snapshot().upload_bytes, 4);
    assert_eq!(proxy.shared.overall.snapshot().download_bytes, 4);
    proxy.stop().await;
}

#[tokio::test]
async fn failed_http_pool_setup_drops_its_connecting_row() {
    let mut worker = Worker::start().await;
    let mut config = pooled(&[&worker]);
    config.endpoints[0].max_retries = 0;
    config.proxy.http = true;
    config.bindings[0].pool_ids = vec!["pool_socks".into()];
    config.bindings[0].allow_legacy_fallback = false;
    let mut proxy = Proxy::start(config);
    let mut stream = proxy.client().await;
    stream
        .write_all(b"CONNECT local.invalid:443 HTTP/1.1\r\nHost: local.invalid:443\r\n\r\n")
        .await
        .unwrap();
    let opening = worker.opening().await;
    assert_eq!(proxy.shared.connections.snapshot().len(), 1);
    opening.answer.send(false).unwrap();
    assert!(http_head(&mut stream).await.starts_with(b"HTTP/1.1 502"));
    assert!(proxy.shared.connections.snapshot().is_empty());
    let expected = TrafficSnapshot {
        attempts: 1,
        failures: 1,
        ..TrafficSnapshot::default()
    };
    assert_eq!(proxy.shared.overall.snapshot(), expected);
    assert_eq!(
        proxy.shared.pool_counters("pool_socks").snapshot(),
        expected
    );
    assert_eq!(proxy.shared.stats.get("ep_0").unwrap().in_flight(), 0);
    drop(stream);
    proxy.stop().await;
}

#[tokio::test]
async fn copy_errors_finalize_partial_payload_for_http_and_socks5() {
    for socks in [false, true] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let mut config = socks5_config(None);
        config.proxy.http = true;
        config.relay.enabled = true;
        config.relay.url = format!("http://{}", listener.local_addr().unwrap());
        config.relay.token = ["local", "error", "fixture"].join("-");
        let (fail, failed) = oneshot::channel();
        let worker = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            assert!(matches!(ws.next().await, Some(Ok(Message::Binary(_)))));
            ws.send(Message::text(r#"{"ok":true}"#)).await.unwrap();
            assert!(
                matches!(ws.next().await, Some(Ok(Message::Binary(bytes))) if bytes.as_ref() == b"hello")
            );
            ws.send(Message::binary(b"download!".as_slice()))
                .await
                .unwrap();
            failed.await.unwrap();
            // A reserved opcode makes the upstream read fail after the acknowledged payload.
            ws.get_mut().write_all(&[0x83, 0x00]).await.unwrap();
        });
        let mut proxy = Proxy::start(config);
        let mut stream = if socks {
            no_auth(&proxy).await
        } else {
            proxy.client().await
        };
        if socks {
            stream
                .write_all(&domain_request(b"local.invalid", 443))
                .await
                .unwrap();
            reply(&mut stream, 0).await;
        } else {
            stream
                .write_all(b"CONNECT local.invalid:443 HTTP/1.1\r\nHost: local.invalid:443\r\n\r\n")
                .await
                .unwrap();
            assert!(http_head(&mut stream).await.starts_with(b"HTTP/1.1 200"));
        }
        stream.write_all(b"hello").await.unwrap();
        assert_eq!(&read::<9>(&mut stream).await, b"download!");
        fail.send(()).unwrap();
        closed(&mut stream).await;
        wait_until(|| proxy.shared.connections.snapshot().is_empty()).await;
        let expected = TrafficSnapshot {
            attempts: 1,
            successes: 1,
            upload_bytes: 5,
            download_bytes: 9,
            ..TrafficSnapshot::default()
        };
        assert_eq!(proxy.shared.overall.snapshot(), expected);
        assert_eq!(proxy.shared.direct.snapshot(), expected);
        timeout(WAIT, worker).await.unwrap().unwrap();
        proxy.stop().await;
    }
}

#[test]
fn dropping_runtime_finalizes_a_partial_socks5_tunnel() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (proxy, _stream) = runtime.block_on(async {
        let (target, _echo) = echo("127.0.0.1").await;
        let proxy = Proxy::start(socks5_config(None));
        let mut stream = no_auth(&proxy).await;
        stream.write_all(&request(target)).await.unwrap();
        reply(&mut stream, 0).await;
        ping(&mut stream).await;
        (proxy, stream)
    });
    drop(runtime);
    let expected = TrafficSnapshot {
        attempts: 1,
        successes: 1,
        upload_bytes: 4,
        download_bytes: 4,
        ..TrafficSnapshot::default()
    };
    assert_eq!(proxy.shared.overall.snapshot(), expected);
    assert_eq!(proxy.shared.direct.snapshot(), expected);
    assert!(proxy.shared.connections.snapshot().is_empty());
}
