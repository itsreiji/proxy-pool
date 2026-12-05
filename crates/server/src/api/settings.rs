//! The settings API: listener summaries and presence flags, never a secret.
//!
//! Credentials are write-only across the API: this module reports whether a
//! password, token or password hash exists, and never its value.

use axum::{Json, Router, extract::State, routing::get};

use crate::AppState;

/// The read-only settings DTOs, shared with the console through `core`.
pub use proxy_pool_core::api::{
    ProxyListenerSummary, RelaySummary, SettingsSummary, WebListenerSummary,
};

/// The settings route, mounted behind the session guard by [`crate::app`].
pub fn router() -> Router<AppState> {
    Router::new().route("/api/settings", get(settings))
}

/// `GET /api/settings`: listener summaries, log level and version.
async fn settings(State(state): State<AppState>) -> Json<SettingsSummary> {
    let config = state.store().snapshot();
    Json(SettingsSummary {
        version: state.version.into(),
        log_level: std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()),
        web: WebListenerSummary {
            bind: config.web.bind.to_string(),
            username: config.web.username.clone(),
            has_password: config.web.password_hash.is_some(),
        },
        proxy: ProxyListenerSummary {
            bind: config.proxy.bind.to_string(),
            http: config.proxy.http,
            https: config.proxy.https,
            socks5: config.proxy.socks5,
            username: config.proxy.username.clone(),
            has_password: config.proxy.password_hash.is_some(),
            has_tls_cert: config.proxy.tls_cert.is_some(),
            has_tls_key: config.proxy.tls_key.is_some(),
            max_connections: config.proxy.max_connections,
        },
        relay: RelaySummary {
            enabled: config.relay.enabled,
            has_token: !config.relay.token.is_empty(),
            has_pass: !config.relay.password.is_empty(),
            timeout_ms: config.relay.timeout_ms,
        },
    })
}
