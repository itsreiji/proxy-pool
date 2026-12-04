# Software Architecture Document

Status: current for M1-M4; provider fetch egress is disabled. Sections marked
Planned cover M5-M7 and are not implemented. Source of truth for the spec is
`docs/PLAN.md`; this document records the architecture as built and as
intended.

## 1. Purpose and scope

proxy-pool is one Rust binary that listens as a local proxy for magpie, carries
traffic through relays deployed on Cloudflare Workers or Vercel, manages those
relays as a pool, and serves an operator web UI on Linux. magpie connects to it
as an ordinary HTTP/HTTPS/SOCKS5 proxy; no magpie code changes are involved.

In scope: proxy listeners (HTTP implemented; HTTPS and SOCKS5 Planned M6),
proxy authentication, CONNECT tunneling, relay transport, pool management
(implemented M3), fetch relay and Vercel (implemented locally M4; provider
egress disabled and FR-011 still planned), Dioxus web UI (Planned M5),
packaging (Planned M7).

Out of scope: terminating upstream TLS (the proxy stays out of the encrypted
stream), provider-specific API logic inside magpie, and multi-user tenancy.

## 2. System context

```mermaid
flowchart LR
    magpie["magpie client"] -->|"HTTP proxy: absolute-form and CONNECT"| pp["proxy-pool binary"]
    browser["Operator browser (Planned M5)"] -->|"HTTP + JWT cookie"| pp
    cfg[("config.toml, mode 0600")] --- pp
    pp -->|"WebSocket tunnel (M2)"| cf["Cloudflare Worker relay"]
    pp -->|"fetch relay (M4)"| cf
    pp -->|"fetch relay (M4)"| vercel["Vercel relay"]
    pp -->|"direct TCP when relay is disabled"| target["Upstream target"]
    cf -->|"connect() TCP"| target
    vercel -->|"fetch()"| target
```

Actors: the magpie client (proxy traffic), the operator (CLI now, browser UI
Planned M5), Cloudflare and Vercel (relay hosts), and the upstream targets.
The proxy is a relay, not a TLS endpoint: HTTPS traffic arrives as CONNECT and
is copied as raw bytes.

## 3. Component view

Implemented crates:

| Crate | Path | Responsibility |
| --- | --- | --- |
| `proxy-pool-core` | `crates/core` | Config model, validation, atomic 0600 persistence, password hashing and Basic parsing |
| `proxy-pool-proxy` | `crates/proxy` | hyper HTTP/1 listener, proxy auth, CONNECT (direct or relay), absolute-form forwarding |
| `proxy-pool-transport` | `crates/transport` | Relay WebSocket client and the `AsyncRead + AsyncWrite` tunnel adapter |
| `proxy-pool-cli` | `crates/cli` | `proxy-pool` binary: `init`, `run`, `check` |

Planned crates (M5-M7): `worker` (Cloudflare/Vercel deploy APIs and Worker
templates), `server` (axum plus Dioxus fullstack, JWT, API), `ui` (Dioxus web
app). The Worker template itself exists at `workers/cloudflare-tunnel/`; the
M4 Vercel deploy command is in `crates/cli/src/deploy`.

Dependency direction is acyclic: `cli` depends on `core` and `proxy`; `proxy`
depends on `core` and `transport`; `transport` depends on `core`; `core`
depends on nothing in the workspace.

## 4. Architecture decisions

AD-1: Rust Cargo workspace with one deployable binary.
Rationale: one process to ship and operate, shared types between proxy, CLI and
(later) UI, and a static Linux binary is feasible (rustls, no C TLS library).

AD-2: tokio plus hyper 1.x for the proxy listener and HTTP forwarding.
Rationale: the proxy needs HTTP/1 parsing, absolute-form request handling,
CONNECT upgrades and bidirectional byte copying; hyper provides the first three,
`copy_bidirectional` the last, all on one async runtime.

AD-3: WebSocket tunnel for CONNECT, HTTP fetch relay for absolute-form, split
by vendor capability.
Rationale: CONNECT requires raw bytes after a successful upgrade, which only
Cloudflare Workers can provide (`WebSocketPair` plus `connect()` from
`cloudflare:sockets`); Vercel functions have neither WebSocket upgrade nor raw
TCP, so they serve fetch only. Endpoints will carry `capabilities` and Vercel
endpoints will be marked fetch only (M3/M4).

AD-4: Expose the tunnel as the tokio IO traits instead of a custom transport
trait.
Rationale: `Tunnel` implements `AsyncRead + AsyncWrite`, so the CONNECT path
boxes it as `dyn AsyncReadWrite` and `copy_bidirectional` works unchanged for
direct TCP and relay. `docs/PLAN.md` sketched a `RelayTransport` trait; the M2
implementation did not need one, and avoiding it keeps the streaming path free
of an abstraction layer.

AD-5: Dioxus web with client-side rendering (CSR) for the UI (Planned M5).
Rationale: the UI is a Rust admin panel behind a login, so SEO and SSR buy
nothing; CSR keeps one build target and shares request/response types with the
server. Recorded in `docs/PLAN.md` section 4.2; `DESIGN.md` records the visual direction.

AD-6: TOML config file at `$XDG_CONFIG_HOME/proxy-pool/config.toml` or
`~/.config/proxy-pool/config.toml`, schema-versioned, mode 0600, written
atomically.
Rationale: human-editable, comment-friendly, easy to back up, and the same file
the CLI prints diagnostics from. Secrets live in the file, so permissions and
atomic replacement are part of the design, not an afterthought.

AD-7: Relay credentials are write-only secrets in the config type.
Rationale: `RelayConfig` implements `Debug` manually and redacts token and
password; validation errors never echo the URL because it may embed userinfo.
This matches the project rule that secrets never appear in logs or errors.

## 5. Deployment topology

- Single Linux process (x86_64 or aarch64, Planned M7) started by
  `proxy-pool run` or a systemd unit.
- Proxy listener on loopback by default (`127.0.0.1:3333`); a non-loopback bind
  is refused unless a proxy password hash is configured (`Config::validate`).
- Web listener on loopback by default (`127.0.0.1:8787`); wired up in M5.
- The Cloudflare Worker is deployed separately with `npx wrangler deploy` and
  receives its credential through `wrangler secret` (`docs/relay.md`).
- No database: state is the config file plus in-memory health (M3)
  and traffic counters (Planned M5).
- Public exposure is the operator's choice; the plan says a public bind should
  sit behind TLS and credentials (`docs/PLAN.md` section 9).

## 6. Quality attributes

### Security

- Credentials: Argon2id hashes for proxy and web passwords (both
  generated by `init`; the web login is Planned M5); constant-time
  comparison for the proxy username; Basic parsing accepts a password with
  colons. Worker credentials are compared as SHA-256 digests in constant time.
- Default loopback bind, with a startup refusal for unauthenticated public
  binds.
- Config 0600 with an atomic replace and a warning when a file is group or
  world readable.
- Relay secrets are redacted from `Debug`; the CLI prints only the relay host
  and port.
- Worker: credential required before upgrade, SSRF guard on the target, no
  credential echo, hop-by-hop headers stripped on the Rust absolute-form path
  (the fetch relay is implemented locally in M4; provider egress is disabled).
- Residual risk: the Worker SSRF guard inspects the hostname string, not the
  resolved address, so DNS rebinding remains possible (`docs/relay.md`).

### Reliability

- Timeouts bound every setup step: relay timeout for WebSocket connect and
  handshake, `connect_timeout_ms` for CONNECT, the smaller of both when relaying.
- Shutdown drains active connections for 5 s, then aborts; CONNECT tunnels
  observe the shutdown watch and close early.
- Connection cap per listener via a semaphore (`max_connections`, default 512);
  upgraded CONNECT tunnels are detached and not counted (known limitation).
- Errors are mapped to explicit HTTP statuses (400, 407, 502, 504) instead of
  hanging.
- Fail-closed pool behavior, bounded selection attempts and pre-egress-only
  retries were added in M3.

### Performance

- Streaming everywhere: absolute-form bodies are forwarded as hyper bodies;
  tunnels are copied with `copy_bidirectional`; the tunnel adapter returns
  partial WebSocket frames instead of buffering whole frames.
- Bounded WebSocket buffers (64 KiB write frame, 1 MiB max write buffer,
  16 MiB max message) and TCP_NODELAY on accepted sockets.
- Per-endpoint concurrency caps were added in M3.

### Operability

- `proxy-pool check` validates the config and prints the listener and relay
  summary without secrets.
- `tracing` structured logs with an `EnvFilter` (`RUST_LOG`), debug-level
  connection events.
- `init` generates random proxy and web passwords plus a JWT secret, writes the
  config, and prints each password once.
- Web UI for pools, endpoints, traffic and logs is Planned M5/M6.

## 7. Cross-cutting concerns

- Configuration: one `Config` tree (`schema`, `web`, `proxy`, `relay`) with serde
  defaults and `deny_unknown_fields`; `validate` is the single gate used by
  `load` and by `run` after overrides.
- Error handling: typed `thiserror` enums per crate (`core::error::Error`,
  `transport::error::Error`, CLI `Error`); transport errors never carry
  credentials.
- Logging: `tracing` in the CLI, proxy and core; secrets are excluded at the
  type level (manual `Debug`) and at call sites (host and port only).
- Testing: unit tests inside each module, integration tests under each crate's
  `tests/` (proxy auth, CONNECT, forwarding, real client, relay CONNECT, WS
  tunnel), and a Node test harness for the Worker. CI runs fmt, clippy with
  `-D warnings`, and `cargo test`.

## 8. Consequences and risks

- The relay Worker is a trusted hop that sees plaintext for fetch-relayed
  traffic and encrypted bytes for CONNECT; the operator must trust the
  deployment. The UI will carry a callout that deploying creates a remote
  service (Planned M5).
- A single-process design has no horizontal scale story; the connection
  semaphore bounds accepted connections (not upgraded tunnels), and the
  per-endpoint caps (M3) set the rest of the ceiling.
- Cloudflare-only CONNECT means a Vercel-only pool cannot serve HTTPS clients;
  capability gating must fail with an explicit error (M3/M4).
- The SSRF guard is a policy check, not a network boundary; DNS rebinding is
  documented rather than solved.
- `schema = 1` has no migration engine yet; adding fields relies on serde
  defaults, and a schema bump will need a migration step before M3 lands
  persistent pool state.
- The web UI does not exist yet, so `[web]` config (bind, JWT secret, TTL) is
  validated but unused; only `proxy-pool check` reports it.
