# Technical Design Document

Status: design of the locally implemented mechanisms through M6, plus explicit
deferrals and planned M7 packaging. Provider fetch egress remains disabled.
It records what was chosen, why, and what was rejected. The spec is
`docs/PLAN.md`; the as-built details are in `LLD.md`.

## 1. Relay protocol and framing

The relay must carry two different things: raw bytes for CONNECT (TLS from
magpie cannot be terminated) and ordinary HTTP for absolute-form traffic. They
are split by vendor capability: a WebSocket tunnel for CONNECT, an HTTP fetch
relay for plain requests (fetch relay implemented locally in M4; provider egress
disabled).

Framing after the upgrade:

| Direction | Frame | Meaning |
| --- | --- | --- |
| Client to Worker | BINARY | First frame: JSON handshake `{version, host, port, nonce}` |
| Worker to client | TEXT | Handshake reply `{ok:true}` or `{ok:false, error, detail?}` |
| Both, after ok | BINARY | Raw tunnel bytes |
| Both, after ok | TEXT | Reserved for control; the Rust reader logs and ignores it |
| Both | Ping/Pong/Close | WebSocket control; close ends the tunnel |

Why BINARY for the handshake request and TEXT for the reply: the request is a
data frame that must not be confused with control, while the reply is small
JSON that is easy to inspect in Worker logs and tests. `PROTOCOL_VERSION = 1` is
declared on both sides (`crates/transport/src/tunnel.rs`,
`workers/cloudflare-tunnel/src/index.js`); a mismatch returns
`{"ok":false,"error":"version","detail":"client X, worker Y"}` and the Rust side
raises `Error::VersionMismatch`, so an old Worker and a new client fail with a
message instead of hanging. The handshake is capped at 4096 bytes and 5 s on
the Worker, and at the relay timeout on the client.

Alternatives rejected: magpie's header relay (`x-relay-target`,
`x-relay-path`) cannot carry raw bytes after a CONNECT; a fully binary
handshake was left as an open question and the JSON first frame was simpler to
debug; SSE or long polling cannot do bidirectional streaming.

## 2. TLS choice

`tokio-tungstenite` is built with `rustls-tls-webpki-roots`, and `rustls` uses
`default-features = false` with the `ring` provider (`Cargo.toml`). Reasons:
no OpenSSL or system TLS library, so the release binary can be static on Linux
(M7); one TLS stack on every platform; the bundled Mozilla root store means the
Worker's public certificate verifies without relying on the host trust store.

Tradeoffs: a private or enterprise CA cannot sign the relay endpoint without a
code change to load extra roots, and `ring` rather than `aws-lc-rs` keeps the
build simple (no CMake or NASM). `native-tls` was rejected for platform-varying
behavior and a runtime OpenSSL dependency. The M6 HTTPS proxy listener is the
reverse case: it serves a user-provided PEM chain and key from
`proxy.tls_cert`/`proxy.tls_key`, loaded once at startup using tokio-rustls/ring
with no ALPN. This terminates client-to-proxy TLS, not opaque target TLS inside
CONNECT. Invalid/missing material fails startup with safe path-only diagnostics.

## 3. Streaming adapter

`Tunnel<S>` implements `AsyncRead + AsyncWrite` directly over the WebSocket
instead of exposing a custom relay trait. `poll_read` hands out the remainder of
one binary frame at a time, so a frame is never fully copied before the caller
consumes it. `poll_write` accepts at most `MAX_FRAME` (64 KiB) per call, sends
one BINARY frame, and records it in `write_buf`; if the flush returns `Pending`,
the next call flushes that frame first and reports its length, so
`copy_bidirectional` never loses or duplicates bytes. WebSocket buffers are
bounded (64 KiB write buffer, 1 MiB max write buffer, 16 MiB max message).

The `AsyncReadWrite` marker trait in `crates/proxy/src/connect.rs` exists only to
box either a `TcpStream` or a `Tunnel` as `Box<dyn AsyncReadWrite>`; the CONNECT
path is identical for both. `docs/PLAN.md` section 4.1 sketched a
`RelayTransport` trait, but no second transport existed in M2 and a trait would
have added indirection to the hot copy path.

Alternatives rejected: buffering whole frames or whole tunnels (violates the
streaming constraint and the M2 review focus); a `tokio_util::codec` adapter
(extra dependency and still needs the same partial-read bookkeeping); a
`Stream`/`Sink` interface (copy_bidirectional needs the IO traits).

## 4. Config schema evolution

Schema 1 is a single integer at the root (`crates/core/src/config.rs`). Every
section and field has a serde default, so an M1 file without `[relay]` still
loads; `m1_toml_without_relay_still_loads` pins this. `deny_unknown_fields` is
deliberate: a typo is an error rather than a silently ignored setting. The cost
is that an older binary rejects a newer file that added fields within schema 1,
which is the safe direction for a security-sensitive config (fail closed, not
ignore credentials).

`Config::validate` rejects any schema other than `SCHEMA_VERSION` with
`UnsupportedSchema { found, expected }`. There is no migration engine yet; when
M3 adds pool state, a schema bump must migrate the parsed document before
validation. Writes are atomic (temp file, `sync_all`, rename) and 0600, and a
permissive existing file loads with a warning rather than a hard failure.

Alternatives rejected: JSON or YAML (less pleasant to hand-edit and to
comment); environment-only configuration (unusable for pools and endpoints);
ignoring unknown fields (hides typos and silently drops settings).

## 5. Authentication design

Proxy passwords are stored as Argon2id PHC strings (`hash_password`), verified
with the argon2 crate's defaults. `Proxy-Authorization: Basic` is parsed
strictly: case-insensitive scheme, standard base64 with a no-pad fallback,
UTF-8, user before the first `:`, password may contain colons, empty user
rejected. The username compare is constant time and the password verify is
Argon2; both always run and are combined with `&`, so timing does not reveal
which part failed.

The Worker cannot run Argon2 cheaply for every upgrade, and its secrets are
shared values, not hashes. `secretEquals` hashes the given and expected values
with SHA-256 and XOR-folds the full digest, which is constant time for equal
lengths and hides the secret length because both inputs become 32 bytes.

Alternatives rejected: plain `==` on credentials; bcrypt/scrypt/PBKDF2 (Argon2id
is the modern memory-hard choice and is named in `docs/PLAN.md`); an HMAC
comparison on the Worker (the digest compare is simpler with WebCrypto and has
the same property).

## 6. SSRF guard and residual risk

The Worker checks the target host string before `connect()`
(`isPublicTarget`): `localhost`, `*.localhost`, `*.internal`, literal private
IPv4 and IPv6 ranges (including IPv4-mapped, translated and NAT64 forms), and
numeric hosts in inet_aton form are rejected. Non-IP names are allowed. This
blocks the obvious metadata and loopback targets without a DNS dependency.

Residual risk, documented in `docs/relay.md`: the guard inspects the name, not
the resolved address. A public name can resolve to a private address at connect
time (DNS rebinding), so the Worker is only as strong as Cloudflare's resolver
and egress policy. A true fix would need to check the address after resolution,
which the Workers `connect()` API does not expose.

Alternatives rejected: resolving in the Worker before connecting (no DNS API,
and a resolve-then-connect check is still TOCTOU); an allowlist of target hosts
(too restrictive for a general proxy, though `allowed_origins` is planned per
endpoint); treating the guard as a network boundary (it is a policy check).

## 7. Shutdown and drain

`ProxyServer::serve` selects between `accept()` and a caller shutdown future
(Ctrl-C in `run`). On shutdown it sends `true` on a `watch` channel, drains the
per-connection `JoinSet` for 5 s, then aborts and joins the remainder. CONNECT
tunnels are detached tasks that subscribe to the same watch and end their
`copy_bidirectional` early when it flips, so long-lived tunnels do not hold the
process open indefinitely.

Alternatives rejected: unbounded drain (a stuck client could block exit);
immediate abort (drops in-flight requests); `tokio_util::sync::CancellationToken`
(a dependency for behavior `watch` already provides).

## 8. Designs by milestone (M3-M7)

Pool core (M3, implemented): endpoints, pools and bindings as in `docs/PLAN.md` section 4.3;
seven strategies (`round-robin`, `random`, `least-used`, `weighted`, `sticky`,
`latency`, `session`) over enabled, healthy, capability-matching endpoints;
bounded selection (at most 8 attempts); fail closed rather than falling back to
direct; replay only when the request was never sent; shared CONNECT setup
budgets and fetch whole-request deadlines (legacy response-body reads remain
unbounded, FR-047 partial/planned); per-endpoint and shared-bind admission caps; health statuses `unknown`,
`healthy`, `dead` with backoff, never flipping `enabled`.

Fetch relay and Vercel (M4, implemented locally; provider egress disabled and
FR-011 still planned): the magpie-style `x-relay-target` /
`x-relay-path` contract, authenticated `HEAD` health expecting 204, no redirect
following, hop-by-hop and relay headers stripped, private hosts refused. Vercel
endpoints are fetch only, and a CONNECT against a pool without a tunnel-capable
endpoint fails explicitly.

Web UI (M5): Dioxus web with client-side rendering, served by axum; login
checks Argon2id and issues an HS256 JWT in an HttpOnly, SameSite=Strict cookie;
JSON REST handlers, the console and CLI share types from `core`; the built WASM bundle is
embedded in the binary. Styling follows `DESIGN.md`.

SOCKS5 and HTTPS listeners (M6, implemented locally): one shared bind peeks the
first byte without consuming it: TLS 0x16, SOCKS5 0x05, otherwise HTTP. Each
flag independently gates its protocol; disabled protocols never fall through.
Bounded per-client negotiation avoids a silent client's blocking the accept
loop. One semaphore covers admission/setup until tunnel handoff. SOCKS5 CONNECT
uses RFC 1929 when configured and the shared HTTP CONNECT opener for listener
bindings, fail-closed routing, deadlines/retries, endpoint permits and stats.
BIND/UDP ASSOCIATE are refused. Separate ports and a duplicated SOCKS routing
pipeline were rejected to preserve schema 1 and one routing authority.

M6 observability uses one shared runtime for proxy and console. Tunnel bytes
are counted at successful upstream IO and finalized by RAII on close/error/
shutdown/drop; fetch/legacy wrappers count submitted/read data frames even
for unknown-length bodies. Headers/trailers/probes do not count. One dispatch
row survives retries and streaming; the 4096-entry registry can omit overflow
rows without losing traffic. Aggregate equality holds only after quiescence;
shared endpoints are an independent cut, not a pool subtotal decomposition.
Memory-only totals and manual Refresh avoid claiming persistence or atomic
live snapshots.

The process-wide tracing buffer captures DEBUG independently of stderr
`RUST_LOG`, holds 1000 entries and caps messages at 4096 bytes. Sensitive field
masking and exact registered-value masking are defense in depth, not universal
stderr/dependency TRACE sanitization. API snapshots/filter/download read that
buffer; JSON output is still planned. Log targets have no absolute byte cap;
the secret registry is bounded to 512 values / 256 KiB with pinned active
config values (the caps win if the active set alone exceeds them) and LRU
retirement that
re-redacts retained entries first, and registration masks prior entries too.

Settings edits validate and atomically persist for restart, including web auth
and TTL; no hot auth or live rebind is implied. Passwords and TLS paths are
write-only. Task 16 FIX1 separates app-root secret-free completion/restart
notification from scoped form updates to survive in-app navigation without
retaining stale form callbacks. Route diagnostics open/close exactly one
tunnel, allow explicit disabled/dead endpoints and never change traffic/health;
strict target/literal guards do not fix the Worker's DNS-rebinding limitation.

Packaging (M7, planned): static x86_64 and aarch64
Linux binaries, checksums, `cargo install`, docs and a systemd unit.

## 9. Open questions

From `docs/PLAN.md` section 13, with current status:

1. Strategy count: open; the plan keeps all seven magpie strategies.
2. Persist traffic totals: open; magpie-style memory-only is the default
   behavior, opt-in persistence is a divergence the plan allows.
3. Worker language: plain JavaScript was implemented in M2 with no build step;
   a TypeScript step remains possible.
4. Single binary with embedded UI versus external assets: open; embedded is the
   plan's default.
5. Tunnel framing: answered by M2, a small JSON handshake then binary data.
6. HTTPS listener milestone: answered by M6, implemented locally.
