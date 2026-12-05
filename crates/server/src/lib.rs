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
    /// Binds the `[web]` address from the state's config (loopback in tests).
    ///
    /// The address comes from the validated config, never from a caller's
    /// separate value, and the loopback/password rule is re-checked here so a
    /// state built around an unvalidated config cannot start an
    /// unauthenticated non-loopback listener.
    pub fn bind(state: AppState) -> io::Result<Self> {
        let web = state.store().snapshot().web;
        if !web.bind.ip().is_loopback() && web.password_hash.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "web bind is not loopback and no web password is set",
            ));
        }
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

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::{Arc, RwLock},
        time::Instant,
    };

    use proxy_pool_core::config::{Config, WebConfig};
    use proxy_pool_proxy::pool::SharedRuntime;

    use super::{AppState, WebServer};

    fn state_with(web: WebConfig) -> AppState {
        let config = Config {
            web,
            ..Config::default()
        };
        let shared = SharedRuntime::from_config(&config);
        AppState {
            config: Arc::new(RwLock::new(config)),
            config_path: PathBuf::new(),
            shared,
            started: Instant::now(),
            version: "test",
        }
    }

    #[test]
    fn bind_refuses_a_non_loopback_bind_without_a_password() {
        let web = WebConfig {
            bind: "0.0.0.0:0".parse().expect("an address"),
            ..WebConfig::default()
        };
        let error = match WebServer::bind(state_with(web)) {
            Ok(_) => panic!("the listener is refused"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn bind_uses_the_states_web_bind() {
        let web = WebConfig {
            bind: "127.0.0.1:0".parse().expect("an address"),
            ..WebConfig::default()
        };
        let server = WebServer::bind(state_with(web)).expect("the listener binds");
        assert!(server.local_addr().ip().is_loopback());
        assert_ne!(server.local_addr().port(), 0);
    }
}
