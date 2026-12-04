//! CONNECT through the relay tunnel, with a self-contained fake Worker.
//!
//! The fake Worker speaks the M2 protocol: it authenticates `x-relay-auth`,
//! parses the versioned handshake, connects to the target it names, replies
//! `{ok:true}` and bridges binary frames to the TCP socket.

use std::{net::SocketAddr, time::Duration};

use futures_util::{SinkExt, StreamExt};
use http::Response as HttpResponse;
use proxy_pool_core::config::{ProxyConfig, RelayConfig};
use proxy_pool_proxy::server::ProxyServer;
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

const TOKEN: &str = "test-token";
const WAIT: Duration = Duration::from_secs(10);

type WsStream = WebSocketStream<TcpStream>;

enum Behavior {
    /// Bridge the tunnel to the host and port named in the handshake.
    Bridge,
    /// Accept the handshake, then refuse the target.
    RejectTarget,
}

fn relay_config(worker: SocketAddr) -> RelayConfig {
    RelayConfig {
        enabled: true,
        url: format!("ws://{worker}"),
        token: TOKEN.to_string(),
        timeout_ms: 2000,
        ..RelayConfig::default()
    }
}

async fn start_worker(behavior: Behavior) -> (SocketAddr, oneshot::Receiver<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("worker binds");
    let addr = listener.local_addr().expect("worker address");
    let (opened_tx, opened_rx) = oneshot::channel();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("worker accepts");
        let check_auth =
            |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
                let authorized = request
                    .headers()
                    .get("x-relay-auth")
                    .and_then(|value| value.to_str().ok())
                    == Some(TOKEN);
                if authorized {
                    return Ok(response);
                }
                Err(HttpResponse::builder()
                    .status(401)
                    .header("x-relay-auth", "required")
                    .body(None)
                    .expect("valid auth response"))
            };
        let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, check_auth).await else {
            return;
        };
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

        match behavior {
            Behavior::Bridge => {
                // Like the real Worker: open the target before accepting, then
                // report it so the test cannot pass without the relay path.
                let Ok(tcp) = TcpStream::connect((host.as_str(), port)).await else {
                    return;
                };
                let _ = opened_tx.send(());
                if ws.send(Message::text(r#"{"ok":true}"#)).await.is_err() {
                    return;
                }
                bridge(ws, tcp).await;
            }
            Behavior::RejectTarget => {
                let _ = ws
                    .send(Message::text(r#"{"ok":false,"error":"target"}"#))
                    .await;
                drain(ws).await;
            }
        }
    });
    (addr, opened_rx)
}

async fn drain(mut ws: WsStream) {
    while ws.next().await.is_some() {}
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

async fn start_echo() -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("echo binds");
    let addr = listener.local_addr().expect("echo address");
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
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
    addr
}

async fn start_proxy(relay: RelayConfig) -> SocketAddr {
    let cfg = ProxyConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ProxyConfig::default()
    };
    let server = ProxyServer::bind_with_relay(cfg, relay).expect("proxy binds");
    let addr = server.local_addr();
    tokio::spawn(async move {
        server
            .serve(std::future::pending())
            .await
            .expect("proxy serves until the test ends");
    });
    addr
}

/// Sends CONNECT and returns the tunnel plus the proxy's status code.
async fn connect(proxy: SocketAddr, target: SocketAddr) -> (TcpStream, u16) {
    let mut client = TcpStream::connect(proxy).await.expect("connect to proxy");
    client
        .write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes())
        .await
        .expect("send CONNECT");
    let status = read_status(&mut client).await;
    (client, status)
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

#[tokio::test]
async fn connect_through_relay_echoes() {
    let echo = start_echo().await;
    let (worker, opened) = start_worker(Behavior::Bridge).await;
    let proxy = start_proxy(relay_config(worker)).await;

    let (mut tunnel, status) = connect(proxy, echo).await;
    assert_eq!(status, 200, "CONNECT should be accepted");
    timeout(WAIT, opened)
        .await
        .expect("worker opened the target")
        .expect("opened signal");
    exchange_ping(&mut tunnel).await;
}

#[tokio::test]
async fn relay_refusal_is_502() {
    let echo = start_echo().await;
    let (worker, _opened) = start_worker(Behavior::RejectTarget).await;
    let proxy = start_proxy(relay_config(worker)).await;

    let (_tunnel, status) = connect(proxy, echo).await;
    assert_eq!(status, 502, "a refused tunnel is a bad gateway");
}

#[tokio::test]
async fn relay_disabled_uses_direct_tcp() {
    let echo = start_echo().await;
    let proxy = start_proxy(RelayConfig::default()).await;

    let (mut tunnel, status) = connect(proxy, echo).await;
    assert_eq!(status, 200, "CONNECT should be accepted");
    exchange_ping(&mut tunnel).await;
}
