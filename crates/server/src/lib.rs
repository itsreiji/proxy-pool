//! Axum web server for the proxy-pool console.
//!
//! [`app`] builds the router, [`WebServer`] owns the listener. Login, JWT
//! sessions, the login rate limit and the CSRF check live in [`auth`].

pub mod api;
pub mod assets;
pub mod auth;
pub mod error;
pub mod extract;
pub mod rate_limit;
pub mod state;

use std::{future::Future, io, net::SocketAddr};

use axum::{
    Json, Router,
    http::Uri,
    middleware,
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use serde_json::json;
use tokio::net::TcpListener;

pub use error::ApiError;
pub use state::{AppState, ConfigStore};

/// Builds the router: liveness, the API namespace and the UI fallback.
///
/// `/api/login` is the only API route reachable without a session; every
/// other `/api` path goes through the session guard (and every state-changing
/// request through the same-origin check) when a web password is configured.
pub fn app(state: AppState) -> Router {
    build_app(state, api::deploy::router(), api::route_test::router())
}

/// [`app`] with an injected Vercel deploy backend, so tests exercise the Vercel
/// deploy route end to end without a provider.
pub fn app_with_deploy<V: api::deploy::VercelDeployer>(state: AppState, deploy: V) -> Router {
    build_app(
        state,
        api::deploy::router_with(deploy, api::deploy::ProductionCloudflareDeploy),
        api::route_test::router(),
    )
}

/// [`app`] with an injected Cloudflare deploy backend, so tests exercise the
/// Cloudflare deploy route end to end without a provider.
pub fn app_with_cloudflare_deploy<C: api::deploy::CloudflareDeployer>(
    state: AppState,
    deploy: C,
) -> Router {
    build_app(
        state,
        api::deploy::router_with(api::deploy::ProductionVercelDeploy, deploy),
        api::route_test::router(),
    )
}

/// [`app`] with a diagnostic tunnel backend that does not need a provider.
pub fn app_with_route_tester<T: api::route_test::RouteTester>(
    state: AppState,
    tester: T,
) -> Router {
    build_app(
        state,
        api::deploy::router(),
        api::route_test::router_with(tester),
    )
}

fn build_app(state: AppState, deploy: Router<AppState>, route_test: Router<AppState>) -> Router {
    let guard_state = state.clone();
    let protected: Router<AppState> = Router::new()
        .route("/api/session", get(auth::session))
        .merge(api::endpoints::router())
        .merge(api::pools::router())
        .merge(api::bindings::router())
        .merge(api::overview::router())
        .merge(api::observability::router())
        .merge(api::settings::router())
        .merge(api::transfer::router())
        .merge(deploy)
        .merge(route_test)
        // The bare prefix, a trailing slash and any deeper path are all
        // unknown API routes; mounting each form keeps them behind the guard
        // (`/api/{*rest}` does not match an empty rest).
        .route("/api", any(api_not_found))
        .route("/api/", any(api_not_found))
        .route("/api/{*rest}", any(api_not_found))
        .route_layer(middleware::from_fn_with_state(
            guard_state,
            auth::require_session,
        ));

    Router::new()
        .route("/healthz", get(healthz))
        .route("/api/login", post(auth::login))
        // Logout always clears the cookie, even when the session already
        // expired; it is still behind the same-origin check.
        .route("/api/logout", post(auth::logout))
        .merge(protected)
        .route_layer(middleware::from_fn(auth::csrf_check))
        .fallback(fallback)
        .with_state(state)
}

async fn healthz() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok" }))
}

/// An unknown API path, answered behind the session guard when one is set.
async fn api_not_found() -> ApiError {
    ApiError::not_found("no such API route")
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
        axum::serve(
            listener,
            self.router
                .into_make_service_with_connect_info::<SocketAddr>(),
        )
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

    use super::{AppState, WebServer, auth::AuthState};

    fn state_with(web: WebConfig) -> AppState {
        let config = Config {
            web,
            ..Config::default()
        };
        let shared = SharedRuntime::from_config(&config);
        let auth = AuthState::from_web(&config.web, [1u8; 32]);
        AppState {
            auth,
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
