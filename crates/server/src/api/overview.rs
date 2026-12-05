//! The traffic overview API.
//!
//! Totals are summed from the shared per-endpoint counters; the latency total
//! is the mean of the endpoints that have a sample, so it never invents a
//! number for an endpoint that has not answered yet.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::{Json, Router, extract::State, routing::get};
use proxy_pool_core::{
    api::{EndpointSummary, Overview, TrafficTotals},
    config::EndpointConfig,
    health::HealthStatus,
};
use proxy_pool_proxy::pool::SharedRuntime;

use crate::{AppState, auth::rfc3339};

/// The overview route, mounted behind the session guard by [`crate::app`].
pub fn router() -> Router<AppState> {
    Router::new().route("/api/overview", get(overview))
}

/// `GET /api/overview`: traffic totals plus one row per endpoint.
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
        generated_at: rfc3339(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        ),
    })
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
