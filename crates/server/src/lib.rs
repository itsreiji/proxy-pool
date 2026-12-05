//! Axum web server for the proxy-pool console.
//!
//! [`app`] builds the router, [`WebServer`] owns the listener. The API modules
//! are added in the following M5 tasks; `/healthz` and the static UI are here.

pub mod assets;
pub mod error;
pub mod state;

use std::{future::Future, io, net::SocketAddr};

use axum::{
    Json, Router,
    http::Uri,
    response::{IntoResponse, Response},
    routing::get,
};
use proxy_pool_core::config::WebConfig;
use serde_json::json;
use tokio::net::TcpListener;

pub use error::ApiError;
pub use state::{AppState, ConfigStore};

/// Builds the router: liveness, the API namespace and the UI fallback.
pub fn app(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .fallback(fallback)
        .with_state(state)
}

async fn healthz() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok" }))
}

/// Unknown API paths get the JSON envelope; every other path is a UI route.
async fn fallback(uri: Uri) -> Response {
    if uri.path() == "/api" || uri.path().starts_with("/api/") {
        return ApiError::not_found("no such API route").into_response();
    }
    assets::serve(&uri)
}

/// A bound web listener.
pub struct WebServer {
    listener: std::net::TcpListener,
    router: Router,
}

impl WebServer {
    /// Binds `web.bind` (loopback in tests) without starting to serve.
    pub fn bind(web: WebConfig, state: AppState) -> io::Result<Self> {
        let listener = std::net::TcpListener::bind(web.bind)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            router: app(state),
        })
    }

    /// The address the listener actually bound (an ephemeral port resolves).
    pub fn local_addr(&self) -> SocketAddr {
        self.listener
            .local_addr()
            .expect("a bound listener always has a local address")
    }

    /// Serves until `shutdown` resolves.
    pub async fn serve(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<()> {
        let listener = TcpListener::from_std(self.listener)?;
        axum::serve(listener, self.router)
            .with_graceful_shutdown(shutdown)
            .await
    }
}
