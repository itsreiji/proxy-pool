# proxy-pool Foundation (M1) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ship the foundation of `proxy-pool`: one Rust binary that loads an authenticated config, listens as an HTTP proxy on `127.0.0.1`, and serves both absolute-form requests and `CONNECT` tunnels, with `init`, `run` and `check` commands.

**Architecture:** A Cargo workspace with three crates. `core` owns config and auth (pure logic plus file I/O). `proxy` owns the tokio/hyper listeners. `cli` is the `proxy-pool` binary that wires them together. M1 forwards directly; the relay pool, the Cloudflare/Vercel transports and the web UI arrive in later plans.

**Tech Stack:** Rust 2024 (rustc 1.100.1 in this environment), tokio 1.54, hyper 1.13, hyper-util 0.1.21, http-body-util 0.1.5, serde 1.0.229, toml 1.2.3, clap 4.6.10, argon2 0.6.0, base64 0.23.1, thiserror 2.0.21, tracing 0.1.44, tracing-subscriber 0.3.23, rand 0.10.4, tempfile 3.27.0 (dev).

**Spec:** `docs/PLAN.md` (sections 4, 7, 9, 10, 12). This plan covers milestone M1 only; M2 to M7 get their own plans under `docs/superpowers/plans/`.

## Global Constraints

- Edition 2024, `rust-version = "1.85"`, workspace resolver 3, workspace at the repo root.
- No `unsafe` code.
- Secrets never appear in logs, error messages or `Debug` output. Config types holding secrets use `#[serde(skip_serializing)]` where the spec says write-only, and no test prints a secret.
- The config file is written with mode 0600, atomically (temp file in the same directory, `sync_all`, rename).
- A listener bound to a non-loopback address must refuse to start without credentials (`Config::validate`).
- Every task ends green: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.
- Tests bind `127.0.0.1:0`, never a fixed port.
- Default config path: `$XDG_CONFIG_HOME/proxy-pool/config.toml`, else `~/.config/proxy-pool/config.toml`.

## Review Focus

Five failure modes the spec implies but does not spell out. Each line is pinned by a test in the named task.

1. CONNECT authority parsing: IPv6 literals `[::1]:443`, a missing port, an empty host and `host:0` are accepted or rejected deliberately, never by accident. Test in Task 6.
2. Proxy auth edges: missing header, wrong scheme, invalid base64, and a password containing `:`. Tests in Tasks 4 and 7.
3. Config on disk: a 0644 file still loads (with a warning), invalid TOML, an unknown schema number, and a public bind without credentials. Tests in Tasks 2 and 3.
4. Streaming and leaks: large or unknown-length bodies are not buffered, and a client that disconnects mid-tunnel closes the upstream socket. Tests in Tasks 5 and 6.
5. Lifecycle: port already in use, keep-alive reuse of one connection, and shutdown with an active tunnel (drain, then abort). Tests in Tasks 5, 6 and 8.

---

### Task 1: Workspace and crate skeletons

**Files:**
- Create: `Cargo.toml`
- Create: `crates/core/Cargo.toml`, `crates/core/src/lib.rs`
- Create: `crates/proxy/Cargo.toml`, `crates/proxy/src/lib.rs`
- Create: `crates/cli/Cargo.toml`, `crates/cli/src/main.rs`
- Create: `.gitignore`, `LICENSE-MIT`, `LICENSE-APACHE`
- Create: `.github/workflows/ci.yml`

**Interfaces:**
- Produces: workspace members `proxy-pool-core`, `proxy-pool-proxy`, `proxy-pool-cli`; the `proxy-pool` binary name; shared workspace dependencies every later task uses.

- [ ] **Step 1: Write the workspace manifest** `Cargo.toml`:

```toml
[workspace]
resolver = "3"
members = ["crates/core", "crates/proxy", "crates/cli"]

[workspace.package]
edition = "2024"
rust-version = "1.85"
license = "MIT OR Apache-2.0"
repository = "https://github.com/itsreiji/proxy-pool"

[workspace.dependencies]
proxy-pool-core = { path = "crates/core" }
proxy-pool-proxy = { path = "crates/proxy" }
tokio = { version = "1.54", features = ["full"] }
hyper = { version = "1.13", features = ["http1", "server", "client"] }
hyper-util = { version = "0.1.21", features = ["tokio", "client-legacy", "http1"] }
http-body-util = "0.1.5"
serde = { version = "1.0.229", features = ["derive"] }
toml = "1.2"
clap = { version = "4.6", features = ["derive"] }
argon2 = "0.6"
base64 = "0.23"
thiserror = "2.0"
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter"] }
rand = "0.10"
tempfile = "3.27"

[profile.release]
lto = "thin"
strip = true
```

- [ ] **Step 2: Write the three crate manifests**

`crates/core/Cargo.toml`:

```toml
[package]
name = "proxy-pool-core"
version = "0.1.0"
edition.workspace = true
rust-version.workspace = true
license.workspace = true
repository.workspace = true

[dependencies]
serde.workspace = true
toml.workspace = true
argon2.workspace = true
base64.workspace = true
thiserror.workspace = true
tracing.workspace = true

[dev-dependencies]
tempfile.workspace = true
```

`crates/proxy/Cargo.toml`:

```toml
[package]
name = "proxy-pool-proxy"
version = "0.1.0"
edition.workspace = true
rust-version.workspace = true
license.workspace = true
repository.workspace = true

[dependencies]
proxy-pool-core.workspace = true
tokio.workspace = true
hyper.workspace = true
hyper-util.workspace = true
http-body-util.workspace = true
thiserror.workspace = true
tracing.workspace = true
```

`crates/cli/Cargo.toml`:

```toml
[package]
name = "proxy-pool-cli"
version = "0.1.0"
edition.workspace = true
rust-version.workspace = true
license.workspace = true
repository.workspace = true

[[bin]]
name = "proxy-pool"
path = "src/main.rs"

[dependencies]
proxy-pool-core.workspace = true
proxy-pool-proxy.workspace = true
tokio.workspace = true
clap.workspace = true
tracing.workspace = true
tracing-subscriber.workspace = true
thiserror.workspace = true
```

- [ ] **Step 3: Write skeletons** so the workspace builds: `crates/core/src/lib.rs` with `pub mod auth; pub mod config; pub mod error;` and empty `auth.rs`, `config.rs`, `error.rs` files; `crates/proxy/src/lib.rs` empty; `crates/cli/src/main.rs` with `fn main() {}`.

- [ ] **Step 4: Build**

Run: `cargo build`
Expected: compiles with no errors (warnings allowed until later tasks add code).

- [ ] **Step 5: Ignore build output**

`.gitignore`:

```
/target
```

- [ ] **Step 6: Add licenses**

Create `LICENSE-MIT` and `LICENSE-APACHE` with the standard MIT and Apache-2.0 texts (fetch from `https://opensource.org/licenses/MIT` and `https://www.apache.org/licenses/LICENSE-2.0` if needed).

- [ ] **Step 7: Add CI** `.github/workflows/ci.yml`:

```yaml
name: CI
on: [push, pull_request]
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
        with:
          components: rustfmt, clippy
      - run: cargo fmt --check
      - run: cargo clippy --all-targets -- -D warnings
      - run: cargo test
```

- [ ] **Step 8: Commit**

```bash
git add Cargo.toml crates .gitignore LICENSE-MIT LICENSE-APACHE .github
git commit -m "chore: scaffold cargo workspace with core, proxy and cli crates"
```

---

### Task 2: Config model, defaults and validation

**Files:**
- Create: `crates/core/src/config.rs`
- Create: `crates/core/src/error.rs`
- Modify: `crates/core/src/lib.rs` (already declares the modules)

**Interfaces:**
- Consumes: nothing.
- Produces: `SCHEMA_VERSION: u32`, `Config`, `WebConfig`, `ProxyConfig`, `Config::validate(&self) -> Result<(), Error>`, and the `Error` enum. Later tasks construct `ProxyConfig` in tests and read its fields (`bind`, `password_hash`, `connect_timeout_ms`, `max_connections`).

- [ ] **Step 1: Write the failing tests** in `crates/core/src/config.rs` (`#[cfg(test)] mod tests`):

```rust
#[test]
fn default_config_is_valid() {
    assert!(Config::default().validate().is_ok());
}

#[test]
fn public_proxy_bind_requires_credentials() {
    let mut cfg = Config::default();
    cfg.proxy.bind = "0.0.0.0:3333".parse().unwrap();
    assert!(matches!(cfg.validate(), Err(Error::Invalid(_))));
    cfg.proxy.password_hash = Some("$argon2id$fake".into());
    assert!(cfg.validate().is_ok());
}

#[test]
fn https_listener_requires_cert_and_key() {
    let mut cfg = Config::default();
    cfg.proxy.https = true;
    assert!(matches!(cfg.validate(), Err(Error::Invalid(_))));
    cfg.proxy.tls_cert = Some("/tmp/cert.pem".into());
    cfg.proxy.tls_key = Some("/tmp/key.pem".into());
    assert!(cfg.validate().is_ok());
}

#[test]
fn at_least_one_listener_must_be_enabled() {
    let mut cfg = Config::default();
    cfg.proxy.http = false;
    cfg.proxy.socks5 = false;
    assert!(matches!(cfg.validate(), Err(Error::Invalid(_))));
}

#[test]
fn unknown_schema_is_rejected() {
    let mut cfg = Config::default();
    cfg.schema = 99;
    assert!(matches!(cfg.validate(), Err(Error::UnsupportedSchema { found: 99, expected: 1 })));
}

#[test]
fn toml_roundtrip_preserves_config() {
    let cfg = Config::default();
    let text = toml::to_string_pretty(&cfg).unwrap();
    let back: Config = toml::from_str(&text).unwrap();
    assert_eq!(cfg, back);
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p proxy-pool-core config`
Expected: FAIL to compile, `Config` is not defined.

- [ ] **Step 3: Implement the error type** in `crates/core/src/error.rs`:

```rust
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid config: {0}")]
    Invalid(String),
    #[error("config schema {found} is not supported (expected {expected})")]
    UnsupportedSchema { found: u32, expected: u32 },
    #[error("failed to parse config: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("failed to encode config: {0}")]
    TomlEncode(#[from] toml::ser::Error),
    #[error("password hashing failed")]
    PasswordHash,
}
```

- [ ] **Step 4: Implement the config types** in `crates/core/src/config.rs`:

```rust
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub schema: u32,
    pub web: WebConfig,
    pub proxy: ProxyConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebConfig {
    pub bind: SocketAddr,
    pub username: String,
    /// Argon2id hash. `None` means no web login (loopback only).
    pub password_hash: Option<String>,
    /// Generated on first run or by `init`. Never printed by the API.
    pub jwt_secret: Option<String>,
    pub jwt_ttl_minutes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyConfig {
    pub bind: SocketAddr,
    pub http: bool,
    pub https: bool,
    pub socks5: bool,
    pub username: String,
    /// Argon2id hash. `None` means no proxy auth (loopback only).
    pub password_hash: Option<String>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub connect_timeout_ms: u64,
    pub max_connections: usize,
}
```

Defaults: `schema = SCHEMA_VERSION`; web `127.0.0.1:8787`, user `admin`, no hash, no secret, 720 minutes; proxy `127.0.0.1:3333`, `http = true`, `https = false`, `socks5 = false`, user `proxy`, no hash, 10000 ms connect timeout, 512 max connections.

`validate` rejects, each as `Error::Invalid` with a specific message: schema mismatch (`Error::UnsupportedSchema`); no listener enabled; empty `proxy.username` or `web.username`; non-loopback `proxy.bind` or `web.bind` without `password_hash`; `https = true` without both `tls_cert` and `tls_key`; `connect_timeout_ms < 1000`; `max_connections == 0`.

- [ ] **Step 5: Run the tests to verify they pass**

Run: `cargo test -p proxy-pool-core`
Expected: all pass.

- [ ] **Step 6: Format, lint, commit**

```bash
cargo fmt
cargo clippy --all-targets -- -D warnings
git add crates/core
git commit -m "feat(core): config model with defaults and validation"
```

---

### Task 3: Config load and atomic 0600 save

**Files:**
- Modify: `crates/core/src/config.rs`
- Create: `crates/core/tests/config_file.rs`

**Interfaces:**
- Consumes: `Config`, `Error` from Task 2.
- Produces:
  - `Config::load(path: &Path) -> Result<Config, Error>`
  - `Config::save(&self, path: &Path) -> Result<(), Error>`
  - `Config::default_path() -> Result<PathBuf, Error>`
  - `config_path_from(xdg: Option<&Path>, home: Option<&Path>) -> Option<PathBuf>` (pure, testable)

- [ ] **Step 1: Write the failing tests** in `crates/core/tests/config_file.rs`:

```rust
#[test]
fn save_then_load_roundtrips() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let cfg = Config::default();
    cfg.save(&path).unwrap();
    assert_eq!(Config::load(&path).unwrap(), cfg);
}

#[cfg(unix)]
#[test]
fn saved_config_is_0600() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    Config::default().save(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn invalid_toml_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "schema = [").unwrap();
    assert!(matches!(Config::load(&path), Err(Error::Toml(_))));
}

#[test]
fn missing_file_is_io_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(Config::load(&dir.path().join("nope.toml")), Err(Error::Io(_))));
}

#[test]
fn xdg_wins_over_home() {
    let p = config_path_from(Some(Path::new("/xdg")), Some(Path::new("/home/u"))).unwrap();
    assert_eq!(p, PathBuf::from("/xdg/proxy-pool/config.toml"));
    let p = config_path_from(None, Some(Path::new("/home/u"))).unwrap();
    assert_eq!(p, PathBuf::from("/home/u/.config/proxy-pool/config.toml"));
    assert!(config_path_from(None, None).is_none());
}
```

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test -p proxy-pool-core --test config_file`
Expected: FAIL to compile (methods missing).

- [ ] **Step 3: Implement**

- `load`: `fs::read_to_string` (I/O error passes through), `toml::from_str`, `validate`. If the file is readable and, on unix, `mode & 0o077 != 0`, `tracing::warn!` once with the path and the mode (never the contents).
- `save`: create the parent directory with `create_dir_all` (unix: mode 0700 via `DirBuilderExt`), serialize with `toml::to_string_pretty`, open `<path>.tmp` with `OpenOptions` + `mode(0o600)` + `truncate(true)`, write, `sync_all`, `fs::rename` over the target. Permission bits are set through `#[cfg(unix)]` helpers so the crate stays portable.
- `default_path`: `config_path_from(env::var_os("XDG_CONFIG_HOME"), env::var_os("HOME"))`, error `Error::Invalid` when both are unset.
- `config_path_from`: `xdg.map(|d| d.join("proxy-pool/config.toml"))` or `home.map(|h| h.join(".config/proxy-pool/config.toml"))`.

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test -p proxy-pool-core`
Expected: all pass.

- [ ] **Step 5: Commit**

```bash
cargo fmt && cargo clippy --all-targets -- -D warnings
git add crates/core
git commit -m "feat(core): atomic 0600 config load and save"
```

---

### Task 4: Password hashing and proxy authorization parsing

**Files:**
- Create: `crates/core/src/auth.rs`
- Modify: `crates/core/src/lib.rs`

**Interfaces:**
- Consumes: `Error` from Task 2.
- Produces:
  - `hash_password(password: &str) -> Result<String, Error>`
  - `verify_password(hash: &str, password: &str) -> Result<bool, Error>`
  - `parse_basic_auth(header: &str) -> Option<BasicCredentials>` where `BasicCredentials { user: String, password: String }`
  - `constant_time_eq(a: &[u8], b: &[u8]) -> bool`

- [ ] **Step 1: Write the failing tests** (inline `#[cfg(test)] mod tests` in `auth.rs`):

```rust
#[test]
fn hash_then_verify() {
    let h = hash_password("s3cret").unwrap();
    assert!(verify_password(&h, "s3cret").unwrap());
    assert!(!verify_password(&h, "wrong").unwrap());
}

#[test]
fn malformed_hash_is_an_error() {
    assert!(matches!(verify_password("not-a-hash", "x"), Err(Error::PasswordHash)));
}

#[test]
fn basic_auth_parses_password_with_colon() {
    let h = format!("Basic {}", STANDARD.encode("user:pa:ss"));
    assert_eq!(parse_basic_auth(&h), Some(BasicCredentials { user: "user".into(), password: "pa:ss".into() }));
}

#[test]
fn basic_auth_rejects_bad_headers() {
    assert_eq!(parse_basic_auth("Bearer abc"), None);
    assert_eq!(parse_basic_auth("Basic !!!"), None);
    assert_eq!(parse_basic_auth(&format!("Basic {}", STANDARD.encode("nocolon"))), None);
    assert_eq!(parse_basic_auth(&format!("Basic {}", STANDARD.encode(":empty-user"))), None);
}

#[test]
fn constant_time_compare() {
    assert!(constant_time_eq(b"abc", b"abc"));
    assert!(!constant_time_eq(b"abc", b"abd"));
    assert!(!constant_time_eq(b"abc", b"ab"));
}
```

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test -p proxy-pool-core auth`
Expected: FAIL to compile.

- [ ] **Step 3: Implement**

- `hash_password`: `Argon2::default()` (Argon2id) with `SaltString::generate(&mut OsRng)` and `hash_password` from `argon2::PasswordHasher`; map any error to `Error::PasswordHash`.
- `verify_password`: `PasswordHash::new(hash)` error maps to `Error::PasswordHash`; `Argon2::default().verify_password(...)` returns `Ok(true)` on match, `Ok(false)` on mismatch, and `Error::PasswordHash` for a malformed hash.
- `parse_basic_auth`: scheme is case-insensitive `basic`, one space, then base64 (STANDARD, tolerate missing padding by trying STANDARD then STANDARD_NO_PAD); decode to UTF-8 or `None`; split at the first `:`; `None` for an empty user.
- `constant_time_eq`: XOR every byte over the longer length, seed with the length difference, fold to one bool. Never short-circuit.

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test -p proxy-pool-core`
Expected: all pass.

- [ ] **Step 5: Commit**

```bash
cargo fmt && cargo clippy --all-targets -- -D warnings
git add crates/core
git commit -m "feat(core): argon2id hashing and proxy basic auth parsing"
```

---

### Task 5: HTTP proxy, absolute-form forwarding

**Files:**
- Create: `crates/proxy/src/server.rs`
- Create: `crates/proxy/src/http_forward.rs`
- Modify: `crates/proxy/src/lib.rs`
- Create: `crates/proxy/tests/common/mod.rs`
- Create: `crates/proxy/tests/forward.rs`

**Interfaces:**
- Consumes: `ProxyConfig` from `proxy-pool-core`.
- Produces:
  - `ProxyServer::bind(cfg: ProxyConfig) -> std::io::Result<ProxyServer>`
  - `ProxyServer::local_addr(&self) -> SocketAddr`
  - `ProxyServer::serve(self, shutdown: impl Future<Output = ()> + Send) -> std::io::Result<()>`
  - `ProxyState` (crate-private): `{ cfg: ProxyConfig, client: Client<HttpConnector, Incoming>, semaphore: Arc<Semaphore>, shutdown: watch::Sender<bool> }`

- [ ] **Step 1: Write the failing tests**

`tests/common/mod.rs`: helpers `start_proxy(cfg) -> (SocketAddr, JoinHandle)` (bind on port 0, serve with a pending shutdown, return the address) and `start_upstream() -> (SocketAddr, JoinHandle)` (a hyper server answering `GET /hello` with `hello`, `POST /echo` with the request body, and everything else with 404).

`tests/forward.rs`:

```rust
#[tokio::test]
async fn forwards_absolute_form_get() {
    // GET http://<upstream>/hello through the proxy -> 200 "hello"
}

#[tokio::test]
async fn forwards_post_body() {
    // POST http://<upstream>/echo with body "ping" -> 200 "ping"
}

#[tokio::test]
async fn unreachable_upstream_is_502() {
    // GET http://127.0.0.1:<closed-port>/ -> 502
}

#[tokio::test]
async fn origin_form_is_rejected() {
    // GET /hello with Host header -> 400
}

#[tokio::test]
async fn keep_alive_reuses_one_connection() {
    // two sequential GET requests on the same client connection, both 200
}
```

Write the proxy client in tests with a raw `TcpStream` and hand-written HTTP/1.1 requests, so the test does not depend on the proxy's own hyper version: `GET http://{addr}/hello HTTP/1.1\r\nHost: {addr}\r\n\r\n`, read until the response completes (Content-Length).

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test -p proxy-pool-proxy`
Expected: FAIL to compile.

- [ ] **Step 3: Implement `server.rs`**

- `bind`: `TcpListener::bind(cfg.bind)`; store the config.
- `serve`: `tokio::pin!` the shutdown future. Loop with `tokio::select!` over `listener.accept()` and `&mut shutdown`. For each accepted `(stream, peer)`: `stream.set_nodelay(true)`; spawn into a `JoinSet` a task that acquires a semaphore permit (`max_connections`), builds `http1::Builder::new().keep_alive(true).serve_connection(TokioIo::new(stream), service_fn(move |req| handle(req, state.clone()))).with_upgrades()` and awaits it; log errors at debug.
- On shutdown: `state.shutdown.send(true)`; stop accepting; wait for the JoinSet with `tokio::time::timeout(Duration::from_secs(5), ...)` and `abort_all()` on expiry.
- `handle` dispatches: `CONNECT` (method) goes to Task 6's `connect::handle_connect`; absolute-form URIs (`uri.scheme().is_some()`) go to `http_forward::handle`; anything else gets `400` with the body `absolute-form request required (configure this as an HTTP proxy)\n`.

- [ ] **Step 4: Implement `http_forward.rs`**

- Reject non-`http`/`https` schemes with 400.
- Clone the request and strip: `Proxy-Authorization`, `Proxy-Connection`, `Connection` and every header it names, `Keep-Alive`, `TE`, `Trailer`, `Transfer-Encoding`, `Upgrade`.
- Send with the shared `Client<HttpConnector, Incoming>`; a connect error maps to `502 Bad Gateway`, a timeout to `504 Gateway Timeout`.
- Return the upstream response unchanged (body `Incoming` streams through; nothing is collected).

- [ ] **Step 5: Run to verify they pass**

Run: `cargo test -p proxy-pool-proxy`
Expected: all pass.

- [ ] **Step 6: Commit**

```bash
cargo fmt && cargo clippy --all-targets -- -D warnings
git add crates/proxy
git commit -m "feat(proxy): http proxy with absolute-form forwarding"
```

---

### Task 6: CONNECT tunnel

**Files:**
- Create: `crates/proxy/src/connect.rs`
- Modify: `crates/proxy/src/server.rs`, `crates/proxy/src/lib.rs`
- Create: `crates/proxy/tests/connect.rs`

**Interfaces:**
- Consumes: `ProxyState` and `ProxyServer` from Task 5.
- Produces: `pub fn parse_authority(authority: &str) -> Option<(String, u16)>` (unit-tested directly) and the internal `handle_connect(req, state) -> Response<BoxBody>`.

- [ ] **Step 1: Write the failing tests**

Unit tests for `parse_authority`: `"example.com:443"` -> `("example.com", 443)`; `"[::1]:8080"` -> `("::1", 8080)`; `"[2001:db8::1]:443"`; `"example.com"` -> `None`; `"example.com:0"` -> `None`; `":443"` -> `None`; `"[::1]"` -> `None`; `"exa mple.com:80"` -> `None`.

Integration tests in `tests/connect.rs`, all with an in-process TCP echo upstream:

```rust
#[tokio::test]
async fn tunnels_bytes_both_ways() { /* CONNECT 127.0.0.1:<echo>, send "ping", expect "ping" */ }

#[tokio::test]
async fn refused_upstream_is_502() { /* CONNECT to a closed port */ }

#[tokio::test]
async fn malformed_authority_is_400() { /* CONNECT noport HTTP/1.1 */ }

#[tokio::test]
async fn ipv6_literal_target_works() { /* bind [::1]:0 echo, CONNECT [::1]:port */ }

#[tokio::test]
async fn client_disconnect_closes_upstream() {
    // echo server signals EOF; client drops the socket; assert the signal
    // arrives within 2s (proves the upstream socket is not leaked)
}
```

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test -p proxy-pool-proxy connect`
Expected: FAIL to compile.

- [ ] **Step 3: Implement `connect.rs`**

1. Authority: `req.uri().authority().map(|a| a.as_str())`, falling back to `req.uri().path()` (hyper may parse the CONNECT target as authority-form).
2. `parse_authority` rules: split on the last `:` outside brackets; IPv6 must be bracketed; host non-empty and without whitespace/`/`; port parses to `1..=65535`.
3. Connect: `tokio::time::timeout(cfg.connect_timeout_ms, TcpStream::connect((host.as_str(), port)))`. Timeout -> 504, refused or DNS error -> 502.
4. Before returning, `let on_upgrade = hyper::upgrade::on(req);` then spawn a task that awaits `on_upgrade`, wraps it in `TokioIo`, and runs `tokio::select!` between `copy_bidirectional(&mut upstream, &mut client)` and `state.shutdown.subscribe().changed()`. Log the copied byte counts at debug.
5. Return `200` with `http_body_util::Empty::<hyper::body::Bytes>::new()`.
6. Errors: malformed authority -> 400; method not CONNECT is never routed here.

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test -p proxy-pool-proxy`
Expected: all pass.

- [ ] **Step 5: Commit**

```bash
cargo fmt && cargo clippy --all-targets -- -D warnings
git add crates/proxy
git commit -m "feat(proxy): CONNECT tunnel with shutdown-aware draining"
```

---

### Task 7: Proxy authentication enforcement

**Files:**
- Modify: `crates/proxy/src/server.rs`
- Create: `crates/proxy/tests/auth.rs`

**Interfaces:**
- Consumes: `parse_basic_auth`, `verify_password` from Task 4; `ProxyServer` from Task 5.
- Produces: `fn authorize(cfg: &ProxyConfig, req: &Request<Incoming>) -> Result<(), Response<...>>` (crate-private), called before any routing.

- [ ] **Step 1: Write the failing tests** in `tests/auth.rs`, each starting the proxy with `password_hash = Some(hash_password("secret"))`:

```rust
#[tokio::test]
async fn connect_without_credentials_is_407_with_challenge() { /* CONNECT, expect 407 and Proxy-Authenticate: Basic realm="proxy-pool" */ }

#[tokio::test]
async fn wrong_password_is_407() { /* CONNECT with Basic user:wrong */ }

#[tokio::test]
async fn correct_credentials_tunnel() { /* CONNECT with Basic user:secret, echo works */ }

#[tokio::test]
async fn absolute_form_without_credentials_is_407() { /* GET http://.../hello */ }

#[tokio::test]
async fn password_with_colon_authenticates() { /* hash of "pa:ss", header Basic base64("user:pa:ss") */ }
```

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test -p proxy-pool-proxy auth`
Expected: FAIL (requests succeed today instead of 407).

- [ ] **Step 3: Implement**

In `handle`, before routing: when `cfg.password_hash` is `Some(hash)`, parse `Proxy-Authorization` with `parse_basic_auth`; require `user == cfg.username` (constant-time compare) and `verify_password(hash, password) == Ok(true)`. Anything else returns `407 Proxy Authentication Required` with `Proxy-Authenticate: Basic realm="proxy-pool"` and an empty body. No detail about which part failed. When the hash is `None`, continue (validation already guarantees a loopback bind).

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test -p proxy-pool-proxy`
Expected: all pass.

- [ ] **Step 5: Commit**

```bash
cargo fmt && cargo clippy --all-targets -- -D warnings
git add crates/proxy
git commit -m "feat(proxy): enforce proxy basic auth with 407 challenge"
```

---

### Task 8: CLI init, run, check

**Files:**
- Create: `crates/cli/src/init.rs`, `crates/cli/src/run.rs`, `crates/cli/src/check.rs`
- Modify: `crates/cli/src/main.rs`
- Create: `crates/cli/tests/cli.rs`

**Interfaces:**
- Consumes: `Config`, `hash_password`, `ProxyServer`.
- Produces: the `proxy-pool` commands `init [--config <path>] [--force]`, `run [--config <path>] [--bind <addr>]`, `check [--config <path>]`.

- [ ] **Step 1: Write the failing tests** in `tests/cli.rs` using `std::process::Command::new(env!("CARGO_BIN_EXE_proxy-pool"))`:

```rust
#[test]
fn init_writes_0600_config_and_refuses_overwrite() {
    // init --config <tmp>/config.toml -> success, file exists, mode 0600
    // second init -> failure (non-zero exit)
    // init --force -> success
}

#[test]
fn check_accepts_generated_config() {
    // init, then check --config ... -> exit 0, stdout contains "config OK"
}

#[test]
fn check_rejects_broken_config() {
    // write "schema = [" -> exit 1, stderr mentions the path or error
}

#[test]
fn run_without_config_fails_clearly() {
    // run --config <missing> -> exit 1 before binding, stderr mentions "proxy-pool init"
}
```

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test -p proxy-pool-cli`
Expected: FAIL (no subcommands yet).

- [ ] **Step 3: Implement `main.rs`**

```rust
#[derive(clap::Parser)]
#[command(name = "proxy-pool", version, about = "Local proxy with a pool of Cloudflare/Vercel relays")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
enum Command {
    Init(init::Args),
    Run(run::Args),
    Check(check::Args),
}
```

`main` parses, initializes tracing (`tracing_subscriber::fmt().with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"))).init()`), dispatches, and maps errors to `eprintln!("proxy-pool: {err}")` plus `std::process::ExitCode::FAILURE`. Each subcommand gets `#[derive(clap::Args)]` with `--config` (default `Config::default_path()`).

- [ ] **Step 4: Implement `init.rs`**

Refuse when the file exists unless `--force`. Generate two random 16-character alphanumeric passwords (proxy and web) and a 32-byte hex JWT secret (`rand::rng()` with `rand::distr::Alphanumeric`; check the current rand module path in the docs if it differs). Build `Config` with both password hashes set, `ProxyConfig::default()` bind, and save it. Print to stdout, once:

```
config written to <path>
web login:  admin / <web password>
proxy auth: proxy / <proxy password>
store these now: only hashes are saved.
```

- [ ] **Step 5: Implement `run.rs`**

Load the config; `--bind` overrides `proxy.bind`; `ProxyServer::bind(cfg.proxy.clone()).await?`; log `proxy listening on <addr> (http)`; serve with `tokio::signal::ctrl_c()` as shutdown; log `shutdown complete` and return 0. A missing config error is wrapped with `run \`proxy-pool init\` first`.

- [ ] **Step 6: Implement `check.rs`**

Load and validate; print `config OK: <path>` plus one line per enabled listener (`http 127.0.0.1:3333`), the pool endpoint count (0 in M1) and the bind addresses. Errors exit non-zero.

- [ ] **Step 7: Run to verify they pass**

Run: `cargo test -p proxy-pool-cli`
Expected: all pass.

- [ ] **Step 8: Commit**

```bash
cargo fmt && cargo clippy --all-targets -- -D warnings
git add crates/cli
git commit -m "feat(cli): init, run and check commands"
```

---

### Task 9: Real-client verification

**Files:**
- Create: `crates/proxy/tests/real_client.rs`
- Create: `docs/verification.md`

**Interfaces:**
- Consumes: `ProxyServer` with auth (Tasks 5 to 7).
- Produces: proof that a real HTTP client (curl, the same shape magpie uses) works through the proxy, plus a manual checklist.

- [ ] **Step 1: Write the test** `real_client.rs`:

```rust
#[tokio::test]
async fn curl_absolute_form_and_connect() {
    // skip when curl is missing: Command::new("curl").arg("--version").output().is_err()
    // start upstream + proxy (auth user:secret)
    // curl --noproxy '' --proxy http://user:secret@<proxy> http://<upstream>/hello  -> "hello"
    // curl --noproxy '' -p --proxy http://user:secret@<proxy> http://<upstream>/hello -> "hello" (forces CONNECT)
}
```

`--noproxy ''` is required because curl bypasses the proxy for localhost by default; without it the test would not exercise the proxy at all.

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p proxy-pool-proxy --test real_client`
Expected: FAIL (test not written yet).

- [ ] **Step 3: Implement and run**

Run: `cargo test -p proxy-pool-proxy --test real_client`
Expected: pass (or skip with a printed note when curl is absent).

- [ ] **Step 4: Write the manual checklist** `docs/verification.md`: start `proxy-pool run`, point the official magpie binary at `http://127.0.0.1:3333` (custom proxy field, with the proxy user/pass), send one provider request over HTTPS, confirm it succeeds and `proxy-pool` logs a CONNECT with byte counts. Record date, magpie version and result per run.

- [ ] **Step 5: Full gate**

Run: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
Expected: all green.

- [ ] **Step 6: Commit**

```bash
git add crates/proxy/tests/real_client.rs docs/verification.md
git commit -m "test(proxy): verify a real curl client through both proxy paths"
```

---

## Following plans

Each gets its own document in this directory, written when its predecessor is merged:

- M2 Cloudflare tunnel: Worker WS template, `connect()`, handshake, `WsTunnel` transport.
- M3 Pool core: endpoints, pools, bindings, strategies, health, failover.
- M4 Fetch relay and Vercel deploy.
- M5 Web UI (Dioxus): must follow `DESIGN.md` and the antislop Delivery Gate.
- M6 SOCKS5 and HTTPS listener, traffic/log detail.
- M7 Packaging: Linux binaries, checksums, docs, systemd.
