//! Cloudflare provider transport.
//!
//! The authority is fixed at compile time: every request targets
//! [`API_HOST`] on [`API_PORT`] over TLS. Methods, requests and responses are
//! the shared provider types; Cloudflare additionally uses `PUT` for a Worker
//! script upload.

pub use crate::vercel::transport::{Method, ProviderRequest, ProviderResponse, Transport};

pub const API_HOST: &str = "api.cloudflare.com";
pub const API_PORT: u16 = 443;

/// A transport bound to the fixed Cloudflare authority.
pub struct HttpsTransport(crate::vercel::transport::HttpsTransport);

impl HttpsTransport {
    pub fn new(timeout: std::time::Duration) -> Self {
        Self(crate::vercel::transport::HttpsTransport::new(
            API_HOST, timeout,
        ))
    }
}

impl Transport for HttpsTransport {
    async fn execute(
        &mut self,
        token: &crate::Secret,
        request: ProviderRequest,
    ) -> Result<ProviderResponse, crate::DeployError> {
        self.0.execute(token, request).await
    }
}
