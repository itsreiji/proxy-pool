//! HTTPS transport shared by the provider APIs.
//!
//! The authority is fixed at compile time by the provider module that
//! constructs the transport. Requests carry only a path, the connection always
//! targets that authority, TLS is required, and a redirect is returned as a
//! status instead of being followed.

use std::{fmt, sync::Arc, time::Duration};

use bytes::Bytes;
use http::{Request, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio_rustls::{
    TlsConnector,
    rustls::{self, pki_types::ServerName},
};

use crate::{DeployError, Secret};

pub const API_HOST: &str = "api.vercel.com";
pub const API_PORT: u16 = 443;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
}

pub struct ProviderRequest {
    pub method: Method,
    pub path: String,
    pub body: Option<Vec<u8>>,
    /// Content type of a body. `None` means `application/json`.
    pub content_type: Option<String>,
}

impl fmt::Debug for ProviderRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderRequest")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("body", &self.body.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

pub struct ProviderResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// One provider HTTP exchange.
///
/// Tests inject a recording implementation; production uses [`HttpsTransport`].
#[allow(async_fn_in_trait)]
pub trait Transport {
    async fn execute(
        &mut self,
        token: &Secret,
        request: ProviderRequest,
    ) -> Result<ProviderResponse, DeployError>;
}

pub struct HttpsTransport {
    host: &'static str,
    timeout: Duration,
    /// Test-only dial target. Production always dials `host`:443.
    #[cfg(test)]
    test_target: Option<TestTarget>,
}

#[cfg(test)]
struct TestTarget {
    addr: std::net::SocketAddr,
    roots: rustls::RootCertStore,
}

impl HttpsTransport {
    /// A transport for `host`, the provider authority fixed at compile time.
    pub fn new(host: &'static str, timeout: Duration) -> Self {
        Self {
            host,
            timeout,
            #[cfg(test)]
            test_target: None,
        }
    }

    #[cfg(test)]
    fn with_test_target(
        timeout: Duration,
        addr: std::net::SocketAddr,
        roots: rustls::RootCertStore,
    ) -> Self {
        Self {
            host: API_HOST,
            timeout,
            test_target: Some(TestTarget { addr, roots }),
        }
    }
}

impl Transport for HttpsTransport {
    async fn execute(
        &mut self,
        token: &Secret,
        request: ProviderRequest,
    ) -> Result<ProviderResponse, DeployError> {
        // A provider path is always origin-form on the fixed authority. This
        // rejects an absolute-form or scheme-relative path before any I/O.
        if !request.path.starts_with('/') || request.path.starts_with("//") {
            return Err(DeployError::Provider);
        }
        let timeout = self.timeout;
        let host = self.host;
        #[cfg(test)]
        let test_target = self.test_target.as_ref();
        let exchange = async move {
            #[cfg(test)]
            let (tcp, server, roots) = match test_target {
                Some(target) => (
                    TcpStream::connect(target.addr).await,
                    ServerName::IpAddress(target.addr.ip().into()),
                    target.roots.clone(),
                ),
                None => (
                    TcpStream::connect((host, API_PORT)).await,
                    ServerName::try_from(host).map_err(|_| DeployError::Provider)?,
                    root_store(),
                ),
            };
            #[cfg(not(test))]
            let (tcp, server, roots) = (
                TcpStream::connect((host, API_PORT)).await,
                ServerName::try_from(host).map_err(|_| DeployError::Provider)?,
                root_store(),
            );
            let tcp = tcp.map_err(|_| DeployError::Provider)?;
            tcp.set_nodelay(true).map_err(|_| DeployError::Provider)?;
            let connector = tls_connector(roots)?;
            let tls = connector
                .connect(server, tcp)
                .await
                .map_err(|_| DeployError::Provider)?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(tls))
                .await
                .map_err(|_| DeployError::Provider)?;
            tokio::spawn(async move {
                let _ = connection.await;
            });

            let method = match request.method {
                Method::Get => http::Method::GET,
                Method::Post => http::Method::POST,
                Method::Put => http::Method::PUT,
            };
            let bearer = format!("Bearer {}", token.expose());
            let mut builder = Request::builder()
                .method(method)
                .uri(&request.path)
                // Always the fixed authority, even for a test dial target.
                .header(header::HOST, host)
                .header(
                    header::AUTHORIZATION,
                    http::HeaderValue::from_str(&bearer).map_err(|_| DeployError::Provider)?,
                )
                .header(header::ACCEPT, "application/json")
                .header(
                    header::USER_AGENT,
                    concat!("proxy-pool-cli/", env!("CARGO_PKG_VERSION")),
                );
            let body = match request.body {
                Some(body) => {
                    builder = builder.header(
                        header::CONTENT_TYPE,
                        request
                            .content_type
                            .unwrap_or_else(|| "application/json".into()),
                    );
                    Full::new(Bytes::from(body))
                }
                None => Full::new(Bytes::new()),
            };
            let request = builder.body(body).map_err(|_| DeployError::Provider)?;
            let response = sender
                .send_request(request)
                .await
                .map_err(|_| DeployError::Provider)?;
            let status = response.status().as_u16();
            let body = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
                .collect()
                .await
                .map_err(|_| DeployError::Provider)?
                .to_bytes();
            Ok(ProviderResponse {
                status,
                body: body.to_vec(),
            })
        };
        tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| DeployError::Provider)?
    }
}

// The workspace pins rustls to the ring provider. The deprecation only notes
// that ring has no post-quantum algorithms; an explicit provider is still the
// supported way to avoid depending on a process-wide default.
#[allow(deprecated)]
fn tls_connector(roots: rustls::RootCertStore) -> Result<TlsConnector, DeployError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| DeployError::Provider)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

fn root_store() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots
}

#[cfg(test)]
mod tests {
    use std::{
        convert::Infallible,
        net::SocketAddr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use http::{Method as HttpMethod, Response};
    use http_body_util::Full;
    use hyper::{body::Incoming, server::conn::http1 as server_http1, service::service_fn};
    use tokio::{
        net::TcpListener,
        sync::mpsc,
        time::{sleep, timeout},
    };
    use tokio_rustls::{TlsAcceptor, rustls};

    use super::*;

    const CERT: &[u8] = include_bytes!("../../../transport/tests/fixtures/relay-test-cert.der");
    const KEY: &[u8] = include_bytes!("../../../transport/tests/fixtures/relay-test-key.der");
    const ROOT: &[u8] = include_bytes!("../../../transport/tests/fixtures/relay-test-root.der");
    const WAIT: Duration = Duration::from_secs(5);

    fn roots() -> rustls::RootCertStore {
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(ROOT.to_vec()))
            .unwrap();
        roots
    }

    fn server_tls() -> rustls::ServerConfig {
        let cert = rustls::pki_types::CertificateDer::from(CERT.to_vec());
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(KEY.to_vec()),
        );
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        #[allow(deprecated)]
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap()
    }

    struct Recorded {
        method: HttpMethod,
        uri: String,
        host: String,
        authorization: String,
    }

    /// One-request TLS server that records the request head and answers JSON.
    async fn tls_server() -> (SocketAddr, mpsc::UnboundedReceiver<Recorded>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_tls()));
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let tls = acceptor.accept(stream).await.unwrap();
            let service = service_fn(move |request: http::Request<Incoming>| {
                let tx = tx.clone();
                async move {
                    let _ = tx.send(Recorded {
                        method: request.method().clone(),
                        uri: request.uri().to_string(),
                        host: request
                            .headers()
                            .get(header::HOST)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_string(),
                        authorization: request
                            .headers()
                            .get(header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_string(),
                    });
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(
                        b"{\"ok\":true}",
                    ))))
                }
            });
            let _ = server_http1::Builder::new()
                .serve_connection(TokioIo::new(tls), service)
                .await;
        });
        (addr, rx)
    }

    #[tokio::test]
    async fn https_exchange_uses_the_fixed_authority_and_bearer_token() {
        let (addr, mut recorded) = tls_server().await;
        let token = Secret::new("synthetic-provider-token".into());
        let mut transport = HttpsTransport::with_test_target(WAIT, addr, roots());

        let response = transport
            .execute(
                &token,
                ProviderRequest {
                    method: Method::Get,
                    path: "/v9/projects/demo".into(),
                    body: None,
                    content_type: None,
                },
            )
            .await
            .expect("the exchange succeeds");

        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"{\"ok\":true}");
        let recorded = timeout(WAIT, recorded.recv())
            .await
            .expect("the server records the request")
            .expect("the request channel is open");
        assert_eq!(recorded.method, HttpMethod::GET);
        assert_eq!(recorded.uri, "/v9/projects/demo");
        assert_eq!(
            recorded.host, API_HOST,
            "the Host header stays the fixed authority even when dialing the test server"
        );
        assert!(
            recorded.authorization == format!("Bearer {}", token.expose()),
            "the provider token is sent as bearer"
        );
    }

    #[tokio::test]
    async fn absolute_form_paths_are_refused_without_a_connection_attempt() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        let accept = tokio::spawn(async move {
            loop {
                let (_stream, _) = listener.accept().await.unwrap();
                counter.fetch_add(1, Ordering::SeqCst);
            }
        });

        let mut transport =
            HttpsTransport::with_test_target(Duration::from_millis(50), addr, roots());
        for path in ["https://evil.example/x", "//evil.example/x", "x"] {
            let error = match transport
                .execute(
                    &Secret::new("synthetic".into()),
                    ProviderRequest {
                        method: Method::Get,
                        path: path.into(),
                        body: None,
                        content_type: None,
                    },
                )
                .await
            {
                Ok(_) => panic!("an absolute-form path must be refused"),
                Err(error) => error,
            };
            assert!(matches!(error, DeployError::Provider), "{path}");
        }
        sleep(Duration::from_millis(50)).await;
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            0,
            "the path check must run before any connection attempt"
        );
        accept.abort();
    }
}
