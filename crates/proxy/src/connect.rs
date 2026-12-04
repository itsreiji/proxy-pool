use std::{
    collections::HashMap,
    convert::Infallible,
    time::{Duration, Instant},
};

use http_body_util::{BodyExt, Empty};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
};
use hyper_util::rt::TokioIo;
use proxy_pool_core::{
    config::{Capability, EndpointAuth, EndpointConfig, PoolConfig, PoolMember, RelayConfig},
    pool::Resolution,
    stats::EndpointStats,
    strategy::SelectionKey,
};
use proxy_pool_transport::{Error as TunnelError, WsTunnel};
use tokio::{
    io::{AsyncRead, AsyncWrite, copy_bidirectional},
    net::TcpStream,
    sync::OwnedSemaphorePermit,
};

use crate::{
    pool::PoolRuntime,
    server::{ProxyBody, ProxyState, text_response},
};

/// At most this many endpoint attempts per CONNECT, across all endpoints.
const MAX_ATTEMPTS: usize = 8;

/// Anything a CONNECT tunnel can be copied to: a direct TCP stream or a relay
/// tunnel. A blanket impl covers every `AsyncRead + AsyncWrite` stream.
pub trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T> AsyncReadWrite for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

pub(crate) async fn handle_connect(
    req: Request<Incoming>,
    state: ProxyState,
) -> Response<ProxyBody> {
    let authority = req
        .uri()
        .authority()
        .map(|authority| authority.as_str())
        .unwrap_or_else(|| req.uri().path());
    let Some((host, port)) = parse_authority(authority) else {
        tracing::debug!("CONNECT with a malformed authority");
        return text_response(StatusCode::BAD_REQUEST, "malformed CONNECT authority\n");
    };

    let Some(pools) = state.pools.clone() else {
        return legacy_connect(req, state, &host, port).await;
    };
    match pools.registry.resolve("http") {
        Resolution::Legacy => legacy_connect(req, state, &host, port).await,
        Resolution::Unbound => {
            tracing::debug!(%host, port, transport = "pool", "CONNECT has no usable pool");
            text_response(StatusCode::BAD_GATEWAY, "no usable pool for this client\n")
        }
        Resolution::Bound(pool) => {
            connect_through_pool(req, state, &pools, pool, &host, port).await
        }
    }
}

/// Absolute-form requests are fetch traffic. While pools are in play the fetch
/// relay does not exist yet (M4), so they fail closed instead of going direct.
pub(crate) fn fetch_unavailable(state: &ProxyState) -> Option<Response<ProxyBody>> {
    let pools = state.pools.as_ref()?;
    match pools.registry.resolve("http") {
        Resolution::Legacy => None,
        Resolution::Bound(_) | Resolution::Unbound => Some(text_response(
            StatusCode::BAD_GATEWAY,
            "fetch relay is not available\n",
        )),
    }
}

/// The M2 path: the legacy relay when enabled, otherwise a direct TCP stream.
async fn legacy_connect(
    req: Request<Incoming>,
    state: ProxyState,
    host: &str,
    port: u16,
) -> Response<ProxyBody> {
    // The relay handshake has its own budget; the smaller of the two caps the
    // whole CONNECT setup so neither timeout can be exceeded.
    let timeout_ms = if state.relay.enabled {
        state.cfg.connect_timeout_ms.min(state.relay.timeout_ms)
    } else {
        state.cfg.connect_timeout_ms
    };
    let connect_timeout = Duration::from_millis(timeout_ms);

    let upstream: Box<dyn AsyncReadWrite> = if state.relay.enabled {
        tracing::debug!(%host, port, transport = "relay", "CONNECT");
        match tokio::time::timeout(connect_timeout, WsTunnel::open(&state.relay, host, port)).await
        {
            Ok(Ok(tunnel)) => Box::new(tunnel),
            Ok(Err(error)) => {
                let timed_out = matches!(error, TunnelError::Timeout);
                tracing::debug!(%host, port, %error, "CONNECT relay failed");
                return if timed_out {
                    text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n")
                } else {
                    text_response(StatusCode::BAD_GATEWAY, "bad gateway\n")
                };
            }
            Err(_) => {
                tracing::debug!(%host, port, "CONNECT relay timed out");
                return text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n");
            }
        }
    } else {
        tracing::debug!(%host, port, transport = "direct", "CONNECT");
        match tokio::time::timeout(connect_timeout, TcpStream::connect((host, port))).await {
            Ok(Ok(stream)) => Box::new(stream),
            Ok(Err(error)) => {
                tracing::debug!(%host, port, %error, "CONNECT upstream failed");
                return text_response(StatusCode::BAD_GATEWAY, "bad gateway\n");
            }
            Err(_) => {
                tracing::debug!(%host, port, "CONNECT upstream timed out");
                return text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n");
            }
        }
    };

    spawn_tunnel(req, state, upstream, None, None)
}

/// Routes one CONNECT through a bound pool with bounded failover.
async fn connect_through_pool(
    req: Request<Incoming>,
    state: ProxyState,
    pools: &PoolRuntime,
    pool: &PoolConfig,
    host: &str,
    port: u16,
) -> Response<ProxyBody> {
    let candidates: Vec<(&EndpointConfig, &PoolMember)> = pools
        .registry
        .members(pool)
        .into_iter()
        .filter(|(endpoint, member)| {
            member.enabled
                && endpoint.enabled
                && endpoint.capabilities.contains(&Capability::Tunnel)
                && pools.health.is_usable(&endpoint.id)
        })
        .collect();
    if candidates.is_empty() {
        tracing::debug!(%host, port, pool = %pool.name, "CONNECT has no tunnel-capable endpoint");
        return text_response(
            StatusCode::BAD_GATEWAY,
            "no tunnel-capable endpoint in pool\n",
        );
    }

    // The whole CONNECT setup shares one connect_timeout_ms budget: a slow
    // attempt must not restart the clock for the next endpoint. An absurd
    // operator value overflows the deadline and fails closed as a timeout.
    let Some(deadline) = setup_deadline(
        Instant::now(),
        Duration::from_millis(state.cfg.connect_timeout_ms),
    ) else {
        return text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n");
    };
    let peer = state.peer.to_string();
    let mut tries: HashMap<String, u32> = HashMap::new();
    let mut last_timed_out = false;

    loop {
        let attempted: usize = tries.values().map(|count| *count as usize).sum();
        if attempted >= MAX_ATTEMPTS {
            break;
        }
        // An endpoint is tried at most 1 + max_retries times.
        let available: Vec<(&EndpointConfig, &PoolMember)> = candidates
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

        let selection_candidates: Vec<_> = available
            .iter()
            .map(|(endpoint, member)| pools.candidate(endpoint, member))
            .collect();
        let key = SelectionKey {
            target: host,
            client: &peer,
        };
        let Some(index) = pools
            .selection
            .select(pool, &selection_candidates, &key, Instant::now())
        else {
            break;
        };
        let (endpoint, _member) = available[index];

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            last_timed_out = true;
            break;
        }
        let Some(semaphore) = pools.permit(&endpoint.id) else {
            // Impossible for a configured endpoint; count it as a failed try.
            *tries.entry(endpoint.id.clone()).or_insert(0) += 1;
            continue;
        };
        let permit = match tokio::time::timeout(remaining, semaphore.acquire_owned()).await {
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

        let budget = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(endpoint.timeout_ms));
        if budget.is_zero() {
            last_timed_out = true;
            drop(permit);
            break;
        }

        let stats = pools.stats(&endpoint.id);
        if let Some(stats) = &stats {
            stats.begin();
        }
        let relay = endpoint_relay(endpoint);
        tracing::debug!(
            %host,
            port,
            pool = %pool.name,
            endpoint = %endpoint.id,
            transport = "tunnel",
            "CONNECT"
        );
        let started = Instant::now();
        let opened = tokio::time::timeout(budget, WsTunnel::open(&relay, host, port)).await;
        let error = match opened {
            Ok(Ok(tunnel)) => {
                if let Some(stats) = &stats {
                    let latency = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    stats.record_success(latency);
                }
                let upstream: Box<dyn AsyncReadWrite> = Box::new(tunnel);
                return spawn_tunnel(req, state, upstream, Some(permit), stats);
            }
            Ok(Err(error)) => error,
            Err(_) => TunnelError::Timeout,
        };
        // Only pre-egress failures reach here: WsTunnel::open returns after the
        // Worker confirmed the target, so a success is never replayed.
        last_timed_out = matches!(error, TunnelError::Timeout);
        if let Some(stats) = &stats {
            stats.record_failure();
            stats.end();
        }
        drop(permit);
        *tries.entry(endpoint.id.clone()).or_insert(0) += 1;
        tracing::debug!(%host, port, endpoint = %endpoint.id, %error, "CONNECT attempt failed");
    }

    if last_timed_out {
        text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n")
    } else {
        text_response(StatusCode::BAD_GATEWAY, "bad gateway\n")
    }
}

/// The endpoint as the tunnel transport's connection settings.
///
/// The transport redacts these fields in `Debug`, and this value is never
/// logged: only the endpoint id and host appear in debug lines.
fn endpoint_relay(endpoint: &EndpointConfig) -> RelayConfig {
    let (token, username, password) = match &endpoint.auth {
        EndpointAuth::Token { token } => (token.clone(), String::new(), String::new()),
        EndpointAuth::Basic { user, pass } => (String::new(), user.clone(), pass.clone()),
    };
    RelayConfig {
        enabled: true,
        url: endpoint.endpoint.clone(),
        token,
        username,
        password,
        timeout_ms: endpoint.timeout_ms,
    }
}

/// Spawns the task that owns the upgraded client and the upstream stream.
///
/// The endpoint permit and the in-flight counter live exactly as long as the
/// tunnel: both are released when this task ends.
fn spawn_tunnel(
    req: Request<Incoming>,
    state: ProxyState,
    upstream: Box<dyn AsyncReadWrite>,
    permit: Option<OwnedSemaphorePermit>,
    stats: Option<std::sync::Arc<EndpointStats>>,
) -> Response<ProxyBody> {
    let on_upgrade = hyper::upgrade::on(req);
    let mut shutdown = state.shutdown.subscribe();
    tokio::spawn(async move {
        struct Held {
            stats: Option<std::sync::Arc<EndpointStats>>,
        }
        impl Drop for Held {
            fn drop(&mut self) {
                if let Some(stats) = &self.stats {
                    stats.end();
                }
            }
        }
        let _held = Held { stats };
        let _permit = permit;

        let upgraded = match on_upgrade.await {
            Ok(upgraded) => upgraded,
            Err(error) => {
                tracing::debug!(%error, "CONNECT upgrade failed");
                return;
            }
        };
        let mut client = TokioIo::new(upgraded);
        let mut upstream = upstream;
        tokio::select! {
            copied = copy_bidirectional(&mut upstream, &mut client) => {
                match copied {
                    Ok((upstream_to_client, client_to_upstream)) => {
                        tracing::debug!(upstream_to_client, client_to_upstream, "CONNECT tunnel closed");
                    }
                    Err(error) => tracing::debug!(%error, "CONNECT tunnel error"),
                }
            }
            changed = shutdown.changed() => {
                if changed.is_ok() && *shutdown.borrow() {
                    tracing::debug!("CONNECT tunnel closed by shutdown");
                }
            }
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .body(Empty::<Bytes>::new().map_err(infallible).boxed())
        .expect("static response is valid")
}

/// Parses a CONNECT authority (`host:port`) into its host and port.
///
/// IPv6 literals must be bracketed (`[::1]:443`). The host must be non-empty
/// and free of whitespace or `/`, and the port must be in `1..=65535`.
pub fn parse_authority(authority: &str) -> Option<(String, u16)> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, rest) = rest.split_once(']')?;
        (host, rest.strip_prefix(':')?)
    } else {
        if authority.contains(['[', ']']) {
            return None;
        }
        let (host, port) = authority.rsplit_once(':')?;
        if host.contains(':') {
            return None;
        }
        (host, port)
    };

    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c == '/') {
        return None;
    }
    let port: u16 = port.parse().ok()?;
    if port == 0 {
        return None;
    }
    Some((host.to_string(), port))
}

/// The CONNECT setup deadline, or `None` when the budget overflows `Instant`.
fn setup_deadline(now: Instant, budget: Duration) -> Option<Instant> {
    now.checked_add(budget)
}

fn infallible(never: Infallible) -> hyper::Error {
    match never {}
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{parse_authority, setup_deadline};

    #[test]
    fn an_overflowing_setup_budget_is_a_timeout_not_a_panic() {
        let now = Instant::now();
        assert!(setup_deadline(now, Duration::from_secs(1)).is_some());
        assert_eq!(
            setup_deadline(now, Duration::MAX),
            None,
            "an unrepresentable deadline must fall back to a timeout"
        );
    }

    #[test]
    fn parses_host_and_port() {
        assert_eq!(
            parse_authority("example.com:443"),
            Some(("example.com".to_string(), 443))
        );
        assert_eq!(
            parse_authority("[::1]:8080"),
            Some(("::1".to_string(), 8080))
        );
        assert_eq!(
            parse_authority("[2001:db8::1]:443"),
            Some(("2001:db8::1".to_string(), 443))
        );
    }

    #[test]
    fn rejects_malformed_authorities() {
        for authority in [
            "example.com",
            "example.com:0",
            ":443",
            "[::1]",
            "exa mple.com:80",
        ] {
            assert_eq!(parse_authority(authority), None, "{authority}");
        }
    }
}
