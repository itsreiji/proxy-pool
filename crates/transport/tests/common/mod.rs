use std::net::SocketAddr;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use futures_util::{SinkExt, StreamExt};
use http::Response as HttpResponse;
use proxy_pool_core::config::RelayConfig;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::server::{ErrorResponse, Request, Response},
    },
};

pub const TOKEN: &str = "test-token";

pub type WsStream = WebSocketStream<TcpStream>;

pub enum Behavior {
    /// Reply `{ok:true}` and bridge frames to the TCP target.
    Bridge(SocketAddr),
    /// Reply `{ok:true}`, send one binary frame, then close.
    SendFrame(Vec<u8>),
    /// Reply `{ok:true}`, send a Ping then a binary frame, and report the Pong.
    PingThenBinary,
    /// Reply `{ok:true}`, send a TEXT control frame then a binary frame.
    TextThenBinary,
    /// Reply `{ok:true}` and report the client's Close frame.
    WaitClose,
    /// Reply `{ok:false,error:"version"}`.
    RejectVersion { detail: Option<String> },
    /// Reply `{ok:false,error:"target"}`.
    RejectTarget,
    /// Reply `{ok:false,error:<code>}` with an arbitrary code.
    RejectCode(String),
    /// Reply with a handshake payload whose `ok` field is the given string,
    /// so serde's error echoes it.
    MalformedReply(String),
    /// Complete the upgrade and the handshake read, but never reply.
    Silent,
}

pub struct WorkerConfig {
    pub token: String,
    pub basic: Option<(String, String)>,
    pub behavior: Behavior,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            token: TOKEN.to_string(),
            basic: None,
            behavior: Behavior::Silent,
        }
    }
}

pub struct FakeWorker {
    pub addr: SocketAddr,
    pub handshake: oneshot::Receiver<Value>,
    pub pong: oneshot::Receiver<()>,
    pub close_seen: oneshot::Receiver<()>,
}

pub fn endpoint(addr: SocketAddr, token: &str, timeout_ms: u64) -> RelayConfig {
    RelayConfig {
        url: format!("ws://{addr}"),
        token: token.to_string(),
        timeout_ms,
        ..RelayConfig::default()
    }
}

pub async fn start_worker(cfg: WorkerConfig) -> FakeWorker {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("worker binds");
    let addr = listener.local_addr().expect("worker address");
    let (handshake_tx, handshake_rx) = oneshot::channel();
    let (pong_tx, pong_rx) = oneshot::channel();
    let (close_tx, close_rx) = oneshot::channel();
    let mut pong_tx = Some(pong_tx);
    let mut close_tx = Some(close_tx);

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("worker accepts");
        let expected_token = cfg.token;
        let expected_basic = cfg.basic.map(|(user, password)| {
            format!("Basic {}", BASE64.encode(format!("{user}:{password}")))
        });
        let check_auth =
            move |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
                let headers = request.headers();
                let token_ok = !expected_token.is_empty()
                    && headers
                        .get("x-relay-auth")
                        .and_then(|value| value.to_str().ok())
                        == Some(expected_token.as_str());
                let basic_ok = expected_basic.as_deref().is_some_and(|expected| {
                    headers
                        .get("Proxy-Authorization")
                        .and_then(|value| value.to_str().ok())
                        == Some(expected)
                });
                if token_ok || basic_ok {
                    return Ok(response);
                }
                Err(HttpResponse::builder()
                    .status(401)
                    .header("x-relay-auth", "required")
                    .body(None)
                    .expect("valid auth response"))
            };

        let mut ws = match tokio_tungstenite::accept_hdr_async(stream, check_auth).await {
            Ok(ws) => ws,
            Err(_) => return,
        };

        let handshake = match ws.next().await {
            Some(Ok(Message::Binary(bytes))) => serde_json::from_slice::<Value>(&bytes).ok(),
            _ => None,
        };
        let Some(handshake) = handshake else {
            return;
        };
        let _ = handshake_tx.send(handshake);

        match cfg.behavior {
            Behavior::Bridge(target) => {
                if ws.send(Message::text(r#"{"ok":true}"#)).await.is_ok() {
                    bridge(ws, target).await;
                }
            }
            Behavior::SendFrame(bytes) => {
                if ws.send(Message::text(r#"{"ok":true}"#)).await.is_ok()
                    && ws.send(Message::Binary(bytes.into())).await.is_ok()
                {
                    let _ = ws.close(None).await;
                    drain(ws).await;
                }
            }
            Behavior::PingThenBinary => {
                if ws.send(Message::text(r#"{"ok":true}"#)).await.is_ok()
                    && ws
                        .send(Message::Ping(b"probe".to_vec().into()))
                        .await
                        .is_ok()
                    && ws
                        .send(Message::Binary(b"ok".to_vec().into()))
                        .await
                        .is_ok()
                {
                    while let Some(message) = ws.next().await {
                        if matches!(message, Ok(Message::Pong(_))) {
                            if let Some(tx) = pong_tx.take() {
                                let _ = tx.send(());
                            }
                            break;
                        }
                    }
                    drain(ws).await;
                }
            }
            Behavior::TextThenBinary => {
                if ws.send(Message::text(r#"{"ok":true}"#)).await.is_ok()
                    && ws.send(Message::text("control")).await.is_ok()
                    && ws
                        .send(Message::Binary(b"ok".to_vec().into()))
                        .await
                        .is_ok()
                {
                    let _ = ws.close(None).await;
                    drain(ws).await;
                }
            }
            Behavior::WaitClose => {
                if ws.send(Message::text(r#"{"ok":true}"#)).await.is_ok() {
                    while let Some(message) = ws.next().await {
                        if matches!(message, Ok(Message::Close(_))) {
                            if let Some(tx) = close_tx.take() {
                                let _ = tx.send(());
                            }
                            break;
                        }
                    }
                    drain(ws).await;
                }
            }
            Behavior::RejectVersion { detail } => {
                let reply = match detail {
                    Some(detail) => {
                        serde_json::json!({"ok": false, "error": "version", "detail": detail})
                    }
                    None => serde_json::json!({"ok": false, "error": "version"}),
                };
                if ws.send(Message::text(reply.to_string())).await.is_ok() {
                    drain(ws).await;
                }
            }
            Behavior::RejectTarget => {
                if ws
                    .send(Message::text(r#"{"ok":false,"error":"target"}"#))
                    .await
                    .is_ok()
                {
                    drain(ws).await;
                }
            }
            Behavior::RejectCode(code) => {
                let reply = serde_json::json!({"ok": false, "error": code});
                if ws.send(Message::text(reply.to_string())).await.is_ok() {
                    drain(ws).await;
                }
            }
            Behavior::MalformedReply(value) => {
                let reply = serde_json::json!({ "ok": value });
                if ws.send(Message::text(reply.to_string())).await.is_ok() {
                    drain(ws).await;
                }
            }
            Behavior::Silent => drain(ws).await,
        }
    });

    FakeWorker {
        addr,
        handshake: handshake_rx,
        pong: pong_rx,
        close_seen: close_rx,
    }
}

async fn drain(mut ws: WsStream) {
    while ws.next().await.is_some() {}
}

async fn bridge(ws: WsStream, target: SocketAddr) {
    let Ok(tcp) = TcpStream::connect(target).await else {
        return;
    };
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

pub async fn start_echo() -> SocketAddr {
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
