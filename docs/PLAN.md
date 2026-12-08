# proxy-pool - concrete implementation plan

Status: M1-M7 implemented locally, including shared-bind HTTP/HTTPS/SOCKS5, traffic/connections/log views, route tests, restart-only listener/credential editing and release packaging (static musl archives, checksums, systemd unit) and a tag-driven release workflow with smoke tests. No real-provider/live-client approval is inferred; provider fetch egress stays disabled. FR-047 legacy body deadline remains partial/planned, FR-086 proxy-auth rate limiting partial, FR-095 JSON logs planned, daily persistence open; M6.5 adds Cloudflare deploy (CLI, API, UI); bulk/sort UI, file picker and exact 960/640px layouts remain unimplemented (see SRS, UI-UX-SPEC and `docs/verification.md`).

## 1. Goal

One Rust binary that:

1. listens locally (or publicly) as an HTTP proxy, HTTPS proxy and SOCKS5 proxy;
2. accepts a user/password on the proxy listeners (separate from the web UI login);
3. forwards each connection through a relay deployed on Cloudflare Workers or Vercel;
4. manages those relays as a pool (deploy, register manually, test, health, failover, strategy);
5. exposes a web UI on Linux to do all of that, with a payload-traffic view like magpie's.

The client is magpie's official binary, configured to use this binary through
the ordinary proxy fields (`http://`, `https://`, `socks5://`). No magpie code
changes are involved.

## 2. Reference: magpie's proxy pools

Everything below is what we reuse conceptually from magpie, and where we
diverge. Source: `docs/subsystems/proxy-pools.md`, `internal/settings/proxy_pools.go`,
`internal/netproxy/`, `internal/pooldeploy/`, `internal/gui/proxy_pools.go`,
`internal/gui/assets/pools.js`.

### 2.1 Concepts we keep

| magpie concept | proxy-pool equivalent |
| --- | --- |
| Leaf pool (one endpoint: `http`, `cloudflare`, `vercel`, ...) | Endpoint (one deployed relay: URL + credential + capability) |
| Group pool (`kind == "group"`, 7 strategies) | Pool (ordered/weighted set of endpoints, same strategies) |
| Per-key binding (`PoolBinding`, ordered, legacy fallback) | Client binding: which pool(s) a listener/client uses, in priority order |
| Health monitor (interval per leaf, deduplicated) | Endpoint health monitor, same |
| Payload traffic counters | Traffic counters per endpoint/pool/target, reset on restart (plus persisted totals, see 6.10) |
| Deploy relay (Cloudflare, Vercel, Deno, Netlify) | Deploy relay (Cloudflare and Vercel only, per user decision) |
| Register existing relay | Add endpoint manually |
| Test pool / test member | Test endpoint (health) and test route (end-to-end) |
| Secret redaction, write-only tokens | Same, plus password hashing for local auth |

### 2.2 Strategies (same names)

`round-robin`, `random`, `least-used`, `weighted`, `sticky`, `latency`, `session`.

- `sticky` / `session`: keep a target host (or a client session key) on one endpoint for a window (default 30 minutes).
- Selection is bounded (magpie: max 8 attempts) and only over enabled, healthy, capability-matching endpoints.

### 2.3 Failure behavior we keep

- Fail closed: a bound pool that is missing/disabled/unusable never silently becomes direct.
- Replay only when the request was safely not sent (pre-egress failure); never replay an ambiguous relay failure, a streamed partial reply, or a non-replayable request.
- A pool timeout is a whole-request deadline, covering connect, headers and body reads.
- Health checks do not flip `enabled`; they only report status.

### 2.4 Where we must diverge

| Topic | magpie | proxy-pool | Why |
| --- | --- | --- | --- |
| Transport | Relay protocol: `x-relay-target` / `x-relay-path` headers on an HTTP request | WS tunnel (`CONNECT`) plus fetch relay | magpie now connects to us as an ordinary proxy, so HTTPS needs CONNECT |
| Binding owner | Upstream API key inside magpie | Listener/client in our config | We are a standalone daemon |
| Credentials | Relay token only | Relay token or user/pass; separate proxy and web UI logins | User decision |
| Runtimes | Go + JS assets | Rust core + web UI | User decision |
| Runtimes per vendor | Deno, Netlify too | Cloudflare, Vercel | User decision |

## 3. Hard constraint: CONNECT and vendor capability

magpie's official binary, pointed at us as an HTTP proxy, sends `CONNECT host:443`
for every HTTPS upstream, then speaks TLS through the tunnel. We cannot
terminate that TLS (we would need a CA trusted by magpie and we would be a
MITM), so the relay must carry raw bytes.

- **Cloudflare Worker**: can accept WebSocket and open outbound TCP with
  `connect()` from `cloudflare:sockets`. This is the only vendor that can serve
  CONNECT in scope. It also serves the fetch relay.
- **Vercel**: serverless functions have no WebSocket upgrade or raw TCP
  sockets. In the M4 contract it serves only explicit HTTPS fetch requests
  using the relay-header protocol, not plain HTTP targets. Every HTTPS CONNECT
  must skip it.

UI consequences:

- Each endpoint has `capabilities: ["tunnel", "fetch"]`.
- Vercel endpoints are created as `fetch` only and shown with a "fetch only"
  badge.
- If a CONNECT arrives and the selected pool has no `tunnel` endpoint, fail
  with an explicit error (and a UI hint), never hang.

## 4. Architecture

```
magpie (official binary)
   | HTTP proxy (CONNECT / absolute-form), SOCKS5, optional HTTPS proxy
   | Basic auth / RFC 1929 user-pass
   v
proxy-pool (Rust, one binary)
   listeners -> auth -> routing (client binding -> pool -> endpoint)
                              |
                              +-- WsTunnel    -> Cloudflare Worker -> connect() -> target
                              +-- FetchRelay  -> Cloudflare Worker / Vercel -> fetch() -> target
   web UI (axum, JWT) <-> control plane (config store, health, traffic, deploy)
```

### 4.1 Workspace

```
proxy-pool/
  Cargo.toml                # workspace
  crates/
    core/                   # config, pools, bindings, strategies, health state, redaction
    transport/              # RelayTransport trait, WsTunnel, FetchRelay, worker protocol
    proxy/                  # HTTP/HTTPS/SOCKS5 listeners, auth, connection limits
    worker/                 # Cloudflare/Vercel deploy APIs + Worker templates
    server/                 # axum JSON REST API: JWT, pools, traffic, logs
    ui/                     # Dioxus web app (RSX), rendered to the DOM via WASM
    cli/                    # binary: run/check/deploy/pool/status/import
  docs/
```

Dependencies (candidates): `tokio`, `hyper` + `hyper-util`, `tokio-tungstenite`,
`rustls` + `tokio-rustls`, `axum`, `dioxus` +
`dioxus-router`, `jsonwebtoken` (or `josekit`), `argon2`,
`serde` + `toml`, `clap`, `tracing` + `tracing-subscriber`, `dashmap` /
`arc-swap`, `subtle`, `rand`, `uuid`.

### 4.2 UI stack: Dioxus web, client-side rendering (decided)

The web UI is a Dioxus app (`dioxus`, web target) served as a static WASM
bundle by the same axum server. `dioxus-fullstack` is not used: with
client-side rendering there is no SSR benefit, and a plain JSON REST API is
testable without a Dioxus runtime. The UI is written in Rust (RSX), so
request/response types for pools, endpoints, traffic and deploy forms live
once in `core` and are shared by the server and the UI; there is no separate
JS contract. The UI is a WASM bundle rendered to the DOM in the browser.

- `ui/` holds the Dioxus app and routes: login, proxy pools, endpoint detail,
  listeners & credentials, bindings, settings. It talks to the server with
  `gloo-net`.
- `server/` serves the bundle and exposes a plain JSON REST API under `/api`
  on axum (the same API the CLI uses); it does not mount a Dioxus fullstack
  router.
- Styling is HTML/CSS in Dioxus; keep the visual language of magpie's pools
  page (tables, cards, dialogs).
- Build uses the Dioxus CLI (`dx serve` for development, `dx build --release`
  for production). `cargo` alone builds the server; `dx` builds the UI
  bundle. `cli/` embeds the built bundle so the shipped binary is one file.
- Dioxus Desktop is not used for the Linux UI (web UI requested); the same
  components could later power a desktop build (WebKitGTK on Linux) without a
  rewrite.
- Rendering mode: client-side rendering (CSR). The browser loads the WASM
  bundle, renders the app, and fetches data from the JSON API; the axum
  server does not render HTML for the app (no SSR, no hydration). This keeps
  one build target for the UI and suits an admin panel behind a login, where
  SEO is irrelevant.

### 4.3 Data model (core)

```toml
# ~/.config/proxy-pool/config.toml (0600)
schema = 1

[web]
bind = "127.0.0.1:8787"
username = "admin"                 # password stored as argon2id hash
password_hash = "$argon2id$..."
jwt_secret = "..."                 # generated on first run, 0600
jwt_ttl_minutes = 720

[proxy]
bind = "127.0.0.1:3333"
http = true
https = false                      # needs tls cert/key
socks5 = true
username = "proxy"
password_hash = "$argon2id$..."

[[endpoints]]
id = "ep_..."
name = "cf-relay-1"
kind = "cloudflare"                # cloudflare | vercel
endpoint = "https://magpie-relay-1.example.workers.dev"
capabilities = ["tunnel", "fetch"]
auth = { type = "token", token = "..." }        # or { type = "basic", user = "...", pass = "..." }
allowed_origins = []
enabled = true
timeout_ms = 20000
max_retries = 1
max_concurrent = 32
health_interval_s = 60

[[pools]]
id = "pool_..."
name = "default"
strategy = "round-robin"           # or random|least-used|weighted|sticky|latency|session
sticky_window_minutes = 30
members = [{ endpoint = "ep_...", enabled = true, weight = 1 }]

[[bindings]]
# Which pool a listener/client uses, in priority order.
client = "*"                       # all proxy clients, or a listener id
pool_ids = ["pool_..."]
allow_legacy_fallback = false
```

IDs are stable (`ep_`, `pool_`), names unique case-insensitively, secrets are
write-only in the API (`hasToken`, `hasPass`), config writes are atomic
(temp file + rename) and schema-versioned with migrations.

## 5. Relay protocol

### 5.1 WS tunnel (Cloudflare)

- Client connects `wss://<worker>/tunnel` with the endpoint credential in the
  upgrade request (`x-relay-auth: <token>` or `Proxy-Authorization: Basic ...`).
- First binary frame is a handshake: `{version, host, port, nonce}` (JSON or
  a compact binary encoding; decided in implementation).
- After `ok`, binary frames carry raw bytes both ways; control frames carry
  `close` and `ping`.
- Worker validates the credential (constant-time), the target (public host
  only: reject loopback, private, link-local, CGNAT, ULA, metadata, IPv4 and
  IPv6), opens `connect()`, pipes both ways, closes cleanly.
- Protocol version is exchanged so an old Worker and a new client fail with a
  clear message instead of hanging.

### 5.2 Fetch relay (Cloudflare and Vercel)

**Approved decision (2026-12-04), M4:** All upstream targets are HTTPS
for the LLM gateway path: client/gateway -> proxy pool -> relay provider ->
HTTPS LLM endpoint (for example, OpenRouter). Fetch accepts explicit HTTPS
absolute-form requests for operator-approved origins. The wire contract uses
`x-relay-target` (canonical HTTPS origin), `x-relay-path` (relative escaped
path + query), authenticated `HEAD` health (204), no redirect following,
hop-by-hop and relay headers stripped, and private hosts refused. Provider
enablement requires evidence of connection-time destination enforcement;
mock connector success does not prove provider safety.

Conventional HTTPS through an HTTP proxy uses CONNECT and the existing
Cloudflare tunnel. This differs from an explicit HTTPS fetch request;
fetch-only providers cannot transparently carry CONNECT. Bound HTTP targets
remain rejected with 502 and zero egress, without silent HTTP-to-HTTPS rewrite
or direct fallback. This decision does not change implemented legacy direct
HTTP forwarding or add TLS support to that legacy forwarder. M4 implements
explicit HTTPS fetch dispatch through a bound pool, the shared
Cloudflare/Vercel handler and the Vercel deployment CLI. Production provider
fetch egress remains disabled until connection-time destination enforcement is
implemented and reviewed, so fetch acceptance is not complete; authenticated
health `204` is not evidence of it. Bound HTTP targets stay a zero-egress 502.

## 6. Magpie parity checklist (UI/UX)

From `internal/gui/assets/pools.js`, `internal/gui/proxy_pools.go` and
`docs/subsystems/proxy-pools.md`. Each row is a concrete item for our UI.

### 6.1 Payload traffic card
6.1.1 Per-route rows: overall, pool subtotal, direct (not through a pool), each endpoint, removed endpoints by id.
6.1.2 Columns: route, submitted upload, read download, attempts, known uploads/attempts, complete downloads/attempts, send failures, cancelled downloads, download errors.
6.1.3 Notes: totals since start, reset on restart, health tests not counted. Approved M6 design section 6 supersedes the older unknown-length omission: actual submitted/read payload data frames count for both known- and unknown-length bodies; headers and trailers do not. Known upload length is flagged per attempt. After writers quiesce, overall = direct + pool subtotals; concurrent snapshots are not atomic. Endpoint rows are an independent cut because endpoints may be shared across pools.
6.1.4 Refresh button (no timer), busy state, error state.
6.1.5 Divergence: we can also count real wire bytes per connection, and persist daily totals (opt-in), since we are the proxy itself.

### 6.2 Registry table
6.2.1 Columns: name, kind, endpoint, status, health, usage, actions.
6.2.2 Row detail: endpoint line (truncated with title), health badge, latency, attempts, success rate, in-flight.
6.2.3 Filters/sort: `q`, kind, enabled, health, sort, order (as magpie's `/api/proxy-pools`).
6.2.4 Actions: test, edit, delete (conflict response when a pool or binding still uses it), enable/disable, bulk enable/disable/test.
6.2.5 Empty state copy: add a saved proxy, deploy a relay, or create a pool group.

### 6.3 Add menu
6.3.1 Tiles: HTTP (saved proxy), Group, Cloudflare, Deno, Netlify, Vercel, Existing.
6.3.2 Our version: Cloudflare, Vercel, Existing, Pool group, Manual endpoint (saved proxy is not a concept here; the listener is the local proxy).

### 6.4 Deploy Cloudflare dialog
6.4.1 Account ID, API token (used once, never stored), Worker name.
6.4.2 Hint: create token under My Profile -> API Tokens -> Custom Token -> Account -> Workers Scripts -> Edit.
6.4.3 Callout: deploying creates a remote service and may incur charges; the relay host handles request content.
6.4.4 Optional relay username/password (the feature we prototyped: Worker binds `MAGPIE_RELAY_USER` / `MAGPIE_RELAY_PASSWORD`, client sends `Proxy-Authorization: Basic`).
6.4.5 Result: endpoint URL shown, pool created, health check run.

### 6.5 Deploy Vercel dialog
6.5.1 Access token and project name; token never stored; existing project reused; env var upserted; SSO protection disabled (magpie's reason: protected deployment answers 302).
6.5.2 Badge: fetch only.

### 6.6 Existing relay / manual endpoint dialog
6.6.1 Endpoint (HTTPS URL), relay type, allowed origins, token or user/pass.
6.6.2 Validation: HTTPS, no credentials/query/fragment, public DNS hostname, token >= 32 chars or user+pass.

### 6.7 Edit endpoint / pool form
6.7.1 Endpoint fields: name, endpoint, origins, token (write-only, "saved; blank keeps it"), user/pass (same convention), health interval, timeout, max retries, max concurrent, enabled.
6.7.2 Pool fields: name, strategy, sticky window, members (add existing, enabled, weight), enabled.

### 6.8 Test
6.8.1 Endpoint health: authenticated `HEAD` (204 expected), latency, error text.
6.8.2 Pool test: bounded fan-out over enabled members, per-member outcome.
6.8.3 Route test (new): through the selected endpoint, open a tunnel to a known HTTPS target and report status.

### 6.9 Delete/manage
6.9.1 Delete endpoint: refused while a pool member or binding uses it (with the reason).
6.9.2 Delete pool: refused while a binding uses it.
6.9.3 Bulk remove members.

### 6.10 Traffic/log detail (new, because standalone)
6.10.1 Active connections: client, target host:port, pool, endpoint, bytes up/down, duration.
6.10.2 Logs: level filter, redacted secrets, download as text.
6.10.3 Export/import config (secrets excluded unless explicitly included).

## 7. Web UI (Linux)

- Server: `axum` on `127.0.0.1:8787` by default, serving the Dioxus web bundle (WASM + JS glue + CSS) embedded in the binary.
- Auth: login form (Dioxus route) -> Argon2id check -> JWT (HS256) in an `HttpOnly`, `SameSite=Strict` cookie; logout; rate limit on failures.
- Pages:
  1. Login.
  2. Proxy pools (default): traffic card + registry table (section 6).
  3. Endpoints detail (Overview, Traffic and process-wide Logs tabs; manual tunnel route test in Overview).
  4. Listeners & credentials (editable proxy/web forms, password rotation, TLS presence with write-only paths; all saved edits apply after restart, including auth and session TTL).
  5. Bindings: client/listener -> ordered pools, legacy fallback toggle.
  6. Settings: theme, log level, export/import, about/version.
- UI framework: Dioxus (web, client-side rendering), routes with `dioxus-router`; see 4.2.
- English strings first, kept in one place in the `ui` crate so translation can follow.

## 8. CLI

```
proxy-pool run            # start listeners + web UI
proxy-pool check          # validate config, test endpoints, exit code
proxy-pool deploy cf      # deploy a Cloudflare Worker
proxy-pool deploy vercel  # deploy a Vercel function
proxy-pool pool list|add|remove|test
proxy-pool status         # endpoint health summary
proxy-pool import <file>  # import endpoints/pools
```

Implemented today: `init`, `run` (with `--no-web`), `check` and
`deploy vercel`. The other commands in this list are planned. The global flags
`--log-level` and `--json` are also planned; `--config` and `--bind` exist, and
the deploy command has its own flags (`--project`, repeatable `--origin`,
`--endpoint-name`, `--token-stdin`).

Global flags in the design: `--config <path>`, `--bind`, `--no-web`, `--log-level`, `--json`.

## 9. Security requirements

- Default bind loopback. Refuse to start a listener bound to a non-loopback address without credentials.
- Separate credentials for web UI and proxy listeners; both Argon2id; constant-time verification for proxy Basic/RFC 1929.
- JWT secret generated on first run (0600); short TTL; `HttpOnly` cookie.
- Relay credentials never logged; config 0600; API returns `hasToken`/`hasPass` only.
- Worker side: auth before reading the body, target allowlist optional for Cloudflare/Vercel but SSRF guards mandatory (public IPs only), strip hop-by-hop/forwarding/relay headers, never echo credentials.
- No open relay: the Worker must always require a credential.
- Rate-limit web login and proxy auth failures.
- TLS for the HTTPS listener from user-provided cert/key; document that public bind should sit behind TLS.

## 10. Reliability and limits

- Whole-request timeout per endpoint (default 20s), retries only pre-egress, max 8 selection attempts.
- Concurrency cap per endpoint (default 32) and per listener.
- Graceful shutdown with drain, systemd unit example.
- Health monitor: immediate pass, then interval with backoff; statuses `unknown`, `healthy`, `dead`.
- Structured logs (`tracing`), optional JSON.

## 11. Testing and quality

- Unit: config parsing/migrations, strategy selection, sticky windows, auth (hash, Basic, RFC 1929), redaction, handshake framing.
- Integration: local fake Worker (WebSocket echo + connect to a local target), proxy CONNECT through it, SOCKS5, fetch relay with `httptest`-style server.
- Fuzz: WS frame decoder and handshake parser.
- UI: API tests via `tower::ServiceExt`, `dx build` in CI, plus a browser smoke test of the Dioxus bundle.
- CI: `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test`, `cargo audit` (optional).
- `gofmt`-like baseline: `cargo fmt`.

## 12. Milestones

1. **M1 - Skeleton**: workspace, config load/save (0600, atomic), auth hashing, HTTP proxy listener (absolute-form + CONNECT via direct TCP), CLI `run`/`check`.
2. **M2 - Cloudflare tunnel**: Worker WS template, `connect()`, handshake, WsTunnel transport, end-to-end CONNECT through one Worker.
3. **M3 - Pool core**: endpoints, pools, bindings, strategies, health monitor, failover, concurrency, timeouts.
4. **M4 - Fetch relay + Vercel**: fetch protocol, Vercel deploy, capability gating. Implemented locally; provider fetch egress remains disabled by the safety gate.
5. **M5 - Web UI (Dioxus)**: `dx` setup, login/JWT route, pools page (traffic card, registry, deploy/test/manage dialogs), listeners/bindings pages, embedded bundle in the binary. Implemented; original M6 deferrals are now shipped except the remaining items in the status line.
6. **M6 - SOCKS5 + HTTPS listener + traffic/log detail**: implemented locally with automated Rust/release-build evidence and scoped Chromium fixtures, not provider/deployment/live-client acceptance. Remaining partial/planned work is named in the status line and SRS.
7. **M7 - Packaging**: static Linux binaries (x86_64, aarch64), checksums, `cargo install`, docs, systemd. Implemented: `scripts/release.sh` builds `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` archives with `SHA256SUMS`, `packaging/systemd/proxy-pool.service` ships with the docs, and `.github/workflows/release.yml` publishes a tagged release after `scripts/smoke.sh` passes on each architecture.

## 13. Open decisions

1. Strategy count: keep all 7 magpie strategies, or start with round-robin/sticky/least-used?
2. Persist traffic totals across restarts (opt-in) or memory-only like magpie?
3. Worker script language: plain JS vs TypeScript with a build step.
4. Single binary with embedded UI (default) vs an optional external asset directory.
5. Tunnel framing: JSON handshake vs fully binary (default: binary after a small JSON handshake).
6. HTTPS listener milestone: answered by M6 (implemented locally).

Decided: UI stack is Dioxus web with client-side rendering (section 4.2).
