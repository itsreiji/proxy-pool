//! A minimal HTTP health probe for relay endpoints.
//!
//! Sends `HEAD /health` and reads only the status line, over plain TCP or
//! rustls. The whole exchange is bounded by the caller's timeout and by a fixed
//! response-head limit.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use proxy_pool_core::config::EndpointAuth;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};
use tokio_rustls::{
    TlsConnector,
    rustls::{self, pki_types::ServerName},
};
use url::{Host, Url};

use crate::error::Error;

/// Path appended to the endpoint root.
const HEALTH_PATH: &str = "/health";

/// The most of a response head that is ever buffered.
const MAX_RESPONSE_HEAD: usize = 8 * 1024;

/// Probes `url` (an endpoint root) at `/health` and returns the HTTP status.
///
/// `http` and `https` are accepted; `https` is wrapped with rustls using the
/// ring provider and the bundled webpki roots. The connect, TLS handshake,
/// write and read all share `timeout`.
pub async fn probe_health(url: &str, auth: &EndpointAuth, timeout: Duration) -> Result<u16, Error> {
    let url = Url::parse(url).map_err(|_| Error::InvalidUrl)?;
    let scheme = url.scheme();
    if !matches!(scheme, "http" | "https") {
        return Err(Error::InvalidUrl);
    }
    let port = url.port_or_known_default().ok_or(Error::InvalidUrl)?;
    let (host_header, target) = match url.host().ok_or(Error::InvalidUrl)? {
        Host::Ipv4(addr) => (addr.to_string(), Target::Ip(IpAddr::V4(addr))),
        Host::Ipv6(addr) => (format!("[{addr}]"), Target::Ip(IpAddr::V6(addr))),
        Host::Domain(domain) => (domain.to_string(), Target::Domain(domain)),
    };
    let host_header = if url.port().is_some() {
        format!("{host_header}:{port}")
    } else {
        host_header
    };

    // Accept either the endpoint root or an already complete probe URL.
    let mut path = url.path().trim_end_matches('/').to_string();
    if !path.ends_with(HEALTH_PATH) {
        path.push_str(HEALTH_PATH);
    }
    let request = request_head(&path, &host_header, auth)?;

    // Build the TLS side before connecting, so a missing crypto provider can
    // never depend on whether the endpoint happens to be reachable.
    let tls = if scheme == "https" {
        Some((tls_connector()?, server_name(&target)?))
    } else {
        None
    };

    tokio::time::timeout(timeout, async move {
        let stream = match target {
            Target::Ip(addr) => TcpStream::connect(SocketAddr::new(addr, port)).await?,
            Target::Domain(domain) => TcpStream::connect((domain, port)).await?,
        };
        stream.set_nodelay(true)?;
        match tls {
            Some((connector, server_name)) => {
                let stream = connector.connect(server_name, stream).await?;
                exchange(stream, &request).await
            }
            None => exchange(stream, &request).await,
        }
    })
    .await
    .map_err(|_| Error::Timeout)?
}

/// What the URL host resolves to: a literal address or a name to look up.
#[derive(Clone, Copy)]
enum Target<'a> {
    Ip(IpAddr),
    Domain(&'a str),
}

fn request_head(path: &str, host: &str, auth: &EndpointAuth) -> Result<String, Error> {
    let mut request = format!("HEAD {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    match auth {
        EndpointAuth::Token { token } => {
            // Rejects control characters, so the token cannot split the request.
            http::HeaderValue::from_str(token)
                .map_err(|_| Error::Handshake("relay token is not a valid header value".into()))?;
            request.push_str(&format!("x-relay-auth: {token}\r\n"));
        }
        EndpointAuth::Basic { user, pass } => {
            // Base64 output is always header-safe.
            let encoded = BASE64.encode(format!("{user}:{pass}"));
            request.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
        }
    }
    request.push_str("\r\n");
    Ok(request)
}

// The workspace pins rustls to the ring provider. The deprecation only notes
// that ring has no post-quantum algorithms; an explicit provider is still the
// supported way to avoid depending on a process-wide default.
#[allow(deprecated)]
fn tls_connector() -> Result<TlsConnector, Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| Error::Handshake("TLS configuration failed".into()))?
        .with_root_certificates(root_store())
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

fn root_store() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots
}

fn server_name(target: &Target<'_>) -> Result<ServerName<'static>, Error> {
    match target {
        Target::Ip(addr) => Ok(ServerName::IpAddress((*addr).into())),
        Target::Domain(domain) => {
            ServerName::try_from(domain.to_string()).map_err(|_| Error::InvalidUrl)
        }
    }
}

async fn exchange<S>(mut stream: S, request: &str) -> Result<u16, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;

    let mut head = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = head.windows(4).position(|window| window == b"\r\n\r\n") {
            return parse_status(&head[..end]);
        }
        if head.len() >= MAX_RESPONSE_HEAD {
            return Err(Error::Handshake(
                "health response head exceeds 8192 bytes".into(),
            ));
        }
        let limit = (MAX_RESPONSE_HEAD - head.len()).min(chunk.len());
        let read = stream.read(&mut chunk[..limit]).await?;
        if read == 0 {
            return Err(Error::Handshake(
                "health response ended before its head".into(),
            ));
        }
        head.extend_from_slice(&chunk[..read]);
    }
}

fn parse_status(head: &[u8]) -> Result<u16, Error> {
    let line_end = head
        .windows(2)
        .position(|window| window == b"\r\n")
        .unwrap_or(head.len());
    let line = std::str::from_utf8(&head[..line_end])
        .map_err(|_| Error::Handshake("health status line is not UTF-8".into()))?;
    let mut parts = line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    // Exactly HTTP/1.<digit>: "HTTP/1.1x" or "HTTP/2" are not accepted.
    let valid_version = version.len() == 8
        && version.starts_with("HTTP/1.")
        && version.as_bytes()[7].is_ascii_digit();
    if !valid_version {
        return Err(Error::Handshake("health response is not HTTP/1.x".into()));
    }
    let code = parts
        .next()
        .ok_or_else(|| Error::Handshake("health response has no status code".into()))?;
    if code.len() != 3 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Error::Handshake(
            "health response status code is invalid".into(),
        ));
    }
    code.parse::<u16>()
        .map_err(|_| Error::Handshake("health response status code is invalid".into()))
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        time::{Duration, Instant},
    };

    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use proxy_pool_core::config::EndpointAuth;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
        time::timeout,
    };

    use super::probe_health;
    use crate::Error;

    const WAIT: Duration = Duration::from_secs(5);

    fn token() -> EndpointAuth {
        EndpointAuth::Token {
            token: "probe-token".into(),
        }
    }

    struct TestServer {
        addr: SocketAddr,
        request: oneshot::Receiver<String>,
    }

    /// Serves exactly one connection: records the request head, then writes
    /// `response` and closes.
    async fn serve_once(response: Vec<u8>) -> TestServer {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("server binds");
        let addr = listener.local_addr().expect("server address");
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("server accepts");
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let read = stream.read(&mut chunk).await.expect("server reads");
                if read == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..read]);
                if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
            let _ = stream.write_all(&response).await;
            let _ = stream.flush().await;
            // Hold the socket open until the client is done with the answer.
            let _ = stream.read(&mut chunk).await;
        });
        TestServer { addr, request: rx }
    }

    /// Accepts one connection and never answers.
    async fn serve_silently() -> SocketAddr {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("server binds");
        let addr = listener.local_addr().expect("server address");
        tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.expect("server accepts");
            std::future::pending::<()>().await;
        });
        addr
    }

    async fn captured(server: TestServer) -> String {
        timeout(WAIT, server.request)
            .await
            .expect("request captured")
            .expect("request channel")
    }

    #[tokio::test]
    async fn sends_head_health_with_token_auth() {
        let server = serve_once(b"HTTP/1.1 204 No Content\r\n\r\n".to_vec()).await;
        let addr = server.addr;
        let status = probe_health(&format!("http://{addr}"), &token(), WAIT)
            .await
            .expect("probe succeeds");
        assert_eq!(status, 204);

        let request = captured(server).await;
        assert!(
            request.starts_with("HEAD /health HTTP/1.1\r\n"),
            "request line: {request}"
        );
        let lower = request.to_lowercase();
        assert!(
            lower.contains(&format!("host: {addr}\r\n")),
            "host header: {request}"
        );
        assert!(lower.contains("connection: close"), "request: {request}");
        assert!(
            lower.contains("x-relay-auth: probe-token"),
            "auth header: {request}"
        );
    }

    #[tokio::test]
    async fn sends_basic_auth_when_configured() {
        let server = serve_once(b"HTTP/1.1 204 No Content\r\n\r\n".to_vec()).await;
        let auth = EndpointAuth::Basic {
            user: "relay".into(),
            pass: "secret".into(),
        };
        let status = probe_health(&format!("http://{}", server.addr), &auth, WAIT)
            .await
            .expect("probe succeeds");
        assert_eq!(status, 204);

        let request = captured(server).await;
        let expected = format!(
            "Proxy-Authorization: Basic {}",
            BASE64.encode("relay:secret")
        );
        assert!(request.contains(&expected), "auth header: {request}");
    }

    #[tokio::test]
    async fn a_server_error_is_returned_as_its_status() {
        let server = serve_once(b"HTTP/1.1 500 Internal Server Error\r\n\r\n".to_vec()).await;
        let status = probe_health(&format!("http://{}", server.addr), &token(), WAIT)
            .await
            .expect("a 500 is still an HTTP answer");
        assert_eq!(status, 500);
    }

    #[tokio::test]
    async fn a_url_ending_in_health_is_probed_once() {
        let server = serve_once(b"HTTP/1.1 204 No Content\r\n\r\n".to_vec()).await;
        let addr = server.addr;
        let status = probe_health(&format!("http://{addr}/health"), &token(), WAIT)
            .await
            .expect("probe succeeds");
        assert_eq!(status, 204);

        let request = captured(server).await;
        assert!(
            request.starts_with("HEAD /health HTTP/1.1\r\n"),
            "the path is not appended twice: {request}"
        );
        assert!(
            !request.contains("/health/health"),
            "the path is not appended twice: {request}"
        );
    }

    #[tokio::test]
    async fn a_malformed_status_line_is_an_error() {
        for line in ["HTTP/1.1x 20 OK", "HTTP/1.1 20 OK", "HTTP/2 204 No Content"] {
            let server = serve_once(format!("{line}\r\n\r\n").into_bytes()).await;
            let result = probe_health(&format!("http://{}", server.addr), &token(), WAIT).await;
            assert!(
                matches!(result, Err(Error::Handshake(_))),
                "{line}: unexpected result: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_silent_server_times_out() {
        let addr = serve_silently().await;
        let started = Instant::now();
        let result = probe_health(
            &format!("http://{addr}"),
            &token(),
            Duration::from_millis(100),
        )
        .await;
        assert!(
            matches!(result, Err(Error::Timeout)),
            "unexpected result: {result:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the timeout bounds the whole probe"
        );
    }

    #[tokio::test]
    async fn an_oversized_response_head_is_an_error() {
        let mut response = b"HTTP/1.1 204 No Content\r\nX-Oversized: ".to_vec();
        response.extend(std::iter::repeat_n(b'a', 9000));
        response.extend_from_slice(b"\r\n\r\n");
        let server = serve_once(response).await;

        let result = probe_health(&format!("http://{}", server.addr), &token(), WAIT).await;
        assert!(
            matches!(result, Err(Error::Handshake(_))),
            "unexpected result: {result:?}"
        );
    }

    #[tokio::test]
    async fn https_to_a_closed_port_is_an_io_error() {
        // Reserve a port, then release it so nothing listens there.
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("port reserved");
        let addr = listener.local_addr().expect("reserved address");
        drop(listener);

        let result = probe_health(&format!("https://{addr}"), &token(), WAIT).await;
        assert!(
            matches!(result, Err(Error::Io(_))),
            "unexpected result: {result:?}"
        );
    }
}
