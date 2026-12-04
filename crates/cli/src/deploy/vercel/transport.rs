//! HTTPS transport for the Vercel provider API.
//!
//! The authority is fixed at compile time. Requests carry only a path, the
//! connection always targets [`API_HOST`], TLS is required, and a redirect is
//! returned as a status instead of being followed.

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

use crate::deploy::{DeployError, Secret};

pub const API_HOST: &str = "api.vercel.com";
pub const API_PORT: u16 = 443;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

pub struct ProviderRequest {
    pub method: Method,
    pub path: String,
    pub body: Option<Vec<u8>>,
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
    timeout: Duration,
}

impl HttpsTransport {
    pub fn new(timeout: Duration) -> Self {
        Self { timeout }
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
        let exchange = async move {
            let tcp = TcpStream::connect((API_HOST, API_PORT))
                .await
                .map_err(|_| DeployError::Provider)?;
            tcp.set_nodelay(true).map_err(|_| DeployError::Provider)?;
            let connector = tls_connector()?;
            let server = ServerName::try_from(API_HOST).map_err(|_| DeployError::Provider)?;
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
            };
            let bearer = format!("Bearer {}", token.expose());
            let mut builder = Request::builder()
                .method(method)
                .uri(&request.path)
                .header(header::HOST, API_HOST)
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
                    builder = builder.header(header::CONTENT_TYPE, "application/json");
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
fn tls_connector() -> Result<TlsConnector, DeployError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| DeployError::Provider)?
        .with_root_certificates(root_store())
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
    use super::*;

    #[tokio::test]
    async fn absolute_form_paths_are_refused_before_any_io() {
        let mut transport = HttpsTransport::new(Duration::from_millis(1));
        for path in ["https://evil.example/x", "//evil.example/x", "x"] {
            let error = match transport
                .execute(
                    &Secret::new("synthetic".into()),
                    ProviderRequest {
                        method: Method::Get,
                        path: path.into(),
                        body: None,
                    },
                )
                .await
            {
                Ok(_) => panic!("an absolute-form path must be refused"),
                Err(error) => error,
            };
            assert!(matches!(error, DeployError::Provider), "{path}");
        }
    }
}
