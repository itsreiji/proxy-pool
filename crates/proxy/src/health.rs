//! The background health monitor for pool endpoints.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use proxy_pool_core::{
    config::EndpointConfig,
    health::{HealthState, next_delay},
};
use proxy_pool_transport::health::probe_health;
use tokio::{sync::watch, task::JoinHandle, time::sleep};
use tracing::debug;

/// How often the monitor reconciles its probe loops with the current endpoint
/// set, so endpoints added, edited or removed at runtime take effect without a
/// restart.
const REFRESH: Duration = Duration::from_secs(1);

/// Keeps one probe loop per configured endpoint and returns their join handle.
///
/// `source` is read again on every refresh: a new endpoint is probed
/// immediately, an edited one restarts with its new URL, timeout and interval,
/// and a removed one stops. Each loop probes immediately, then waits
/// [`next_delay`] between probes. A `204` records a success with the measured
/// latency; any other status, error or timeout records a failure. The
/// endpoint's `enabled` flag is never read or written: health only records
/// `unknown`, `healthy` or `dead`. The loops stop when `shutdown` flips to true.
pub fn spawn_health_monitor(
    source: impl Fn() -> Vec<EndpointConfig> + Send + 'static,
    health: Arc<HealthState>,
    shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut shutdown = shutdown;
        let mut running: HashMap<String, (EndpointConfig, JoinHandle<()>)> = HashMap::new();
        loop {
            let current = source();
            running.retain(|id, (endpoint, task)| {
                let keep = current
                    .iter()
                    .any(|candidate| candidate.id == *id && candidate == endpoint);
                if !keep {
                    task.abort();
                }
                keep
            });
            for endpoint in current {
                if running.contains_key(&endpoint.id) {
                    continue;
                }
                let task = tokio::spawn(probe_loop(
                    endpoint.clone(),
                    Arc::clone(&health),
                    shutdown.clone(),
                ));
                running.insert(endpoint.id.clone(), (endpoint, task));
            }
            tokio::select! {
                _ = sleep(REFRESH) => {}
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
        for (_, (_, task)) in running {
            task.abort();
        }
    })
}

/// One endpoint's probe loop: immediate probe, then interval with backoff.
async fn probe_loop(
    endpoint: EndpointConfig,
    health: Arc<HealthState>,
    mut shutdown: watch::Receiver<bool>,
) {
    let interval = Duration::from_secs(endpoint.health_interval_s);
    let timeout = Duration::from_millis(endpoint.timeout_ms);
    let url = format!("{}/health", endpoint.endpoint.trim_end_matches('/'));
    let host = host_of(&endpoint.endpoint);
    let mut failures = 0u32;
    loop {
        if *shutdown.borrow() {
            break;
        }
        let started = Instant::now();
        match probe_health(&url, &endpoint.auth, timeout).await {
            Ok(204) => {
                health.record_success(&endpoint.id, started.elapsed());
                failures = 0;
                debug!(endpoint = %endpoint.id, host, "health probe ok");
            }
            Ok(status) => {
                health.record_failure(&endpoint.id);
                failures = failures.saturating_add(1);
                debug!(endpoint = %endpoint.id, host, status, "health probe failed");
            }
            Err(error) => {
                health.record_failure(&endpoint.id);
                failures = failures.saturating_add(1);
                debug!(endpoint = %endpoint.id, host, %error, "health probe failed");
            }
        }
        let delay = next_delay(interval, failures);
        tokio::select! {
            _ = sleep(delay) => {}
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}

/// The host part of an endpoint URL, for debug logs that never carry a
/// credential or a path.
fn host_of(endpoint: &str) -> &str {
    endpoint
        .split("://")
        .nth(1)
        .unwrap_or(endpoint)
        .split('/')
        .next()
        .unwrap_or(endpoint)
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };

    use proxy_pool_core::{
        config::{Capability, EndpointAuth, EndpointConfig},
        health::{HealthState, HealthStatus},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::watch,
        time::timeout,
    };

    use super::spawn_health_monitor;

    const WAIT: Duration = Duration::from_secs(10);
    const INTERVAL: Duration = Duration::from_secs(1);
    const SLACK: Duration = Duration::from_millis(100);

    /// Serves probes forever, recording each arrival. The first probe gets 204
    /// and later ones 500, unless `always_healthy`.
    async fn health_server(always_healthy: bool) -> (SocketAddr, Arc<Mutex<Vec<Instant>>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("server binds");
        let addr = listener.local_addr().expect("server address");
        let arrivals = Arc::new(Mutex::new(Vec::new()));
        let probes = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&arrivals);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let seen = Arc::clone(&seen);
                let probes = Arc::clone(&probes);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        let read = match stream.read(&mut chunk).await {
                            Ok(read) => read,
                            Err(_) => return,
                        };
                        if read == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..read]);
                        if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    seen.lock().unwrap().push(Instant::now());
                    let healthy = always_healthy || probes.fetch_add(1, Ordering::SeqCst) == 0;
                    let response: &[u8] = if healthy {
                        b"HTTP/1.1 204 No Content\r\n\r\n"
                    } else {
                        b"HTTP/1.1 500 Internal Server Error\r\n\r\n"
                    };
                    let _ = stream.write_all(response).await;
                    let _ = stream.flush().await;
                });
            }
        });
        (addr, arrivals)
    }

    fn endpoint(id: &str, addr: SocketAddr) -> EndpointConfig {
        EndpointConfig {
            id: id.into(),
            name: id.into(),
            endpoint: format!("http://{addr}"),
            capabilities: vec![Capability::Tunnel],
            auth: EndpointAuth::Token {
                token: "probe-token".into(),
            },
            health_interval_s: 1,
            timeout_ms: 1000,
            ..EndpointConfig::default()
        }
    }

    async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        timeout(WAIT, async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    fn times(arrivals: &Mutex<Vec<Instant>>) -> Vec<Instant> {
        arrivals.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn probes_each_endpoint_immediately_with_interval_and_backoff() {
        let (addr_a, arrivals_a) = health_server(false).await;
        let (addr_b, arrivals_b) = health_server(true).await;
        let original = vec![endpoint("ep_a", addr_a), endpoint("ep_b", addr_b)];
        let configured = Arc::new(Mutex::new(original.clone()));
        let health = Arc::new(HealthState::new(&original));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let started = Instant::now();

        let source = {
            let configured = Arc::clone(&configured);
            move || configured.lock().unwrap().clone()
        };
        let monitor = spawn_health_monitor(source, Arc::clone(&health), shutdown_rx);

        // One probe loop per endpoint: both endpoints are probed independently.
        wait_until("both endpoints to be probed", || {
            !times(&arrivals_a).is_empty() && !times(&arrivals_b).is_empty()
        })
        .await;

        // The first probe is immediate, not after one interval.
        for (label, arrivals) in [("a", &arrivals_a), ("b", &arrivals_b)] {
            let first = times(arrivals)[0].duration_since(started);
            assert!(
                first < INTERVAL,
                "endpoint {label} is probed immediately: {first:?}"
            );
        }

        wait_until("both endpoints healthy", || {
            health.status("ep_a") == HealthStatus::Healthy
                && health.status("ep_b") == HealthStatus::Healthy
        })
        .await;
        assert!(
            health
                .snapshot("ep_a")
                .expect("configured endpoint")
                .latency_ms
                .is_some(),
            "a success records the measured latency"
        );

        // The second probe fails and marks A dead.
        wait_until("endpoint a to be dead", || {
            health.status("ep_a") == HealthStatus::Dead
        })
        .await;
        let probe_times = times(&arrivals_a);
        assert!(probe_times.len() >= 2, "two probes ran: {probe_times:?}");
        let interval_gap = probe_times[1].duration_since(probe_times[0]);
        assert!(
            interval_gap >= INTERVAL - SLACK,
            "a healthy endpoint waits the base interval: {interval_gap:?}"
        );

        // After a failure the next wait doubles, not the base interval.
        wait_until("the backed-off probe", || times(&arrivals_a).len() >= 3).await;
        let probe_times = times(&arrivals_a);
        let backoff_gap = probe_times[2].duration_since(probe_times[1]);
        assert!(
            backoff_gap >= INTERVAL * 2 - SLACK,
            "a failure doubles the delay: {backoff_gap:?}"
        );

        shutdown_tx.send(true).expect("the monitor still listens");
        timeout(WAIT, monitor)
            .await
            .expect("the monitor stops on shutdown")
            .expect("the monitor task joins");

        assert_eq!(
            *configured.lock().unwrap(),
            original,
            "health never changes the endpoint config"
        );
    }

    #[tokio::test]
    async fn endpoints_added_or_removed_at_runtime_are_followed() {
        let (addr_a, arrivals_a) = health_server(true).await;
        let (addr_b, arrivals_b) = health_server(true).await;
        let configured = Arc::new(Mutex::new(vec![endpoint("ep_a", addr_a)]));
        let health = Arc::new(HealthState::new(&[]));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let source = {
            let configured = Arc::clone(&configured);
            move || configured.lock().unwrap().clone()
        };
        let monitor = spawn_health_monitor(source, Arc::clone(&health), shutdown_rx);

        wait_until("the startup endpoint to be probed", || {
            !times(&arrivals_a).is_empty()
        })
        .await;
        assert!(times(&arrivals_b).is_empty(), "ep_b does not exist yet");

        configured.lock().unwrap().push(endpoint("ep_b", addr_b));
        wait_until("a runtime-added endpoint to be probed", || {
            !times(&arrivals_b).is_empty()
        })
        .await;
        wait_until("the runtime-added endpoint to be healthy", || {
            health.status("ep_b") == HealthStatus::Healthy
        })
        .await;

        configured.lock().unwrap().retain(|e| e.id != "ep_a");
        tokio::time::sleep(INTERVAL * 5 / 2).await;
        let after_removal = times(&arrivals_a).len();
        tokio::time::sleep(INTERVAL * 2).await;
        assert_eq!(
            times(&arrivals_a).len(),
            after_removal,
            "a removed endpoint stops being probed"
        );

        shutdown_tx.send(true).expect("the monitor still listens");
        timeout(WAIT, monitor)
            .await
            .expect("the monitor stops on shutdown")
            .expect("the monitor task joins");
    }
}
