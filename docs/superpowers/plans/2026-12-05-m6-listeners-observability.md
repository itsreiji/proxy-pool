# proxy-pool M6 (Listeners and Observability) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Serve HTTP, HTTPS and SOCKS5 from the one proxy bind, and give the operator full traffic accounting, active connections, redacted logs, a route test, and editable listeners and credentials.

**Architecture:** One accept loop peeks the first byte and dispatches to TLS+HTTP, plain HTTP, or SOCKS5. SOCKS5 and HTTP CONNECT share one upstream-opening path (binding, pool, failover, budget, permits, stats). A shared runtime carries per-endpoint and per-route counters, a bounded connection registry and a bounded log buffer into both the proxy and the web API. The console renders the full traffic card, connections, a logs tab, the route test and listener forms.

**Tech Stack:** Rust 2024, tokio, hyper 1 + hyper-util, tokio-rustls/rustls (ring), axum 0.8, Dioxus 0.7 web, tracing + tracing-subscriber, serde.

**Spec:** `docs/superpowers/specs/2026-12-05-m6-listeners-observability-design.md` (approved). Also `docs/PLAN.md` sections 4, 5, 6.1, 6.8, 6.10, 7, 9, 10, 12; `docs/specs/SRS.md`; `docs/specs/API-SPEC.md` section 4; `docs/specs/UI-UX-SPEC.md`.

## Global Constraints

- Rust 2024, no `unsafe`. Every task ends with `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` green. UI tasks also run `dx build --release` in `crates/ui` (bundled with `sh build.sh` when `dist` must be updated).
- Secrets never appear in logs, errors, API responses, built assets or test output. Responses use `hasToken`/`hasPass`; passwords are write-only ("blank keeps it").
- Tests bind `127.0.0.1:0` only. No real provider calls, deployments or credentials in tests.
- Config schema 1 is unchanged: one `[proxy] bind`, the three listener flags, `tls_cert`/`tls_key`, credentials and limits. No migration.
- Listener and credential edits are persisted atomically and apply after restart; the UI says so. The JWT secret is never editable through the API.
- Health probes never write traffic counters or routing health. Manual tests report results only.
- Every requirement not shipped in M6 keeps its recorded `planned`/`partial` status; docs are reconciled in the same change.
- `Cargo.lock` stays untracked and is never staged.
- Test snippets name helpers that may not exist yet (`start_proxy_with_runtime`, `write_test_pem`, `eventually`, `Client::with_route_tester`, ...): add each to that crate's test common module in the same task, following the existing helpers there.

## Review Focus

1. **Byte accounting:** a tunnel or fetch that counts headers, health probes or pre-egress retries, or loses bytes when the copy ends, fails over, or the body is dropped. Owning tasks: 8, 9; tests pin exact up/down values.
2. **Secret leakage:** a log entry, `/api/logs/download`, a settings response or a test assertion message containing a token, password, cookie or JWT. Owning tasks: 2, 10, 11, 12.
3. **Protocol detection:** a valid TLS, SOCKS5 or HTTP client rejected, or its first byte consumed, when several listeners share the bind. Owning task: 6.
4. **Auth and binding bypass:** SOCKS5 accepting no-auth when a password is set, or any listener ignoring its binding or fail-closed rule. Owning tasks: 5, 6, 7.
5. **Traffic arithmetic:** `overall != direct + Σ pool subtotals`, endpoint rows that silently vanish when an endpoint is removed, or a connections row that shows stale or zero bytes while moving data. Owning tasks: 4, 8, 14.

---

## File Structure

New files and their single responsibility:

```
crates/core/src/observability.rs   # bounded log buffer, levels, redaction
crates/core/src/net.rs             # forbidden literal/hostname check for route tests
crates/proxy/src/observe.rs        # connection registry, live counters, CountingIo
crates/proxy/src/socks5.rs         # SOCKS5 greeting, auth, CONNECT, detached copy
crates/proxy/src/tls.rs            # PEM cert/key loading and the TLS acceptor
crates/cli/src/logging.rs          # tracing layer feeding the shared log buffer
crates/server/src/api/observability.rs # /api/connections, /api/logs(+download)
crates/server/src/api/route_test.rs    # /api/endpoints/{id}/route-test + RouteTester
crates/proxy/tests/listeners.rs    # shared bind, detection, HTTPS listener
crates/proxy/tests/socks5.rs       # SOCKS5 auth, commands, routing, shutdown
crates/proxy/tests/observe.rs      # registry lifecycle, cap, CountingIo bytes
crates/server/tests/observability.rs # connections, logs, download, overview routes
crates/server/tests/settings.rs    # PATCH proxy/web settings and rotation
crates/server/tests/route_test.rs  # route test validation and no side effects
```

Modified: `crates/core/src/{stats,api,config,lib}.rs`; `crates/proxy/src/{pool,connect,fetch,server,lib}.rs`; `crates/cli/src/{main,run,check,lib}.rs` and `Cargo.toml`; `crates/server/src/{lib,state}.rs` and `api/{settings,overview,endpoints,bindings}.rs`; `crates/ui/src/{api.rs,app.rs,pages/*,components/*}`; the docs listed in Task 17.

---

### Task 1: Traffic counters in core

**Files:**
- Modify: `crates/core/src/stats.rs`
- Test: unit tests in `crates/core/src/stats.rs`

**Interfaces:**
- Produces: `TrafficCounters` with `new()`, `begin_attempt()`, `record_success()`, `record_failure()`, `add_upload(u64)`, `add_download(u64)`, `record_known_upload()`, `record_complete_download()`, `record_send_failure()`, `record_cancelled_download()`, `record_download_error()`, `snapshot() -> TrafficSnapshot`.
- Produces: `TrafficSnapshot { attempts, successes, failures, upload_bytes, download_bytes, known_upload_attempts, complete_download_attempts, send_failures, cancelled_downloads, download_errors }` (all `u64`, `Copy`, `Default`, `PartialEq`) and `TrafficSnapshot::merge(&mut self, other: TrafficSnapshot)` saturating.
- Produces: `EndpointStats::traffic(&self) -> &TrafficCounters`; the existing `attempts/successes/failures` methods delegate so strategy code and tests keep compiling.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn traffic_counters_track_each_column_independently() {
    let counters = TrafficCounters::new();
    counters.begin_attempt();
    counters.add_upload(120);
    counters.add_download(340);
    counters.record_known_upload();
    counters.record_complete_download();
    counters.record_success();
    let snapshot = counters.snapshot();
    assert_eq!(snapshot.attempts, 1);
    assert_eq!(snapshot.successes, 1);
    assert_eq!(snapshot.failures, 0);
    assert_eq!(snapshot.upload_bytes, 120);
    assert_eq!(snapshot.download_bytes, 340);
    assert_eq!(snapshot.known_upload_attempts, 1);
    assert_eq!(snapshot.complete_download_attempts, 1);
}

#[test]
fn traffic_snapshot_merge_saturates() {
    let mut a = TrafficSnapshot { attempts: u64::MAX, ..TrafficSnapshot::default() };
    a.merge(TrafficSnapshot { attempts: 2, ..TrafficSnapshot::default() });
    assert_eq!(a.attempts, u64::MAX);
}

#[test]
fn endpoint_stats_delegate_attempts_to_its_traffic_counters() {
    let stats = EndpointStats::new();
    stats.begin();
    stats.record_failure();
    assert_eq!(stats.traffic().snapshot().attempts, 1);
    assert_eq!(stats.attempts(), 1);
    assert_eq!(stats.failures(), 1);
}
```

- [ ] **Step 2: Run to confirm failure**

Run: `cargo test -p proxy-pool-core traffic_` and `cargo test -p proxy-pool-core endpoint_stats_delegate`
Expected: FAIL, `TrafficCounters` is not defined.

- [ ] **Step 3: Implement `TrafficCounters`, `TrafficSnapshot` and delegate `EndpointStats`**

Atomics with `Ordering::Relaxed` (independent counters, no synchronization) and saturating snapshot reads are not needed for atomics, but `merge` uses `saturating_add`. `EndpointStats` gains `traffic: TrafficCounters`; `begin()` keeps incrementing `in_flight` then calls `traffic.begin_attempt()`; `record_success(latency_ms)` folds the latency EWMA and calls `traffic.record_success()`; `record_failure()` delegates.

- [ ] **Step 4: Run the core suite**

Run: `cargo test -p proxy-pool-core`
Expected: PASS, including the existing strategy and endpoint stats tests.

- [ ] **Step 5: Commit**

```bash
git add crates/core/src/stats.rs
git commit -m "feat(core): traffic counters for per-route accounting"
```

---

### Task 2: Bounded log buffer with redaction in core

**Files:**
- Create: `crates/core/src/observability.rs`
- Modify: `crates/core/src/lib.rs` (export the module)
- Modify: `crates/core/Cargo.toml` only if a missing dependency is needed (none expected)
- Test: unit tests in `crates/core/src/observability.rs`

**Interfaces:**
- Produces: `LogLevel { Trace, Debug, Info, Warn, Error }` with `as_str()`, `parse(&str) -> Option<Self>`, and `PartialOrd` so a minimum level filters.
- Produces: `LogEntry { timestamp_ms: u64, level: LogLevel, target: String, message: String }` (`Clone`, `PartialEq`, `Serialize` is not needed here; the server DTO lives in `core::api`).
- Produces: `LogBuffer` with `new()`, `register_secret(&str)`, `register_config_secrets(&Config)`, `push(LogLevel, &str, &str)`, `snapshot(Option<LogLevel>, usize) -> Vec<LogEntry>` (newest first, limit clamped to `LOG_CAPACITY`), `render_text(Option<LogLevel>) -> String`.
- Produces: constants `LOG_CAPACITY: usize = 1000`, `LOG_MESSAGE_LIMIT: usize = 4096`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn the_ring_keeps_the_newest_entries() {
    let buffer = LogBuffer::new();
    for i in 0..(LOG_CAPACITY + 5) {
        buffer.push(LogLevel::Info, "test", &format!("line {i}"));
    }
    let entries = buffer.snapshot(None, LOG_CAPACITY);
    assert_eq!(entries.len(), LOG_CAPACITY);
    assert_eq!(entries[0].message, format!("line {}", LOG_CAPACITY + 4));
    assert!(entries.iter().all(|entry| entry.message != "line 0"));
}

#[test]
fn snapshot_filters_by_level_and_limit_newest_first() {
    let buffer = LogBuffer::new();
    buffer.push(LogLevel::Debug, "test", "debug");
    buffer.push(LogLevel::Warn, "test", "warn");
    buffer.push(LogLevel::Error, "test", "error");
    let entries = buffer.snapshot(Some(LogLevel::Warn), 1);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].message, "error");
}

#[test]
fn registered_secrets_are_redacted_everywhere() {
    let buffer = LogBuffer::new();
    buffer.register_secret("relay-token-0123456789");
    buffer.register_secret("short");
    buffer.push(LogLevel::Info, "test", "auth relay-token-0123456789 ok");
    buffer.push(LogLevel::Info, "test", "short stays");
    let entries = buffer.snapshot(None, 10);
    assert_eq!(entries[1].message, "auth [redacted] ok");
    assert_eq!(entries[0].message, "short stays");
}

#[test]
fn long_messages_are_truncated_to_the_limit() {
    let buffer = LogBuffer::new();
    buffer.push(LogLevel::Info, "test", &"x".repeat(LOG_MESSAGE_LIMIT + 100));
    assert_eq!(buffer.snapshot(None, 1)[0].message.len(), LOG_MESSAGE_LIMIT);
}
```

- [ ] **Step 2: Run to confirm failure**

Run: `cargo test -p proxy-pool-core log_buffer`
Expected: FAIL, `LogBuffer` is not defined (name the tests with a `log_buffer_` prefix or run the module filter).

- [ ] **Step 3: Implement the buffer**

`LogBuffer { entries: Mutex<VecDeque<LogEntry>>, secrets: Mutex<HashSet<String>> }`. `push` redacts exact registered secrets of at least 8 bytes (longest first, so a secret containing another is fully masked), truncates on a char boundary to `LOG_MESSAGE_LIMIT`, stamps `SystemTime::now()` in milliseconds, and pops the front past capacity. `register_config_secrets` registers the relay token and password, every endpoint token and password, and `web.jwt_secret`. `render_text` is one `timestamp level target message` line per entry, oldest first. A poisoned lock is recovered with `PoisonError::into_inner`, matching the config store.

- [ ] **Step 4: Run the core suite**

Run: `cargo test -p proxy-pool-core`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/core/src/observability.rs crates/core/src/lib.rs
git commit -m "feat(core): bounded log buffer with secret redaction"
```

---

### Task 3: Connection registry and live byte counting in the proxy

**Files:**
- Create: `crates/proxy/src/observe.rs`
- Modify: `crates/proxy/src/lib.rs` (export `observe`)
- Modify: `crates/core/src/api.rs` (add `ConnectionSummary`)
- Test: `crates/proxy/tests/observe.rs` for the registry, unit tests in `crates/proxy/src/observe.rs` for `CountingIo`

**Interfaces:**
- Produces (core::api): `ConnectionSummary { id: u64, client: String, listener: String, target: String, pool: Option<String>, endpoint: Option<String>, state: String, duration_ms: u64, up_bytes: u64, down_bytes: u64 }` (`Clone`, `PartialEq`, `Serialize`, `Deserialize`).
- Produces (proxy::observe): `CONNECTION_CAPACITY: usize = 4096`; `ConnectionState { Connecting, Active }`; `ConnectionCounters` with `up()`, `down()`, `add_up(u64)`, `add_down(u64)`; `ConnectionRegistry::new(usize)`, `register(String, &'static str, String) -> Option<ConnectionHandle>`, `snapshot() -> Vec<ConnectionSummary>`, `dropped() -> u64`; `ConnectionHandle` with `counters() -> Arc<ConnectionCounters>`, `set_route(Option<String>, Option<String>)`, `set_active()`; `CountingIo<T>` with `new(T, Arc<ConnectionCounters>)`.

- [ ] **Step 1: Write the failing registry test**

```rust
#[tokio::test]
async fn a_handle_is_listed_until_it_is_dropped() {
    let registry = ConnectionRegistry::new(4);
    let handle = registry
        .register("127.0.0.1:5555".into(), "http", "example.com:443".into())
        .expect("under capacity");
    handle.set_route(Some("default".into()), Some("ep_a".into()));
    handle.set_active();
    handle.counters().add_up(10);
    handle.counters().add_down(20);
    let rows = registry.snapshot();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].pool.as_deref(), Some("default"));
    assert_eq!(rows[0].up_bytes, 10);
    assert_eq!(rows[0].down_bytes, 20);
    drop(handle);
    assert!(registry.snapshot().is_empty());
}

#[test]
fn the_capacity_bounds_registration() {
    let registry = ConnectionRegistry::new(1);
    let _first = registry.register("c".into(), "http", "t:1".into()).expect("first");
    assert!(registry.register("c".into(), "http", "t:2".into()).is_none());
    assert_eq!(registry.dropped(), 1);
}
```

- [ ] **Step 2: Write the failing `CountingIo` test**

```rust
#[tokio::test]
async fn counting_io_counts_reads_as_down_and_writes_as_up() {
    let (mut client, server) = tokio::io::duplex(64);
    let counters = Arc::new(ConnectionCounters::default());
    let mut io = CountingIo::new(server, Arc::clone(&counters));
    client.write_all(b"hello").await.unwrap();
    let mut buf = [0u8; 5];
    io.read_exact(&mut buf).await.unwrap();
    io.write_all(b"world!").await.unwrap();
    assert_eq!(counters.down(), 5);
    assert_eq!(counters.up(), 6);
}
```

- [ ] **Step 3: Run to confirm failure**

Run: `cargo test -p proxy-pool-proxy --test observe`
Expected: FAIL, the module does not exist.

- [ ] **Step 4: Implement the registry and `CountingIo`**

`ConnectionRegistry` holds `Mutex<HashMap<u64, Entry>>`, `AtomicU64 next_id`, `capacity`, `AtomicU64 dropped`. `ConnectionHandle` owns an `Arc<HandleInner>` whose `Drop` removes the id; it is intentionally not `Clone`. `snapshot` locks, copies fields, drops the lock, then builds summaries with `started.elapsed().as_millis()`, sorted by id. `CountingIo<T: Unpin>` implements `AsyncRead`/`AsyncWrite` through `Pin::new(&mut self.get_mut().inner)` and adds `n` on every `Ready(Ok(n))`.

- [ ] **Step 5: Run the proxy suite**

Run: `cargo test -p proxy-pool-proxy --test observe`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git add crates/proxy/src/observe.rs crates/proxy/src/lib.rs crates/core/src/api.rs crates/proxy/tests/observe.rs
git commit -m "feat(proxy): connection registry and live byte counters"
```

---

### Task 4: Shared runtime with aggregates and on-demand stats

**Files:**
- Modify: `crates/proxy/src/pool.rs`
- Modify: `crates/server/src/state.rs` (clone the shared runtime as one value)
- Test: unit tests in `crates/proxy/src/pool.rs`

**Interfaces:**
- Consumes: `TrafficCounters` (Task 1), `LogBuffer` (Task 2), `ConnectionRegistry` (Task 3).
- Produces: `SharedRuntime` gains `connections: Arc<ConnectionRegistry>`, `logs: Arc<LogBuffer>`, `overall: Arc<TrafficCounters>`, `direct: Arc<TrafficCounters>` and `pool_counters(&self, pool_id: &str) -> Arc<TrafficCounters>` plus `pool_snapshots(&self) -> Vec<(String, Arc<TrafficCounters>)>`.
- Produces: `SharedRuntime::with_logs(cfg: &Config, logs: Arc<LogBuffer>) -> Self`; `SharedRuntime::from_config` uses a fresh `LogBuffer`. `SharedRuntime` is `Clone` (all fields are `Arc`).
- Produces: `AttemptCounters` (`Clone`) with `begin()`, `success(u64 latency_ms)`, `failure()`, `end()`, `add_upload(u64)`, `add_download(u64)`, the body-aware `record_known_upload()`, `record_complete_download()`, `record_send_failure()`, `record_cancelled_download()`, `record_download_error()`, and `for_test(endpoint: Option<Arc<EndpointStats>>, route: Arc<TrafficCounters>, overall: Arc<TrafficCounters>) -> Self`. It holds `endpoint: Option<Arc<EndpointStats>>`, `route: Arc<TrafficCounters>` and `overall: Arc<TrafficCounters>`.
- Produces: `SharedRuntime::attempt(&self, endpoint: Option<Arc<EndpointStats>>, pool: Option<&str>) -> AttemptCounters` (route is the pool row, or `direct`).
- Produces: `StatsMap` keeps `get`, `iter`, and gains `get_or_create(&self, id: &str) -> Arc<EndpointStats>` behind an `RwLock`.

- [ ] **Step 1: Write the failing arithmetic test**

```rust
#[test]
fn aggregate_rows_move_with_each_attempt() {
    // Reuse the existing `endpoint(id)` helper and add one pool with ep_a as
    // a member.
    let mut cfg = Config::default();
    cfg.endpoints = vec![endpoint("ep_a")];
    cfg.pools = vec![PoolConfig {
        id: "pool_a".into(),
        name: "default".into(),
        members: vec![PoolMember { endpoint: "ep_a".into(), ..PoolMember::default() }],
        ..PoolConfig::default()
    }];
    let shared = SharedRuntime::from_config(&cfg);
    let stats_a = shared.stats.get_or_create("ep_a");
    let attempt = shared.attempt(Some(stats_a), Some("pool_a"));
    attempt.begin();
    attempt.success(12);
    attempt.add_upload(7);
    attempt.add_download(9);
    attempt.end();

    let endpoint = shared.stats.get_or_create("ep_a").traffic().snapshot();
    let pool = shared.pool_counters("pool_a").snapshot();
    let overall = shared.overall.snapshot();
    assert_eq!(pool, endpoint, "the pool row mirrors its endpoint attempt");
    assert_eq!(overall.attempts, pool.attempts);
    assert_eq!(overall.upload_bytes, pool.upload_bytes);
    assert_eq!(shared.direct.snapshot().attempts, 0);
}

#[test]
fn a_legacy_attempt_lands_in_direct() {
    let shared = SharedRuntime::from_config(&Config::default());
    let attempt = shared.attempt(None, None);
    attempt.begin();
    attempt.failure();
    attempt.end();
    assert_eq!(shared.direct.snapshot().failures, 1);
    assert_eq!(shared.overall.snapshot().failures, 1);
}

#[test]
fn stats_for_an_endpoint_added_at_runtime_are_created_on_demand() {
    let shared = SharedRuntime::from_config(&Config::default());
    assert!(shared.stats.get("ep_new").is_none());
    let stats = shared.stats.get_or_create("ep_new");
    stats.begin();
    assert!(shared.stats.get("ep_new").is_some());
    assert!(shared.stats.get("ep_removed").is_none(), "no entry is invented");
}
```

- [ ] **Step 2: Run to confirm failure**

Run: `cargo test -p proxy-pool-proxy aggregate_rows_move`
Expected: FAIL, `attempt`/`pool_counters` are not defined.

- [ ] **Step 3: Implement the shared runtime changes**

`StatsMap { stats: RwLock<HashMap<String, Arc<EndpointStats>>> }`; `iter` clones the entries under the read lock. `SharedRuntime` gets a manual `Clone` (or derives it once every field is an `Arc`). `AttemptCounters` mirrors every counter call on `route` and `overall` and, when present, on `endpoint` (delegating to its existing methods so `in_flight` is balanced by `end()`). `AppState::clone` becomes `shared: self.shared.clone()`.

- [ ] **Step 4: Run the suite**

Run: `cargo test -p proxy-pool-proxy -p proxy-pool-server`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/proxy/src/pool.rs crates/server/src/state.rs
git commit -m "feat(proxy): shared runtime aggregates for traffic, logs and connections"
```

---

### Task 5: Shared upstream path, listener ids and binding clients

**Files:**
- Modify: `crates/proxy/src/server.rs` (`Listener` enum, `ProxyState` fields)
- Modify: `crates/proxy/src/connect.rs` (`open_upstream`, `OpenedUpstream`, `UpstreamFailure`)
- Modify: `crates/proxy/src/fetch.rs` (resolve by listener id)
- Modify: `crates/server/src/api/bindings.rs` (`ACCEPTED_CLIENTS`)
- Test: `crates/server/tests/bindings.rs`, existing `crates/proxy/tests/{connect,pool_connect,pool_fetch,forward}.rs`

**Interfaces:**
- Produces: `proxy_pool_proxy::server::Listener { Http, Https, Socks5 }` with `id(self) -> &'static str` returning `"http"`, `"https"`, `"socks5"`.
- Produces: `ProxyState` gains `pub listener: Listener` and `pub shared: SharedRuntime`.
- Produces: `ProxyServer::bind_with_shared(cfg, relay, pools, shared: SharedRuntime) -> std::io::Result<ProxyServer>`; the existing `bind`/`bind_with_relay`/`bind_with_options` delegate with `SharedRuntime::from_config(&cfg)`, and `cli run` uses the shared one it already builds.
- Produces: `connect::OpenedUpstream { stream: Box<dyn AsyncReadWrite>, permit: Option<OwnedSemaphorePermit>, traffic: Option<AttemptCounters> }` and `connect::open_upstream(state: &ProxyState, host: &str, port: u16) -> Result<OpenedUpstream, UpstreamFailure>` with `UpstreamFailure { NoPool, NoTunnelEndpoint, Timeout, Error }`.
- Consumes: `SharedRuntime::attempt` (Task 4).
- Produces: `ACCEPTED_CLIENTS: [&str; 4] = ["*", "http", "https", "socks5"]`.

- [ ] **Step 1: Write the failing binding test**

In `crates/server/tests/bindings.rs`:

```rust
#[tokio::test]
async fn every_listener_id_is_accepted_as_a_binding_client() {
    let (_dir, client) = common::Client::new(config_with(vec![pool("pool_a", "first")], vec![]));
    for listener in ["http", "https", "socks5"] {
        let (status, _) = client
            .call_json(
                "PUT",
                &format!("/api/bindings/{listener}"),
                Some(json!({ "pool_ids": ["pool_a"], "allow_legacy_fallback": false })),
            )
            .await;
        assert_ne!(status, StatusCode::BAD_REQUEST, "{listener}");
    }
}
```

Also update the existing `binding_rejects_unknown_client_and_pool` test: it currently uses `socks5` as the unknown client, and must use a still-unknown id such as `ftp`.

- [ ] **Step 2: Run to confirm failure**

Run: `cargo test -p proxy-pool-server --test bindings every_listener_id`
Expected: FAIL for `https` and `socks5` with 400.

- [ ] **Step 3: Extend the accepted clients and thread the listener id**

Add the two ids and update the module comment (`crates/server/src/api/bindings.rs:4`). In `connect.rs`, replace `pools.registry.resolve("http")` (`connect.rs:58`) and `fetch.rs:107` with `state.listener.id()`. In `fetch.rs:124` keep the scheme match unchanged. Set `listener` in `ProxyState` from the accept loop (Task 6 passes it; until then the HTTP loop passes `Listener::Http`).

- [ ] **Step 4: Extract `open_upstream`**

Move the routing from `handle_connect` (`connect.rs:41-68`) and the legacy/pool opening from `legacy_connect`/`connect_through_pool` into `open_upstream`, returning `OpenedUpstream` on success. `handle_connect` becomes: parse authority, call `open_upstream`, map failures to the existing 502/504 texts, then `spawn_tunnel`. Every attempt creates `AttemptCounters` via `state.shared.attempt(...)`; `begin` replaces `stats.begin()`, and `failure`/`success` replace the existing `record_failure`/`record_success` calls so the endpoint row and the aggregate rows move together. The legacy path also creates an attempt (`endpoint = None`, pool = None).

- [ ] **Step 5: Run the proxy and server suites**

Run: `cargo test -p proxy-pool-proxy -p proxy-pool-server`
Expected: PASS, including all existing CONNECT, fetch, forward and auth tests.

- [ ] **Step 6: Commit**

```bash
git add crates/proxy/src/server.rs crates/proxy/src/connect.rs crates/proxy/src/fetch.rs crates/server/src/api/bindings.rs crates/server/tests/bindings.rs
git commit -m "refactor(proxy): share the upstream path and resolve bindings per listener"
```

---

### Task 6: Listener topology and the HTTPS listener

**Files:**
- Create: `crates/proxy/src/tls.rs`
- Modify: `crates/proxy/src/server.rs` (peek and dispatch, TLS acceptor, per-listener serving)
- Modify: `crates/proxy/src/lib.rs` (export nothing new; `tls` stays private)
- Modify: `Cargo.toml` (workspace `rustls-pemfile = "2"`), `crates/proxy/Cargo.toml` (depend on it; move `rustls`/`tokio-rustls` from dev-dependencies to dependencies)
- Test: `crates/proxy/tests/listeners.rs`

**Interfaces:**
- Consumes: `Listener` (Task 5).
- Produces: `fn detect_protocol(first: u8, http: bool, https: bool, socks5: bool) -> Option<Listener>` (crate-private, unit tested).
- Produces: `tls::acceptor(cert: &Path, key: &Path) -> Result<tokio_rustls::TlsAcceptor, tls::Error>` where `Error` names the file but never its contents.

- [ ] **Step 1: Write the failing detection and HTTPS tests**

```rust
#[tokio::test]
async fn the_first_byte_selects_socks5_on_a_shared_bind() {
    let mut cfg = ProxyConfig::default();
    cfg.bind = "127.0.0.1:0".parse().unwrap();
    cfg.socks5 = true;
    let (addr, _handle) = start_proxy(cfg).await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut reply = [0u8; 2];
    stream.read_exact(&mut reply).await.unwrap();
    // The SOCKS5 version byte proves the detector chose SOCKS5 over HTTP.
    // The method byte (0xFF here, 0x00 after Task 7) belongs to the handshake.
    assert_eq!(reply[0], 0x05);
}

#[tokio::test]
async fn a_plain_http_request_still_parses_when_socks5_shares_the_bind() {
    let mut cfg = ProxyConfig::default();
    cfg.bind = "127.0.0.1:0".parse().unwrap();
    cfg.socks5 = true;
    let (addr, _handle) = start_proxy(cfg).await;
    // A refusing loopback target keeps the test off the network; the HTTP
    // path answers 502 instead of the SOCKS5 handshake.
    let response = raw_request(addr, "GET http://127.0.0.1:1/ HTTP/1.1\r\nHost: 127.0.0.1:1\r\n\r\n").await;
    assert!(response.starts_with("HTTP/1.1 502"), "the HTTP path handled it: {response}");
}

#[tokio::test]
async fn the_https_listener_terminates_tls_and_serves_the_proxy() {
    let (cert, key, roots) = write_test_pem();
    let mut cfg = ProxyConfig::default();
    cfg.bind = "127.0.0.1:0".parse().unwrap();
    cfg.https = true;
    cfg.tls_cert = Some(cert);
    cfg.tls_key = Some(key);
    let (addr, _handle) = start_proxy(cfg).await;
    let tls = tls_client(roots).connect(server_name(), TcpStream::connect(addr).await.unwrap()).await.unwrap();
    let response = over(tls, "GET http://example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n").await;
    assert!(response.starts_with("HTTP/1.1 "), "{response}");
}
```

`write_test_pem` reuses the DER fixtures in `crates/transport/tests/fixtures/` and wraps them as PEM with `base64`; the TLS client follows the pattern in `crates/proxy/tests/pool_fetch.rs:628-660`.

- [ ] **Step 2: Run to confirm failure**

Run: `cargo test -p proxy-pool-proxy --test listeners`
Expected: FAIL (the SOCKS5 test hangs or resets because HTTP is served on the shared bind; the HTTPS test fails to connect).

- [ ] **Step 3: Implement peek, dispatch and TLS**

In `ProxyServer::serve` build the acceptor once when `cfg.https`, then for each accepted stream: `peek` one byte (0 bytes means the peer closed; skip), call `detect_protocol`, close with a debug log when `None`, otherwise acquire the semaphore and spawn the matching serve. HTTP and HTTPS share the `hyper` `http1` connection with upgrades over `TokioIo<TcpStream>` or `TokioIo<TlsStream<TcpStream>>`. SOCKS5 calls `socks5::serve` (Task 7); until that task lands, keep a `todo`-free rejection: answer the SOCKS5 greeting with `0xFF` and close, so the test's first assertion fails for the right reason rather than hanging.

`tls.rs` loads the chain and key with `rustls_pemfile`, builds `ServerConfig` with the ring provider and no ALPN, and returns a `TlsAcceptor`. Certificate or key parse errors are `InvalidData` with the file path. Also update the CLI startup line (`crates/cli/src/run.rs:107`) from `proxy listening (http)` to the enabled listener ids, for example `proxy listening (http,socks5)`; `check` already prints one line per enabled protocol.

- [ ] **Step 4: Run the listener suite**

Run: `cargo test -p proxy-pool-proxy --test listeners`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml crates/proxy/Cargo.toml crates/proxy/src/tls.rs crates/proxy/src/server.rs crates/proxy/tests/listeners.rs
git commit -m "feat(proxy): protocol detection and the HTTPS listener"
```

---

### Task 7: SOCKS5 listener

**Files:**
- Create: `crates/proxy/src/socks5.rs`
- Modify: `crates/proxy/src/lib.rs` (private module), `crates/proxy/src/server.rs` (call it)
- Test: `crates/proxy/tests/socks5.rs`

**Interfaces:**
- Consumes: `open_upstream`, `OpenedUpstream`, `UpstreamFailure` (Task 5); `Listener::Socks5` (Task 5); the registry and counters (Tasks 3 and 4).
- Produces: `pub(crate) async fn serve(stream: TcpStream, state: ProxyState) -> std::io::Result<()>`.

- [ ] **Step 1: Write the failing tests**

With a local echo TCP upstream and a minimal test client:

```rust
#[tokio::test]
async fn connect_tunnels_bytes_with_no_auth() {
    let (upstream_addr, _up) = start_echo().await;
    let (addr, _handle) = start_proxy(socks5_config(None)).await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    negotiate_no_auth(&mut stream).await;
    let reply = connect_request(&mut stream, &upstream_addr.to_string()).await;
    assert_eq!(reply, 0x00);
    stream.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    stream.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ping");
}

#[tokio::test]
async fn a_wrong_password_is_rejected() {
    let (addr, _handle) = start_proxy(socks5_config(Some("correct-horse"))).await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    negotiate_user_pass(&mut stream).await;
    stream.write_all(&[0x01, 5, b'p', b'r', b'o', b'x', b'y', 5, b'w', b'r', b'o', b'n', b'g']).await.unwrap();
    let mut reply = [0u8; 2];
    stream.read_exact(&mut reply).await.unwrap();
    assert_ne!(reply[1], 0x00);
}

#[tokio::test]
async fn bind_and_udp_are_refused() {
    // request command 0x02 / 0x03 → reply 0x07
}
```

`socks5_config(password: Option<&str>)` sets `cfg.socks5 = true`, `cfg.http = false` and hashes the password with `proxy_pool_core::auth::hash_password`.

- [ ] **Step 2: Run to confirm failure**

Run: `cargo test -p proxy-pool-proxy --test socks5`
Expected: FAIL (no SOCKS5 handshake is served).

- [ ] **Step 3: Implement the handshake and the detached copy**

Read the greeting, choose `0x02` when a password hash is set and `0x00` otherwise, run RFC 1929 with both credential checks, parse the CONNECT request into `host:port` (IPv4, domain, IPv6), call `open_upstream`, and reply `0x00` with `0.0.0.0:0` on success or `0x06` for timeouts and `0x01` otherwise. On success, register the connection row, spawn a task that holds the `OpenedUpstream` permit and traffic counters, copies with `CountingIo` (Task 8 adds the counting; for this task use the plain copy and a shutdown `watch`), and returns so the listener permit is released. Invalid or unsupported requests get the RFC 1928 reply code and the connection closes.

- [ ] **Step 4: Run the SOCKS5 suite**

Run: `cargo test -p proxy-pool-proxy --test socks5`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/proxy/src/socks5.rs crates/proxy/src/lib.rs crates/proxy/src/server.rs crates/proxy/tests/socks5.rs
git commit -m "feat(proxy): SOCKS5 CONNECT listener with RFC 1929 auth"
```

---

### Task 8: Tunnel byte accounting and connection rows

**Files:**
- Modify: `crates/proxy/src/connect.rs` (`spawn_tunnel`), `crates/proxy/src/socks5.rs` (copy task)
- Test: `crates/proxy/tests/observe.rs` (extend), `crates/proxy/tests/socks5.rs` (extend)

**Interfaces:**
- Consumes: `AttemptCounters` (Task 4), `ConnectionHandle`/`CountingIo` (Task 3).

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test]
async fn a_closed_tunnel_reports_exact_payload_bytes() {
    let (upstream_addr, _up) = start_echo().await;
    let (addr, handle) = start_proxy_with_runtime(http_config()).await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(format!("CONNECT {upstream_addr} HTTP/1.1\r\nHost: {upstream_addr}\r\n\r\n").as_bytes()).await.unwrap();
    read_until(&mut stream, b"\r\n\r\n").await;
    stream.write_all(b"hello").await.unwrap();
    let mut buf = [0u8; 5];
    stream.read_exact(&mut buf).await.unwrap();
    drop(stream);
    eventually(|| handle.runtime.overall.snapshot().download_bytes == 5 && handle.runtime.overall.snapshot().upload_bytes == 5).await;
    assert!(handle.connections.snapshot().is_empty(), "the row is removed at close");
}
```

(The helper returns the same `SharedRuntime` the proxy serves with; `eventually` polls with a short sleep bound.)

- [ ] **Step 2: Run to confirm failure**

Run: `cargo test -p proxy-pool-proxy --test observe a_closed_tunnel`
Expected: FAIL, the aggregate byte counters stay zero.

- [ ] **Step 3: Wire the counters**

In `spawn_tunnel`, wrap the upstream in `CountingIo` with the connection row's counters, hold the `AttemptCounters`, and on task end add `up`/`down` to them, then `end()`. Register the row at dispatch start, `set_route`/`set_active` once the upstream is open, and rely on the handle's drop at task end. Do the same in the SOCKS5 copy task. Fetch is Task 9.

- [ ] **Step 4: Run the suites**

Run: `cargo test -p proxy-pool-proxy --test observe --test socks5 --test connect --test pool_connect`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/proxy/src/connect.rs crates/proxy/src/socks5.rs crates/proxy/tests/observe.rs crates/proxy/tests/socks5.rs
git commit -m "feat(proxy): count tunnel payload bytes into the traffic rows"
```

---

### Task 9: Fetch traffic columns and connection rows

**Files:**
- Modify: `crates/proxy/src/fetch.rs`
- Test: extend `crates/proxy/tests/pool_fetch.rs` and unit tests in `crates/proxy/src/fetch.rs`

**Interfaces:**
- Consumes: `AttemptCounters` (Task 4), `ConnectionHandle`/`ConnectionCounters` (Task 3).

- [ ] **Step 1: Write the failing unit test**

```rust
#[tokio::test]
async fn a_fully_read_response_records_a_complete_download() {
    let counters = Arc::new(TrafficCounters::new());
    let stats = EndpointStats::new();
    let attempt = AttemptCounters::for_test(Some(Arc::new(stats)), counters.clone(), counters.clone());
    let body = CountingBody::new(Full::new(Bytes::from_static(b"abcd")), attempt.clone(), None);
    let collected = body.collect().await.unwrap().to_bytes();
    assert_eq!(collected, "abcd");
    let snapshot = counters.snapshot();
    assert_eq!(snapshot.download_bytes, 4);
    assert_eq!(snapshot.complete_download_attempts, 1);
    assert_eq!(snapshot.cancelled_downloads, 0);
}

#[tokio::test]
async fn dropping_a_response_early_records_a_cancelled_download() {
    // A two-frame body, read one frame, drop the body.
    // Assert cancelled_downloads == 1 and only the first frame's bytes.
}
```

`CountingBody<B>` is a small `Body` wrapper over any `B: Body<Data = Bytes>` with an `AttemptCounters`, an optional `Arc<ConnectionCounters>`, and per-body pending up/down flushed on end, error or drop.

- [ ] **Step 2: Run to confirm failure**

Run: `cargo test -p proxy-pool-proxy a_fully_read_response`
Expected: FAIL, `CountingBody` is not defined.

- [ ] **Step 3: Wire the fetch path**

In `handle_bound`: register one connection row after the target parses; at dispatch, `record_known_upload` when `incoming.size_hint().exact()` is `Some`; wrap the request body so written bytes add to the row and to a pending upload flushed to the attempt on drop; wrap the response body in `CountingBody` (keeping `DeadlineBody` inside) with `complete`/`cancelled`/`download_error` and the row handle held in `FetchBody`; on `SendError` call `record_send_failure` before `failure()`/`end()`. Add bytes only for real body frames, never headers.

- [ ] **Step 4: Run the fetch suites**

Run: `cargo test -p proxy-pool-proxy --test pool_fetch`
Expected: PASS, including the existing deadline, retry and partial-upload tests.

- [ ] **Step 5: Commit**

```bash
git add crates/proxy/src/fetch.rs crates/proxy/tests/pool_fetch.rs
git commit -m "feat(proxy): fetch traffic columns and connection rows"
```

---

### Task 10: CLI log layer and secret registration

**Files:**
- Create: `crates/cli/src/logging.rs`
- Modify: `crates/cli/src/main.rs`, `crates/cli/src/run.rs`, `crates/cli/src/lib.rs` (`mod logging`)
- Modify: `crates/server/src/state.rs` (`ConfigStore` registers secrets after a save)
- Test: unit tests in `crates/cli/src/logging.rs`

**Interfaces:**
- Consumes: `LogBuffer`, `LogLevel` (Task 2).
- Produces: `BufferLayer::new(Arc<LogBuffer>)` implementing `tracing_subscriber::Layer<S>`; `FieldVisitor` collects event fields.
- Produces: `run::run(args: Args, logs: Arc<LogBuffer>)` and `serve_with_path(config, path, no_web, logs, shutdown)`.

- [ ] **Step 1: Write the failing redaction test**

```rust
#[test]
fn sensitive_field_names_and_registered_values_are_masked() {
    let buffer = Arc::new(LogBuffer::new());
    buffer.register_secret("registered-secret-value");
    let subscriber = tracing_subscriber::registry().with(BufferLayer::new(Arc::clone(&buffer)));
    tracing::subscriber::with_default(subscriber, || {
        tracing::info!(token = "abc123", note = "registered-secret-value visible", "relay ready");
    });
    let message = &buffer.snapshot(None, 1)[0].message;
    assert!(message.contains("token=[redacted]"), "{message}");
    assert!(!message.contains("registered-secret-value"), "{message}");
    assert!(message.contains("relay ready"), "{message}");
}
```

- [ ] **Step 2: Run to confirm failure**

Run: `cargo test -p proxy-pool-cli sensitive_field_names`
Expected: FAIL, `BufferLayer` is not defined.

- [ ] **Step 3: Implement the layer and thread the buffer**

`FieldVisitor` records each field as `name=value`; names matching `token`, `password`, `pass`, `secret`, `authorization`, `cookie`, `jwt` are recorded as `[redacted]` instead of their value. The layer maps `tracing::Level` to `LogLevel`, formats `target` and the message, and calls `buffer.push`. In `main`, create one `Arc<LogBuffer>`, build:

```rust
let env = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
tracing_subscriber::registry()
    .with(tracing_subscriber::fmt::layer().with_filter(env))
    .with(logging::BufferLayer::new(Arc::clone(&logs)).with_filter(LevelFilter::DEBUG))
    .init();
```

Then pass `logs` to `run::run`. `serve_with_path` builds `SharedRuntime::with_logs(&config, logs)`; the public `serve` keeps its signature and uses a fresh buffer. `ConfigStore` gains `logs: Option<Arc<LogBuffer>>` (set from `shared.logs` in `AppState::from_config_with_runtime`) and calls `register_config_secrets(&candidate)` after a successful swap.

- [ ] **Step 4: Run the CLI and server suites**

Run: `cargo test -p proxy-pool-cli -p proxy-pool-server`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/cli/src/logging.rs crates/cli/src/main.rs crates/cli/src/run.rs crates/cli/src/lib.rs crates/server/src/state.rs
git commit -m "feat(cli): feed a redacted log buffer from tracing"
```

---

### Task 11: Observability API and overview routes

**Files:**
- Create: `crates/server/src/api/observability.rs`
- Modify: `crates/server/src/api/mod.rs`, `crates/server/src/lib.rs` (mount the router), `crates/server/src/api/overview.rs`, `crates/core/src/api.rs` (`TrafficRow`, `LogEntrySummary`, extend `Overview`)
- Test: `crates/server/tests/observability.rs`

**Interfaces:**
- Consumes: `SharedRuntime.connections`/`logs`/aggregates (Task 4), `LogBuffer` (Task 2).
- Produces (core::api): `TrafficRow { route: String, kind: String, id: Option<String>, upload_bytes, download_bytes, attempts, known_upload_attempts, complete_download_attempts, send_failures, cancelled_downloads, download_errors }`; `Overview.routes: Vec<TrafficRow>`; `LogEntrySummary { timestamp_ms: u64, level: String, target: String, message: String }`.
- Produces: `GET /api/connections`, `GET /api/logs?level=&limit=`, `GET /api/logs/download?level=`.

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test]
async fn connections_are_listed_and_logs_filter_by_level() {
    let (_dir, client) = common::Client::new(common::test_config());
    let handle = client
        .state
        .shared
        .connections
        .register("127.0.0.1:1".into(), "http", "example.com:443".into())
        .unwrap();
    handle.set_active();
    client.state.shared.logs.push(LogLevel::Info, "test", "info line");
    client.state.shared.logs.push(LogLevel::Error, "test", "error line");

    let (status, rows) = client.call_json("GET", "/api/connections", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rows.as_array().unwrap().len(), 1);
    drop(handle);
    let (_, rows) = client.call_json("GET", "/api/connections", None).await;
    assert!(rows.as_array().unwrap().is_empty());

    let (_, logs) = client.call_json("GET", "/api/logs?level=warn", None).await;
    assert_eq!(logs.as_array().unwrap().len(), 1);
    assert_eq!(logs[0]["message"], "error line");

    let (status, headers, text) = client
        .call_response("GET", "/api/logs/download", &[])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    assert!(headers["content-disposition"].to_str().unwrap().contains("logs.txt"));
    assert!(text.contains("error line"));
}

#[tokio::test]
async fn overview_routes_add_up() {
    // Two members in one pool, one success and one failure, then assert
    // overall.attempts == 2, pool row attempts == 2, direct attempts == 0.
}

#[tokio::test]
async fn a_removed_endpoint_keeps_its_traffic_row() {
    // Stats created for "ep_gone", not in config → a row with kind "removed"
    // and id Some("ep_gone").
}
```

- [ ] **Step 2: Run to confirm failure**

Run: `cargo test -p proxy-pool-server --test observability`
Expected: FAIL, the routes are 404.

- [ ] **Step 3: Implement the routes and the overview rows**

`observability.rs` follows the existing module shape (`router() -> Router<AppState>`, handlers with `State`). Invalid `level` is a 400 envelope; `limit` is clamped to `1..=1000` (default 200). The download response sets the two headers and the rendered text. In `overview.rs`, build `routes` in this order: Overall, one row per pool id seen in `pool_snapshots()` (label `Pool <name-or-id>`), Direct, one row per configured endpoint (label its name, `kind: "endpoint"`), then one `removed` row per stats id absent from the config.

- [ ] **Step 4: Run the server suite**

Run: `cargo test -p proxy-pool-server`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/server/src/api/observability.rs crates/server/src/api/mod.rs crates/server/src/lib.rs crates/server/src/api/overview.rs crates/core/src/api.rs crates/server/tests/observability.rs
git commit -m "feat(server): connections, logs and full traffic routes"
```

---

### Task 12: Listener editing and credential rotation API

**Files:**
- Modify: `crates/server/src/api/settings.rs`
- Modify: `crates/core/src/api.rs` (`ProxySettingsUpdate`, `WebSettingsUpdate`)
- Test: `crates/server/tests/settings.rs`

**Interfaces:**
- Produces (core::api): `ProxySettingsUpdate { bind: Option<String>, http: Option<bool>, https: Option<bool>, socks5: Option<bool>, username: Option<String>, password: Option<String>, tls_cert: Option<String>, tls_key: Option<String>, connect_timeout_ms: Option<u64>, max_connections: Option<usize> }` and `WebSettingsUpdate { bind: Option<String>, username: Option<String>, password: Option<String>, jwt_ttl_minutes: Option<u64> }`, both with a manual `Debug` that redacts `password`.
- Produces: `PATCH /api/settings/proxy` and `PATCH /api/settings/web`, both returning the updated `SettingsSummary`.

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test]
async fn a_blank_password_keeps_the_hash_and_a_new_one_rotates_it() {
    let mut config = test_config();
    config.proxy.password_hash = Some(hash_password("first").unwrap());
    let old = config.proxy.password_hash.clone();
    let (_dir, client) = common::Client::new(config);
    let (status, _) = client
        .call_json("PATCH", "/api/settings/proxy", Some(json!({ "password": "" })))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(client.state.store().snapshot().proxy.password_hash, old);
    let (status, body) = client
        .call_json("PATCH", "/api/settings/proxy", Some(json!({ "password": "second" })))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(client.state.store().snapshot().proxy.password_hash, old);
    assert!(!body.to_string().contains("second"), "never echoed");
}

#[tokio::test]
async fn enabling_https_without_a_cert_is_rejected_and_changes_nothing() {
    let (_dir, client) = common::Client::new(common::test_config());
    let before = client.state.store().snapshot();
    let (status, _) = client
        .call_json("PATCH", "/api/settings/proxy", Some(json!({ "https": true })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(client.state.store().snapshot(), before);
}

#[tokio::test]
async fn tls_paths_support_keep_clear_and_set() {
    // set both → Some(path); send "" for both → None; absent keeps.
}
```

- [ ] **Step 2: Run to confirm failure**

Run: `cargo test -p proxy-pool-server --test settings`
Expected: FAIL, the routes are 404.

- [ ] **Step 3: Implement the two handlers**

Parse the bind with a 400 on failure; map fields into a clone; hash a non-blank password with `hash_password`; `Some("")` clears a TLS path and absent keeps it; then `state.store().mutate_async(...)` so validation and the atomic save run in one place. `SettingsSummary` is built by one function shared with `GET`.

- [ ] **Step 4: Run the settings suite**

Run: `cargo test -p proxy-pool-server --test settings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/server/src/api/settings.rs crates/core/src/api.rs crates/server/tests/settings.rs
git commit -m "feat(server): edit listeners and rotate credentials"
```

---

### Task 13: Route test

**Files:**
- Create: `crates/core/src/net.rs` (literal guard), export it in `crates/core/src/lib.rs`
- Create: `crates/server/src/api/route_test.rs`
- Modify: `crates/server/src/api/mod.rs`, `crates/server/src/lib.rs` (mount with an injectable tester like `deploy`), `crates/server/src/api/endpoints.rs` (or keep the route in the new module), `crates/core/src/config.rs` (`relay_for_endpoint`), `crates/proxy/src/connect.rs` (use it)
- Test: `crates/server/tests/route_test.rs`, unit tests in `crates/core/src/net.rs`

**Interfaces:**
- Produces: `proxy_pool_core::net::forbidden_literal(host: &str) -> bool` (loopback, private, link-local, CGNAT, ULA, unspecified, metadata IPs including IPv4-mapped, and `localhost`/`*.localhost`/metadata hostnames).
- Produces: `proxy_pool_core::config::relay_for_endpoint(endpoint: &EndpointConfig) -> RelayConfig` (moved from `connect.rs:262`).
- Produces (core::api): `RouteTestRequest { host: Option<String>, port: Option<u16> }`, `RouteTestReport { ok: bool, latency_ms: u64, error: Option<String> }`.
- Produces: `POST /api/endpoints/{id}/route-test`, plus a `RouteTester` injection point mirroring `VercelDeployer` (`crates/server/src/api/deploy.rs`).

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn private_and_local_literals_are_forbidden() {
    for host in ["127.0.0.1", "::1", "10.1.2.3", "192.168.1.1", "172.16.0.1", "169.254.169.254", "100.64.0.1", "fd00::1", "localhost", "api.localhost", "metadata.google.internal"] {
        assert!(forbidden_literal(host), "{host}");
    }
    assert!(!forbidden_literal("example.com"));
    assert!(!forbidden_literal("203.0.113.10"), "documentation range is not private");
}

#[tokio::test]
async fn a_route_test_never_touches_health_or_traffic() {
    let (_dir, client) =
        Client::with_route_tester(config_with_one_tunnel_endpoint(), FakeTester::ok(12));
    let before = client.state.shared.stats.get_or_create("ep_a").traffic().snapshot();
    let (status, body) = client
        .call_json("POST", "/api/endpoints/ep_a/route-test", Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK);
    let report: RouteTestReport = serde_json::from_value(body).expect("a route report");
    assert!(report.ok);
    assert_eq!(report.latency_ms, 12);
    assert_eq!(client.state.shared.stats.get_or_create("ep_a").traffic().snapshot(), before);
}

#[tokio::test]
async fn a_private_target_is_refused_before_dialing() {
    // FakeTester that panics if called; expect 400.
}
```

- [ ] **Step 2: Run to confirm failure**

Run: `cargo test -p proxy-pool-server --test route_test` and `cargo test -p proxy-pool-core forbidden`
Expected: FAIL.

- [ ] **Step 3: Implement the guard, the route and the real tester**

`forbidden_literal` parses an IP literal (including `to_ipv4_mapped`) and otherwise checks the hostname list. The handler: 404 for an unknown endpoint, 400 when the endpoint lacks the `tunnel` capability, default host/port, 400 for port 0 or a forbidden literal, then the injected tester. The real tester builds the relay config with `relay_for_endpoint`, opens `WsTunnel` under `endpoint.timeout_ms`, measures the latency and drops the tunnel. The error text is sanitized (no URL, no credential).

- [ ] **Step 4: Run the suites**

Run: `cargo test -p proxy-pool-core -p proxy-pool-server`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/core/src/net.rs crates/core/src/lib.rs crates/core/src/config.rs crates/core/src/api.rs crates/proxy/src/connect.rs crates/server/src/api/route_test.rs crates/server/src/api/mod.rs crates/server/src/lib.rs crates/server/tests/route_test.rs
git commit -m "feat(server): end-to-end route test with a literal target guard"
```

---

### Task 14: Full traffic card and connections table in the UI

**Files:**
- Modify: `crates/ui/src/api.rs`, `crates/ui/src/pages/pools.rs`, `crates/ui/src/theme.css`
- Test: unit tests for formatting in `crates/ui/src/pages/pools.rs`

**Interfaces:**
- Consumes: `Overview.routes`, `ConnectionSummary` (Task 11 DTOs).

- [ ] **Step 1: Write the failing unit test**

```rust
#[test]
fn bytes_and_durations_format_honestly() {
    assert_eq!(format_bytes(0), "0 B");
    assert_eq!(format_bytes(1024), "1.0 KiB");
    assert_eq!(format_bytes(1536), "1.5 KiB");
    assert_eq!(format_duration(0), "0s");
    assert_eq!(format_duration(65_000), "1m 5s");
}
```

- [ ] **Step 2: Run to confirm failure**

Run: `cargo test -p proxy-pool-ui bytes_and_durations` (or the closest host-testable filter; if the crate cannot run host tests, the plan's gate is `dx build` plus the logic moved to a testable helper module and covered here).
Expected: FAIL.

- [ ] **Step 3: Implement the card and the table**

`TrafficCard` renders one row per `TrafficRow` with columns Route, Upload, Download, Attempts, Known uploads, Complete downloads, Send failures, Cancelled, Download errors. A Refresh button reloads `/api/overview`, keeps its label with a busy word while running, and is disabled until the request settles; a failed load shows the shared error block with Retry. Removed rows carry a "Removed" badge. Below it, `ConnectionsTable` polls on load and after actions (no timer), showing client, listener, target, pool, endpoint, up, down and duration, with the empty state "No active connections." and the shared loading/error states.

- [ ] **Step 4: Build the UI**

Run: `cd crates/ui && dx build --release`
Expected: success.

- [ ] **Step 5: Commit**

```bash
git add crates/ui/src/api.rs crates/ui/src/pages/pools.rs crates/ui/src/theme.css
git commit -m "feat(ui): full traffic card and active connections"
```

---

### Task 15: Logs tab and route test in the UI

**Files:**
- Modify: `crates/ui/src/api.rs`, `crates/ui/src/pages/endpoint_detail.rs`, `crates/ui/src/theme.css`
- Test: unit tests for the level filter and log formatting

**Interfaces:**
- Consumes: `LogEntrySummary`, `RouteTestReport` (Tasks 11 and 13).

- [ ] **Step 1: Write the failing unit test**

```rust
#[test]
fn the_level_filter_is_a_floor() {
    assert_eq!(level_query(LogFilter::Warn), Some("warn"));
    assert_eq!(level_query(LogFilter::All), None);
}
```

- [ ] **Step 2: Run to confirm failure**

Run: `cargo test -p proxy-pool-ui the_level_filter`
Expected: FAIL.

- [ ] **Step 3: Implement the Logs tab and the route test control**

Add `DetailTab::Logs` with the ARIA tab pattern already used (`tab_id`/`panel_id`/`tab_target`), fetch `/api/logs?level=...`, render newest-first with level, time, target and message, and a Download link to `/api/logs/download?level=...`. In the Overview tab add a route test form (target `host:port`, default `example.com:443`), a busy state and the result (ok plus latency or the sanitized error). Every view keeps empty, loading and error states.

- [ ] **Step 4: Build the UI**

Run: `cd crates/ui && dx build --release`
Expected: success.

- [ ] **Step 5: Commit**

```bash
git add crates/ui/src/api.rs crates/ui/src/pages/endpoint_detail.rs crates/ui/src/theme.css
git commit -m "feat(ui): logs tab and route test"
```

---

### Task 16: Editable listeners and credentials in the UI

**Files:**
- Modify: `crates/ui/src/api.rs`, `crates/ui/src/pages/listeners.rs`, `crates/ui/src/theme.css`
- Test: unit tests for form validation (bind parsing is server-side; the UI checks required pairs)

**Interfaces:**
- Consumes: `ProxySettingsUpdate`, `WebSettingsUpdate`, `SettingsSummary` (Task 12).

- [ ] **Step 1: Write the failing unit test**

```rust
#[test]
fn https_requires_both_tls_paths_before_submit() {
    let form = ProxyForm { https: true, tls_cert: "".into(), tls_key: "/tmp/key.pem".into(), ..ProxyForm::default() };
    assert_eq!(form.validate(), Err("HTTPS needs both a certificate and a key"));
}
```

- [ ] **Step 2: Run to confirm failure**

Run: `cargo test -p proxy-pool-ui https_requires_both`
Expected: FAIL.

- [ ] **Step 3: Implement the forms**

Replace the read-only listeners view with two forms (proxy: bind, HTTP/HTTPS/SOCKS5 toggles, username, password, TLS cert/key, connect timeout, max connections; web: bind, username, password, JWT TTL). Password fields are `type="password"` with "saved; blank keeps it". Submit calls the PATCH route, shows inline errors, and shows the restart banner on success. TLS fields show existing paths as text (the API already exposes only presence; paths become editable text inputs, so the current presence is shown as a hint).

- [ ] **Step 4: Build the UI**

Run: `cd crates/ui && dx build --release`
Expected: success.

- [ ] **Step 5: Commit**

```bash
git add crates/ui/src/api.rs crates/ui/src/pages/listeners.rs crates/ui/src/theme.css
git commit -m "feat(ui): edit listeners and rotate credentials"
```

---

### Task 17: Reconcile the docs and run the final gate

**Files:**
- Modify: `docs/specs/SRS.md`, `docs/specs/API-SPEC.md`, `docs/specs/UI-UX-SPEC.md`, `docs/specs/{DDD,HLD,LLD,TDD}.md` where behavior changed, `docs/PLAN.md` (status line), `README.md`, `docs/specs/OPERATIONS-RUNBOOK.md`, `docs/verification.md`

- [ ] **Step 1: Update requirement statuses with named tests**

SRS: FR-003, FR-004, FR-087 to implemented (name the listener tests); FR-065 route test; FR-066/FR-100/FR-101/FR-102/FR-103 to implemented or partial exactly as shipped; FR-047, FR-086 and FR-095 keep their partial/planned status. API-SPEC section 4: mount the new routes and drop the M6 deferral notes. UI-UX-SPEC: remove the M6 deviations that are now shipped and keep the ones that are not (bulk/sort controls, 960/640 layouts, file picker). PLAN status line and README: M6 implemented with what remains open.

- [ ] **Step 2: Record verification honestly**

`docs/verification.md`: add the M6 automated results (commands and counts from the actual run) and the M6 manual browser checklist rows, leaving them empty unless a browser run was actually performed. Never record an unrun check as passed.

- [ ] **Step 3: Run the full gate**

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cd crates/ui && dx build --release
```

Expected: fmt clean, clippy exit 0, all tests pass, `dx build` succeeds. Run the worker suites only if their files changed (they do not in M6).

- [ ] **Step 4: Commit**

```bash
git add docs README.md
git commit -m "docs: reconcile the specifications with M6"
```
