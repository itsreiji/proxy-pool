//! One-shot HTTPS HTTP/1 transport for the authenticated fetch relay.

use std::{
    error::Error as StdError,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, Uri};
use http_body_util::BodyExt;
use hyper::body::Body;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use proxy_pool_core::{
    config::{EndpointAuth, EndpointConfig},
    fetch::{FetchTarget, OriginPolicy, relay_url, validate_method},
};
use tokio::{
    net::TcpStream,
    task::{AbortHandle, JoinHandle},
    time::{Instant, sleep_until, timeout_at},
};
use tokio_rustls::{TlsConnector, rustls};
use url::{Host, Url};

use crate::error::Error;

/// Request passed to a fetch relay. The body is moved once and is never buffered
/// or replayed by this transport.
pub struct FetchRequest<B> {
    method: Method,
    target: FetchTarget,
    headers: HeaderMap,
    body: B,
}

impl<B> FetchRequest<B> {
    pub fn new(method: Method, target: FetchTarget, headers: HeaderMap, body: B) -> Self {
        Self {
            method,
            target,
            headers,
            body,
        }
    }
}

/// An HTTP result with the relay's streamed response body.
pub struct FetchResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: DeadlineBody,
}

pub struct DeadlineBody {
    inner: hyper::body::Incoming,
    _deadline: DeadlineGuard,
}

impl Body for DeadlineBody {
    type Data = hyper::body::Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        Pin::new(&mut this.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// Failures before a request can reach the relay may be retried by a caller.
/// Every failure after dispatch begins is terminal, including GET failures.
#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error("fetch request was not dispatched")]
    PreDispatch(#[source] Error),
    #[error("fetch relay exchange failed after dispatch")]
    Terminal(#[source] Error),
    #[error("fetch relay reported a sanitized failure: {0}")]
    RelayFailure(RelayFailure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RelayFailure {
    #[error("relay egress safety is unavailable")]
    SafetyUnavailable,
    #[error("relay could not complete the upstream exchange")]
    Upstream,
    #[error("relay rejected the fetch request")]
    Rejected,
}

impl RelayFailure {
    /// Any reserved relay error class is a relay fault, never an origin
    /// status. Unknown classes are treated as a rejection rather than passed
    /// through.
    fn from_header(value: &[u8]) -> Self {
        match value {
            b"safety-unavailable" => Self::SafetyUnavailable,
            b"upstream" => Self::Upstream,
            _ => Self::Rejected,
        }
    }
}

/// Configured, HTTPS-only relay transport.
pub struct FetchClient {
    endpoint: EndpointConfig,
    timeout: Duration,
    tls: TlsConnector,
}

impl FetchClient {
    pub fn new(endpoint: &EndpointConfig, timeout: Duration) -> Result<Self, Error> {
        Self::with_root_store(endpoint, timeout, default_root_store())
    }

    /// Construct a client with an explicit trust store. This is useful for
    /// private relay PKI; callers must still use an HTTPS endpoint.
    pub fn with_root_store(
        endpoint: &EndpointConfig,
        timeout: Duration,
        roots: rustls::RootCertStore,
    ) -> Result<Self, Error> {
        Ok(Self {
            endpoint: endpoint.clone(),
            timeout,
            tls: tls_connector(roots)?,
        })
    }

    /// Dispatch one request and return as soon as the origin response headers
    /// arrive. The same absolute deadline also covers response-body consumption.
    pub async fn send<B>(&self, request: FetchRequest<B>) -> Result<FetchResponse, SendError>
    where
        B: Body<Data = hyper::body::Bytes> + Send + 'static,
        B::Error: Into<Box<dyn StdError + Send + Sync>>,
    {
        let deadline = Instant::now().checked_add(self.timeout).ok_or_else(|| {
            SendError::PreDispatch(Error::Handshake("relay timeout is out of range".into()))
        })?;
        let FetchRequest {
            method,
            target,
            headers,
            body,
        } = request;
        validate_method(method.as_str(), false).map_err(|_| {
            SendError::PreDispatch(Error::Handshake("unsupported fetch method".into()))
        })?;
        let policy = OriginPolicy::new(&self.endpoint.allowed_origins)
            .map_err(|_| SendError::PreDispatch(Error::InvalidUrl))?;
        if !policy.allows(&target) {
            return Err(SendError::PreDispatch(Error::TargetRejected(
                "destination is not approved".into(),
            )));
        }
        if has_upgrade(&headers) {
            return Err(SendError::PreDispatch(Error::Handshake(
                "protocol upgrades are unsupported".into(),
            )));
        }
        let fetch_url =
            relay_url(&self.endpoint).map_err(|_| SendError::PreDispatch(Error::InvalidUrl))?;
        let relay =
            Url::parse(&fetch_url).map_err(|_| SendError::PreDispatch(Error::InvalidUrl))?;
        let host = relay
            .host()
            .ok_or_else(|| SendError::PreDispatch(Error::InvalidUrl))?;
        let port = relay
            .port_or_known_default()
            .ok_or_else(|| SendError::PreDispatch(Error::InvalidUrl))?;
        let (host_header, server_name) = match &host {
            Host::Domain(name) => (
                name.to_string(),
                rustls::pki_types::ServerName::try_from(name.to_string())
                    .map_err(|_| SendError::PreDispatch(Error::InvalidUrl))?,
            ),
            Host::Ipv4(ip) => (
                ip.to_string(),
                rustls::pki_types::ServerName::IpAddress((*ip).into()),
            ),
            Host::Ipv6(ip) => (
                format!("[{ip}]"),
                rustls::pki_types::ServerName::IpAddress((*ip).into()),
            ),
        };
        let host_header = if relay.port().is_some() {
            format!("{host_header}:{port}")
        } else {
            host_header
        };
        type ReqBody = http_body_util::combinators::UnsyncBoxBody<
            hyper::body::Bytes,
            Box<dyn StdError + Send + Sync>,
        >;
        let uri: Uri = relay
            .path()
            .parse()
            .map_err(|_| SendError::PreDispatch(Error::InvalidUrl))?;
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .body(
                body.map_err(|e| -> Box<dyn StdError + Send + Sync> { e.into() })
                    .boxed_unsync(),
            )
            .map_err(|_| {
                SendError::PreDispatch(Error::Handshake("invalid fetch request".into()))
            })?;
        let request_headers = request.headers_mut();
        strip_controls(request_headers, &headers);
        request_headers.insert(
            http::header::HOST,
            HeaderValue::from_str(&host_header)
                .map_err(|_| SendError::PreDispatch(Error::InvalidUrl))?,
        );
        request_headers.insert(
            "x-relay-target",
            HeaderValue::from_str(target.origin())
                .map_err(|_| SendError::PreDispatch(Error::InvalidUrl))?,
        );
        request_headers.insert(
            "x-relay-path",
            HeaderValue::from_str(target.path())
                .map_err(|_| SendError::PreDispatch(Error::InvalidUrl))?,
        );
        inject_auth(request_headers, &self.endpoint.auth).map_err(SendError::PreDispatch)?;
        let address = match &host {
            Host::Domain(name) => name.to_string(),
            Host::Ipv4(ip) => ip.to_string(),
            Host::Ipv6(ip) => ip.to_string(),
        };
        let stream = timeout_at(deadline, TcpStream::connect((address.as_str(), port)))
            .await
            .map_err(|_| SendError::PreDispatch(Error::Timeout))?
            .map_err(|e| SendError::PreDispatch(Error::Io(e)))?;
        let stream = timeout_at(deadline, self.tls.connect(server_name, stream))
            .await
            .map_err(|_| SendError::PreDispatch(Error::Timeout))?
            .map_err(|_| {
                SendError::PreDispatch(Error::Handshake("relay TLS verification failed".into()))
            })?;

        let (mut sender, connection) = timeout_at(
            deadline,
            http1::handshake::<_, ReqBody>(TokioIo::new(stream)),
        )
        .await
        .map_err(|_| SendError::PreDispatch(Error::Timeout))?
        .map_err(|_| SendError::PreDispatch(Error::Handshake("relay HTTP setup failed".into())))?;
        // The connection task is aborted by this guard on every exit path,
        // including cancellation of this future, so a dropped exchange never
        // leaves a detached connection behind.
        let connection = ConnectionGuard::new(tokio::spawn(connection));
        let mut response = timeout_at(deadline, sender.send_request(request))
            .await
            .map_err(|_| SendError::Terminal(Error::Timeout))?
            .map_err(|_| {
                SendError::Terminal(Error::Handshake("fetch relay exchange failed".into()))
            })?;
        if let Some(value) = response.headers().get("x-relay-error") {
            return Err(SendError::RelayFailure(RelayFailure::from_header(
                value.as_bytes(),
            )));
        }
        let guard = DeadlineGuard::new(connection, deadline);
        let status = response.status();
        let headers = std::mem::take(response.headers_mut());
        Ok(FetchResponse {
            status,
            headers,
            body: DeadlineBody {
                inner: response.into_body(),
                _deadline: guard,
            },
        })
    }
}

/// Owns the relay HTTP/1 connection task and aborts it when dropped.
struct ConnectionGuard {
    handle: JoinHandle<Result<(), hyper::Error>>,
}

impl ConnectionGuard {
    fn new(handle: JoinHandle<Result<(), hyper::Error>>) -> Self {
        Self { handle }
    }

    fn abort_handle(&self) -> AbortHandle {
        self.handle.abort_handle()
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Aborts the connection at the absolute deadline even when the caller stops
/// polling the response body.
struct DeadlineGuard {
    timer: JoinHandle<()>,
    _connection: ConnectionGuard,
}

impl DeadlineGuard {
    fn new(connection: ConnectionGuard, deadline: Instant) -> Self {
        let abort = connection.abort_handle();
        let timer = tokio::spawn(async move {
            sleep_until(deadline).await;
            abort.abort();
        });
        Self {
            timer,
            _connection: connection,
        }
    }
}

impl Drop for DeadlineGuard {
    fn drop(&mut self) {
        self.timer.abort();
    }
}

fn default_root_store() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots
}

fn tls_connector(roots: rustls::RootCertStore) -> Result<TlsConnector, Error> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| Error::Handshake("TLS configuration failed".into()))?;
    Ok(TlsConnector::from(Arc::new(
        builder.with_root_certificates(roots).with_no_client_auth(),
    )))
}

fn inject_auth(headers: &mut HeaderMap, auth: &EndpointAuth) -> Result<(), Error> {
    match auth {
        EndpointAuth::Token { token } if !token.is_empty() => {
            let value = HeaderValue::from_str(token)
                .map_err(|_| Error::Handshake("invalid relay authentication".into()))?;
            headers.insert("x-relay-auth", value);
        }
        EndpointAuth::Basic { user, pass } if !user.is_empty() && !pass.is_empty() => {
            headers.insert(
                http::header::PROXY_AUTHORIZATION,
                HeaderValue::from_str(&format!(
                    "Basic {}",
                    BASE64.encode(format!("{user}:{pass}"))
                ))
                .map_err(|_| Error::Handshake("invalid relay authentication".into()))?,
            );
        }
        _ => {
            return Err(Error::Handshake(
                "relay authentication is not configured".into(),
            ));
        }
    }
    Ok(())
}

fn strip_controls(out: &mut HeaderMap, caller: &HeaderMap) {
    let mut nominated = Vec::new();
    for value in caller.get_all(http::header::CONNECTION) {
        if let Ok(value) = value.to_str() {
            nominated.extend(
                value
                    .split(',')
                    .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok()),
            );
        }
    }
    let removed = [
        http::header::CONNECTION,
        http::header::HOST,
        http::header::CONTENT_LENGTH,
        http::header::TRANSFER_ENCODING,
        http::header::UPGRADE,
        http::header::PROXY_AUTHORIZATION,
        http::header::PROXY_AUTHENTICATE,
        http::header::TE,
        http::header::TRAILER,
        HeaderName::from_static("proxy-connection"),
        HeaderName::from_static("keep-alive"),
        HeaderName::from_static("x-relay-auth"),
        HeaderName::from_static("x-relay-target"),
        HeaderName::from_static("x-relay-path"),
        HeaderName::from_static("x-forwarded-for"),
        HeaderName::from_static("x-forwarded-host"),
        HeaderName::from_static("x-forwarded-proto"),
        HeaderName::from_static("forwarded"),
    ];
    *out = caller.clone();
    for name in removed.into_iter().chain(nominated) {
        out.remove(name);
    }
    let reserved: Vec<_> = out
        .keys()
        .filter(|name| {
            let name = name.as_str();
            name.starts_with("x-relay-")
                || name.starts_with("x-forwarded-")
                || matches!(name, "forwarded" | "x-real-ip" | "x-client-ip" | "via")
        })
        .cloned()
        .collect();
    for name in reserved {
        out.remove(name);
    }
}

fn has_upgrade(headers: &HeaderMap) -> bool {
    if headers.contains_key(http::header::UPGRADE) {
        return true;
    }
    headers
        .get_all(http::header::CONNECTION)
        .iter()
        .any(|value| {
            value.to_str().is_ok_and(|tokens| {
                tokens
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
            })
        })
}
