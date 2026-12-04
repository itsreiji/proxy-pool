use std::{
    collections::VecDeque,
    fmt, io,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{
        Bytes, Message, client::IntoClientRequest, error::Error as WsError,
        protocol::WebSocketConfig,
    },
};
use tracing::debug;
use url::Url;

use crate::error::Error;

/// Protocol version this client speaks; the Worker replies with its own.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum size of the worker's handshake reply, and of binary frames buffered
/// before it.
const MAX_HANDSHAKE_BYTES: usize = 4096;

/// Maximum payload accepted by one [`AsyncWrite::poll_write`] call, so a write
/// never grows the frame buffer without bound.
const MAX_FRAME: usize = 64 * 1024;

/// Minimal relay connection settings.
///
/// Placeholder until `proxy-pool-core` grows its `RelayConfig` (M2 Task 4);
/// [`WsTunnel::open`] takes this type for now and Task 4 adapts it to core's
/// config.
#[derive(Clone, Default)]
pub struct RelayEndpoint {
    /// Worker endpoint, e.g. `https://magpie-relay-1.example.workers.dev`.
    pub url: String,
    /// Relay token sent as `x-relay-auth`.
    pub token: String,
    /// Basic auth username, used when no token is set.
    pub username: String,
    /// Basic auth password, used when no token is set.
    pub password: String,
    /// Connect and handshake timeout in milliseconds.
    pub timeout_ms: u64,
}

impl fmt::Debug for RelayEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayEndpoint")
            .field("url", &self.url)
            .field("token", &"<redacted>")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

/// Normalize a relay endpoint into the tunnel WebSocket URL.
///
/// `http` becomes `ws` and `https` becomes `wss`; `/tunnel` is appended when the
/// path is empty or `/`. Credentials, queries and fragments are rejected.
pub fn tunnel_url(endpoint: &str) -> Result<Url, Error> {
    let mut url = Url::parse(endpoint).map_err(|_| Error::InvalidUrl)?;
    let scheme = url.scheme().to_owned();
    let normalized = match scheme.as_str() {
        "https" => "wss",
        "http" => "ws",
        "wss" | "ws" => scheme.as_str(),
        _ => return Err(Error::InvalidUrl),
    };
    if normalized != scheme.as_str() {
        url.set_scheme(normalized).map_err(|_| Error::InvalidUrl)?;
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(Error::InvalidUrl);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::InvalidUrl);
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(Error::InvalidUrl);
    }
    if url.path().is_empty() || url.path() == "/" {
        url.set_path("/tunnel");
    }
    Ok(url)
}

/// Opens tunnels to a relay Worker.
pub struct WsTunnel;

impl WsTunnel {
    /// Open a tunnel to `host:port` through the relay at `cfg`.
    ///
    /// Sends the versioned handshake and returns once the worker accepted the
    /// target. The connection and the handshake share `cfg.timeout_ms`.
    pub async fn open(cfg: &RelayEndpoint, host: &str, port: u16) -> Result<Tunnel, Error> {
        let url = tunnel_url(&cfg.url)?;
        let duration = Duration::from_millis(cfg.timeout_ms.max(1));

        let uri: http::Uri = url.as_str().parse().map_err(|_| Error::InvalidUrl)?;
        let mut request = uri.into_client_request()?;
        if !cfg.token.is_empty() {
            let value = http::HeaderValue::from_str(&cfg.token)
                .map_err(|_| Error::Handshake("relay token is not a valid header value".into()))?;
            request.headers_mut().insert("x-relay-auth", value);
        } else if !cfg.username.is_empty() || !cfg.password.is_empty() {
            let encoded = BASE64.encode(format!("{}:{}", cfg.username, cfg.password));
            let value = http::HeaderValue::from_str(&format!("Basic {encoded}")).map_err(|_| {
                Error::Handshake("relay credentials are not a valid header value".into())
            })?;
            request.headers_mut().insert("Proxy-Authorization", value);
        }

        let (mut ws, _response) = match timeout(
            duration,
            connect_async_with_config(request, Some(ws_config()), false),
        )
        .await
        {
            Err(_) => return Err(Error::Timeout),
            Ok(Err(err)) => return Err(Error::WebSocket(err)),
            Ok(Ok(pair)) => pair,
        };

        let payload = serde_json::json!({
            "version": PROTOCOL_VERSION,
            "host": host,
            "port": port,
            "nonce": nonce(),
        })
        .to_string();
        let pending = match timeout(duration, handshake(&mut ws, payload)).await {
            Err(_) => return Err(Error::Timeout),
            Ok(result) => result?,
        };

        Ok(Tunnel::new(ws, pending))
    }
}

/// Bounded WebSocket settings: the frame buffer cannot grow past one frame,
/// and a stuck writer is capped at 1 MiB instead of the unbounded default.
fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .write_buffer_size(MAX_FRAME)
        .max_write_buffer_size(1024 * 1024)
        .max_message_size(Some(16 * 1024 * 1024))
        .max_frame_size(Some(16 * 1024 * 1024))
}

/// Hex nonce built from the wall clock, unique enough to correlate a handshake
/// with the worker logs.
fn nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}")
}

#[derive(serde::Deserialize)]
struct HandshakeReply {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    detail: Option<String>,
}

async fn handshake(
    ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
    payload: String,
) -> Result<VecDeque<Bytes>, Error> {
    ws.send(Message::Binary(payload.into())).await?;

    let mut pending = VecDeque::new();
    let mut pending_bytes = 0usize;
    loop {
        let Some(message) = ws.next().await else {
            return Err(Error::Handshake(
                "worker closed the connection during handshake".into(),
            ));
        };
        match message? {
            Message::Text(text) => {
                if text.len() > MAX_HANDSHAKE_BYTES {
                    return Err(Error::Handshake(
                        "handshake reply exceeds 4096 bytes".into(),
                    ));
                }
                return parse_reply(text.as_str(), pending);
            }
            Message::Binary(bytes) => {
                pending_bytes += bytes.len();
                if pending_bytes > MAX_HANDSHAKE_BYTES {
                    return Err(Error::Handshake("handshake exceeds 4096 bytes".into()));
                }
                pending.push_back(bytes);
            }
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            Message::Close(_) => {
                return Err(Error::Handshake(
                    "worker closed the connection during handshake".into(),
                ));
            }
        }
    }
}

fn parse_reply(text: &str, pending: VecDeque<Bytes>) -> Result<VecDeque<Bytes>, Error> {
    let reply: HandshakeReply = serde_json::from_str(text)?;
    if reply.ok {
        return Ok(pending);
    }
    let code = reply.error.unwrap_or_else(|| "unknown".to_string());
    match code.as_str() {
        "version" => Err(Error::VersionMismatch {
            client: PROTOCOL_VERSION,
            worker: reply.detail.unwrap_or_else(|| "unknown".to_string()),
        }),
        "target" => Err(Error::TargetRejected(
            reply.detail.unwrap_or_else(|| code.clone()),
        )),
        _ => Err(Error::Handshake(format!(
            "worker refused the tunnel: {code}"
        ))),
    }
}

/// A tunnel carrying raw bytes over a WebSocket.
///
/// Reads return the remainder of the current binary frame, so a frame is never
/// fully buffered before it is handed to the caller. Writes become one binary
/// frame each, capped at [`MAX_FRAME`] bytes per call.
pub struct Tunnel<S = MaybeTlsStream<TcpStream>> {
    inner: WebSocketStream<S>,
    read_buf: Vec<u8>,
    read_offset: usize,
    pending: VecDeque<Bytes>,
    write_buf: Vec<u8>,
    shutdown: bool,
}

impl<S> Tunnel<S> {
    fn new(inner: WebSocketStream<S>, pending: VecDeque<Bytes>) -> Self {
        Self {
            inner,
            read_buf: Vec::new(),
            read_offset: 0,
            pending,
            write_buf: Vec::new(),
            shutdown: false,
        }
    }
}

impl<S> AsyncRead for Tunnel<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.read_offset < this.read_buf.len() {
                let remaining = &this.read_buf[this.read_offset..];
                let take = remaining.len().min(buf.remaining());
                if take == 0 {
                    return Poll::Ready(Ok(()));
                }
                buf.put_slice(&remaining[..take]);
                this.read_offset += take;
                if this.read_offset == this.read_buf.len() {
                    this.read_buf.clear();
                    this.read_offset = 0;
                }
                return Poll::Ready(Ok(()));
            }

            if let Some(bytes) = this.pending.pop_front() {
                if bytes.is_empty() {
                    continue;
                }
                this.read_buf = bytes.to_vec();
                this.read_offset = 0;
                continue;
            }

            match Pin::new(&mut this.inner).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Ready(Some(Ok(message))) => match message {
                    Message::Binary(bytes) => {
                        if bytes.is_empty() {
                            continue;
                        }
                        this.read_buf = bytes.to_vec();
                        this.read_offset = 0;
                    }
                    // Control frames are reserved after the handshake; a text
                    // frame is a protocol error, not tunnel data.
                    Message::Text(text) => {
                        debug!(
                            bytes = text.len(),
                            "ignoring text frame on an established tunnel"
                        );
                    }
                    // tungstenite queues the pong reply while reading a ping.
                    Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
                    Message::Close(_) => return Poll::Ready(Ok(())),
                },
                Poll::Ready(Some(Err(err))) => match err {
                    WsError::ConnectionClosed | WsError::AlreadyClosed => {
                        return Poll::Ready(Ok(()));
                    }
                    other => return Poll::Ready(Err(ws_err_to_io(other))),
                },
            }
        }
    }
}

impl<S> AsyncWrite for Tunnel<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        // A previous call queued a frame but could not flush it; finish that
        // frame instead of accepting more bytes.
        if !this.write_buf.is_empty() {
            match Pin::new(&mut this.inner).poll_flush(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => {
                    this.write_buf.clear();
                    return Poll::Ready(Err(ws_err_to_io(err)));
                }
                Poll::Ready(Ok(())) => {
                    let accepted = this.write_buf.len().min(buf.len());
                    this.write_buf.clear();
                    return Poll::Ready(Ok(accepted));
                }
            }
        }

        let take = buf.len().min(MAX_FRAME);
        match Pin::new(&mut this.inner).poll_ready(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(err)) => return Poll::Ready(Err(ws_err_to_io(err))),
            Poll::Ready(Ok(())) => {}
        }
        if let Err(err) =
            Pin::new(&mut this.inner).start_send(Message::Binary(buf[..take].to_vec().into()))
        {
            return Poll::Ready(Err(ws_err_to_io(err)));
        }
        this.write_buf.extend_from_slice(&buf[..take]);

        match Pin::new(&mut this.inner).poll_flush(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => {
                this.write_buf.clear();
                Poll::Ready(Err(ws_err_to_io(err)))
            }
            Poll::Ready(Ok(())) => {
                this.write_buf.clear();
                Poll::Ready(Ok(take))
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_flush(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(ws_err_to_io(err))),
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.shutdown {
            match Pin::new(&mut this.inner).poll_ready(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(ws_err_to_io(err))),
                Poll::Ready(Ok(())) => {}
            }
            if let Err(err) = Pin::new(&mut this.inner).start_send(Message::Close(None)) {
                return Poll::Ready(Err(ws_err_to_io(err)));
            }
            this.shutdown = true;
        }
        match Pin::new(&mut this.inner).poll_flush(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(ws_err_to_io(err))),
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
        }
    }
}

fn ws_err_to_io(err: WsError) -> io::Error {
    match err {
        WsError::Io(err) => err,
        other => io::Error::other(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::RelayEndpoint;

    #[test]
    fn relay_endpoint_debug_redacts_credentials() {
        let cfg = RelayEndpoint {
            url: "https://relay.example".to_string(),
            token: "test-token-value".to_string(),
            username: "user".to_string(),
            password: "test-password-value".to_string(),
            timeout_ms: 1000,
        };
        let debug = format!("{cfg:?}");
        assert!(
            !debug.contains("test-token-value"),
            "token must not be printed"
        );
        assert!(
            !debug.contains("test-password-value"),
            "password must not be printed"
        );
        assert!(debug.contains("relay.example"), "endpoint stays visible");
    }
}
