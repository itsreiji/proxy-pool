use std::{
    io,
    net::SocketAddr,
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant},
};

use proxy_pool_core::{
    config::{Config, ProxyConfig},
    stats::TrafficSnapshot,
};
use proxy_pool_proxy::{
    observe::{CONNECTION_CAPACITY, ConnectionRegistry},
    pool::SharedRuntime,
    server::ProxyServer,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(5);

struct Proxy {
    addr: SocketAddr,
    shared: SharedRuntime,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<io::Result<()>>,
}

impl Proxy {
    fn start(capacity: usize) -> Self {
        let config = Config {
            proxy: ProxyConfig {
                bind: ([127, 0, 0, 1], 0).into(),
                ..ProxyConfig::default()
            },
            ..Config::default()
        };
        let mut shared = SharedRuntime::from_config(&config);
        shared.connections = Arc::new(ConnectionRegistry::new(capacity));
        let server =
            ProxyServer::bind_with_shared(config.proxy, config.relay, None, shared.clone())
                .unwrap();
        let addr = server.local_addr();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.serve(async {
            let _ = stopped.await;
        }));
        Self {
            addr,
            shared,
            stop: Some(stop),
            task,
        }
    }

    async fn connect(&self, target: SocketAddr, early: &[u8]) -> TcpStream {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        let mut request =
            format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").into_bytes();
        request.extend_from_slice(early);
        stream.write_all(&request).await.unwrap();
        assert!(
            response_head(&mut stream)
                .await
                .starts_with(b"HTTP/1.1 200")
        );
        stream
    }

    async fn stop(&mut self) {
        self.stop.take().unwrap().send(()).unwrap();
        timeout(WAIT, &mut self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        wait_until(|| self.shared.connections.snapshot().is_empty()).await;
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

async fn wait_until(mut ready: impl FnMut() -> bool) {
    timeout(WAIT, async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("observable tunnel state deadline");
}

async fn response_head(stream: &mut TcpStream) -> Vec<u8> {
    timeout(WAIT, async {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
            assert!(head.len() < 8192);
        }
        head
    })
    .await
    .expect("CONNECT response deadline")
}

async fn asymmetric_target() -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut upload = [0; 5];
        stream.read_exact(&mut upload).await.unwrap();
        assert_eq!(&upload, b"hello");
        stream.write_all(b"download!").await.unwrap();
        let mut byte = [0];
        assert_eq!(stream.read(&mut byte).await.unwrap(), 0);
    });
    (addr, task)
}

fn assert_direct_totals(shared: &SharedRuntime) {
    let expected = TrafficSnapshot {
        attempts: 1,
        successes: 1,
        upload_bytes: 5,
        download_bytes: 9,
        ..TrafficSnapshot::default()
    };
    assert_eq!(shared.overall.snapshot(), expected);
    assert_eq!(shared.direct.snapshot(), expected);
    assert!(shared.pool_snapshots().is_empty());
    assert!(shared.stats.iter().is_empty());
}

#[tokio::test]
async fn a_closed_tunnel_reports_exact_payload_bytes() {
    let (target, upstream) = asymmetric_target().await;
    let mut proxy = Proxy::start(4);
    let mut stream = proxy.connect(target, b"hello").await;
    let mut download = [0; 9];
    timeout(WAIT, stream.read_exact(&mut download))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&download, b"download!");
    drop(stream);
    timeout(WAIT, upstream).await.unwrap().unwrap();
    wait_until(|| proxy.shared.overall.snapshot().download_bytes == 9).await;
    assert_direct_totals(&proxy.shared);
    wait_until(|| proxy.shared.connections.snapshot().is_empty()).await;
    proxy.stop().await;
    assert_direct_totals(&proxy.shared);
}

#[tokio::test]
async fn an_active_http_row_has_live_payload_bytes_and_survives_upgrade() {
    let (target, upstream) = asymmetric_target().await;
    let mut proxy = Proxy::start(4);
    let mut stream = proxy.connect(target, b"hello").await;
    let mut download = [0; 9];
    timeout(WAIT, stream.read_exact(&mut download))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&download, b"download!");
    let rows = proxy.shared.connections.snapshot();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].listener, "http");
    assert_eq!(rows[0].client, stream.local_addr().unwrap().to_string());
    assert_eq!(rows[0].target, target.to_string());
    assert_eq!(rows[0].state, "active");
    assert!(rows[0].pool.is_none() && rows[0].endpoint.is_none());
    assert_eq!((rows[0].up_bytes, rows[0].down_bytes), (5, 9));
    assert_eq!(proxy.shared.overall.snapshot().upload_bytes, 0);
    assert_eq!(proxy.shared.overall.snapshot().download_bytes, 0);
    drop(stream);
    timeout(WAIT, upstream).await.unwrap().unwrap();
    wait_until(|| proxy.shared.connections.snapshot().is_empty()).await;
    assert_direct_totals(&proxy.shared);
    proxy.stop().await;
}

#[tokio::test]
async fn a_full_http_registry_still_counts_payload_at_close() {
    let (target, upstream) = asymmetric_target().await;
    let mut proxy = Proxy::start(0);
    let mut stream = proxy.connect(target, b"hello").await;
    let mut download = [0; 9];
    timeout(WAIT, stream.read_exact(&mut download))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&download, b"download!");
    assert_eq!(proxy.shared.connections.dropped(), 1);
    assert!(proxy.shared.connections.snapshot().is_empty());
    drop(stream);
    timeout(WAIT, upstream).await.unwrap().unwrap();
    wait_until(|| proxy.shared.overall.snapshot().download_bytes == 9).await;
    assert_direct_totals(&proxy.shared);
    proxy.stop().await;
}

#[tokio::test]
async fn http_shutdown_finalizes_payload_without_waiting_for_eof() {
    let (target, upstream) = asymmetric_target().await;
    let mut proxy = Proxy::start(4);
    let mut stream = proxy.connect(target, b"hello").await;
    let mut download = [0; 9];
    timeout(WAIT, stream.read_exact(&mut download))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&download, b"download!");
    proxy.stop().await;
    timeout(WAIT, upstream).await.unwrap().unwrap();
    assert_direct_totals(&proxy.shared);
}

#[tokio::test]
async fn failed_http_setup_removes_its_dispatch_row_without_payload() {
    let target = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = target.local_addr().unwrap();
    drop(target);
    let mut proxy = Proxy::start(0);
    let mut stream = TcpStream::connect(proxy.addr).await.unwrap();
    stream
        .write_all(format!("CONNECT {addr} HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    assert!(
        response_head(&mut stream)
            .await
            .starts_with(b"HTTP/1.1 502")
    );
    assert_eq!(
        proxy.shared.connections.dropped(),
        1,
        "registration precedes opening, even on failure"
    );
    assert!(proxy.shared.connections.snapshot().is_empty());
    let expected = TrafficSnapshot {
        attempts: 1,
        failures: 1,
        ..TrafficSnapshot::default()
    };
    assert_eq!(proxy.shared.overall.snapshot(), expected);
    assert_eq!(proxy.shared.direct.snapshot(), expected);
    drop(stream);
    proxy.stop().await;
}

#[test]
fn dropping_runtime_finalizes_a_partial_http_tunnel() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (proxy, _stream) = runtime.block_on(async {
        let (target, _upstream) = asymmetric_target().await;
        let proxy = Proxy::start(4);
        let mut stream = proxy.connect(target, b"hello").await;
        let mut download = [0; 9];
        timeout(WAIT, stream.read_exact(&mut download))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&download, b"download!");
        (proxy, stream)
    });
    drop(runtime);
    assert_direct_totals(&proxy.shared);
    assert!(proxy.shared.connections.snapshot().is_empty());
}

#[test]
fn a_handle_is_listed_until_it_is_dropped() {
    let registry = ConnectionRegistry::new(4);
    assert!(registry.snapshot().is_empty());
    let handle = registry
        .register("127.0.0.1:5555".into(), "http", "example.com:443".into())
        .expect("under capacity");
    let connecting = registry.snapshot();
    assert_eq!(connecting.len(), 1);
    assert_eq!(connecting[0].client, "127.0.0.1:5555");
    assert_eq!(connecting[0].listener, "http");
    assert_eq!(connecting[0].target, "example.com:443");
    assert_eq!(connecting[0].pool, None);
    assert_eq!(connecting[0].endpoint, None);
    assert_eq!(connecting[0].state, "connecting");
    assert_eq!(connecting[0].up_bytes, 0);
    assert_eq!(connecting[0].down_bytes, 0);

    handle.set_route(Some("default".into()), Some("ep_a".into()));
    assert_eq!(registry.snapshot()[0].state, "connecting");
    handle.set_active();
    handle.set_active();
    let counters = handle.counters();
    assert!(Arc::ptr_eq(&counters, &handle.counters()));
    counters.add_up(10);
    counters.add_down(20);
    let active = registry.snapshot();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, connecting[0].id);
    assert_eq!(active[0].pool.as_deref(), Some("default"));
    assert_eq!(active[0].endpoint.as_deref(), Some("ep_a"));
    assert_eq!(active[0].state, "active");
    assert_eq!(active[0].up_bytes, 10);
    assert_eq!(active[0].down_bytes, 20);
    counters.add_up(7);
    counters.add_down(9);
    let live = registry.snapshot();
    assert_eq!(live[0].up_bytes, 17);
    assert_eq!(live[0].down_bytes, 29);
    assert_eq!(connecting[0].state, "connecting");
    assert_eq!(active[0].up_bytes, 10);
    drop(handle);
    assert!(registry.snapshot().is_empty());
    counters.add_up(1);
    assert_eq!(counters.up(), 18);
    assert!(registry.snapshot().is_empty());
}

#[test]
fn route_fields_can_be_replaced_and_cleared_independently() {
    let registry = ConnectionRegistry::new(1);
    let handle = registry
        .register("peer".into(), "socks5", "example.com:443".into())
        .unwrap();
    handle.set_route(Some("pool_a".into()), Some("ep_a".into()));
    handle.set_route(Some("pool_b".into()), None);
    let rows = registry.snapshot();
    assert_eq!(rows[0].pool.as_deref(), Some("pool_b"));
    assert_eq!(rows[0].endpoint, None);
    handle.set_route(None, Some("ep_b".into()));
    let rows = registry.snapshot();
    assert_eq!(rows[0].pool, None);
    assert_eq!(rows[0].endpoint.as_deref(), Some("ep_b"));
    handle.set_route(None, None);
    let rows = registry.snapshot();
    assert_eq!(rows[0].pool, None);
    assert_eq!(rows[0].endpoint, None);
}

#[test]
fn cloned_registries_share_entries_capacity_and_removal() {
    let registry = ConnectionRegistry::new(1);
    let clone = registry.clone();
    let first = clone
        .register("peer".into(), "https", "example.com:443".into())
        .unwrap();
    assert_eq!(registry.snapshot().len(), 1);
    assert!(
        registry
            .register("peer".into(), "http", "t:1".into())
            .is_none()
    );
    assert_eq!(clone.dropped(), 1);
    drop(registry);
    first.set_active();
    assert_eq!(clone.snapshot()[0].state, "active");
    drop(first);
    assert!(clone.snapshot().is_empty());
    assert!(
        clone
            .register("peer".into(), "http", "t:2".into())
            .is_some()
    );
    assert_eq!(clone.dropped(), 1);
}

#[test]
fn the_capacity_bounds_registration() {
    let registry = ConnectionRegistry::new(1);
    let first = registry
        .register("c".into(), "http", "t:1".into())
        .expect("first");
    assert!(
        registry
            .register("c".into(), "http", "t:2".into())
            .is_none()
    );
    assert_eq!(registry.dropped(), 1);
    assert_eq!(registry.snapshot().len(), 1);
    drop(first);
    let _second = registry.register("c".into(), "http", "t:2".into()).unwrap();
    assert_eq!(registry.snapshot().len(), 1);
    assert_eq!(registry.dropped(), 1);
}

#[test]
fn zero_capacity_rejects_every_registration() {
    let registry = ConnectionRegistry::new(0);
    for _ in 0..3 {
        assert!(
            registry
                .register("c".into(), "http", "t:1".into())
                .is_none()
        );
    }
    assert!(registry.snapshot().is_empty());
    assert_eq!(registry.dropped(), 3);
}

#[test]
fn duplicate_dispatch_fields_get_unique_sorted_ids_and_independent_lifetimes() {
    let registry = ConnectionRegistry::new(3);
    let register = || registry.register("c".into(), "http", "t:1".into()).unwrap();
    let first = register();
    let second = register();
    let third = register();
    let rows = registry.snapshot();
    assert_eq!(rows.len(), 3);
    assert!(rows.windows(2).all(|pair| pair[0].id < pair[1].id));
    drop(second);
    let rows_after_drop = registry.snapshot();
    assert_eq!(rows_after_drop.len(), 2);
    assert_eq!(rows_after_drop[0].id, rows[0].id);
    assert_eq!(rows_after_drop[1].id, rows[2].id);
    let fourth = register();
    assert!(registry.snapshot()[2].id > rows[2].id);
    drop((first, third, fourth));
    assert!(registry.snapshot().is_empty());
}

#[test]
fn concurrent_registration_never_exceeds_capacity() {
    let registry = ConnectionRegistry::new(8);
    let barrier = Arc::new(Barrier::new(32));
    let handles = thread::scope(|scope| {
        let workers: Vec<_> = (0..32)
            .map(|_| {
                let registry = registry.clone();
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    barrier.wait();
                    registry.register("c".into(), "http", "t:1".into())
                })
            })
            .collect();
        workers
            .into_iter()
            .filter_map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(handles.len(), 8);
    let rows = registry.snapshot();
    assert_eq!(rows.len(), 8);
    assert!(rows.windows(2).all(|pair| pair[0].id < pair[1].id));
    assert_eq!(registry.dropped(), 24);
    drop(handles);
    assert!(registry.snapshot().is_empty());
}

#[test]
fn default_capacity_retains_exactly_the_advertised_number_of_rows() {
    let registry = ConnectionRegistry::new(CONNECTION_CAPACITY);
    let handles: Vec<_> = (0..4096)
        .map(|_| registry.register("c".into(), "http", "t:1".into()).unwrap())
        .collect();
    assert_eq!(registry.snapshot().len(), 4096);
    assert!(
        registry
            .register("c".into(), "http", "t:1".into())
            .is_none()
    );
    assert_eq!(registry.dropped(), 1);
    drop(handles);
    assert!(registry.snapshot().is_empty());
}

#[test]
fn counters_accumulate_concurrent_updates_without_crossing_directions() {
    let registry = ConnectionRegistry::new(1);
    let handle = registry.register("c".into(), "http", "t:1".into()).unwrap();
    let counters = handle.counters();
    counters.add_up(0);
    counters.add_down(0);
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..1000 {
                    counters.add_up(1);
                    counters.add_down(2);
                }
            });
        }
    });
    let rows = registry.snapshot();
    assert_eq!(counters.up(), 4000);
    assert_eq!(counters.down(), 8000);
    assert_eq!(rows[0].up_bytes, 4000);
    assert_eq!(rows[0].down_bytes, 8000);
}

#[test]
fn snapshots_measure_elapsed_milliseconds_without_resetting_the_start() {
    let registry = ConnectionRegistry::new(1);
    let before = Instant::now();
    let _handle = registry.register("c".into(), "http", "t:1".into()).unwrap();
    let first = registry.snapshot()[0].duration_ms;
    thread::sleep(Duration::from_millis(3));
    let second = registry.snapshot()[0].duration_ms;
    assert!(second >= first + 3);
    assert!(u128::from(second) <= before.elapsed().as_millis());
}
