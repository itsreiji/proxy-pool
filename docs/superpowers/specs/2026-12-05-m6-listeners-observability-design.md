# M6 Listeners and Observability Design

Date: 2026-12-05
Status: approved (per plan/ledger)
Milestone: M6
References: `docs/PLAN.md` sections 4, 5, 6.1, 6.8, 6.10, 7, 9, 10, 12;
`docs/specs/SRS.md` FR-003, FR-004, FR-065, FR-066, FR-087, FR-100 to FR-103,
NFR-001, NFR-005, NFR-009, NFR-012; `docs/specs/API-SPEC.md` section 4;
`docs/specs/UI-UX-SPEC.md`; `AGENTS.md`.

## Intent and why

M5 shipped the console with a read-only listeners page, a reduced traffic
card, and no connection or log view. M6 finishes the daemon an operator can
actually run: SOCKS5 and HTTPS listeners so magpie can point at us with any
proxy scheme, and the observability that explains what the proxy is doing
(live connections, full traffic accounting, redacted logs). It also completes
the items M5 explicitly deferred: the end-to-end route test, listener editing
and credential rotation.

## Goals

- Serve the HTTP, HTTPS and SOCKS5 proxy protocols from the one
  `[proxy] bind`, each gated by its config flag.
- Route SOCKS5 CONNECT through the same auth, binding, pool, failover, budget
  and statistics path as HTTP CONNECT.
- Serve the HTTPS proxy listener with the configured TLS certificate and key.
- Count payload traffic per route with the PLAN 6.1.2 columns and a manual
  Refresh control; keep the totals in memory and reset them on restart.
- Track active connections and a redacted log buffer, exposed through the API
  and the console.
- Provide the route test, editable listeners and credential rotation in the
  console.
- Leave every requirement not implemented in M6 at its honest `planned` or
  `partial` status; no silent claims.

## Non-goals

- SOCKS5 BIND and UDP ASSOCIATE; only CONNECT is a proxy feature here.
- HTTP/2, or TLS to the upstream target: the CONNECT tunnel stays opaque
  (NFR-003).
- Persisting traffic totals across restarts (PLAN 13 open decision): M6
  counters are memory-only.
- Proxy-auth rate limiting (FR-086 stays partial), JSON log output (FR-095),
  and the legacy forwarder body deadline (FR-047 stays partial).
- The Cloudflare deploy dialog.
- Config hot reload: listener and credential edits apply after restart, as the
  existing restart banner says.

## Anti-goals

What would make this fail even if it works:

- A byte count that includes headers, health probes, or bytes that never
  crossed the wire.
- A log line, API response or test output containing a token, password,
  cookie or JWT.
- A SOCKS5 or HTTPS listener that bypasses the auth, binding or fail-closed
  rules of the HTTP listener.
- Protocol detection that consumes bytes or rejects a valid client.
- A connections table that lies: stale rows, or zero bytes for a connection
  that is moving data.

## Constraints

- Rust 2024, no `unsafe`. Every task ends with `cargo fmt --check`,
  `cargo clippy --all-targets -- -D warnings` and `cargo test` green.
- Config schema 1 is unchanged: `[proxy]` keeps one `bind`, the three flags,
  `tls_cert`/`tls_key` paths, the credential hash and the limits. No migration.
- Secrets never appear in logs, errors, API responses, built assets or test
  output. API surfaces keep using `hasToken`/`hasPass` presence flags.

## Approaches considered

### Listener topology

1. **One bind, one accept loop, first-byte detection (chosen by the human
   partner).** Keeps schema 1 and the `check` output (`http <bind>`,
   `https <bind>`, `socks5 <bind>` for the same address). Cost: one detection
   layer that must be tested.
2. **Separate ports per protocol.** More explicit and no sniffing, but it adds
   config fields and a schema migration, and contradicts the existing `check`
   contract.

### Upstream path for SOCKS5

1. **Extract the existing CONNECT upstream pipeline and share it (chosen).**
   Failover, the shared setup budget, the attempt cap, permits and stats stay
   in one place.
2. A SOCKS5-specific routing implementation. Rejected: it duplicates the
   hardest logic in the proxy and would drift from the HTTP path.

### Log source

1. **A tracing layer writing into a bounded ring buffer (chosen).** Every
   event the process emits is eligible, so the log view is not a curated
   subset.
2. Hand-written pushes at selected call sites. Rejected: easy to miss lines
   and dishonest about being a log view.

### Connection byte accounting

1. **A counting `AsyncRead`/`AsyncWrite` wrapper on the upstream side,
   updated per poll (chosen).** Active rows show live bytes.
2. Read the totals only when the copy finishes. Rejected: an active row would
   show zero bytes until close.

## Design

### 1. Listener topology and protocol detection

`ProxyServer::serve` owns one `TcpListener` on `[proxy] bind`. It reserves a
connection permit before accepting, then a per-client task peeks the first
byte without consuming it (`TcpStream::peek`):

| First byte | Protocol | Served when |
| --- | --- | --- |
| `0x16` (TLS handshake record) | HTTPS proxy: TLS accept, then HTTP/1 proxy over TLS | `https = true` |
| `0x05` (SOCKS version) | SOCKS5 | `socks5 = true` |
| anything else | HTTP proxy | `http = true` |

- Protocol flags never fall through: a TLS byte with HTTPS disabled or a SOCKS5
  byte with SOCKS5 disabled closes the connection, even when HTTP is enabled.
  Other bytes require HTTP enabled. Rejection emits only a safe debug log.
- Detection and TLS or SOCKS5 negotiation share one `connect_timeout_ms` deadline in the
  per-client task and observe shutdown. Silent clients count against
  `max_connections` but cannot block other accepts when capacity remains or
  delay shutdown. Completed client tasks are reaped as the listener runs.
- TLS is terminated with `tokio-rustls` (`rustls` ring provider), loading the
  PEM certificate chain and private key from `tls_cert`/`tls_key` once at
  startup. ALPN is not offered, so `http/1.1` is the only protocol inside.
- The HTTP service (plain or TLS) is the existing `hyper` `http1` server with
  upgrades, so CONNECT and absolute-form behave identically on both.
- `ProxyState` gains a `listener` field (`Http`, `Https`, `Socks5`) whose id is
  used for binding resolution. HTTP and HTTPS share the HTTP handler; SOCKS5
  has its own.
- The one shared-bind connection semaphore (`max_connections`) applies across
  all three protocols, including negotiating clients; upgraded tunnels remain
  detached and release the listener permit as today (NFR-005).
- Certificate loading errors fail startup with a message naming the file, not
  its contents.

### 2. SOCKS5 listener (RFC 1928, RFC 1929)

New module `crates/proxy/src/socks5.rs`:

1. Greeting: version `0x05`, 1 to 255 methods. Offer `0x02` (user/pass) when
   `[proxy] password_hash` is set, otherwise `0x00` (no auth). Anything else
   is answered with `0xFF` and closed.
2. Auth (RFC 1929): compare the username in constant time and verify the
   password with Argon2id, running both checks. Failure is `0x01` followed by
   close.
3. Request: only `CONNECT (0x01)` with `ATYP` IPv4, domain or IPv6. BIND and
   UDP ASSOCIATE are answered with reply `0x07` (command not supported); a
   malformed request with `0x01`, unsupported address types with `0x08`.
4. The target `host:port` goes through the same upstream path as HTTP CONNECT
   (section 3), keyed by the `socks5` listener id.
5. On success, reply `0x00` with a zero bound address (`0.0.0.0:0`), then hand
   the copy to a detached task exactly like the HTTP CONNECT tunnel: the
   listener permit is released once the reply is sent, and the task holds the
   endpoint permit and connection entry until the copy ends or shutdown
   drains it (NFR-005 applies consistently to both protocols).
6. Failures map to SOCKS replies: a timeout to `0x06` (TTL expired), every
   other route failure to `0x01` (general failure). The HTTP path keeps its
   `502`/`504` texts.

Domain names are passed through as-is (the Worker resolves them and enforces
its public-only guard); no local resolution is added.
The domain field is nonempty ASCII alphanumeric/dot/hyphen/underscore, excluding
controls, whitespace and URI/userinfo delimiters before routing or registration.
Port zero is invalid. Greeting, auth and request parsing share the detector's
negotiation deadline and observe shutdown. Password verification runs off the
async executor; its result is combined with the constant-time username check
without short-circuiting. Setup retains `open_upstream`'s separate budget.
Reply writes are bounded and shutdown-aware as well.

### 3. Shared upstream path

`connect.rs` is refactored around one function that both protocols call:

```rust
pub(crate) struct OpenedUpstream {
    pub(crate) stream: Box<dyn AsyncReadWrite>,
    pub(crate) permit: Option<OwnedSemaphorePermit>,
    pub(crate) traffic: Option<AttemptCounters>,
    pub(crate) pool: Option<String>,
    pub(crate) endpoint: Option<String>,
}
pub(crate) enum UpstreamFailure { NoPool, NoTunnelEndpoint, Timeout, Error }
pub(crate) async fn open_upstream(
    state: &ProxyState, host: &str, port: u16,
) -> Result<OpenedUpstream, UpstreamFailure>
```

It resolves the binding for a listener id, chooses the legacy relay/direct path
or the pool path, applies the shared CONNECT setup deadline, the per-endpoint
budget, the retry rules and the attempt cap, and records the existing
`EndpointStats` attempts/successes/failures through `AttemptCounters`, updating
the endpoint, route and overall rows together. `OpenedUpstream` owns in-flight
cleanup and the endpoint permit until dropped; opening cancellation has its own
guard. Consumers keep it alive through reply/upgrade and copying rather than
ending its counters separately. HTTP CONNECT then performs the
upgrade and copies; SOCKS5 replies and copies. Fetch stays a separate path but
uses the same listener id for resolution.

`fetch.rs` and `connect.rs` replace the hard-coded `"http"` with the listener
id, and `crates/server/src/api/bindings.rs` accepts `*`, `http`, `https` and
`socks5` (the listeners that can exist today).

### 4. HTTPS proxy listener

The TLS acceptor lives next to the listener in `server.rs`. Inside it, the
same `service_fn(handle)` serves the request. Bindings keyed by `https`
select pools for both CONNECT and fetch on that listener. The cert and key are
read once at startup; `Config::validate` already requires both when
`https = true`. Detected SOCKS5 clients use the separate RFC 1928/1929 listener
in section 2, without passing through HTTP or TLS.

### 5. Connection registry and live byte counting

New module `crates/proxy/src/observe.rs`:

```rust
pub struct ConnectionRegistry { /* bounded map */ }
pub struct ConnectionEntry {
    pub id: u64,
    pub client: String,      // peer address
    pub listener: &'static str,
    pub target: String,      // host:port, redacted as today
    pub pool: Option<String>,
    pub endpoint: Option<String>,
    pub started: Instant,
    pub up: Arc<AtomicU64>,   // client -> upstream
    pub down: Arc<AtomicU64>, // upstream -> client
}
```

- One entry is registered per client dispatch (HTTP CONNECT, SOCKS5 CONNECT or
  fetch), not per endpoint attempt: it starts in `connecting` with no pool or
  endpoint, and the pool/endpoint fields are filled when an attempt opens the
  upstream. It is removed when its task ends (guard on drop), and for fetch it
  lives inside the response body guard, so it stays listed until the body
  finishes streaming. Only active entries are listed; a row with zero bytes
  while `connecting` is honest, and a row that is moving data always has live
  bytes.
- Capacity is 4096 entries. Beyond it, registration returns `None` (the
  connection still runs and counts), and a dropped-entries counter is
  incremented and logged once per fill event.
- Byte counting for tunnels is a `CountingIo<T>` wrapper around the upstream
  stream: reads add to `down`, writes add to `up`, on every `Poll::Ready`.
  `copy_bidirectional` keeps its half-close behavior. Fetch wraps its request
  body and response body similarly.
- `SharedRuntime` gains `connections: Arc<ConnectionRegistry>` and
  `logs: Arc<LogBuffer>`, so the proxy and the web server observe the same
  state. `StatsMap` becomes insert-on-demand behind a lock: endpoints created
  at runtime get counters on first use, and entries for deleted endpoints are
  retained so the traffic card can show removed rows.

### 6. Traffic counters and the full traffic card

`crates/core/src/stats.rs` grows a `TrafficCounters` struct of atomics, and
`EndpointStats` embeds it (existing methods delegate, so strategy code and
tests keep working):

```text
attempts, successes, failures,
upload_bytes, download_bytes,
known_upload_attempts, complete_download_attempts,
send_failures, cancelled_downloads, download_errors
```

- Counters move per attempt, and aggregate rows move at the same points as
  the endpoint row, so the main arithmetic is visible: overall = direct + the
  sum of every pool subtotal (each attempt is routed through exactly one pool
  or the legacy path). This equality holds after writers quiesce; concurrent
  snapshots are not synchronized across counters or rows. Endpoint rows are a
  separate cut: one endpoint can be a member of several pools, so endpoint rows
  do not necessarily sum to a pool subtotal. One dispatch that fails on A and
  succeeds on B is 2 attempts, 1 failure, 1 success, and only B's bytes.
- Tunnel attempts contribute attempts, success/failure, upload and download
  bytes (added once at close from the live counters).
- Fetch attempts additionally contribute the body-aware columns:
  `known_upload_attempts` when the request body had a known length,
  `complete_download_attempts` when the response body was fully read,
  `send_failures` on a request-body or send error, `cancelled_downloads` when
  the client dropped the body early, `download_errors` on a response-body
  error. Bytes that were actually written or read before a failure still
  count: they crossed the wire. A pre-egress retry moves no bytes. Unknown
  length bodies count as attempts without knowing their length up front
  (FR-101).
- `direct` counts the legacy relay/direct path (no pool). Health probes never
  touch these counters (they do not use `EndpointStats`).
- Aggregate rows (overall, direct, one per pool) use `Arc<TrafficCounters>` in
  the shared runtime. Per-route totals are updated at dispatch end; the
  connections table is the live view.
- `GET /api/overview` gains `routes: Vec<TrafficRow>`: overall, each pool
  subtotal, direct, each endpoint by id (with `kind: "removed"` and a
  `Removed <id>` label when no longer configured). Removed pools keep their
  subtotal and use a `Pool <id>` label. The existing `totals` and `endpoints` fields
  stay.
- The pools page card renders PLAN 6.1.2's columns for those rows, a Refresh
  button with a busy state, and the shared error state. No timer (6.1.4).
- Daily persistence stays out; the card says totals are since start.

### 7. Log buffer and log view

- `LogBuffer` lives in `crates/core/src/observability.rs`: a
  `Mutex<VecDeque<LogEntry>>` with capacity 1000. `LogEntry` carries a Unix
  timestamp in milliseconds, level, target and message; each message is
  truncated to 4096 bytes so memory stays bounded.
- `crates/cli/src/logging.rs` installs a custom `tracing_subscriber` layer that
  formats event fields into the message and pushes them into the buffer. The
  layer has its own `DEBUG` filter, independent of `RUST_LOG`, so the console
  can show debug detail while stderr keeps the operator's level; the API query
  filters at read time. `main` creates the buffer, installs the layer and
  passes the handle to `run` (and thus to `SharedRuntime` and `AppState`).
- Redaction is two layers: field names matching `token`, `password`, `pass`,
  `secret`, `authorization`, `cookie`, `jwt` are masked as `[redacted]`, and
  exact registered secret values (8+ chars: relay token/password, endpoint
  tokens and passwords, the JWT secret) are replaced wherever they appear.
  Secrets are registered at startup and after each config mutation. The
  existing rule that code never logs secrets stays the first line of defense.
- `GET /api/logs?level=&limit=` returns newest-first entries (default limit
  200, max 1000); `GET /api/logs/download?level=` serves them as a text
  attachment. The endpoint detail page gets a third tab, Logs, with a level
  filter, the list and a Download action (the UI-UX-SPEC places logs there).
- Active connections are a new table on the pools page: client, listener,
  target, pool, endpoint, up, down, duration, with an empty state and the
  shared loading/error states.

### 8. Listener editing and credential rotation

`crates/server/src/api/settings.rs` gains two routes, both through the config
store (atomic save, restart banner in the UI):

| Route | Body | Rules |
| --- | --- | --- |
| `PATCH /api/settings/proxy` | `bind`, `http`, `https`, `socks5`, `username`, `password`, `tls_cert`, `tls_key`, `connect_timeout_ms`, `max_connections` | All optional. `password` blank keeps it, non-blank is hashed with Argon2id. `tls_cert`/`tls_key`: absent keeps, empty string clears, value sets. `Config::validate` rejects an HTTPS listener without both, an empty listener set, a non-loopback bind without a password, and bad limits. |
| `PATCH /api/settings/web` | `bind`, `username`, `password`, `jwt_ttl_minutes` | `password` blank keeps it, non-blank is hashed. The JWT secret is never editable through the API. A bind change to non-loopback without a password is rejected by validation. |

The listeners page becomes a form (proxy and web sections) with write-only
password fields ("saved; blank keeps it"), TLS path fields, and the restart
banner after a successful save. Every saved edit, web credentials included,
applies after restart: the running auth state is fixed at startup, and the
current session stays valid until then. The UI states this the same way the
existing restart banner does. Making auth reloadable is not in M6.

### 9. Route test

`POST /api/endpoints/{id}/route-test` with `{ "host": "...", "port": 443 }`
(defaults `example.com:443` when omitted) opens one `WsTunnel` to the target
through that endpoint, reports `{ok, latency_ms, error}` and closes it. It
requires a tunnel-capable endpoint and never writes routing health or traffic
counters, like the existing manual tests. The server validates the target
syntactically and refuses loopback, private, link-local, CGNAT, ULA and
metadata literals plus local/metadata hostnames, mirroring the Worker's
literal checks; it does not resolve DNS itself, so the Worker's connect-time
public-only guard remains the enforcement for hostnames that resolve
privately. The server injects a `RouteTester` trait so
tests do not need a provider. The endpoint detail Overview tab renders the
control with a target field, busy state and result.

### 10. API summary added in M6

| Method and path | Purpose |
| --- | --- |
| `GET /api/connections` | Active connections |
| `GET /api/logs` | Redacted log entries, level and limit filters |
| `GET /api/logs/download` | The same as a text attachment |
| `POST /api/endpoints/{id}/route-test` | Tunnel to a target through one endpoint |
| `PATCH /api/settings/proxy` | Listener and proxy credential edits |
| `PATCH /api/settings/web` | Web listener and credential edits |

`GET /api/overview` is extended with `routes`. No response carries a secret.

### 11. Testing

- `core`: `TrafficCounters` aggregation and snapshot, `LogBuffer` ring
  behavior, limit, truncation and redaction.
- `proxy`: detection picks the right protocol and consumes no bytes (a
  following valid request still parses); SOCKS5 no-auth, user/pass, wrong
  password, rejected BIND/UDP, CONNECT through a pool with failover, and
  shutdown; HTTPS listener end to end with the existing test certificates
  written as PEM; bindings by listener id; byte counts exact against a local
  echo target; connection registry insert/remove/cap; `CountingIo` semantics.
- `server`: `/api/connections`, `/api/logs` and download with an injected
  buffer, route test with an injected `RouteTester`, settings PATCH validation,
  password hashing, write-only responses, saved config 0600, and a failed save
  leaving memory unchanged. Existing suites stay green.
- `ui`: `dx build --release`; unit tests for formatting and filters; the
  manual browser checklist in `docs/verification.md` gains the M6 rows and
  stays honest about what was run.
- Docs reconciled in the same change: SRS statuses, API-SPEC, UI-UX-SPEC,
  PLAN status line, README, OPERATIONS-RUNBOOK, HLD/LLD/TDD/DDD where behavior
  changed, and `docs/verification.md`.

## Decisions made here (builder may adjust)

These are my calls, marked so they can be checked while reading:

1. One bind with first-byte detection, as the human partner chose; TLS wins
   over SOCKS5 over HTTP when several flags are on.
2. SOCKS5 CONNECT only, reusing the proxy credential and RFC 1929; no BIND or
   UDP. Its tunnel copy is detached after the reply, so the listener permit is
   released like the HTTP CONNECT upgrade.
3. The connections table lives on the pools page; the logs tab lives in
   endpoint detail, per UI-UX-SPEC.
4. Counters move per attempt, so overall = pool subtotals + direct after
   writers quiesce. Endpoint totals are a separate cut shared across pools.
   Per-route byte totals update when a dispatch ends; the connections table
   (one row per dispatch) is the live byte view.
5. The log buffer is a tracing layer filtered at DEBUG independently of
   `RUST_LOG`; the API applies the level filter.
6. Capacities: 1000 log entries (4096-byte messages) and 4096 connection rows.
7. The route test takes an operator target with an `example.com:443` default,
   checks literal private/loopback targets locally only, and never writes
   health or traffic.
8. Settings edits are `PATCH` routes; passwords are write-only, TLS paths
   support keep/clear/set, the JWT secret is never editable, and every change
   (web credentials included) applies after restart.
9. Persisted daily totals, JSON logs, proxy-auth rate limiting, the legacy
   body deadline and the Cloudflare dialog stay out of M6 and keep their
   recorded status.
