//! `run` wiring: the proxy and the web console share one shutdown.
//!
//! `serve` hands back its addresses only when it stops, so a test that talks
//! to a server while it runs must know the port in advance. Ports are reserved
//! by binding `127.0.0.1:0`, never fixed by hand.

use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{Mutex, OnceLock, PoisonError},
    time::Duration,
};

use proxy_pool_cli::{
    Error,
    run::{Serving, serve},
};
use proxy_pool_core::config::{Capability, Config, EndpointAuth, EndpointConfig};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};

const WAIT: Duration = Duration::from_secs(10);

/// Every port handed to a test in this process.
///
/// A released ephemeral port can be handed out again by the OS, so once a test
/// has used one it is never reused: two tests can never share a port.
fn used_ports() -> &'static Mutex<HashSet<u16>> {
    static USED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    USED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Reserves `COUNT` distinct loopback ports by holding every bind until all
/// are taken (the OS never hands one port to two live listeners), then
/// releases them together for the servers to bind.
fn reserve_ports<const COUNT: usize>() -> [SocketAddr; COUNT] {
    let mut held = Vec::with_capacity(COUNT);
    let mut addrs = Vec::with_capacity(COUNT);
    while addrs.len() < COUNT {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let addr = listener.local_addr().expect("the bound address");
        let fresh = used_ports()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(addr.port());
        if fresh {
            addrs.push(addr);
            held.push(listener);
        }
    }
    drop(held);
    std::array::from_fn(|index| addrs[index])
}

fn loopback_addr() -> SocketAddr {
    reserve_ports::<1>()[0]
}

fn loopback_pair() -> (SocketAddr, SocketAddr) {
    let [proxy, web] = reserve_ports::<2>();
    (proxy, web)
}

fn config_with(proxy: SocketAddr, web: SocketAddr) -> Config {
    let mut config = Config::default();
    config.proxy.bind = proxy;
    config.web.bind = web;
    // A fixed dummy secret keeps the web state from ever writing a config
    // file; no test here sends a credential.
    config.web.jwt_secret = Some("ab".repeat(32));
    config
}

fn test_config() -> Config {
    let (proxy, web) = loopback_pair();
    config_with(proxy, web)
}

/// Runs `serve` with a shutdown the test triggers.
async fn start(
    config: Config,
    no_web: bool,
) -> (JoinHandle<Result<Serving, Error>>, oneshot::Sender<()>) {
    let (shutdown, wait) = oneshot::channel();
    let task = tokio::spawn(serve(config, no_web, async move {
        let _ = wait.await;
    }));
    (task, shutdown)
}

/// One HTTP/1.1 exchange; the connection closes after the response.
async fn exchange(addr: SocketAddr, request: &str) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(request.as_bytes()).await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    Ok(response)
}

/// Retries until the server on `addr` answers `request`.
async fn wait_for(addr: SocketAddr, request: &str) -> String {
    timeout(WAIT, async {
        loop {
            match exchange(addr, request).await {
                Ok(response) if !response.is_empty() => return response,
                _ => sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for a response on {addr}"))
}

async fn get(addr: SocketAddr, path: &str) -> String {
    wait_for(
        addr,
        &format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    )
    .await
}

/// A one-shot upstream that answers every request with `200 ok`.
async fn upstream() -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("an upstream listener");
    let addr = listener.local_addr().expect("the upstream address");
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = [0u8; 1024];
                let _ = stream.read(&mut buffer).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            });
        }
    });
    (addr, task)
}

#[tokio::test]
async fn serve_starts_the_web_server_by_default() {
    let config = test_config();
    let web = config.web.bind;
    let (task, shutdown) = start(config, false).await;

    let response = get(web, "/healthz").await;
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "unexpected response: {response}"
    );
    assert!(
        response.contains(r#""status":"ok""#),
        "unexpected response: {response}"
    );

    shutdown.send(()).expect("serve still listens");
    let serving = task
        .await
        .expect("the serve task joins")
        .expect("serve succeeds");
    assert_eq!(
        serving.web,
        Some(web),
        "the web server bound its configured address"
    );
}

#[tokio::test]
async fn no_web_skips_the_web_server() {
    let config = test_config();
    let proxy = config.proxy.bind;
    let web = config.web.bind;
    let (upstream, _upstream_task) = upstream().await;
    let (task, shutdown) = start(config, true).await;

    let response = wait_for(
        proxy,
        &format!(
            "GET http://{upstream}/ HTTP/1.1\r\nHost: {upstream}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "the proxy forwards: {response}"
    );
    assert!(
        TcpStream::connect(web).await.is_err(),
        "nothing binds the web address with --no-web"
    );

    shutdown.send(()).expect("serve still listens");
    let serving = task
        .await
        .expect("the serve task joins")
        .expect("serve succeeds");
    assert_eq!(serving.web, None, "no web server address is reported");
    assert_eq!(serving.proxy, proxy);
}

#[tokio::test]
async fn web_bind_is_respected() {
    let mut config = test_config();
    let web = loopback_addr();
    config.web.bind = web;
    let (task, shutdown) = start(config, false).await;

    let response = get(web, "/healthz").await;
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "unexpected response: {response}"
    );

    shutdown.send(()).expect("serve still listens");
    let serving = task
        .await
        .expect("the serve task joins")
        .expect("serve succeeds");
    assert_eq!(
        serving.web,
        Some(web),
        "the configured port is the one used"
    );
}

#[tokio::test]
async fn ephemeral_web_bind_reports_the_resolved_port() {
    let (proxy, _) = loopback_pair();
    let config = config_with(proxy, "127.0.0.1:0".parse().expect("an address"));
    let (task, shutdown) = start(config, false).await;

    // A live request cannot reach a port-0 server (its address is unknown
    // until bound), so the resolved address is asserted from `Serving` once
    // serve returns: it is the listener's local_addr, read at bind time.
    shutdown.send(()).expect("serve still listens");
    let serving = task
        .await
        .expect("the serve task joins")
        .expect("serve succeeds");
    let web = serving.web.expect("the web server is on");
    assert!(web.ip().is_loopback());
    assert_ne!(web.port(), 0, "the ephemeral port is resolved");
}

#[tokio::test]
async fn web_console_reports_endpoint_health_without_pools() {
    let mut config = test_config();
    // Nothing listens on this reserved port, so the probe fails and the
    // endpoint becomes dead; `unknown` would mean no monitor ran.
    let endpoint = EndpointConfig {
        id: "ep_0123456789abcdef".into(),
        name: "unreachable".into(),
        endpoint: format!("https://{}", loopback_addr()),
        capabilities: vec![Capability::Tunnel],
        auth: EndpointAuth::Token {
            token: "test-token".into(),
        },
        health_interval_s: 1,
        timeout_ms: 1000,
        ..EndpointConfig::default()
    };
    config.endpoints = vec![endpoint];
    assert!(
        config.pools.is_empty(),
        "the monitor must not depend on pools"
    );
    let web = config.web.bind;
    let (task, shutdown) = start(config, false).await;

    let response = timeout(WAIT, async {
        loop {
            let response = get(web, "/api/overview").await;
            if response.contains(r#""health":"dead""#) {
                return response;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the monitor probed the endpoint");
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "unexpected response: {response}"
    );

    shutdown.send(()).expect("serve still listens");
    let _ = task
        .await
        .expect("the serve task joins")
        .expect("serve succeeds");
}
