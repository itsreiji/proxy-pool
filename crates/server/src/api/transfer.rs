//! Config export and import.
//!
//! Export is the full config as TOML with every secret redacted unless the
//! request explicitly asks for them with both `?secrets=true` and the
//! `X-Export-Secrets: confirm` header. Import accepts endpoints, pools and
//! bindings and merges them by id; a conflicting id is a 409 and nothing is
//! written. The global `[web]`, `[proxy]` and `[relay]` sections of an imported
//! body are never applied, so a secret cannot ride along implicitly.

use std::collections::HashSet;

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, header},
    response::IntoResponse,
    routing::{get, post},
};
use proxy_pool_core::{
    api::ImportReport,
    config::{Config, EndpointAuth},
};
use serde::Deserialize;

use crate::{ApiError, AppState, api::bindings::accept_client, extract::ApiQuery};

/// The transfer routes, mounted behind the session guard by [`crate::app`].
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/export", get(export))
        .route("/api/import", post(import))
}

#[derive(Debug, Deserialize)]
struct ExportQuery {
    secrets: Option<String>,
}

/// `GET /api/export`: the config as TOML, secrets only when both the query and
/// the confirmation header ask for them.
async fn export(
    State(state): State<AppState>,
    ApiQuery(query): ApiQuery<ExportQuery>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let requested = match query.secrets.as_deref() {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => return Err(ApiError::bad_request("secrets must be true or false")),
    };
    let confirmed = headers
        .get("x-export-secrets")
        .and_then(|value| value.to_str().ok())
        == Some("confirm");
    if requested && !confirmed {
        return Err(ApiError::bad_request(
            "secrets export requires the X-Export-Secrets: confirm header",
        ));
    }
    let include_secrets = requested && confirmed;
    let mut config = state.store().snapshot();
    if !include_secrets {
        redact(&mut config);
    }
    let body = toml::to_string_pretty(&config)
        .map_err(|_| ApiError::internal("could not serialize the config"))?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/toml"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    ))
}

/// Clears every secret while keeping the non-secret shape of the config.
fn redact(config: &mut Config) {
    config.web.password_hash = None;
    config.web.jwt_secret = None;
    config.proxy.password_hash = None;
    config.relay.token.clear();
    config.relay.password.clear();
    for endpoint in &mut config.endpoints {
        endpoint.auth = match &endpoint.auth {
            EndpointAuth::Token { .. } => EndpointAuth::Token {
                token: String::new(),
            },
            EndpointAuth::Basic { user, .. } => EndpointAuth::Basic {
                user: user.clone(),
                pass: String::new(),
            },
        };
    }
}

/// `POST /api/import`: merges endpoints, pools and bindings by id.
async fn import(
    State(state): State<AppState>,
    body: Bytes,
) -> Result<Json<ImportReport>, ApiError> {
    let text = std::str::from_utf8(&body)
        .map_err(|_| ApiError::bad_request("the import body must be UTF-8 TOML"))?;
    let imported: Config = toml::from_str(text).map_err(|error| toml_error(&error, text))?;

    // The M5 binding policy applies to imports too: a client that cannot be
    // managed through the bindings API must not enter the config this way.
    for binding in &imported.bindings {
        accept_client(&binding.client)?;
    }
    // A redacted export has empty credentials, and an endpoint without them
    // cannot work. Refuse the whole import with a message that says what to
    // do instead of a bare validation error.
    let credentialless: Vec<&str> = imported
        .endpoints
        .iter()
        .filter(|endpoint| !has_credentials(&endpoint.auth))
        .map(|endpoint| endpoint.id.as_str())
        .collect();
    if !credentialless.is_empty() {
        let (noun, pronoun) = if credentialless.len() == 1 {
            ("endpoint", "its")
        } else {
            ("endpoints", "their")
        };
        return Err(ApiError::bad_request(format!(
            "no credentials for {noun} '{}'; re-enter {pronoun} token or user and pass before importing",
            credentialless.join("', '")
        )));
    }

    let report = state
        .store()
        .mutate_async(move |config| {
            let mut endpoint_ids: HashSet<String> =
                config.endpoints.iter().map(|e| e.id.clone()).collect();
            let mut endpoint_names: HashSet<String> = config
                .endpoints
                .iter()
                .map(|e| e.name.to_lowercase())
                .collect();
            for endpoint in &imported.endpoints {
                if !endpoint_ids.insert(endpoint.id.clone()) {
                    return Err(ApiError::conflict(format!(
                        "endpoint '{}' already exists",
                        endpoint.id
                    )));
                }
                if !endpoint_names.insert(endpoint.name.to_lowercase()) {
                    return Err(ApiError::conflict(format!(
                        "an endpoint named '{}' already exists",
                        endpoint.name
                    )));
                }
            }

            let mut pool_ids: HashSet<String> = config.pools.iter().map(|p| p.id.clone()).collect();
            let mut pool_names: HashSet<String> =
                config.pools.iter().map(|p| p.name.to_lowercase()).collect();
            for pool in &imported.pools {
                if !pool_ids.insert(pool.id.clone()) {
                    return Err(ApiError::conflict(format!(
                        "pool '{}' already exists",
                        pool.id
                    )));
                }
                if !pool_names.insert(pool.name.to_lowercase()) {
                    return Err(ApiError::conflict(format!(
                        "a pool named '{}' already exists",
                        pool.name
                    )));
                }
            }

            let mut clients: HashSet<String> = config
                .bindings
                .iter()
                .map(|binding| binding.client.clone())
                .collect();
            for binding in &imported.bindings {
                if !clients.insert(binding.client.clone()) {
                    return Err(ApiError::conflict(format!(
                        "a binding for client '{}' already exists",
                        binding.client
                    )));
                }
            }

            let report = ImportReport {
                imported_endpoints: imported.endpoints.len(),
                imported_pools: imported.pools.len(),
                imported_bindings: imported.bindings.len(),
            };
            config.endpoints.extend(imported.endpoints);
            config.pools.extend(imported.pools);
            config.bindings.extend(imported.bindings);
            Ok(report)
        })
        .await?;
    Ok(Json(report))
}

/// True when the endpoint auth carries a usable credential.
fn has_credentials(auth: &EndpointAuth) -> bool {
    match auth {
        EndpointAuth::Token { token } => !token.is_empty(),
        EndpointAuth::Basic { user, pass } => !user.is_empty() && !pass.is_empty(),
    }
}

/// A TOML parse error with only its position; the source line may hold a
/// secret, so it is never echoed.
fn toml_error(error: &toml::de::Error, text: &str) -> ApiError {
    let Some(span) = error.span() else {
        return ApiError::bad_request("invalid TOML body");
    };
    let offset = span.start.min(text.len());
    let before = text.get(..offset).unwrap_or("");
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .map_or(1, |line| line.chars().count() + 1);
    ApiError::bad_request(format!("invalid TOML body at line {line}, column {column}"))
}
