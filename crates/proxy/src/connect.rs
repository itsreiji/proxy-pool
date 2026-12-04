use std::{convert::Infallible, time::Duration};

use http_body_util::{BodyExt, Empty};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
};
use hyper_util::rt::TokioIo;
use proxy_pool_transport::{Error as TunnelError, WsTunnel};
use tokio::{
    io::{AsyncRead, AsyncWrite, copy_bidirectional},
    net::TcpStream,
};

use crate::server::{ProxyBody, ProxyState, text_response};

/// Anything a CONNECT tunnel can be copied to: a direct TCP stream or a relay
/// tunnel. A blanket impl covers every `AsyncRead + AsyncWrite` stream.
pub trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T> AsyncReadWrite for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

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
    // The relay handshake has its own budget; the smaller of the two caps the
    // whole CONNECT setup so neither timeout can be exceeded.
    let timeout_ms = if state.relay.enabled {
        state.cfg.connect_timeout_ms.min(state.relay.timeout_ms)
    } else {
        state.cfg.connect_timeout_ms
    };
    let connect_timeout = Duration::from_millis(timeout_ms);

    let upstream: Box<dyn AsyncReadWrite> = if state.relay.enabled {
        tracing::debug!(%host, port, transport = "relay", "CONNECT");
        match tokio::time::timeout(connect_timeout, WsTunnel::open(&state.relay, &host, port)).await
        {
            Ok(Ok(tunnel)) => Box::new(tunnel),
            Ok(Err(error)) => {
                let timed_out = matches!(error, TunnelError::Timeout);
                tracing::debug!(%host, port, %error, "CONNECT relay failed");
                return if timed_out {
                    text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n")
                } else {
                    text_response(StatusCode::BAD_GATEWAY, "bad gateway\n")
                };
            }
            Err(_) => {
                tracing::debug!(%host, port, "CONNECT relay timed out");
                return text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n");
            }
        }
    } else {
        tracing::debug!(%host, port, transport = "direct", "CONNECT");
        match tokio::time::timeout(connect_timeout, TcpStream::connect((host.as_str(), port))).await
        {
            Ok(Ok(stream)) => Box::new(stream),
            Ok(Err(error)) => {
                tracing::debug!(%host, port, %error, "CONNECT upstream failed");
                return text_response(StatusCode::BAD_GATEWAY, "bad gateway\n");
            }
            Err(_) => {
                tracing::debug!(%host, port, "CONNECT upstream timed out");
                return text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n");
            }
        }
    };

    let on_upgrade = hyper::upgrade::on(req);
    let mut shutdown = state.shutdown.subscribe();
    tokio::spawn(async move {
        let upgraded = match on_upgrade.await {
            Ok(upgraded) => upgraded,
            Err(error) => {
                tracing::debug!(%error, "CONNECT upgrade failed");
                return;
            }
        };
        let mut client = TokioIo::new(upgraded);
        let mut upstream = upstream;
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
/// IPv6 literals must be bracketed (`[::1]:443`). The host must be non-empty
/// and free of whitespace or `/`, and the port must be in `1..=65535`.
pub fn parse_authority(authority: &str) -> Option<(String, u16)> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, rest) = rest.split_once(']')?;
        (host, rest.strip_prefix(':')?)
    } else {
        if authority.contains(['[', ']']) {
            return None;
        }
        let (host, port) = authority.rsplit_once(':')?;
        if host.contains(':') {
            return None;
        }
        (host, port)
    };

    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c == '/') {
        return None;
    }
    let port: u16 = port.parse().ok()?;
    if port == 0 {
        return None;
    }
    Some((host.to_string(), port))
}

fn infallible(never: Infallible) -> hyper::Error {
    match never {}
}

#[cfg(test)]
mod tests {
    use super::parse_authority;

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
            assert_eq!(parse_authority(authority), None, "{authority}");
        }
    }
}
