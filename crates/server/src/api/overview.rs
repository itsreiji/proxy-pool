//! The traffic overview API.
//!
//! Legacy totals retain their endpoint-only semantics. Route rows use the
//! independent overall, pool, direct and endpoint cuts from the shared runtime.

use std::{
    collections::{BTreeMap, HashSet},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{Json, Router, extract::State, routing::get};
use proxy_pool_core::{
    api::{EndpointSummary, Overview, TrafficRow, TrafficTotals},
    config::{Config, EndpointConfig},
    health::HealthStatus,
    stats::TrafficSnapshot,
};
use proxy_pool_proxy::pool::SharedRuntime;

use crate::{AppState, auth::rfc3339};

/// The overview route, mounted behind the session guard by [`crate::app`].
pub fn router() -> Router<AppState> {
    Router::new().route("/api/overview", get(overview))
}

/// `GET /api/overview`: legacy endpoint totals plus full since-start route rows.
async fn overview(State(state): State<AppState>) -> Json<Overview> {
    let config = state.store().snapshot();
    let endpoints: Vec<EndpointSummary> = config
        .endpoints
        .iter()
        .map(|endpoint| summarize(endpoint, &state.shared))
        .collect();

    let mut totals = TrafficTotals {
        attempts: 0,
        successes: 0,
        failures: 0,
        in_flight: 0,
        latency_ms: None,
    };
    let mut latency_total = 0u64;
    let mut latency_samples = 0u64;
    for (_, stats) in state.shared.stats.iter() {
        totals.attempts = totals.attempts.saturating_add(stats.attempts());
        totals.successes = totals.successes.saturating_add(stats.successes());
        totals.failures = totals.failures.saturating_add(stats.failures());
        totals.in_flight = totals
            .in_flight
            .saturating_add(u64::try_from(stats.in_flight()).unwrap_or(u64::MAX));
        if let Some(latency) = stats.latency_ms() {
            latency_total = latency_total.saturating_add(latency);
            latency_samples = latency_samples.saturating_add(1);
        }
    }
    totals.latency_ms = latency_total.checked_div(latency_samples);

    Json(Overview {
        totals,
        endpoints,
        routes: traffic_rows(&config, &state.shared),
        generated_at: rfc3339(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        ),
    })
}

fn traffic_rows(config: &Config, shared: &SharedRuntime) -> Vec<TrafficRow> {
    let mut rows = vec![traffic_row(
        "Overall".into(),
        "overall",
        None,
        shared.overall.snapshot(),
    )];
    let mut pools: BTreeMap<_, _> = shared
        .pool_snapshots()
        .into_iter()
        .map(|(id, counters)| (id, counters.snapshot()))
        .collect();
    for pool in &config.pools {
        pools.entry(pool.id.clone()).or_default();
    }
    for (id, snapshot) in pools {
        let name = config
            .pools
            .iter()
            .find(|pool| pool.id == id)
            .map_or(id.as_str(), |pool| pool.name.as_str());
        rows.push(traffic_row(
            format!("Pool {name}"),
            "pool",
            Some(id),
            snapshot,
        ));
    }
    rows.push(traffic_row(
        "Direct".into(),
        "direct",
        None,
        shared.direct.snapshot(),
    ));
    let mut configured = HashSet::new();
    for endpoint in &config.endpoints {
        configured.insert(endpoint.id.as_str());
        rows.push(traffic_row(
            endpoint.name.clone(),
            "endpoint",
            Some(endpoint.id.clone()),
            shared
                .stats
                .get(&endpoint.id)
                .map_or_else(TrafficSnapshot::default, |stats| stats.traffic().snapshot()),
        ));
    }
    let mut removed: Vec<_> = shared
        .stats
        .iter()
        .into_iter()
        .filter(|(id, _)| !configured.contains(id.as_str()))
        .collect();
    removed.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    for (id, stats) in removed {
        rows.push(traffic_row(
            format!("Removed {id}"),
            "removed",
            Some(id),
            stats.traffic().snapshot(),
        ));
    }
    rows
}

fn traffic_row(
    route: String,
    kind: &str,
    id: Option<String>,
    snapshot: TrafficSnapshot,
) -> TrafficRow {
    TrafficRow {
        route,
        kind: kind.into(),
        id,
        upload_bytes: snapshot.upload_bytes,
        download_bytes: snapshot.download_bytes,
        attempts: snapshot.attempts,
        known_upload_attempts: snapshot.known_upload_attempts,
        complete_download_attempts: snapshot.complete_download_attempts,
        send_failures: snapshot.send_failures,
        cancelled_downloads: snapshot.cancelled_downloads,
        download_errors: snapshot.download_errors,
    }
}

/// One endpoint row with live health and traffic merged in.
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
