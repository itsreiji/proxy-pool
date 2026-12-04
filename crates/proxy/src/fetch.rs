//! Absolute-form fetch dispatch: explicit HTTPS through a bound pool.
//!
//! Bound HTTP targets are rejected without dialing anything: the approved
//! decision is HTTPS-only for the fetch relay, with no rewrite or direct
//! fallback. CONNECT stays a separate opaque tunnel path.

use std::{
    collections::HashMap,
    error::Error as StdError,
    sync::Arc,
    time::{Duration, Instant},
};

use http_body_util::{BodyExt, Empty, combinators::UnsyncBoxBody};
use hyper::{
    Request, Response, StatusCode,
    body::{Body, Bytes, Frame, Incoming, SizeHint},
    header::{self, HeaderMap, HeaderName},
};
use proxy_pool_core::{
    config::{EndpointConfig, PoolConfig},
    fetch::{FetchTarget, validate_method},
    pool::Resolution,
    stats::EndpointStats,
    strategy::SelectionKey,
};
use proxy_pool_transport::{
    Error as TransportError,
    fetch::{DeadlineBody, FetchRequest, SendError},
};
use tokio::{sync::OwnedSemaphorePermit, time::timeout};

use crate::{
    connect::{MAX_ATTEMPTS, setup_deadline},
    http_forward,
    pool::{PoolCapability, PoolRuntime},
    server::{ProxyBody, ProxyState, text_response},
};

type BoxError = Box<dyn StdError + Send + Sync>;
type RequestBody = UnsyncBoxBody<Bytes, BoxError>;

/// The single-use request body for one attempt.
///
/// The client body can be spent by a failed attempt, so a retry is only
/// possible when the original body was already empty; then an empty body is
/// used instead of cloning or rewinding anything.
fn request_body(incoming: Option<Incoming>) -> RequestBody {
    match incoming {
        Some(body) => body
            .map_err(|error| -> BoxError { Box::new(error) })
            .boxed_unsync(),
        None => Empty::<Bytes>::new()
            .map_err(|never| -> BoxError { match never {} })
            .boxed_unsync(),
    }
}

/// Releases the endpoint permit and closes the in-flight counter exactly when
/// the response body is finished, dropped, timed out, disconnected or shut
/// down with the connection.
struct BodyGuard {
    stats: Option<Arc<EndpointStats>>,
}

impl Drop for BodyGuard {
    fn drop(&mut self) {
        if let Some(stats) = &self.stats {
            stats.end();
        }
    }
}

/// The relay response body plus everything that must outlive it.
struct FetchBody {
    inner: DeadlineBody,
    _permit: OwnedSemaphorePermit,
    _guard: BodyGuard,
}

impl Body for FetchBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

pub(crate) async fn handle(req: Request<Incoming>, state: ProxyState) -> Response<ProxyBody> {
    // The endpoint deadline starts at admission, so permit waiting is inside it.
    let admission = Instant::now();
    let Some(pools) = state.pools.clone() else {
        return http_forward::handle(req, &state).await;
    };
    match pools.registry.resolve("http") {
        Resolution::Legacy => http_forward::handle(req, &state).await,
        Resolution::Unbound => {
            tracing::debug!("absolute-form request has no usable pool");
            text_response(StatusCode::BAD_GATEWAY, "fetch relay is not available\n")
        }
        Resolution::Bound(pool) => handle_bound(req, &state, &pools, pool, admission).await,
    }
}

/// Parses an explicit HTTPS absolute-form target.
///
/// A bound HTTP target is a deliberate 502 with no dial and no rewrite.
fn fetch_target(req: &Request<Incoming>) -> Result<FetchTarget, Response<ProxyBody>> {
    let uri = req.uri();
    match uri.scheme_str() {
        Some("https") => {}
        Some("http") => {
            return Err(text_response(
                StatusCode::BAD_GATEWAY,
                "fetch relay is not available\n",
            ));
        }
        _ => {
            return Err(text_response(
                StatusCode::BAD_REQUEST,
                "unsupported URI scheme\n",
            ));
        }
    }
    let Some(authority) = uri.authority() else {
        return Err(text_response(
            StatusCode::BAD_REQUEST,
            "absolute-form request required (configure this as an HTTP proxy)\n",
        ));
    };
    let origin = format!("https://{}", authority.as_str());
    let path = uri.path_and_query().map_or("/", |path| path.as_str());
    FetchTarget::from_wire(&[&origin], &[path])
        .map_err(|_| text_response(StatusCode::BAD_REQUEST, "invalid fetch destination\n"))
}

fn has_upgrade(headers: &HeaderMap) -> bool {
    if headers.contains_key(header::UPGRADE) {
        return true;
    }
    headers.get_all(header::CONNECTION).iter().any(|value| {
        value.to_str().is_ok_and(|tokens| {
            tokens
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        })
    })
}

/// The absolute request deadline for an attempt.
///
/// The first attempted endpoint anchors it at admission. A later endpoint
/// never replaces or extends it, even when its own `timeout_ms` is larger.
fn anchor_deadline(
    admission: Instant,
    anchored: Option<Instant>,
    endpoint: &EndpointConfig,
) -> Option<Instant> {
    match anchored {
        Some(deadline) => Some(deadline),
        None => admission.checked_add(Duration::from_millis(endpoint.timeout_ms)),
    }
}

async fn handle_bound(
    req: Request<Incoming>,
    state: &ProxyState,
    pools: &Arc<PoolRuntime>,
    pool: &PoolConfig,
    admission: Instant,
) -> Response<ProxyBody> {
    let target = match fetch_target(&req) {
        Ok(target) => target,
        Err(response) => return response,
    };
    if validate_method(req.method().as_str(), has_upgrade(req.headers())).is_err() {
        return text_response(StatusCode::BAD_REQUEST, "unsupported fetch method\n");
    }

    let candidates = pools.eligible(pool, PoolCapability::Fetch(&target));
    if candidates.is_empty() {
        tracing::debug!(pool = %pool.name, "fetch has no eligible endpoint");
        return text_response(StatusCode::BAD_GATEWAY, "fetch relay is not available\n");
    }

    // Setup, including permit waiting, also shares the connect budget.
    let Some(setup_deadline) = setup_deadline(
        admission,
        Duration::from_millis(state.cfg.connect_timeout_ms),
    ) else {
        return text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n");
    };

    let peer = state.peer.to_string();
    let origin = target.origin().to_string();
    let (parts, incoming) = req.into_parts();
    let method = parts.method;
    let headers = parts.headers;
    // A non-empty body cannot be replayed after an attempt consumed it.
    let retryable = incoming.is_end_stream();
    let mut body = Some(incoming);
    let mut tries: HashMap<String, u32> = HashMap::new();
    let mut anchored: Option<Instant> = None;
    let mut last_timed_out = false;

    loop {
        let attempted: usize = tries.values().map(|count| *count as usize).sum();
        if attempted >= MAX_ATTEMPTS {
            break;
        }
        let available: Vec<_> = candidates
            .iter()
            .filter(|(endpoint, _)| {
                tries.get(&endpoint.id).copied().unwrap_or(0)
                    < endpoint.max_retries.saturating_add(1)
            })
            .copied()
            .collect();
        if available.is_empty() {
            break;
        }

        let key = SelectionKey {
            target: &origin,
            client: &peer,
        };
        let Some(index) = pools.select(pool, &available, &key, Instant::now()) else {
            break;
        };
        let (endpoint, _member) = available[index];

        let Some(deadline) = anchor_deadline(admission, anchored, endpoint) else {
            last_timed_out = true;
            break;
        };
        anchored = Some(deadline);

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            last_timed_out = true;
            break;
        }
        let Some(semaphore) = pools.permit(&endpoint.id) else {
            *tries.entry(endpoint.id.clone()).or_insert(0) += 1;
            continue;
        };
        // Waiting for the endpoint permit is setup too, so the shared connect
        // budget bounds it as well as the absolute endpoint deadline.
        let now = Instant::now();
        let wait = deadline
            .saturating_duration_since(now)
            .min(setup_deadline.saturating_duration_since(now));
        if wait.is_zero() {
            last_timed_out = true;
            break;
        }
        let permit = match timeout(wait, semaphore.acquire_owned()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => {
                *tries.entry(endpoint.id.clone()).or_insert(0) += 1;
                continue;
            }
            Err(_) => {
                last_timed_out = true;
                break;
            }
        };

        // The endpoint cap and the remaining absolute deadline both apply;
        // setup is additionally bounded by what is left of the connect budget.
        let remaining = deadline.saturating_duration_since(Instant::now());
        let attempt_budget = remaining.min(Duration::from_millis(endpoint.timeout_ms));
        let setup_remaining = setup_deadline.saturating_duration_since(Instant::now());
        let setup_budget = setup_remaining.min(attempt_budget);
        if attempt_budget.is_zero() || setup_budget.is_zero() {
            last_timed_out = true;
            drop(permit);
            break;
        }

        let stats = pools.stats(&endpoint.id);
        if let Some(stats) = &stats {
            stats.begin();
        }
        let client = match pools.fetch_client(endpoint, attempt_budget) {
            Ok(client) => client,
            Err(error) => {
                tracing::debug!(endpoint = %endpoint.id, %error, "fetch client setup failed");
                if let Some(stats) = &stats {
                    stats.record_failure();
                    stats.end();
                }
                drop(permit);
                *tries.entry(endpoint.id.clone()).or_insert(0) += 1;
                continue;
            }
        };
        tracing::debug!(
            pool = %pool.name,
            endpoint = %endpoint.id,
            transport = "fetch",
            origin = %origin,
            "fetch"
        );
        let started = Instant::now();
        let sent = timeout(
            setup_budget,
            client.send(FetchRequest::new(
                method.clone(),
                target.clone(),
                headers.clone(),
                request_body(body.take()),
            )),
        )
        .await;

        match sent {
            Ok(Ok(response)) => {
                if let Some(stats) = &stats {
                    let latency = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    stats.record_success(latency);
                }
                let status = response.status;
                let mut headers = response.headers;
                filter_response_headers(&mut headers);
                let body = FetchBody {
                    inner: response.body,
                    _permit: permit,
                    _guard: BodyGuard { stats },
                };
                let mut result = Response::new(body.boxed());
                *result.status_mut() = status;
                *result.headers_mut() = headers;
                return result;
            }
            Ok(Err(error)) => {
                let timed_out = matches!(
                    &error,
                    SendError::PreDispatch(TransportError::Timeout)
                        | SendError::Terminal(TransportError::Timeout)
                );
                let retry = retryable && matches!(error, SendError::PreDispatch(_));
                if let Some(stats) = &stats {
                    stats.record_failure();
                    stats.end();
                }
                drop(permit);
                *tries.entry(endpoint.id.clone()).or_insert(0) += 1;
                tracing::debug!(origin = %origin, endpoint = %endpoint.id, %error, "fetch attempt failed");
                last_timed_out = timed_out;
                if retry {
                    continue;
                }
                return if timed_out {
                    text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n")
                } else {
                    text_response(StatusCode::BAD_GATEWAY, "bad gateway\n")
                };
            }
            Err(_) => {
                if let Some(stats) = &stats {
                    stats.record_failure();
                    stats.end();
                }
                drop(permit);
                *tries.entry(endpoint.id.clone()).or_insert(0) += 1;
                last_timed_out = true;
                break;
            }
        }
    }

    if last_timed_out {
        text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n")
    } else {
        text_response(StatusCode::BAD_GATEWAY, "bad gateway\n")
    }
}

/// Removes hop-by-hop, proxy and relay-internal response fields before the
/// origin response is written back to the client.
fn filter_response_headers(headers: &mut HeaderMap) {
    let mut nominated = Vec::new();
    for value in headers.get_all(header::CONNECTION) {
        if let Ok(value) = value.to_str() {
            nominated.extend(
                value
                    .split(',')
                    .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok()),
            );
        }
    }
    for name in nominated {
        headers.remove(name);
    }
    let reserved: Vec<HeaderName> = headers
        .keys()
        .filter(|name| name.as_str().starts_with("x-relay-"))
        .cloned()
        .collect();
    for name in reserved {
        headers.remove(name);
    }
    for name in [
        header::CONNECTION,
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
    ] {
        headers.remove(name);
    }
    headers.remove("keep-alive");
    headers.remove("proxy-connection");
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use proxy_pool_core::config::EndpointConfig;

    use super::anchor_deadline;

    fn endpoint(timeout_ms: u64) -> EndpointConfig {
        EndpointConfig {
            timeout_ms,
            ..EndpointConfig::default()
        }
    }

    #[test]
    fn a_later_endpoint_never_extends_the_admission_deadline() {
        let admission = Instant::now();
        let first = anchor_deadline(admission, None, &endpoint(1_000)).expect("deadline");
        assert_eq!(first, admission + Duration::from_millis(1_000));
        let later = anchor_deadline(admission, Some(first), &endpoint(5_000)).expect("deadline");
        assert_eq!(
            later, first,
            "a larger later timeout must not grant a fresh budget"
        );

        let admission = Instant::now();
        let first = anchor_deadline(admission, None, &endpoint(5_000)).expect("deadline");
        let later = anchor_deadline(admission, Some(first), &endpoint(1_000)).expect("deadline");
        assert_eq!(
            later, first,
            "a smaller later timeout does not move the absolute deadline either"
        );
    }

    #[test]
    fn an_unrepresentable_admission_deadline_fails_closed() {
        // Find the largest whole-second offset this platform's `Instant` can
        // represent; one more second then cannot be added, so the deadline
        // must fail closed instead of wrapping.
        let now = Instant::now();
        let (mut low, mut high) = (0u64, u64::MAX);
        while low < high {
            let mid = low + (high - low) / 2 + 1;
            if now.checked_add(Duration::from_secs(mid)).is_some() {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        let Some(near_max) = now.checked_add(Duration::from_secs(low)) else {
            return;
        };
        if near_max.checked_add(Duration::from_millis(1_000)).is_some() {
            // This platform's `Instant` range exceeds any u64-millisecond
            // duration, so the overflow branch is unreachable here.
            return;
        }
        assert!(anchor_deadline(near_max, None, &endpoint(1_000)).is_none());
    }
}
