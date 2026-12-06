//! Listener settings and restart-only credential edits.
//!
//! Credentials are write-only across the API: this module reports whether a
//! password, token or password hash exists, and never its value.

use axum::{
    Json, Router,
    extract::State,
    routing::{get, patch},
};
use proxy_pool_core::{
    api::{ProxySettingsUpdate, WebSettingsUpdate},
    auth::hash_password,
    config::Config,
};

use crate::{ApiError, AppState, extract::ApiJson};

/// The read-only settings DTOs, shared with the console through `core`.
pub use proxy_pool_core::api::{
    ProxyListenerSummary, RelaySummary, SettingsSummary, WebListenerSummary,
};

/// Settings routes, mounted behind the session guard by [`crate::app`].
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/settings", get(settings))
        .route("/api/settings/proxy", patch(update_proxy))
        .route("/api/settings/web", patch(update_web))
}

/// `GET /api/settings`: listener summaries, log level and version.
async fn settings(State(state): State<AppState>) -> Json<SettingsSummary> {
    Json(summarize(&state.store().snapshot(), state.version))
}

async fn update_proxy(
    State(state): State<AppState>,
    ApiJson(request): ApiJson<ProxySettingsUpdate>,
) -> Result<Json<SettingsSummary>, ApiError> {
    let version = state.version;
    let summary = state
        .store()
        .mutate_async(move |config| {
            if let Some(bind) = request.bind {
                config.proxy.bind = bind.parse().map_err(|_| {
                    ApiError::bad_request("proxy bind must be an IP socket address")
                })?;
            }
            if let Some(http) = request.http {
                config.proxy.http = http;
            }
            if let Some(https) = request.https {
                config.proxy.https = https;
            }
            if let Some(socks5) = request.socks5 {
                config.proxy.socks5 = socks5;
            }
            if let Some(username) = request.username {
                config.proxy.username = username;
            }
            if let Some(hash) = hash_if_nonempty(request.password)? {
                config.proxy.password_hash = Some(hash);
            }
            if let Some(path) = request.tls_cert {
                config.proxy.tls_cert = (!path.is_empty()).then(|| path.into());
            }
            if let Some(path) = request.tls_key {
                config.proxy.tls_key = (!path.is_empty()).then(|| path.into());
            }
            if let Some(timeout) = request.connect_timeout_ms {
                config.proxy.connect_timeout_ms = timeout;
            }
            if let Some(max) = request.max_connections {
                config.proxy.max_connections = max;
            }
            Ok(summarize(config, version))
        })
        .await?;
    Ok(Json(summary))
}

async fn update_web(
    State(state): State<AppState>,
    ApiJson(request): ApiJson<WebSettingsUpdate>,
) -> Result<Json<SettingsSummary>, ApiError> {
    let version = state.version;
    let summary = state
        .store()
        .mutate_async(move |config| {
            if let Some(bind) = request.bind {
                config.web.bind = bind
                    .parse()
                    .map_err(|_| ApiError::bad_request("web bind must be an IP socket address"))?;
            }
            if let Some(username) = request.username {
                config.web.username = username;
            }
            if let Some(hash) = hash_if_nonempty(request.password)? {
                config.web.password_hash = Some(hash);
            }
            if let Some(ttl) = request.jwt_ttl_minutes {
                config.web.jwt_ttl_minutes = ttl;
            }
            Ok(summarize(config, version))
        })
        .await?;
    Ok(Json(summary))
}

fn hash_if_nonempty(value: Option<String>) -> Result<Option<String>, ApiError> {
    value
        .filter(|value| !value.is_empty())
        .map(|value| {
            hash_password(&value).map_err(|_| ApiError::internal("could not hash the credential"))
        })
        .transpose()
}

fn summarize(config: &Config, version: &str) -> SettingsSummary {
    SettingsSummary {
        version: version.into(),
        log_level: std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()),
        web: WebListenerSummary {
            bind: config.web.bind.to_string(),
            username: config.web.username.clone(),
            has_password: config.web.password_hash.is_some(),
            jwt_ttl_minutes: config.web.jwt_ttl_minutes,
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
            connect_timeout_ms: config.proxy.connect_timeout_ms,
            max_connections: config.proxy.max_connections,
        },
        relay: RelaySummary {
            enabled: config.relay.enabled,
            has_token: !config.relay.token.is_empty(),
            has_pass: !config.relay.password.is_empty(),
            timeout_ms: config.relay.timeout_ms,
        },
    }
}
