# Low-Level Design

Status: code-level design through M6 as locally implemented; provider fetch
egress is disabled. Explicit deferrals and M7 remain open. Paths are relative
to the repository root.

## 1. proxy-pool-core

### 1.1 Config model (`crates/core/src/config.rs`)

`pub const SCHEMA_VERSION: u32 = 1;` All structs derive serde traits with
`#[serde(default, deny_unknown_fields)]`.
```rust
Config { schema, web, proxy, relay, endpoints, pools, bindings }         WebConfig { bind, username, password_hash, jwt_secret, jwt_ttl_minutes }
ProxyConfig { bind, http, https, socks5, username, password_hash, tls_cert, tls_key, connect_timeout_ms, max_connections }
RelayConfig { enabled, url, token, username, password, timeout_ms }
```
Defaults: web `127.0.0.1:8787` with user `admin`; proxy `127.0.0.1:3333`, HTTP on,
HTTPS and SOCKS5 off, user `proxy`, timeout 10000 ms, 512 connections; relay
disabled, timeout 10000 ms. `RelayConfig` has a manual `Debug` that redacts
token and password. `RelayConfig::validate` requires `timeout_ms >= 1000`, a
username when a password is set, and, when enabled, an `http`/`https`/`ws`/`wss`
URL with a host, no userinfo, query or fragment; errors never echo it.

### 1.2 Validation and persistence

`Config::validate` enforces `schema == SCHEMA_VERSION` (else
`UnsupportedSchema { found, expected }`), at least one listener, non-empty
proxy and web usernames, a password hash for any non-loopback bind (proxy and
web separately), cert plus key for HTTPS, `connect_timeout_ms >= 1000`,
`1 <= max_connections <= 1_000_000`, `1 <= jwt_ttl_minutes <= 10_080`, then
`RelayConfig::validate`.

`Config::load` reads the file, warns on Unix when group or other permission
bits are set (`mode & 0o077 != 0`), parses TOML and validates. `Config::save` creates the parent as 0700, writes
`<path>.tmp` as 0600 (forcing the mode on a pre-existing temp file), `sync_all`,
then renames. `Config::default_path` uses `XDG_CONFIG_HOME` then `HOME`,
appending `proxy-pool/config.toml`.

### 1.3 Auth primitives (`crates/core/src/auth.rs`)

```rust
pub struct BasicCredentials { pub user: String, pub password: String }
pub fn hash_password(password: &str) -> Result<String, Error>
pub fn verify_password(hash: &str, password: &str) -> Result<bool, Error>
pub fn parse_basic_auth(header: &str) -> Option<BasicCredentials>
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool
```
`hash_password` uses `Argon2::default()` (Argon2id) with a random salt and
returns the PHC string. `verify_password` returns `Ok(false)` for a well-formed
mismatch, `Err(PasswordHash)` for a malformed hash. `parse_basic_auth` accepts
`basic` case-insensitively, decodes standard base64 with a no-pad fallback,
requires UTF-8, splits at the first `:` (password may contain colons) and
rejects an empty user. `constant_time_eq` loops over the maximum length with
`get(i).unwrap_or(0)`, folds the length difference in, and never returns early.

### 1.4 Error surface (`crates/core/src/error.rs`)

`Error::{Io, Invalid(String), UnsupportedSchema{found, expected}, Toml,
TomlEncode, PasswordHash}`. `Invalid` text never contains secrets or a URL with
userinfo.

## 2. proxy-pool-proxy

### 2.1 Server lifecycle (`crates/proxy/src/server.rs`)

```rust
pub struct ProxyServer { listener: TcpListener, cfg: ProxyConfig, relay: RelayConfig, pools: Option<Arc<PoolRuntime>>, shared: SharedRuntime, addr: SocketAddr }
impl ProxyServer {
    pub fn bind_with_relay(cfg: ProxyConfig, relay: RelayConfig) -> std::io::Result<Self>;
    pub async fn serve(self, shutdown: impl Future<Output = ()> + Send) -> std::io::Result<()>;
}
```
`bind` delegates with a default relay config; `local_addr` reports the bound
address. `bind_with_relay` binds a standard listener, sets non-blocking,
records the address and converts to tokio. `serve` selects between `accept()`
and the pinned shutdown future.

### 2.2 Concurrency model

`ProxyState { cfg, relay, client: Client<HttpConnector, CountingBody<Incoming>>, semaphore: Arc<Semaphore>, shutdown: watch::Sender<bool>, pools, peer, listener: Listener, shared: SharedRuntime, negotiation_deadline: Option<tokio::time::Instant> }` is cloned per socket. The accept loop reserves an owned permit (`max_connections`) before accepting, then spawns a `tokio::JoinSet` client task. That task peeks without consuming the first byte: 0x16 selects HTTPS only when enabled, 0x05 selects SOCKS5 only when enabled, and all other bytes require HTTP enabled. Disabled protocols close without falling through. Detection and TLS or SOCKS5 negotiation share one `connect_timeout_ms` deadline and are cancelled by shutdown; they never run inline in the accept loop. HTTP and HTTPS use the same generic `http1::Builder::new().keep_alive(true).serve_connection(...).with_upgrades()` service with the selected listener id. SOCKS5 delegates to `socks5::serve`. The loop reaps completed tasks. On shutdown, `shutdown.send_replace(true)` retains the signal even for client tasks not yet subscribed; the JoinSet drains for `DRAIN_TIMEOUT` (5 s), then `abort_all()` and a final join. CONNECT tunnels remain detached `tokio::spawn` tasks observing the same watch; after HTTP upgrade or the SOCKS5 success reply and handoff they no longer hold a listener permit. Accepted sockets get TCP_NODELAY.

The private `tls::acceptor(cert, key)` loads the PEM chain and private key once
in `serve`, before accepting or starting health monitoring. It uses explicit
rustls ring and no ALPN. Read errors retain their I/O kind, parse/invalid-pair
errors use `InvalidData`, and diagnostics include only static text and file
paths, never the underlying parser error or file contents. Missing path options
return `InvalidInput` even for callers bypassing config validation. TLS-disabled
listeners do not read TLS files.

`ProxyServer::bind_with_shared(cfg, relay, pools, shared)` retains the supplied
runtime, including with no pools. `bind_with_options` reuses `PoolRuntime.shared`
when supplied, otherwise constructs a runtime from its proxy/relay inputs.
`bind` and `bind_with_relay` delegate to it; CLI passes its existing shared
runtime through `bind_with_shared` so the console observes the same counters.
With pools supplied, `bind_with_shared` checks identity of every SharedRuntime
Arc handle, including the private pool-counter map. Matching clones are allowed;
independent or partially mixed runtimes return `InvalidInput` before binding.
Neither supplied runtime is silently replaced.

### 2.3 Dispatch and authorization

`handle`: `authorize` first (407 on failure), then CONNECT to
`connect::handle_connect`, then a request URI with a scheme to
`fetch::handle`, else 400 `absolute-form request required`.

```rust
fn authorize(cfg: &ProxyConfig, req: &Request<Incoming>) -> Result<(), Response<ProxyBody>>
```
`authorize` returns `Ok` when `password_hash` is `None`; otherwise it parses
`Proxy-Authorization`, computes `user_ok = constant_time_eq(...)` and
`pass_ok = matches!(verify_password(...), Ok(true))` without short circuiting
(`user_ok & pass_ok`), and on failure returns 407 with `Proxy-Authenticate:
Basic realm="proxy-pool"`. `text_response`, `full_body` and `infallible` build
`ProxyBody = BoxBody<Bytes, hyper::Error>`.

### 2.4 Absolute-form fetch and forwarding

`fetch::handle` resolves the selected listener's binding. A bound pool accepts
validated, explicitly approved HTTPS targets only, with no direct fallback;
the production provider egress safety gate remains unchanged. Requests retain
the nonreplayable-body guard, pre-dispatch-only retries, endpoint/global attempt
caps, shared setup budget and admission-anchored response-body deadline.

One connection row is registered after target/method validation, before permit
waiting. It starts `connecting` without route metadata; the selected pool and
endpoint are filled at attempt start, and headers make it `active`. The same
row survives failover and response streaming. Registry overflow suppresses only
the row, not traffic accounting.

`CountingBody<B>` counts submitted request data frames and read response data
frames, including unknown-length bodies, never headers or trailers. It forwards
body hints without treating a zero size hint as completion. EOF, an authoritative
`is_end_stream`, or trailers finalize a complete download; a body error records
one download error, and early drop records one cancellation. Empty end-stream
bodies finish without a poll. `DeadlineBody` remains inside the response wrapper.
Request/response wrappers share a fetch-only `FetchAttempt` owner: it finalizes
per-attempt bytes to endpoint, pool/direct and overall, ends in-flight once and
releases the endpoint permit after both sides finish or drop, even when headers
arrive before upload completion. Send errors and cancelled setup retain submitted
bytes; pre-egress retries have none. Known request length is flagged per attempt.
Health probes do not enter this accounting path.

Legacy resolution delegates to `http_forward::handle`, which rejects schemes
other than `http`/`https` (400), strips hop-by-hop
headers, and awaits `state.client.request(req)` under `connect_timeout_ms`.
Responses stream back; an upstream error is 502, a timeout 504.
The same body wrappers and dispatch-row lifetime count legacy absolute-form
payload in direct/overall with no endpoint or pool. Its existing unbounded
response-body deadline and HTTP connector behavior are unchanged.
`strip_hop_by_hop` removes headers named by `Connection` plus
`Proxy-Authorization`, `Connection`, `TE`, `Trailer`, `Transfer-Encoding`,
`Upgrade`, `Proxy-Connection` and `Keep-Alive`.

### 2.5 CONNECT (`crates/proxy/src/connect.rs`)

```rust
pub trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}
pub fn parse_authority(authority: &str) -> Option<(String, u16)>
pub(crate) async fn open_upstream(state: &ProxyState, host: &str, port: u16) -> Result<OpenedUpstream, UpstreamFailure>
pub(crate) async fn handle_connect(req: Request<Incoming>, state: ProxyState) -> Response<ProxyBody>
```
`handle_connect` takes the authority from `uri().authority()` or the path and
parses it, then delegates routing and opening to `open_upstream`. Binding
resolution uses `state.listener.id()` for CONNECT and absolute-form fetch.
Setup uses `connect_timeout_ms`, or the smaller of it and
`relay.timeout_ms` when relaying. Relay: `WsTunnel::open` inside the timeout,
`TunnelError::Timeout` to 504, anything else to 502. Direct:
`TcpStream::connect`, error 502, timeout 504. One optional connection row is
registered before opening and retained across failover, upgrade and copying.
Its route is set after opening; it becomes active after upgrade. The detached
task awaits `hyper::upgrade::on(req)` with shutdown cancellation, wraps the
client stream in `TokioIo`, and selects between
`copy_bidirectional(&mut upstream, &mut client)` and `shutdown.changed()`,
logging byte counts on close. The HTTP side returns 200 immediately.
`OpenedUpstream` owns the boxed stream, optional endpoint permit and optional
`AttemptCounters`, and carries the selected pool/endpoint ids (none for legacy).
Its drop ends in-flight and releases the permit, including
on upgrade failure, disconnect or shutdown. A separate opening guard balances
begin/end on setup failure or cancellation. Each opened attempt updates endpoint,
pool/direct and overall counters once. `CountingIo` wraps only the opened
upstream during copying, counting reads as download and writes as upload,
without HTTP, SOCKS5, listener TLS or Worker handshake bytes. `TunnelAccounting` owns
the whole upstream and optional row; its drop adds the live payload totals
once before the upstream ends the attempt and the row is removed. It finalizes
on EOF, copy error, shutdown or task drop, using independent counters if the
registry is full. The typed route failures are `NoPool`, `NoTunnelEndpoint`, `Timeout`
and `Error`, mapped to the existing HTTP responses in API-SPEC section 1.3.
`parse_authority` accepts `host:port` and `[v6]:port`, rejecting unbracketed
colons, an empty host, whitespace or `/` in the host, and port 0 or non-numeric.

### 2.6 Proxy response mapping

| Condition | Status |
| --- | --- |
| Malformed CONNECT authority | 400 |
| Non-CONNECT without absolute-form | 400 |
| Unsupported forwarding scheme | 400 |
| Missing or wrong proxy credentials | 407 plus `Proxy-Authenticate` |
| Direct CONNECT failed | 502 |
| Relay error other than timeout (auth, version, target, handshake, WS) | 502 |
| Upstream HTTP request error | 502 |
| CONNECT setup timeout, relay timeout, forward timeout | 504 |
| Successful CONNECT | 200 |
| Forwarded HTTP | Upstream status, streamed body |

### 2.7 SOCKS5 (`crates/proxy/src/socks5.rs`)

`pub(crate) async fn serve(stream: TcpStream, state: ProxyState) -> io::Result<()>`
uses the detector's negotiation deadline for greeting, RFC 1929 auth and request
parsing. It requires offered method 2 when a password hash exists, otherwise
offered method 0; no compatible method receives [5,255] and close. Auth compares
username bytes in constant time and always runs Argon2id password verification,
off the async executor so negotiation timeout and shutdown stay responsive.
Invalid UTF-8 passwords fail even if verification of the substitute empty input
matches. Malformed/zero-length auth fields receive [1,1] and close.

Only CONNECT is accepted: command errors reply 7, unsupported ATYP replies 8,
and malformed/truncated requests reply 1 when writable. IPv4 and IPv6 use fixed
octet arrays; nonempty domain bytes must be ASCII alphanumeric, dot, hyphen or
underscore. Accepted domains retain case and trailing dots without local DNS
resolution on the Worker path. Port zero is rejected. No credentials or raw
frames enter diagnostics or registry targets.

After target validation, one optional registry guard starts in `connecting`.
`open_upstream` owns routing, retries and its separate setup budget, keyed by
`socks5`; cancellation drops its opening guard. The selected route is attached
when opened. Failure replies use zero bound IPv4 address/port with status 6 for
timeout and 1 for all other route failures. Reply writes have a bounded
`connect_timeout_ms` budget and observe shutdown. The listener permit remains
held through setup and reply. Only a successfully written reply hands the
entire `OpenedUpstream` and registry guard to `TunnelAccounting` in a detached,
shutdown-aware `copy_bidirectional` with an upstream `CountingIo`, preserving
half-close. The row becomes `active` and is
removed on task end. Registry capacity exhaustion never blocks the tunnel.
Live payload bytes and final traffic totals follow the same accounting and
drop ordering as HTTP/HTTPS CONNECT.

### 2.8 Shared observability

`SharedRuntime` shares health, endpoint stats, overall/direct/pool counters,
`ConnectionRegistry` and `LogBuffer` between proxy and `AppState`. Counter maps
retain used ids after removal and allocate dynamic ids on first use. Overview
reads synthesize zeros for configured idle ids without inserting runtime rows.
After writers quiesce, overall = direct + all pool subtotals. Endpoint rows
are an independent cut because an endpoint may belong to several pools;
snapshots are not atomic across rows or columns. Totals reset on restart.

`ConnectionRegistry` defaults to 4096 entries. Its unique RAII handle holds a
weak registry reference and shared directional counters. Registration overflow
returns no handle, increments a saturating dropped counter and logs once per
full episode; the dispatch and payload accounting still run. Snapshots list
connecting/active rows in id order; handle drop removes the row. `CountingIo`
adds successful upstream read growth to down and accepted writes to up, never
Pending, errors, protocol framing or bytes not accepted by that IO boundary.

## 3. proxy-pool-transport (`crates/transport/src/tunnel.rs`)

### 3.1 Constants and URL normalization

```rust
pub const PROTOCOL_VERSION: u32 = 1;
const MAX_HANDSHAKE_BYTES: usize = 4096;
const MAX_FRAME: usize = 64 * 1024;
pub fn tunnel_url(endpoint: &str) -> Result<Url, Error>
```
`tunnel_url` maps `http` to `ws`, `https` to `wss`, keeps `ws`/`wss`, rejects a
missing host, userinfo, query or fragment, and appends `/tunnel` when the path
is empty or `/`.

### 3.2 Opening a tunnel

```rust
pub struct WsTunnel;
impl WsTunnel { pub async fn open(cfg: &RelayConfig, host: &str, port: u16) -> Result<Tunnel, Error>; }
```
`open` builds the upgrade request and sets `x-relay-auth` for a token, else
`Proxy-Authorization: Basic` when a Basic field is set. The connect uses
`ws_config()` (64 KiB write buffer, 1 MiB max write buffer, 16 MiB max message
and frame) under `cfg.timeout_ms`, sends BINARY `{version, host, port, nonce}`
(hex nanosecond nonce), and waits for a TEXT reply under the same timeout.
`handshake` buffers BINARY frames up to 4096 bytes, ignores ping/pong/raw, and
fails on close or EOF. `parse_reply` maps `{ok:true}` to the tunnel, `version` to
`VersionMismatch`, `target` to `TargetRejected`, anything else to `Handshake`.

### 3.3 Tunnel adapter

```rust
pub struct Tunnel<S = MaybeTlsStream<TcpStream>> { inner: WebSocketStream<S>,
    read_buf: Vec<u8>, read_offset: usize, pending: VecDeque<Bytes>,
    write_buf: Vec<u8>, shutdown: bool }
```
`Tunnel` implements `AsyncRead` and `AsyncWrite` for any `S: AsyncRead +
AsyncWrite + Unpin`, so tests use a plain stream.

- `poll_read` returns the remainder of `read_buf` first (partial frame), then queued frames, then polls the WebSocket. BINARY fills `read_buf`; TEXT after the handshake is logged and ignored; ping/pong/frame are skipped; close or `None` is EOF; `ConnectionClosed`/`AlreadyClosed` are EOF; other errors become `io::Error`.
- `poll_write` returns 0 for empty input. If `write_buf` is non-empty from a previous `Pending` flush, it flushes and reports that frame's accepted length. Otherwise it takes at most `MAX_FRAME`, waits for `poll_ready`, sends one BINARY frame, records it in `write_buf`, and flushes. `Pending` leaves the buffer for the next call, so bytes are neither lost nor duplicated.
- `poll_flush` delegates to the WebSocket; `poll_shutdown` sends one Close frame (tracked by `shutdown`) and flushes.

### 3.4 Error surface (`crates/transport/src/error.rs`)

`Error::{InvalidUrl, WebSocket, Handshake(String), VersionMismatch{client,
worker}, TargetRejected(String), Timeout, Json, Io}`. Messages name the client
protocol version and fixed categories only: Worker-supplied detail and serde
parse text are never formatted, so no credential can reach stderr. Unknown
Worker codes are replaced by a fixed message, never echoed.

## 4. proxy-pool-cli

`main.rs` defines clap `Cli { command }` with `Command::{Init, Run, Check, Deploy}`, a
tracing subscriber with an independently filtered stderr layer (`RUST_LOG`,
default `info`) and a `DEBUG`-filtered `logging::BufferLayer`, and
`Error::{Message(String), Core(core::Error), Io(std::io::Error)}`, printed as
`proxy-pool: {error}` with exit code 1. `resolve_config_path` returns
`--config` or `Config::default_path()`.

`main` creates one `Arc<LogBuffer>` and passes it to `run::run(args, logs)`.
`serve_with_path(config, path, no_web, logs, shutdown)` constructs
`SharedRuntime::with_logs`, so CLI tracing, proxy routing and `AppState` share
the same buffer. Public `serve(config, no_web, shutdown)` retains its signature
and supplies a fresh buffer. Startup config secrets are registered before
operational events; `AppState` also registers supplied configs and the generated,
persisted JWT secret. `ConfigStore` optionally shares the buffer and registers
candidate secrets before validation/save diagnostics and before publishing the
persisted candidate under the config write lock. Failed candidates can leave
extra redaction values, but disk and memory still change only after a successful
atomic save; running listener/auth state still changes only on restart.

`FieldVisitor` collects event fields as `name=value`. Names containing `token`,
`password`, `pass`, `secret`, `authorization`, `cookie` or `jwt`, ignoring
ASCII case, are masked before invoking `Debug`/`Display`; this conservatively
covers conventional compound field names too. Level and target accompany the
message in `LogBuffer::push`, which masks exact registered values in both target
and message using original-input overlap unions before truncating/storing.
Registration also re-masks entries already retained. The set is bounded to 512
values / 256 KiB in least-recently-registered order; the current config's
values are pinned against eviction, and a value evicted at a cap is re-redacted
out of the ring before it is retired. The caps win if the active set alone
exceeds them, and a single value larger than the byte budget is not registered. The buffer filter is independent of stderr even at `RUST_LOG=off`
or `RUST_LOG=trace`. The buffer holds 1000 entries and caps each message at
4096 bytes on a UTF-8 boundary after masking. Log targets have no absolute byte
cap; the registered-secret set is bounded as above. Registration masks exact
values of at least eight bytes, not arbitrary future values. The standard stderr
formatter is not this redaction layer; dependency TRACE output is not promised
safe. JSON logging remains planned; the M6 API/UI below read this buffer.

- `init` (`--config`, `--force`): refuses an existing file without `--force`;
  generates 16-character alphanumeric proxy and web passwords and a 32-byte hex
  JWT secret, hashes both with Argon2id, saves, and prints each password once.
- `run` (`--config`, `--bind`): loads the config (NotFound suggests `init`),
  applies the bind override, validates, binds with the relay config, logs the
  address, and serves until Ctrl-C.
- `check` (`--config`): prints the path, enabled listener lines, `pool
  endpoints: 0`, both binds, and the relay as `<host>:<port> (tunnel)`,
  `<host> (tunnel)`, `disabled`, or `invalid url (tunnel)` (a defensive branch,
  unreachable through the CLI because config validation rejects the URL
  first); never credentials.

## 5. Cloudflare Worker (`workers/cloudflare-tunnel/src/index.js`)

### 5.1 Entry and auth

`fetch` routes non-`/tunnel` paths to the shared handler in `workers/fetch-relay/src/index.js`: `HEAD /health` returns 204, `/fetch` serves the fetch relay, and `GET /tunnel` with `Upgrade: websocket` is the tunnel (405 for another method, 426 without the upgrade; unknown paths are 404). `authorize` reads `MAGPIE_RELAY_TOKEN`, `MAGPIE_RELAY_USER` and `MAGPIE_RELAY_PASSWORD`, treating non-strings as empty; no configured credential is 403.
`x-relay-auth` is compared with `secretEquals`; Basic `Proxy-Authorization` is decoded with `atob`, split at the first colon, and both parts compared, with success requiring Basic to be configured. Failures are 401 with `x-relay-auth: required` or 407 with `Proxy-Authenticate: Basic realm="proxy-pool"`.
`secretEquals` hashes both values with SHA-256 and XOR-folds the fixed-length digests, which hides the secret length.

### 5.2 Handshake

After `WebSocketPair`, `server.accept()` and a 101 response, `readHandshake` is
a promise with a 5 s timer and `message`/`close`/`error` listeners that settle
once. `parseHandshake` requires a binary frame of at most 4096 bytes, a JSON
object, `version === 1`, a non-empty host without whitespace or `/`, and an
integer port in `1..=65535`. Errors are sent as TEXT JSON `{ok:false, error}`
with codes `version` (with detail), `handshake`, `target` or `connect`.

### 5.3 SSRF guard

`isPublicTarget` lowercases, strips one trailing dot, rejects `localhost`,
`*.localhost` and `*.internal`, parses literal IPv4 and IPv6, rejects numeric
hosts that are not dotted decimal (inet_aton forms like `127.1`, `0x7f.0.0.1`,
`2130706433`), and allows other names. Rejected IPv4: `0/8`, `10/8`, `127/8`,
`169.254/16`, `172.16/12`, `192.168/16`, `100.64/10`, `>= 224`. Rejected IPv6:
`::`, `::1`, `fc00::/7`, `fe80::/10`, `ff00::/8`, and IPv4-compatible, mapped,
translated and NAT64 forms embedding a rejected IPv4 address.

### 5.4 Piping and lifecycle

`openTarget` calls `connect({hostname, port})` (brackets stripped), awaits
`socket.opened`, sends `{ok:true}`, and runs a reader loop from
`socket.readable` to `server.send(value)`. WebSocket binary messages are queued
on a promise chain that awaits `writer.ready` before `writer.write(bytes)`,
preserving order with backpressure. One `shutdown` closure closes WebSocket,
socket and writer on close/error, reader end or write failure. TEXT messages
are ignored after the handshake.

## 6. Invariants

- Config is 0600 and atomically replaced; permissive files load with a warning. Secrets never appear in `Debug`, errors or `check` output.
- Handshake frames are at most 4096 bytes and time-bounded; writes are at most 64 KiB per frame.
- No whole body or tunnel is buffered: hyper streams bodies, the tunnel returns frame remainders, and `copy_bidirectional` streams both ways.
- The Worker requires a configured credential and checks the target before connecting.

## 7. M6 control plane and console

- `crates/server/src/api/observability.rs` mounts protected connections, logs
  and text-download routes. JSON logs are newest-first (default 200, limit
  clamped 1..=1000); download is oldest-first for all retained matching entries,
  escaping CR/LF. Level is a minimum severity. Production tracing captures
  DEBUG and above; a Trace query cannot recover uncaptured events.
- `api/settings.rs` applies optional proxy/web PATCH DTOs through the config
  store, validates and atomically saves before publishing. Blank passwords
  keep hashes; TLS paths support keep/clear/set. Responses contain safe saved
  timeout/TTL and presence flags, never passwords, hashes, JWT secret or TLS
  paths. Running auth/binds/TTL stay fixed until restart.
- `api/route_test.rs` uses an injected `RouteTester`; the real tester opens
  one endpoint tunnel with its whole setup timeout, sends no application
  payload and drops it. Disabled/dead tunnel endpoints are allowed manually.
  Strict target syntax and literal/local-name guards precede dialing; DNS is
  not resolved here and the Worker's rebinding limitation is unchanged. No
  routing health, traffic, latency, in-flight or registry state is mutated.
- All management routes reuse cookie-session and same-origin checks; bearer
  headers alone do not authenticate. Loopback-only open mode is unchanged.
- `crates/ui` uses independent manual traffic/connections refresh resources,
  endpoint diagnostic tabs and independent settings forms. Process-wide logs
  have a minimum-level select and same-origin cookie-authenticated download.
  Task 16 FIX1 puts secret-free save completion/restart notification at app
  root while original form updates remain scoped, so navigation cannot lose
  a confirmed save's restart notice or let an old result overwrite a remount.
  Browser/tab termination and ambiguous network commit are not covered by
  this in-memory notice. No hot auth, auto restart or refresh timer is added.
