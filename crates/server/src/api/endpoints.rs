//! The endpoint registry API.
//!
//! Listing merges the shared health state and the live endpoint statistics
//! into each row. Credentials are write-only: rows carry `hasToken`/`hasPass`,
//! never a token or a password, and a blank value in an edit keeps the stored
//! secret. A manual test reports only; it never writes routing health.

use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, patch, post},
};
use proxy_pool_core::{
    api::{AuthInput, EndpointCreate, EndpointSummary, EndpointUpdate},
    config::{EndpointAuth, EndpointConfig, EndpointKind},
    health::HealthStatus,
    pool::Registry,
};
use proxy_pool_proxy::pool::SharedRuntime;
use proxy_pool_transport::health::probe_health;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{ApiError, AppState, extract::ApiJson};

/// The endpoint routes, mounted behind the session guard by [`crate::app`].
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/endpoints", get(list).post(create))
        .route("/api/endpoints/bulk", post(bulk))
        .route("/api/endpoints/{id}", patch(update).delete(remove))
        .route("/api/endpoints/{id}/test", post(test_endpoint))
}

/// The filters and ordering of `GET /api/endpoints`.
#[derive(Debug, Deserialize)]
struct ListQuery {
    q: Option<String>,
    kind: Option<String>,
    enabled: Option<String>,
    health: Option<String>,
    sort: Option<String>,
    order: Option<String>,
}

/// The row ordering of `GET /api/endpoints`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sort {
    Name,
    Id,
    Kind,
    Health,
}

/// `GET /api/endpoints`: the registry rows, filtered and sorted.
async fn list(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<EndpointSummary>>, ApiError> {
    let kind = query.kind.as_deref().map(parse_kind).transpose()?;
    let enabled = query.enabled.as_deref().map(parse_enabled).transpose()?;
    if let Some(health) = query.health.as_deref() {
        check_health_filter(health)?;
    }
    let sort = match query.sort.as_deref().unwrap_or("name") {
        "name" => Sort::Name,
        "id" => Sort::Id,
        "kind" => Sort::Kind,
        "health" => Sort::Health,
        _ => {
            return Err(ApiError::bad_request(
                "sort must be name, id, kind or health",
            ));
        }
    };
    let descending = match query.order.as_deref().unwrap_or("asc") {
        "asc" => false,
        "desc" => true,
        _ => return Err(ApiError::bad_request("order must be asc or desc")),
    };

    let config = state.store().snapshot();
    let mut rows: Vec<EndpointSummary> = config
        .endpoints
        .iter()
        .map(|endpoint| summarize(endpoint, &state.shared))
        .filter(|row| kind.is_none_or(|kind| row.kind == kind))
        .filter(|row| enabled.is_none_or(|enabled| row.enabled == enabled))
        .filter(|row| {
            query
                .health
                .as_deref()
                .is_none_or(|health| row.health == health)
        })
        .filter(|row| {
            query
                .q
                .as_deref()
                .is_none_or(|query| matches_query(row, query))
        })
        .collect();
    sort_rows(&mut rows, sort);
    if descending {
        rows.reverse();
    }
    Ok(Json(rows))
}

fn parse_kind(value: &str) -> Result<EndpointKind, ApiError> {
    match value {
        "cloudflare" => Ok(EndpointKind::Cloudflare),
        "vercel" => Ok(EndpointKind::Vercel),
        _ => Err(ApiError::bad_request("kind must be cloudflare or vercel")),
    }
}

fn parse_enabled(value: &str) -> Result<bool, ApiError> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(ApiError::bad_request("enabled must be true or false")),
    }
}

fn check_health_filter(value: &str) -> Result<(), ApiError> {
    match value {
        "unknown" | "healthy" | "dead" => Ok(()),
        _ => Err(ApiError::bad_request(
            "health must be unknown, healthy or dead",
        )),
    }
}

/// `q` matches the name, id or endpoint URL, case-insensitively.
fn matches_query(row: &EndpointSummary, query: &str) -> bool {
    let query = query.to_lowercase();
    row.name.to_lowercase().contains(&query)
        || row.id.to_lowercase().contains(&query)
        || row.endpoint.to_lowercase().contains(&query)
}

fn sort_rows(rows: &mut [EndpointSummary], sort: Sort) {
    match sort {
        Sort::Name => rows.sort_by_key(|row| (row.name.to_lowercase(), row.id.clone())),
        Sort::Id => rows.sort_by_key(|row| row.id.clone()),
        Sort::Kind => {
            rows.sort_by_key(|row| (kind_rank(row.kind), row.name.to_lowercase(), row.id.clone()))
        }
        // Unknown first, then healthy, then dead.
        Sort::Health => rows.sort_by_key(|row| {
            (
                health_rank(&row.health),
                row.name.to_lowercase(),
                row.id.clone(),
            )
        }),
    }
}

fn kind_rank(kind: EndpointKind) -> u8 {
    match kind {
        EndpointKind::Cloudflare => 0,
        EndpointKind::Vercel => 1,
    }
}

fn health_rank(health: &str) -> u8 {
    match health {
        "unknown" => 0,
        "healthy" => 1,
        _ => 2,
    }
}

/// One registry row with its live health and traffic merged in.
fn summarize(endpoint: &EndpointConfig, shared: &SharedRuntime) -> EndpointSummary {
    let mut summary = EndpointSummary::from(endpoint);
    let health = shared.health.snapshot(&endpoint.id);
    summary.health =
        health_status_name(health.map_or(HealthStatus::Unknown, |health| health.status)).into();
    if let Some(stats) = shared.stats.get(&endpoint.id) {
        summary.in_flight = u64::try_from(stats.in_flight()).unwrap_or(u64::MAX);
        summary.attempts = stats.attempts();
        summary.successes = stats.successes();
        summary.failures = stats.failures();
        summary.latency_ms = stats.latency_ms();
    }
    summary
}

fn health_status_name(status: HealthStatus) -> &'static str {
    match status {
        HealthStatus::Unknown => "unknown",
        HealthStatus::Healthy => "healthy",
        HealthStatus::Dead => "dead",
    }
}

/// `POST /api/endpoints`: creates a manual endpoint after validating the
/// resulting config exactly like the CLI's `check`.
async fn create(
    State(state): State<AppState>,
    ApiJson(request): ApiJson<EndpointCreate>,
) -> Result<(StatusCode, Json<EndpointSummary>), ApiError> {
    let endpoint = EndpointConfig {
        id: Registry::new_endpoint_id(),
        name: request.name,
        kind: request.kind,
        endpoint: request.endpoint,
        capabilities: request.capabilities,
        auth: auth_for_create(request.auth)?,
        allowed_origins: request.allowed_origins,
        enabled: request.enabled,
        timeout_ms: request.timeout_ms,
        max_retries: request.max_retries,
        max_concurrent: request.max_concurrent,
        health_interval_s: request.health_interval_s,
    };
    let created = endpoint.clone();
    state
        .store()
        .mutate_async(move |config| {
            config.endpoints.push(endpoint);
            Ok(())
        })
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(summarize(&created, &state.shared)),
    ))
}

fn auth_for_create(input: AuthInput) -> Result<EndpointAuth, ApiError> {
    let token = input.token.filter(|value| !value.is_empty());
    let pass = input.pass.filter(|value| !value.is_empty());
    match (token, pass) {
        (Some(_), Some(_)) => Err(ApiError::bad_request(
            "auth must be a token or a user and pass, not both",
        )),
        (Some(token), None) => Ok(EndpointAuth::Token { token }),
        (None, Some(pass)) => Ok(EndpointAuth::Basic {
            user: input.user.unwrap_or_default(),
            pass,
        }),
        // Both errors are caught by config validation with a precise message.
        (None, None) => match input.user.filter(|user| !user.is_empty()) {
            Some(user) => Ok(EndpointAuth::Basic {
                user,
                pass: String::new(),
            }),
            None => Ok(EndpointAuth::Token {
                token: String::new(),
            }),
        },
    }
}

/// `PATCH /api/endpoints/{id}`: a partial edit; an absent or blank credential
/// keeps the stored secret.
async fn update(
    Path(id): Path<String>,
    State(state): State<AppState>,
    ApiJson(request): ApiJson<EndpointUpdate>,
) -> Result<Json<EndpointSummary>, ApiError> {
    let updated = state
        .store()
        .mutate_async(move |config| {
            let endpoint = config
                .endpoints
                .iter_mut()
                .find(|endpoint| endpoint.id == id)
                .ok_or_else(|| ApiError::not_found(format!("no endpoint '{id}'")))?;
            if let Some(name) = request.name {
                endpoint.name = name;
            }
            if let Some(url) = request.endpoint {
                endpoint.endpoint = url;
            }
            if let Some(capabilities) = request.capabilities {
                endpoint.capabilities = capabilities;
            }
            if let Some(origins) = request.allowed_origins {
                endpoint.allowed_origins = origins;
            }
            if let Some(enabled) = request.enabled {
                endpoint.enabled = enabled;
            }
            if let Some(timeout) = request.timeout_ms {
                endpoint.timeout_ms = timeout;
            }
            if let Some(retries) = request.max_retries {
                endpoint.max_retries = retries;
            }
            if let Some(concurrent) = request.max_concurrent {
                endpoint.max_concurrent = concurrent;
            }
            if let Some(interval) = request.health_interval_s {
                endpoint.health_interval_s = interval;
            }
            if let Some(auth) = request.auth {
                let merged = merge_auth(&endpoint.auth, auth)?;
                endpoint.auth = merged;
            }
            Ok(endpoint.clone())
        })
        .await?;
    Ok(Json(summarize(&updated, &state.shared)))
}

/// Merges a write-only auth edit into the stored credentials.
///
/// An absent or blank field keeps the stored value; a non-blank token replaces
/// the credentials with token auth, and a non-blank pass with basic auth.
fn merge_auth(current: &EndpointAuth, input: AuthInput) -> Result<EndpointAuth, ApiError> {
    let token = input.token.filter(|value| !value.is_empty());
    let pass = input.pass.filter(|value| !value.is_empty());
    let user = input.user.filter(|value| !value.is_empty());
    match (token, pass) {
        (Some(_), Some(_)) => Err(ApiError::bad_request(
            "auth must be a token or a user and pass, not both",
        )),
        (Some(token), None) => Ok(EndpointAuth::Token { token }),
        (None, Some(pass)) => {
            let user = match (user, current) {
                (Some(user), _) => user,
                (None, EndpointAuth::Basic { user, .. }) => user.clone(),
                (None, EndpointAuth::Token { .. }) => String::new(),
            };
            Ok(EndpointAuth::Basic { user, pass })
        }
        (None, None) => match (user, current) {
            (Some(user), EndpointAuth::Basic { pass, .. }) => Ok(EndpointAuth::Basic {
                user,
                pass: pass.clone(),
            }),
            (Some(_), EndpointAuth::Token { .. }) => {
                Err(ApiError::bad_request("a user needs a password"))
            }
            (None, _) => Ok(current.clone()),
        },
    }
}

/// `DELETE /api/endpoints/{id}`: 409 while a pool (and so any binding to it)
/// still references the endpoint.
async fn remove(
    Path(id): Path<String>,
    State(state): State<AppState>,
) -> Result<Json<Value>, ApiError> {
    let deleted = id.clone();
    state
        .store()
        .mutate_async(move |config| {
            let position = config
                .endpoints
                .iter()
                .position(|endpoint| endpoint.id == id)
                .ok_or_else(|| ApiError::not_found(format!("no endpoint '{id}'")))?;
            // Bindings reference pools only, so a pool member check covers
            // every binding that could reach this endpoint; the reason names
            // the bound client when there is one so the conflict is precise.
            if let Some(pool) = config
                .pools
                .iter()
                .find(|pool| pool.members.iter().any(|member| member.endpoint == id))
            {
                let clients: Vec<&str> = config
                    .bindings
                    .iter()
                    .filter(|binding| binding.pool_ids.contains(&pool.id))
                    .map(|binding| binding.client.as_str())
                    .collect();
                let reason = if clients.is_empty() {
                    format!("endpoint '{id}' is used by pool '{}'", pool.id)
                } else {
                    format!(
                        "endpoint '{id}' is used by pool '{}' (bound to client '{}')",
                        pool.id,
                        clients.join("', '")
                    )
                };
                return Err(ApiError::conflict(reason));
            }
            config.endpoints.remove(position);
            Ok(())
        })
        .await?;
    Ok(Json(json!({ "status": "deleted", "id": deleted })))
}

/// The outcome of a manual endpoint test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointTestReport {
    /// `healthy` when the probe answered 204, `dead` otherwise.
    pub status: String,
    pub latency_ms: Option<u64>,
    /// A human error with no credential and no endpoint URL.
    pub error: Option<String>,
}

/// `POST /api/endpoints/{id}/test`: one authenticated probe, reported only.
///
/// The result is never written to [`SharedRuntime::health`], so a manual test
/// cannot shift traffic.
async fn test_endpoint(
    Path(id): Path<String>,
    State(state): State<AppState>,
) -> Result<Json<EndpointTestReport>, ApiError> {
    let endpoint = state
        .store()
        .snapshot()
        .endpoints
        .into_iter()
        .find(|endpoint| endpoint.id == id)
        .ok_or_else(|| ApiError::not_found(format!("no endpoint '{id}'")))?;
    let started = Instant::now();
    let outcome = probe_health(
        &endpoint.endpoint,
        &endpoint.auth,
        Duration::from_millis(endpoint.timeout_ms),
    )
    .await;
    Ok(Json(report(outcome, elapsed_ms(started))))
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Maps a probe outcome; only a 204 counts as healthy, like the monitor.
fn report(
    outcome: Result<u16, proxy_pool_transport::Error>,
    latency_ms: u64,
) -> EndpointTestReport {
    match outcome {
        Ok(204) => EndpointTestReport {
            status: "healthy".into(),
            latency_ms: Some(latency_ms),
            error: None,
        },
        Ok(status) => EndpointTestReport {
            status: "dead".into(),
            latency_ms: Some(latency_ms),
            error: Some(format!("the endpoint answered HTTP {status}")),
        },
        Err(error) => EndpointTestReport {
            status: "dead".into(),
            latency_ms: Some(latency_ms),
            error: Some(error.to_string()),
        },
    }
}

/// A bulk action over a set of endpoint ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum BulkAction {
    Enable,
    Disable,
    Test,
}

/// The body of `POST /api/endpoints/bulk`.
#[derive(Debug, Deserialize)]
struct BulkRequest {
    ids: Vec<String>,
    action: BulkAction,
}

/// One endpoint's outcome in a bulk response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkResult {
    pub id: String,
    /// `enabled`, `disabled`, `healthy`, `dead` or `missing`.
    pub status: String,
    pub latency_ms: Option<u64>,
    pub error: Option<String>,
}

/// The response of `POST /api/endpoints/bulk`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkResponse {
    pub results: Vec<BulkResult>,
}

/// `POST /api/endpoints/bulk`: enable or disable a set atomically, or test it.
///
/// An enable/disable batch with an unknown id is a 404 and changes nothing. A
/// test batch reports an unknown id as `missing` and still probes the rest.
async fn bulk(
    State(state): State<AppState>,
    ApiJson(request): ApiJson<BulkRequest>,
) -> Result<Json<BulkResponse>, ApiError> {
    if request.ids.is_empty() {
        return Err(ApiError::bad_request("ids must not be empty"));
    }
    let mut seen = HashSet::new();
    let ids: Vec<String> = request
        .ids
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect();

    match request.action {
        BulkAction::Enable | BulkAction::Disable => {
            let enable = request.action == BulkAction::Enable;
            let batch = ids.clone();
            state
                .store()
                .mutate_async(move |config| {
                    for id in &batch {
                        let endpoint = config
                            .endpoints
                            .iter_mut()
                            .find(|endpoint| &endpoint.id == id)
                            .ok_or_else(|| ApiError::not_found(format!("no endpoint '{id}'")))?;
                        endpoint.enabled = enable;
                    }
                    Ok(())
                })
                .await?;
            let status = if enable { "enabled" } else { "disabled" };
            let results = ids
                .into_iter()
                .map(|id| BulkResult {
                    id,
                    status: status.into(),
                    latency_ms: None,
                    error: None,
                })
                .collect();
            Ok(Json(BulkResponse { results }))
        }
        BulkAction::Test => {
            let endpoints = state.store().snapshot().endpoints;
            let mut results = Vec::with_capacity(ids.len());
            for id in ids {
                let Some(endpoint) = endpoints.iter().find(|endpoint| endpoint.id == id) else {
                    results.push(BulkResult {
                        id,
                        status: "missing".into(),
                        latency_ms: None,
                        error: Some("no such endpoint".into()),
                    });
                    continue;
                };
                let started = Instant::now();
                let outcome = probe_health(
                    &endpoint.endpoint,
                    &endpoint.auth,
                    Duration::from_millis(endpoint.timeout_ms),
                )
                .await;
                let report = report(outcome, elapsed_ms(started));
                results.push(BulkResult {
                    id,
                    status: report.status,
                    latency_ms: report.latency_ms,
                    error: report.error,
                });
            }
            Ok(Json(BulkResponse { results }))
        }
    }
}

#[cfg(test)]
mod tests {
    use proxy_pool_transport::Error;

    use super::report;

    #[test]
    fn a_probe_report_maps_outcomes_without_credentials() {
        let healthy = report(Ok(204), 5);
        assert_eq!(healthy.status, "healthy");
        assert_eq!(healthy.latency_ms, Some(5));
        assert_eq!(healthy.error, None);

        let wrong_status = report(Ok(500), 7);
        assert_eq!(wrong_status.status, "dead");
        assert_eq!(wrong_status.latency_ms, Some(7));
        assert!(
            wrong_status
                .error
                .as_deref()
                .is_some_and(|error| error.contains("500")),
            "the status is named"
        );

        let failed = report(Err(Error::InvalidUrl), 3);
        assert_eq!(failed.status, "dead");
        assert_eq!(failed.latency_ms, Some(3));
        assert_eq!(failed.error.as_deref(), Some("invalid relay url"));
    }
}
