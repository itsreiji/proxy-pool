use tokio_tungstenite::tungstenite;

/// Errors from opening or driving a relay tunnel.
///
/// Messages never contain relay credentials: only the endpoint host, protocol
/// versions and worker error codes are reported.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid relay url")]
    InvalidUrl,
    #[error("websocket error: {0}")]
    WebSocket(#[from] tungstenite::Error),
    #[error("relay handshake failed: {0}")]
    Handshake(String),
    #[error("relay protocol version mismatch: client speaks {client}, worker says {worker}")]
    VersionMismatch { client: u32, worker: String },
    #[error("relay rejected the target: {0}")]
    TargetRejected(String),
    #[error("relay timed out")]
    Timeout,
    #[error("invalid relay handshake reply: {0}")]
    Json(#[from] serde_json::Error),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}
