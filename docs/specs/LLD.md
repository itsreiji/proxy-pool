# Low-Level Design

Status: code-level design of M1-M4 as implemented; provider fetch egress is
disabled. Planned items are M5-M7. Paths are relative to the repository root.

## 1. proxy-pool-core

### 1.1 Config model (`crates/core/src/config.rs`)

`pub const SCHEMA_VERSION: u32 = 1;` All structs derive serde traits with
`#[serde(default, deny_unknown_fields)]`.
```rust
Config { schema, web, proxy, relay }         WebConfig { bind, username, password_hash, jwt_secret, jwt_ttl_minutes }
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
`max_connections > 0`, then `RelayConfig::validate`.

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
pub struct ProxyServer { listener: TcpListener, cfg: ProxyConfig, relay: RelayConfig, addr: SocketAddr }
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

`ProxyState { cfg, relay, client: Client<HttpConnector, Incoming>, semaphore: Arc<Semaphore>, shutdown: watch::Sender<bool> }` is cloned per socket. Each connection is a `tokio::JoinSet` task that acquires an owned permit (`max_connections`) and serves `http1::Builder::new().keep_alive(true).serve_connection(...).with_upgrades()`. On shutdown the loop breaks, `shutdown.send(true)` fires, the JoinSet drains for `DRAIN_TIMEOUT` (5 s), then `abort_all()` and a final join. CONNECT tunnels are detached `tokio::spawn` tasks that observe the same watch; the drain covers connection tasks, not those tunnels. Accepted sockets get TCP_NODELAY.

### 2.3 Dispatch and authorization

`handle`: `authorize` first (407 on failure), then CONNECT to
`connect::handle_connect`, then a request URI with a scheme to
`http_forward::handle`, else 400 `absolute-form request required`.

```rust
fn authorize(cfg: &ProxyConfig, req: &Request<Incoming>) -> Result<(), Response<ProxyBody>>
```
`authorize` returns `Ok` when `password_hash` is `None`; otherwise it parses
`Proxy-Authorization`, computes `user_ok = constant_time_eq(...)` and
`pass_ok = matches!(verify_password(...), Ok(true))` without short circuiting
(`user_ok & pass_ok`), and on failure returns 407 with `Proxy-Authenticate:
Basic realm="proxy-pool"`. `text_response`, `full_body` and `infallible` build
`ProxyBody = BoxBody<Bytes, hyper::Error>`.

### 2.4 Absolute-form forwarding (`crates/proxy/src/http_forward.rs`)

`handle` rejects schemes other than `http`/`https` (400), strips hop-by-hop
headers, and awaits `state.client.request(req)` under `connect_timeout_ms`.
Responses stream back; an upstream error is 502, a timeout 504.
`strip_hop_by_hop` removes headers named by `Connection` plus
`Proxy-Authorization`, `Connection`, `TE`, `Trailer`, `Transfer-Encoding`,
`Upgrade`, `Proxy-Connection` and `Keep-Alive`.

### 2.5 CONNECT (`crates/proxy/src/connect.rs`)

```rust
pub trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}
pub fn parse_authority(authority: &str) -> Option<(String, u16)>
pub(crate) async fn handle_connect(req: Request<Incoming>, state: ProxyState) -> Response<ProxyBody>
```
`handle_connect` takes the authority from `uri().authority()` or the path and
parses it. Setup uses `connect_timeout_ms`, or the smaller of it and
`relay.timeout_ms` when relaying. Relay: `WsTunnel::open` inside the timeout,
`TunnelError::Timeout` to 504, anything else to 502. Direct:
`TcpStream::connect`, error 502, timeout 504. It spawns a task that awaits
`hyper::upgrade::on(req)`, wraps the stream in `TokioIo`, and selects between
`copy_bidirectional(&mut upstream, &mut client)` and `shutdown.changed()`,
logging byte counts on close. The HTTP side returns 200 immediately.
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
worker}, TargetRejected(String), Timeout, Json, Io}`. Messages name hosts,
versions and worker codes only, never credentials.

## 4. proxy-pool-cli

`main.rs` defines clap `Cli { command }` with `Command::{Init, Run, Check}`, a
tracing subscriber with `EnvFilter` from `RUST_LOG` (default `info`), and
`Error::{Message(String), Core(core::Error), Io(std::io::Error)}`, printed as
`proxy-pool: {error}` with exit code 1. `resolve_config_path` returns
`--config` or `Config::default_path()`.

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
