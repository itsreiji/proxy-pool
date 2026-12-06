use std::{
    future::Future,
    net::IpAddr,
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::post,
};
use proxy_pool_core::{
    api::{RouteTestReport, RouteTestRequest},
    config::{Capability, EndpointConfig, relay_for_endpoint},
    net::forbidden_literal,
};
use proxy_pool_transport::{Error, WsTunnel};

use crate::{ApiError, AppState, extract::ApiJson};

/// Opens one diagnostic tunnel without using routing health, counters or permits.
pub trait RouteTester: Clone + Send + Sync + 'static {
    /// Returns setup latency in milliseconds; the route sanitizes any error.
    fn test(
        &self,
        endpoint: &EndpointConfig,
        host: &str,
        port: u16,
    ) -> impl Future<Output = Result<u64, Error>> + Send;
}

#[derive(Clone, Copy)]
struct ProductionTester;

impl RouteTester for ProductionTester {
    async fn test(&self, endpoint: &EndpointConfig, host: &str, port: u16) -> Result<u64, Error> {
        let relay = relay_for_endpoint(endpoint);
        let started = Instant::now();
        // WsTunnel has per-phase timeouts; this caps the complete setup as well.
        let tunnel = tokio::time::timeout(
            Duration::from_millis(endpoint.timeout_ms),
            WsTunnel::open(&relay, host, port),
        )
        .await
        .map_err(|_| Error::Timeout)??;
        let latency_ms = elapsed_ms(started);
        drop(tunnel);
        Ok(latency_ms)
    }
}

pub(crate) fn router() -> Router<AppState> {
    router_with(ProductionTester)
}

pub(crate) fn router_with<T: RouteTester>(tester: T) -> Router<AppState> {
    Router::new().route(
        "/api/endpoints/{id}/route-test",
        post(
            move |id: Path<String>, state: State<AppState>, body: ApiJson<RouteTestRequest>| {
                let tester = tester.clone();
                async move { handle(id, state, tester, body).await }
            },
        ),
    )
}

async fn handle<T: RouteTester>(
    Path(id): Path<String>,
    State(state): State<AppState>,
    tester: T,
    ApiJson(request): ApiJson<RouteTestRequest>,
) -> Result<Json<RouteTestReport>, ApiError> {
    let endpoint = state
        .store()
        .snapshot()
        .endpoints
        .into_iter()
        .find(|endpoint| endpoint.id == id)
        .ok_or_else(|| ApiError::not_found("no such endpoint"))?;
    if !endpoint.capabilities.contains(&Capability::Tunnel) {
        return Err(ApiError::bad_request("the endpoint must support tunnels"));
    }
    let host = request.host.as_deref().unwrap_or("example.com");
    let port = request.port.unwrap_or(443);
    if port == 0 || !valid_host(host) || forbidden_literal(host) {
        return Err(ApiError::bad_request(
            "invalid or forbidden route test target",
        ));
    }
    let started = Instant::now();
    let report = match tester.test(&endpoint, host, port).await {
        Ok(latency_ms) => RouteTestReport {
            ok: true,
            latency_ms,
            error: None,
        },
        Err(error) => RouteTestReport {
            ok: false,
            latency_ms: elapsed_ms(started),
            // Worker detail, error codes and transport errors are untrusted text.
            error: Some(
                match error {
                    Error::Timeout => "the route test timed out",
                    Error::TargetRejected(_) => "the relay rejected the target",
                    Error::VersionMismatch { .. } => "the relay protocol version does not match",
                    _ => "the route test failed",
                }
                .into(),
            ),
        },
    };
    Ok(Json(report))
}

fn valid_host(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    if let Some(bare) = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
    {
        return bare.parse::<std::net::Ipv6Addr>().is_ok();
    }
    let name = host.strip_suffix('.').unwrap_or(host);
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
