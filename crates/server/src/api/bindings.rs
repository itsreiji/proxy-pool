//! The bindings API.
//!
//! M5 has only the HTTP listener, so a binding client is `*` (every client) or
//! `http`; anything else is rejected until the HTTPS and SOCKS5 listeners
//! exist. A replace keeps the request's pool order.

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, put},
};
use proxy_pool_core::{
    api::{BindingSummary, BindingUpdate},
    config::BindingConfig,
};
use serde_json::{Value, json};

use crate::{ApiError, AppState, extract::ApiJson};

/// The binding clients M5 accepts.
pub const ACCEPTED_CLIENTS: [&str; 2] = ["*", "http"];

/// The binding routes, mounted behind the session guard by [`crate::app`].
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/bindings", get(list))
        .route("/api/bindings/{client}", put(replace).delete(remove))
}

/// `GET /api/bindings`: every binding, ordered by client.
async fn list(State(state): State<AppState>) -> Json<Vec<BindingSummary>> {
    let mut bindings: Vec<BindingSummary> = state
        .store()
        .snapshot()
        .bindings
        .iter()
        .map(BindingSummary::from)
        .collect();
    bindings.sort_by(|left, right| left.client.cmp(&right.client));
    Json(bindings)
}

/// Checks a client key against the accepted set.
pub(crate) fn accept_client(client: &str) -> Result<(), ApiError> {
    if ACCEPTED_CLIENTS.contains(&client) {
        Ok(())
    } else {
        Err(ApiError::bad_request(
            "client must be '*' or 'http' (the only listeners in this version)",
        ))
    }
}

/// `PUT /api/bindings/{client}`: replaces (or creates) one client's binding.
async fn replace(
    Path(client): Path<String>,
    State(state): State<AppState>,
    ApiJson(request): ApiJson<BindingUpdate>,
) -> Result<Json<BindingSummary>, ApiError> {
    accept_client(&client)?;
    let binding = BindingConfig {
        client: client.clone(),
        pool_ids: request.pool_ids,
        allow_legacy_fallback: request.allow_legacy_fallback,
    };
    let replaced = binding.clone();
    state
        .store()
        .mutate_async(move |config| {
            let mut seen = std::collections::HashSet::new();
            for pool_id in &binding.pool_ids {
                if !config.pools.iter().any(|pool| &pool.id == pool_id) {
                    return Err(ApiError::bad_request(format!("no pool '{pool_id}'")));
                }
                if !seen.insert(pool_id.as_str()) {
                    return Err(ApiError::bad_request(format!(
                        "pool '{pool_id}' is listed twice"
                    )));
                }
            }
            match config
                .bindings
                .iter_mut()
                .find(|existing| existing.client == binding.client)
            {
                Some(existing) => *existing = binding,
                None => config.bindings.push(binding),
            }
            Ok(())
        })
        .await?;
    Ok(Json(BindingSummary::from(&replaced)))
}

/// `DELETE /api/bindings/{client}`: removes one binding.
async fn remove(
    Path(client): Path<String>,
    State(state): State<AppState>,
) -> Result<Json<Value>, ApiError> {
    accept_client(&client)?;
    let deleted = client.clone();
    state
        .store()
        .mutate_async(move |config| {
            let position = config
                .bindings
                .iter()
                .position(|binding| binding.client == client)
                .ok_or_else(|| ApiError::not_found(format!("no binding for client '{client}'")))?;
            config.bindings.remove(position);
            Ok(())
        })
        .await?;
    Ok(Json(json!({ "status": "deleted", "client": deleted })))
}
