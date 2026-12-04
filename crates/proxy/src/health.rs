//! The background health monitor for pool endpoints.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use proxy_pool_core::{
    health::{HealthState, next_delay},
    pool::Registry,
};
use proxy_pool_transport::health::probe_health;
use tokio::{
    sync::watch,
    task::{JoinHandle, JoinSet},
    time::sleep,
};
use tracing::debug;

/// Spawns one probe loop per configured endpoint and returns their join handle.
///
/// Each loop probes immediately, then waits [`next_delay`] between probes. A
/// `204` records a success with the measured latency; any other status, error
/// or timeout records a failure. The endpoint's `enabled` flag is never read or
/// written: health only records `unknown`, `healthy` or `dead`. The loops stop
/// when `shutdown` flips to true.
pub fn spawn_health_monitor(
    registry: Arc<Registry>,
    health: Arc<HealthState>,
    shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut tasks = JoinSet::new();
        for endpoint in registry.endpoints() {
            let endpoint = endpoint.clone();
            let health = Arc::clone(&health);
            let mut shutdown = shutdown.clone();
            tasks.spawn(async move {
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
            });
        }
        while tasks.join_next().await.is_some() {}
    })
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
        config::{Capability, Config, EndpointAuth, EndpointConfig},
        health::{HealthState, HealthStatus},
        pool::Registry,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::watch,
        time::timeout,
    };

    use super::spawn_health_monitor;

    const WAIT: Duration = Duration::from_secs(10);

    /// Answers the first probe with 204 and every later one with 500, recording
    /// the arrival time of each request.
    async fn health_server() -> (SocketAddr, Arc<Mutex<Vec<Instant>>>) {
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
                    let response: &[u8] = if probes.fetch_add(1, Ordering::SeqCst) == 0 {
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

    fn endpoint(addr: SocketAddr) -> EndpointConfig {
        EndpointConfig {
            id: "ep_health".into(),
            name: "health".into(),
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

    async fn wait_for(health: &HealthState, wanted: HealthStatus) {
        timeout(WAIT, async {
            while health.status("ep_health") != wanted {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("health never became {wanted:?}"));
    }

    #[tokio::test]
    async fn probes_immediately_backs_off_and_stops_on_shutdown() {
        let (addr, arrivals) = health_server().await;
        let endpoint = endpoint(addr);
        let original = endpoint.clone();
        let registry = Arc::new(Registry::from_config(&Config {
            endpoints: vec![endpoint],
            ..Config::default()
        }));
        let health = Arc::new(HealthState::new(registry.endpoints()));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let monitor = spawn_health_monitor(Arc::clone(&registry), Arc::clone(&health), shutdown_rx);

        wait_for(&health, HealthStatus::Healthy).await;
        assert!(
            health
                .snapshot("ep_health")
                .expect("configured endpoint")
                .latency_ms
                .is_some(),
            "a success records the measured latency"
        );

        wait_for(&health, HealthStatus::Dead).await;

        let times = arrivals.lock().unwrap().clone();
        assert!(times.len() >= 2, "two probes ran: {times:?}");
        let gap = times[1].duration_since(times[0]);
        assert!(
            gap >= Duration::from_millis(900),
            "the health interval is respected: {gap:?}"
        );

        shutdown_tx.send(true).expect("the monitor still listens");
        timeout(WAIT, monitor)
            .await
            .expect("the monitor stops on shutdown")
            .expect("the monitor task joins");

        assert_eq!(
            registry.endpoints()[0],
            original,
            "health never changes the endpoint config"
        );
    }
}
