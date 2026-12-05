//! The pools API.
//!
//! Listing resolves each member's endpoint name from the registry. A manual
//! pool test fans out bounded health probes and reports each member's outcome;
//! it never writes routing health, so it cannot shift traffic.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, patch, post},
};
use proxy_pool_core::{
    api::{PoolCreate, PoolMemberInput, PoolSummary, PoolUpdate},
    config::{PoolConfig, PoolMember},
    pool::Registry,
};
use proxy_pool_transport::health::probe_health;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::{ApiError, AppState, extract::ApiJson};

/// The maximum number of pool members probed at once.
const PROBE_CONCURRENCY: usize = 4;

/// The pool routes, mounted behind the session guard by [`crate::app`].
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/pools", get(list).post(create))
        .route("/api/pools/{id}", patch(update).delete(remove))
        .route("/api/pools/{id}/test", post(test_pool))
}

/// `GET /api/pools`: every pool with its members and resolved endpoint names.
async fn list(State(state): State<AppState>) -> Json<Vec<PoolSummary>> {
    let config = state.store().snapshot();
    let registry = Registry::from_config(&config);
    Json(
        config
            .pools
            .iter()
            .map(|pool| summarize(pool, &registry))
            .collect(),
    )
}

/// One pool row with each member's endpoint name resolved from the registry.
fn summarize(pool: &PoolConfig, registry: &Registry) -> PoolSummary {
    let mut summary = PoolSummary::from(pool);
    for member in &mut summary.members {
        if let Some(endpoint) = registry.endpoint(&member.endpoint_id) {
            member.endpoint_name = endpoint.name.clone();
        }
    }
    summary
}

fn member(input: PoolMemberInput) -> PoolMember {
    PoolMember {
        endpoint: input.endpoint_id,
        enabled: input.enabled,
        weight: input.weight,
    }
}

/// `POST /api/pools`: creates a pool after validating the resulting config.
async fn create(
    State(state): State<AppState>,
    ApiJson(request): ApiJson<PoolCreate>,
) -> Result<(StatusCode, Json<PoolSummary>), ApiError> {
    let pool = PoolConfig {
        id: Registry::new_pool_id(),
        name: request.name,
        strategy: request.strategy,
        sticky_window_minutes: request.sticky_window_minutes,
        members: request.members.into_iter().map(member).collect(),
        enabled: request.enabled,
    };
    let created = pool.clone();
    state
        .store()
        .mutate_async(move |config| {
            if config
                .pools
                .iter()
                .any(|existing| existing.name.eq_ignore_ascii_case(&pool.name))
            {
                return Err(ApiError::conflict(format!(
                    "a pool named '{}' already exists",
                    pool.name
                )));
            }
            config.pools.push(pool);
            Ok(())
        })
        .await?;
    let registry = Registry::from_config(&state.store().snapshot());
    Ok((StatusCode::CREATED, Json(summarize(&created, &registry))))
}

/// `PATCH /api/pools/{id}`: a partial edit; absent fields keep their value.
async fn update(
    Path(id): Path<String>,
    State(state): State<AppState>,
    ApiJson(request): ApiJson<PoolUpdate>,
) -> Result<Json<PoolSummary>, ApiError> {
    let updated = state
        .store()
        .mutate_async(move |config| {
            let position = config
                .pools
                .iter()
                .position(|pool| pool.id == id)
                .ok_or_else(|| ApiError::not_found(format!("no pool '{id}'")))?;
            if let Some(name) = request.name.as_deref()
                && config
                    .pools
                    .iter()
                    .any(|pool| pool.id != id && pool.name.eq_ignore_ascii_case(name))
            {
                return Err(ApiError::conflict(format!(
                    "a pool named '{name}' already exists"
                )));
            }
            let pool = &mut config.pools[position];
            if let Some(name) = request.name {
                pool.name = name;
            }
            if let Some(strategy) = request.strategy {
                pool.strategy = strategy;
            }
            if let Some(window) = request.sticky_window_minutes {
                pool.sticky_window_minutes = window;
            }
            if let Some(members) = request.members {
                pool.members = members.into_iter().map(member).collect();
            }
            if let Some(enabled) = request.enabled {
                pool.enabled = enabled;
            }
            Ok(pool.clone())
        })
        .await?;
    let registry = Registry::from_config(&state.store().snapshot());
    Ok(Json(summarize(&updated, &registry)))
}

/// `DELETE /api/pools/{id}`: 409 while a binding references the pool.
async fn remove(
    Path(id): Path<String>,
    State(state): State<AppState>,
) -> Result<Json<Value>, ApiError> {
    let deleted = id.clone();
    state
        .store()
        .mutate_async(move |config| {
            let position = config
                .pools
                .iter()
                .position(|pool| pool.id == id)
                .ok_or_else(|| ApiError::not_found(format!("no pool '{id}'")))?;
            let clients: Vec<&str> = config
                .bindings
                .iter()
                .filter(|binding| binding.pool_ids.contains(&id))
                .map(|binding| binding.client.as_str())
                .collect();
            if !clients.is_empty() {
                return Err(ApiError::conflict(format!(
                    "pool '{id}' is bound to client '{}'",
                    clients.join("', '")
                )));
            }
            config.pools.remove(position);
            Ok(())
        })
        .await?;
    Ok(Json(json!({ "status": "deleted", "id": deleted })))
}

/// One member's outcome in a pool test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolMemberTest {
    pub endpoint_id: String,
    pub endpoint_name: String,
    /// `healthy`, `dead`, `skipped` or `missing`.
    pub status: String,
    pub latency_ms: Option<u64>,
    /// A human error with no credential and no endpoint URL.
    pub error: Option<String>,
}

/// The response of `POST /api/pools/{id}/test`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolTestReport {
    pub pool_id: String,
    pub members: Vec<PoolMemberTest>,
}

/// A probe result before it is paired with its member.
#[derive(Debug)]
struct ProbeOutcome {
    status: String,
    latency_ms: Option<u64>,
    error: Option<String>,
}

/// `POST /api/pools/{id}/test`: bounded probes over enabled members, reported
/// only. The result is never written to [`AppState::shared`] health.
async fn test_pool(
    Path(id): Path<String>,
    State(state): State<AppState>,
) -> Result<Json<PoolTestReport>, ApiError> {
    let config = state.store().snapshot();
    let pool = config
        .pools
        .iter()
        .find(|pool| pool.id == id)
        .ok_or_else(|| ApiError::not_found(format!("no pool '{id}'")))?;
    let permits = Arc::new(Semaphore::new(PROBE_CONCURRENCY));
    let mut rows: Vec<Option<PoolMemberTest>> = Vec::new();
    rows.resize_with(pool.members.len(), || None);
    let mut running = Vec::new();

    for (index, member) in pool.members.iter().enumerate() {
        let Some(endpoint) = config
            .endpoints
            .iter()
            .find(|endpoint| endpoint.id == member.endpoint)
        else {
            rows[index] = Some(PoolMemberTest {
                endpoint_id: member.endpoint.clone(),
                endpoint_name: String::new(),
                status: "missing".into(),
                latency_ms: None,
                error: Some("no such endpoint".into()),
            });
            continue;
        };
        let endpoint_id = endpoint.id.clone();
        let endpoint_name = endpoint.name.clone();
        if !member.enabled {
            rows[index] = Some(skipped(endpoint_id, endpoint_name, "member is disabled"));
            continue;
        }
        if !endpoint.enabled {
            rows[index] = Some(skipped(endpoint_id, endpoint_name, "endpoint is disabled"));
            continue;
        }
        let endpoint = endpoint.clone();
        let permits = Arc::clone(&permits);
        running.push((
            index,
            endpoint_id,
            endpoint_name,
            tokio::spawn(async move {
                let _permit = permits
                    .acquire_owned()
                    .await
                    .expect("the test semaphore is never closed");
                let started = Instant::now();
                let outcome = probe_health(
                    &endpoint.endpoint,
                    &endpoint.auth,
                    Duration::from_millis(endpoint.timeout_ms),
                )
                .await;
                probe_outcome(outcome, elapsed_ms(started))
            }),
        ));
    }

    for (index, endpoint_id, endpoint_name, task) in running {
        let outcome = task
            .await
            .map_err(|_| ApiError::internal("a pool probe task failed"))?;
        rows[index] = Some(PoolMemberTest {
            endpoint_id,
            endpoint_name,
            status: outcome.status,
            latency_ms: outcome.latency_ms,
            error: outcome.error,
        });
    }

    let members = rows
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| ApiError::internal("a pool probe result was missing"))?;
    Ok(Json(PoolTestReport {
        pool_id: pool.id.clone(),
        members,
    }))
}

fn skipped(endpoint_id: String, endpoint_name: String, reason: &str) -> PoolMemberTest {
    PoolMemberTest {
        endpoint_id,
        endpoint_name,
        status: "skipped".into(),
        latency_ms: None,
        error: Some(reason.into()),
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Maps a probe outcome; only a 204 counts as healthy, like the monitor.
fn probe_outcome(
    outcome: Result<u16, proxy_pool_transport::Error>,
    latency_ms: u64,
) -> ProbeOutcome {
    match outcome {
        Ok(204) => ProbeOutcome {
            status: "healthy".into(),
            latency_ms: Some(latency_ms),
            error: None,
        },
        Ok(status) => ProbeOutcome {
            status: "dead".into(),
            latency_ms: Some(latency_ms),
            error: Some(format!("the endpoint answered HTTP {status}")),
        },
        Err(error) => ProbeOutcome {
            status: "dead".into(),
            latency_ms: Some(latency_ms),
            error: Some(error.to_string()),
        },
    }
}
