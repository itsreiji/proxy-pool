use tokio_tungstenite::tungstenite;

/// Errors from opening or driving a relay tunnel.
///
/// Messages never contain relay credentials or Worker-supplied text: only the
/// client protocol version and fixed error categories are reported.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid relay url")]
    InvalidUrl,
    #[error("websocket error: {0}")]
    WebSocket(#[from] tungstenite::Error),
    #[error("relay handshake failed: {0}")]
    Handshake(String),
    #[error("relay protocol version mismatch: client speaks {client}")]
    VersionMismatch { client: u32, worker: String },
    #[error("relay rejected the target")]
    TargetRejected(String),
    #[error("relay timed out")]
    Timeout,
    #[error("invalid relay handshake reply")]
    Json(#[from] serde_json::Error),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::Error;

    #[test]
    fn worker_details_never_appear_in_display_errors() {
        let marker = "worker-detail-marker";
        let target = Error::TargetRejected(marker.into()).to_string();
        let version = Error::VersionMismatch {
            client: 1,
            worker: marker.into(),
        }
        .to_string();
        let malformed = serde_json::from_str::<bool>(&format!("\"{marker}\""))
            .expect_err("a string is not a boolean");
        let json = Error::Json(malformed).to_string();

        assert!(!target.contains(marker), "target rejection is generic");
        assert!(!version.contains(marker), "version mismatch is generic");
        assert!(
            version.contains('1'),
            "the client protocol version remains useful"
        );
        assert!(!json.contains(marker), "malformed reply is generic");
        assert!(
            json.contains("invalid relay handshake reply"),
            "malformed reply keeps its category"
        );
    }
}
