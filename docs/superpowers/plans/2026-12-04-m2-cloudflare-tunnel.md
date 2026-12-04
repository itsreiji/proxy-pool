# proxy-pool M2 (Cloudflare tunnel) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Carry CONNECT tunnels through a Cloudflare Worker over a WebSocket, so `magpie` -> `proxy-pool` -> Worker `connect()` -> target works end to end, with a versioned handshake, relay auth, an SSRF guard, and streaming (no buffering).

**Architecture:** A plain-JS ES-module Worker (`workers/cloudflare-tunnel/`) upgrades `/tunnel` to a WebSocket, validates relay credentials, reads a JSON handshake on the first binary frame, opens `connect()` to the target, and pipes bytes both ways. On the Rust side a new `proxy-pool-transport` crate implements `WsTunnel`: it opens the WebSocket with the relay auth header, performs the handshake, and exposes the result as an `AsyncRead + AsyncWrite` stream so the existing CONNECT path can `copy_bidirectional` into it unchanged. `crates/proxy` routes CONNECT through the tunnel when `[relay]` is enabled, and falls back to direct TCP otherwise (M1 behavior).

**Tech Stack additions:** tokio-tungstenite 0.29, tungstenite 0.29, futures-util 0.3, serde_json 1.0, url 2.5. Node 22 (built-in test runner) for the Worker harness; no npm packages.

**Spec:** `docs/PLAN.md` sections 3, 4, 5.1, 9, 10, 12 (M2).

## Global Constraints

- Rust 2024, no `unsafe`. Every task ends green: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.
- Relay credentials (token, password) never appear in logs, errors, or test output. Log the endpoint host only.
- Streaming only: no whole-body or whole-tunnel buffering. WS frames are forwarded as they arrive; reads return partial frame payloads.
- The Worker must never be an open relay: every upgrade requires a valid credential (token or Basic user/pass), checked in constant time.
- SSRF guard in the Worker: reject loopback, private, link-local, CGNAT, ULA, unspecified and metadata addresses (literal IPv4/IPv6 and localhost-style names). Document the DNS-rebinding residual risk.
- Protocol version is exchanged: an old Worker and a new client fail with a clear message, never a hang.
- Tests bind `127.0.0.1:0` only. The Worker harness connects to a local TCP echo, never the internet.
- Handshake frames are size-capped (4 KiB) and time-capped (the relay timeout).
- `[relay]` is additive to schema 1 (serde defaults), so M1 config files keep loading.

## Review Focus

1. **Protocol conformance:** the JS Worker and the Rust `WsTunnel` agree byte for byte on the handshake JSON (`{version, host, port, nonce}` -> `{ok}` / `{ok:false,error}`), control frames are TEXT, data frames BINARY, and close/ping are handled. Tested in Tasks 2 and 3.
2. **Streaming:** a tunnel carrying a large payload must not buffer it. Tested in Task 3 (write of 2 MiB in chunks, read back incrementally) and Task 4 (echo through CONNECT).
3. **Auth and SSRF:** missing/wrong token, wrong Basic password, private targets, and localhost are rejected by the Worker. Tested in Task 2.
4. **Error mapping:** worker refusal -> 502, handshake timeout -> 504, version mismatch -> a logged clear error and 502. Tested in Task 3 and 4.
5. **Secrets:** config holds relay token/password; no `Debug`/log/test output prints them. Reviewed in Tasks 3 and 4.

---

### Task 1: Transport crate skeleton and workspace dependencies

**Files:**
- Modify: `Cargo.toml` (workspace dependencies)
- Create: `crates/transport/Cargo.toml`, `crates/transport/src/lib.rs`

**Interfaces:**
- Produces: crate `proxy-pool-transport` with modules `tunnel` (WsTunnel) and `error`; workspace deps `tokio-tungstenite`, `futures-util`, `serde_json`, `url`.

- [ ] **Step 1:** Add to `[workspace.dependencies]` in the root `Cargo.toml`:

```toml
proxy-pool-transport = { path = "crates/transport" }
tokio-tungstenite = "0.29"
futures-util = "0.3"
serde_json = "1.0"
url = "2.5"
```

Add `"crates/transport"` to `members`.

- [ ] **Step 2:** `crates/transport/Cargo.toml`:

```toml
[package]
name = "proxy-pool-transport"
version = "0.1.0"
edition.workspace = true
rust-version.workspace = true
license.workspace = true
repository.workspace = true

[dependencies]
proxy-pool-core.workspace = true
tokio.workspace = true
tokio-tungstenite.workspace = true
futures-util.workspace = true
serde.workspace = true
serde_json.workspace = true
url.workspace = true
base64.workspace = true
thiserror.workspace = true
tracing.workspace = true
http.workspace = true
```

Add `http = "1"` to the workspace dependencies if it is not already there (it is not; hyper re-exports it but we need it directly for the upgrade request).

- [ ] **Step 3:** `crates/transport/src/lib.rs`:

```rust
pub mod error;
pub mod tunnel;

pub use error::Error;
pub use tunnel::{TunnelUrl, WsTunnel, tunnel_url};
```

Empty `error.rs` and `tunnel.rs` placeholders so the workspace builds.

- [ ] **Step 4:** Run `cargo build` and fix any manifest issues.

- [ ] **Step 5:** Commit:

```bash
git add Cargo.toml crates/transport
git commit -m "chore(transport): scaffold the transport crate"
```

---

### Task 2: Cloudflare Worker WS tunnel template and Node harness

**Files:**
- Create: `workers/cloudflare-tunnel/src/index.js`
- Create: `workers/cloudflare-tunnel/wrangler.toml`
- Create: `workers/cloudflare-tunnel/package.json`
- Create: `workers/cloudflare-tunnel/test/harness.mjs`
- Create: `workers/cloudflare-tunnel/test/worker.test.mjs`
- Create: `workers/cloudflare-tunnel/README.md`

**Interfaces:**
- Produces: the Worker protocol, consumed by Task 3:
  - `GET /tunnel` with `Upgrade: websocket`, authenticated by `x-relay-auth: <token>` or `Proxy-Authorization: Basic <base64(user:pass)>`.
  - First binary frame: `{"version":1,"host":"example.com","port":443,"nonce":"<hex>"}`.
  - Reply: TEXT frame `{"ok":true}` or `{"ok":false,"error":"<code>":"<detail>"}`. Error codes: `version`, `handshake`, `target`, `connect`, `auth` is only used before the upgrade (HTTP 401/407).
  - After `ok`: BINARY frames are raw bytes both ways; TEXT frames are reserved for control; close closes the target socket.
- `MAGPIE_RELAY_TOKEN`, or `MAGPIE_RELAY_USER` + `MAGPIE_RELAY_PASSWORD`, are Worker env bindings. No credential set means every request is refused (no open relay).

- [ ] **Step 1: Write the Worker** `src/index.js`. Requirements:
  - `export default { async fetch(request, env) { ... } }`, plain JS, no build step.
  - Only `GET /tunnel` with `Upgrade: websocket`; otherwise 404/426.
  - Auth first, constant-time compare (compare fixed-length SHA-256 digests with a full loop, not `===`). Missing env credentials -> 403. Wrong -> 401 with `x-relay-auth: required`, or 407 with `Proxy-Authenticate: Basic realm="proxy-pool"` when Basic was attempted.
  - `const pair = new WebSocketPair(); const [client, server] = Object.values(pair); server.accept();` and return `new Response(null, { status: 101, webSocket: client })`.
  - Read the first message with a 5 s timer; require a binary frame, size <= 4096, valid JSON, `version === 1`, a valid host (no whitespace, no `/`, non-empty) and port 1..=65535. Wrong version -> `{"ok":false,"error":"version","detail":"client 1, worker 1"}` (the exact shape is `{"ok":false,"error":"<code>"}`; put details in `error` text only if needed, never credentials).
  - SSRF guard `isPublicTarget(host)`: reject `localhost`, `*.localhost`, `*.internal`, `metadata.google.internal`; parse literal IPs (v4 and bracketed v6) and reject loopback `127.0.0.0/8`, `0.0.0.0/8`, private `10/8`, `172.16/12`, `192.168/16`, link-local `169.254/16`, CGNAT `100.64/10`, multicast/reserved; v6 `::`, `::1`, `fc00::/7`, `fe80::/10`, IPv4-mapped private. Non-IP hostnames are allowed (document DNS rebinding as residual risk in the README).
  - `connect({ hostname, port })` from `cloudflare:sockets`, write handshake reply `{"ok":true}`, then pipe: `server.addEventListener("message", ...)` writes binary payloads to the socket writer (queue writes so ordering is kept, handle backpressure with `writer.ready`), and `socket.readable` pipes chunks to `server.send(new Uint8Array(chunk))` as binary messages. Close both ways on `close`/error. No buffering beyond one chunk.
  - Never log or echo credentials.

- [ ] **Step 2: Write `wrangler.toml`** (name, main, compatibility_date) and `package.json`:

```json
{
  "name": "proxy-pool-cloudflare-tunnel",
  "private": true,
  "type": "module",
  "scripts": { "test": "node --test test/" }
}
```

- [ ] **Step 3: Write the harness** `test/harness.mjs` that fakes the Workers runtime without npm packages:
  - `FakeWebSocketPair`: two ends, `accept()` on the server end, `send()` delivering a message event to the peer (asynchronously, via `queueMicrotask`), `addEventListener("message"|"close"|"error")`, `close()`.
  - `makeEnv(overrides)`, `makeRequest({ headers, upgrade })` as a minimal Request-like object with `url`, `headers.get`, `method`.
  - A sockets shim: `connect({hostname, port})` returns `{ readable, writable, close() }` backed by `node:net`, where `writable.getWriter()` returns a writer with `write(Uint8Array)`, `ready`, `close()`. The Worker imports `connect` from `"cloudflare:sockets"`, so the harness must provide it: keep the import in the Worker and run the tests with a Node loader (`module.register`) that resolves `"cloudflare:sockets"` to `test/sockets.mjs`. Provide `test/sockets.mjs` exporting `connect` from the harness shim, and `test/loader.mjs` with a `resolve` hook. `package.json` test script becomes `node --import ./test/register.mjs --test test/`.

- [ ] **Step 4: Write the tests** `test/worker.test.mjs` (`node:test` + `node:assert/strict`), each with a real local TCP echo server (`net.createServer`) and the fake runtime:
  1. no credentials configured -> 403 and no upgrade.
  2. missing header -> 401/407.
  3. wrong token -> 401; correct token -> 101 with a server WebSocket.
  4. wrong Basic password -> 407; correct Basic -> 101.
  5. handshake version 2 -> `{ok:false,error:"version"}` and no target connection.
  6. oversized (>4096) handshake -> `{ok:false,...}`.
  7. private targets rejected without connecting: `127.0.0.1`, `localhost`, `10.0.0.1`, `169.254.169.254`, `[::1]`, `[fc00::1]`, `metadata.google.internal`.
  8. happy path: handshake to the local echo -> `{ok:true}`, send "ping" as binary, receive "ping" back as binary; then close and assert the echo server socket closed. NOTE: the harness's SSRF guard would reject 127.0.0.1 for this test, so the harness env must allow a test-only override (e.g. `env.__ALLOW_PRIVATE_FOR_TEST = true`) that the Worker only honors when `env.ENVIRONMENT === "test"`; document that this override never exists in production. Alternatively export `isPublicTarget` for direct unit tests and test the happy path by exporting an internal `pipe` function. Prefer a test-only export: `export const __test = { isPublicTarget, handleTunnel }` and call `handleTunnel(server, env)` with the echo target after auth, keeping the SSRF check tested separately. Decide while implementing; never weaken the production guard.
  9. no buffering: send a 1 MiB binary frame in chunks and assert the echo receives all bytes in order.

- [ ] **Step 5: README.md:** short deploy notes (`npx wrangler deploy`, env vars, the residual DNS-rebinding risk, the protocol table). No filler.

- [ ] **Step 6:** Run `cd workers/cloudflare-tunnel && npm test` (Node 22, no install needed) until green. Report the exact output.

- [ ] **Step 7:** Commit:

```bash
git add workers/cloudflare-tunnel
git commit -m "feat(worker): cloudflare WS tunnel template with a node test harness"
```

---

### Task 3: WsTunnel transport in Rust

**Files:**
- Create: `crates/transport/src/error.rs`
- Create: `crates/transport/src/tunnel.rs`
- Create: `crates/transport/tests/ws_tunnel.rs`
- Create: `crates/transport/tests/common/mod.rs`

**Interfaces:**
- Consumes: the Worker protocol from Task 2.
- Produces:
  - `pub fn tunnel_url(endpoint: &str) -> Result<Url, Error>`: accept `https`/`wss`/`http`/`ws`; normalize `http` -> `ws`, `https` -> `wss`; append `/tunnel` when the path is empty or `/`; reject credentials, query, fragment, missing host.
  - `pub struct WsTunnel;`
  - `impl WsTunnel { pub async fn open(cfg: &RelayConfig, host: &str, port: u16) -> Result<Tunnel, Error> }`
  - `pub struct Tunnel` implementing `AsyncRead + AsyncWrite + Unpin + Send` (frame payload streaming; partial reads return the current payload remainder; writes become binary frames).
  - `Error` variants: `InvalidUrl`, `WebSocket`, `Handshake(String)`, `VersionMismatch { client: u32, worker: String }`, `TargetRejected(String)`, `Timeout`, `Json`, `Io`.

- [ ] **Step 1: Write the failing tests** in `tests/ws_tunnel.rs`, using a local fake Worker (`tests/common/mod.rs`: a tokio-tungstenite server that authenticates the header, parses the handshake, connects to a local TCP echo target, replies `{ok:true}`, and bridges frames <-> TCP):
  1. `tunnel_url_normalizes` (pure): `https://w.example` -> `wss://w.example/tunnel`; `http://w:8787` -> `ws://w:8787/tunnel`; `wss://w/x` stays; `https://u:p@w` is Err; `https://w?q=1` is Err.
  2. `opens_and_echoes`: open to the fake worker, write "ping", read "ping".
  3. `wrong_token_is_rejected`: fake worker answers 401 -> Error::WebSocket (or Handshake).
  4. `version_mismatch_is_clear`: fake worker replies `{ok:false,error:"version"}` -> Error::VersionMismatch with a message naming both versions.
  5. `target_rejected_is_reported`: `{ok:false,error:"target"}` -> Error::TargetRejected.
  6. `handshake_timeout`: fake worker accepts but never replies, `timeout_ms = 200` -> Error::Timeout.
  7. `streams_large_payload_without_buffering`: write 2 MiB in 16 KiB chunks, read back all bytes; assert equality (this pins correctness, and the adapter design pins that it is streaming).
  8. `partial_reads_return_frame_remainder`: the fake worker sends one binary frame of 100 bytes; a 10-byte read buffer yields 10 bytes per read, 10 reads.

- [ ] **Step 2:** Run `cargo test -p proxy-pool-transport` and confirm it fails to compile.

- [ ] **Step 3: Implement `error.rs`** with `thiserror`, no secret in any message (never include the token/header/password; include only host and error codes).

- [ ] **Step 4: Implement `tunnel.rs`:**
  - `tunnel_url`: parse with `url::Url`; reject `username()`, `password()`, `query()`, `fragment()`; set scheme and path; return.
  - `open`: build the WS request with the auth header (`x-relay-auth` for a token, else `Proxy-Authorization: Basic` when user+password are set; no credentials at all is allowed for a Worker with no auth but validation warns), `tokio_tungstenite::connect_async(request)` inside `tokio::time::timeout(cfg.timeout_ms)`, then send the handshake binary frame `serde_json::json!({"version":1,"host":host,"port":port,"nonce":hex})` (nonce from `rand` or a counter + nanos; do not add a new dependency: use `std::time::SystemTime` nanos), read frames until a TEXT reply, cap the reply at 4096 bytes and the wait at the same timeout, parse `{ok}`; `ok:true` -> `Tunnel` with any buffered binary frames queued; `ok:false` -> map `version` to `VersionMismatch`, `target` to `TargetRejected`, everything else to `Handshake(error)`.
  - `Tunnel` fields: `inner: WebSocketStream<MaybeTlsStream<TcpStream>>` (or generic over the stream for tests: make `Tunnel` generic or box the stream as `Box<dyn AsyncRead+AsyncWrite>`; prefer a concrete `WebSocketStream<MaybeTlsStream<TcpStream>>` for production and a test constructor from any stream), `read_buf: Vec<u8>` + offset, `pending: VecDeque<Message>`, `write_buf: Vec<u8>`.
  - `poll_read`: drain `read_buf`; else poll the stream; Binary -> set buffer; Text after handshake -> ignore or protocol error (log at debug); Ping -> queue Pong; Close -> EOF; Pong -> skip; None -> EOF.
  - `poll_write`: buffer the bytes and flush as one Binary message via `poll_ready`/`start_send`/`poll_flush`; return the number of bytes accepted (all of them) only after flush; `poll_shutdown`: queue Close and flush.
  - Keep it single-frame-per-write with no unbounded buffering: `poll_write` may accept at most one frame's worth per call, returning a short count.

- [ ] **Step 5:** Run `cargo test -p proxy-pool-transport` until green. Then `cargo fmt`, `cargo clippy --all-targets -- -D warnings`.

- [ ] **Step 6:** Commit:

```bash
git add crates/transport
git commit -m "feat(transport): streaming WS tunnel with a versioned handshake"
```

---

### Task 4: Relay config and CONNECT through the tunnel

**Files:**
- Modify: `crates/core/src/config.rs` (RelayConfig, validation, tests)
- Modify: `crates/proxy/src/connect.rs` (open the tunnel when relay is enabled)
- Modify: `crates/proxy/src/server.rs` (log the tunnel mode)
- Modify: `crates/cli/src/check.rs` (print the relay status)
- Create: `crates/proxy/tests/relay_connect.rs`

**Interfaces:**
- Consumes: `WsTunnel` from Task 3; `ProxyState.cfg`.
- Produces: `Config.relay: RelayConfig` with TOML:

```toml
[relay]
enabled = false
url = ""                # https://magpie-relay-1.example.workers.dev
token = ""              # write-only relay token (or use username/password)
username = ""
password = ""
timeout_ms = 10000
```

- [ ] **Step 1: Write the failing core tests** in `config.rs`: defaults (`enabled = false`, empty url, `timeout_ms = 10000`, valid); `enabled = true` with an empty url is Invalid; `enabled = true` with `https://relay.example` is valid; `timeout_ms < 1000` is Invalid; an M1-style TOML without `[relay]` still loads (serde default); roundtrip preserves relay fields. Do not print the token/password.
- [ ] **Step 2:** Run `cargo test -p proxy-pool-core relay` and confirm failure.
- [ ] **Step 3:** Implement `RelayConfig` with `#[serde(default, deny_unknown_fields)]`, Default, validation (enabled -> non-empty parseable url with a host and http(s)/ws(s) scheme; timeout >= 1000; username required when password is set). Add `relay: RelayConfig` to `Config` (default). Ensure `toml_roundtrip_preserves_config` still passes.
- [ ] **Step 4: Write the failing proxy test** `tests/relay_connect.rs`: start a fake worker (reuse the pattern from the transport tests: tokio-tungstenite server + local TCP echo), start the proxy with `relay.enabled = true` and `relay.url = ws://<fake-worker>`, CONNECT to the echo through the proxy, exchange "ping", assert "ping". Also: relay enabled but the worker refuses -> 502; relay disabled -> direct TCP still works (M1 behavior). Keep this test binary's helper self-contained (do not depend on transport's test module).
- [ ] **Step 5:** Run `cargo test -p proxy-pool-proxy relay_connect` and confirm failure.
- [ ] **Step 6:** Implement in `connect.rs`: after parse_authority, if `state.cfg.relay.enabled`, open `WsTunnel::open(&state.cfg.relay, host, port)` inside the same `connect_timeout_ms` timeout (or use relay.timeout_ms, whichever is smaller; document the choice), map Timeout -> 504, TargetRejected/Handshake/WebSocket -> 502 with a debug log (host only, never credentials); else `TcpStream::connect` as today. The upgraded client must then copy to the tunnel: unify both cases as `Box<dyn AsyncReadWrite>` so the upgrade task is unchanged. Add a small trait alias `pub trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}` with a blanket impl.
- [ ] **Step 7:** `check.rs`: print `relay: disabled` or `relay: <url> (tunnel)` (never the credentials). `server.rs` or `connect.rs`: one debug log naming the transport (`direct` or `relay <host>`).
- [ ] **Step 8:** Run `cargo test` for the workspace; `cargo fmt`; `cargo clippy --all-targets -- -D warnings`.
- [ ] **Step 9:** Commit:

```bash
git add crates/core crates/proxy crates/cli
git commit -m "feat(proxy): route CONNECT through the relay tunnel when configured"
```

---

### Task 5: Real end-to-end check and docs

**Files:**
- Modify: `docs/verification.md`
- Create: `docs/relay.md`

- [ ] **Step 1:** Full gate: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.
- [ ] **Step 2:** `docs/relay.md`: short protocol reference (handshake JSON, control vs binary frames, error codes, auth headers), how to deploy the Worker (`cd workers/cloudflare-tunnel && npx wrangler deploy`), env vars, the `[relay]` config example, and the residual DNS-rebinding risk. No fabricated test results.
- [ ] **Step 3:** `docs/verification.md`: add an M2 manual checklist row (deploy a Worker, set `[relay]`, `proxy-pool run`, magpie through the proxy, one HTTPS provider request, confirm CONNECT with byte counts and the relay transport in the logs), with an empty result table. Do not fabricate results.
- [ ] **Step 4:** Commit:

```bash
git add docs/relay.md docs/verification.md
git commit -m "docs: relay protocol and M2 verification checklist"
```

---

## Following plans

- M3 Pool core: endpoints, pools, bindings, strategies, health, failover, concurrency.
- M4 Fetch relay and Vercel deploy.
- M5 Web UI (Dioxus), following `DESIGN.md`.
- M6 SOCKS5 and HTTPS listener, traffic/log detail.
- M7 Packaging.
