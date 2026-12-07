# High-Level Design

Status: describes M1-M6 as locally implemented; provider fetch egress is disabled.
M7 packaging and the explicitly deferred requirements remain planned. Companion documents: `SAD.md`
(architecture and rationale), `LLD.md` (crate internals), `TDD.md` (mechanism
design).

## 1. Purpose

This document maps the subsystems of proxy-pool and traces the main data flows
end to end: startup, a plain HTTP proxy request, a direct CONNECT, a relayed
CONNECT, and a request handled by the Cloudflare Worker. It also maps the
shared runtime and control-plane boundaries.

## 2. Subsystem map

```mermaid
flowchart TB
    cli["crates/cli: init, run, check, deploy vercel"] --> core["crates/core: config, auth, traffic, log buffer, DTOs"]
    cli --> proxy["crates/proxy: shared-bind listeners, routing, accounting"]
    proxy --> core
    proxy --> transport["crates/transport: tunnel, error"]
    transport --> core
    transport --> worker["workers/cloudflare-tunnel: WS tunnel + connect()"]
    cli --> server["crates/server: axum JSON API, session cookie, assets"]
    server --> ui["crates/ui: Dioxus CSR console"]
    proxy --> runtime["SharedRuntime: health, traffic, connections, logs"]
    server --> runtime
    cli --> deploy["crates/deploy: Vercel deployment"]
```

## 3. Crate responsibilities and interfaces

| Crate | Responsibility | Interface at a glance |
| --- | --- | --- |
| `proxy-pool-core` | Config, atomic persistence, auth, shared DTOs, traffic counters and bounded log buffer | `Config::{load, save, validate, default_path}`, auth helpers, `TrafficCounters`, `LogBuffer` |
| `proxy-pool-proxy` | One HTTP/HTTPS/SOCKS5 bind, auth/routing, body/tunnel accounting and connection registry | `ProxyServer::{bind, bind_with_relay, bind_with_options, bind_with_shared, local_addr, serve}`, `SharedRuntime`, shared `open_upstream` |
| `proxy-pool-transport` | Relay WebSocket client and byte-stream adapter | `WsTunnel::open(&RelayConfig, host, port) -> Result<Tunnel, Error>`, `tunnel_url`, `Tunnel: AsyncRead + AsyncWrite` |
| `proxy-pool-cli` | The `proxy-pool` executable | clap subcommands `init`, `run`, `check`; `Error` mapping to exit codes |
| `proxy-pool-server` | Cookie-authenticated JSON API, atomic config edits, embedded assets | `AppState`, config store, overview/connections/logs, settings PATCH, injected route tester |
| `proxy-pool-ui` | Dioxus CSR console | Typed same-origin API client, manual observability refresh, diagnostic and restart-only settings forms |
| `proxy-pool-deploy` | Local orchestration of Vercel and Cloudflare deployments | Provider clients and authenticated health verification; live-provider acceptance not established |

The server/UI are implemented, using JSON REST rather than Dioxus server
functions (`API-SPEC.md` section 4). DTOs and pool/config types live in `core`.
The CLI owns command parsing and shares deployment orchestration from
`crates/deploy`; Cloudflare and Vercel deploy clients and dialogs are shipped.

## 4. Data flows

### 4.1 Startup: config load and validate

1. `run` resolves the path: `--config` or `Config::default_path()` (XDG config
   home, then `$HOME/.config/proxy-pool/config.toml`).
2. `Config::load` reads the file, warns when group or other permission bits
   are set, parses TOML
   into the `Config` tree (serde defaults fill absent sections), then calls
   `validate`.
3. `validate` enforces schema 1, at least one listener, non-empty usernames, a
   password hash for any non-loopback bind, cert plus key for HTTPS, positive
   timeouts and connection limits, and relay URL/credential rules.
4. `--bind` overrides `proxy.bind`, the config is validated again, and startup
   registers secrets before operational events. One `SharedRuntime` connects
   CLI tracing, proxy and web API, including when no pools are configured.
5. `ProxyServer::bind_with_shared` binds one socket. `serve` loads configured
   TLS material once and detects HTTP, TLS or SOCKS5 in bounded client tasks,
   without consuming the first byte or falling back from disabled protocols.
   The web server starts separately unless `--no-web`; Ctrl-C stops both.

`check` loads/validates and prints enabled protocol lines for the same bind,
actual endpoint/pool/binding counts and relay host or `relay: disabled`, never
credentials. It does not dial endpoints or validate live listener health.

### 4.2 HTTP absolute-form request

1. The client sends `GET http://host/path` (or HTTPS absolute-form) to the
   proxy port with optional `Proxy-Authorization`.
2. `handle` authorizes, then sends absolute-form requests to `fetch::handle`
   with the detected listener id. Bound pools use approved explicit HTTPS fetch;
   the legacy path delegates to `http_forward::handle`.
3. The scheme must be `http` or `https`; hop-by-hop headers named by
   `Connection` and the fixed set (`Proxy-Authorization`, `Connection`, `TE`,
   `Trailer`, `Transfer-Encoding`, `Upgrade`, `Proxy-Connection`, `Keep-Alive`)
   are stripped.
4. The legacy client sends under `connect_timeout_ms` through headers; its
   response-body reads remain unbounded (FR-047 partial/planned). Bound fetch
   uses its admission-anchored body deadline. Both paths account actual body
   frames, including unknown-length bodies, and keep one dispatch row through
   streaming. Production provider fetch remains gated.

### 4.3 CONNECT direct

```mermaid
sequenceDiagram
    participant C as magpie client
    participant P as proxy-pool (crates/proxy)
    participant T as upstream target
    C->>P: CONNECT host:port, Proxy-Authorization
    P->>P: authorize: Basic parse, Argon2id verify
    alt auth failed
        P-->>C: 407 Proxy-Authenticate
    end
    P->>P: parse_authority(host:port)
    P->>T: TcpStream::connect under connect_timeout_ms
    alt connect failed
        P-->>C: 502 bad gateway
    else connect timed out
        P-->>C: 504 gateway timeout
    end
    P-->>C: 200 Connection Established
    P->>P: hyper upgrade, then copy_bidirectional
    C->>T: raw bytes both ways
    P->>P: on shutdown watch, close the tunnel
```

### 4.4 CONNECT through the relay

```mermaid
sequenceDiagram
    participant C as magpie client
    participant P as proxy-pool
    participant W as WsTunnel (crates/transport)
    participant R as Cloudflare Worker
    participant T as upstream target
    C->>P: CONNECT host:port, Proxy-Authorization
    P->>P: authorize
    P->>W: WsTunnel::open(relay, host, port)
    W->>R: GET /tunnel, Upgrade websocket, x-relay-auth (or Basic)
    alt credential missing or wrong
        R-->>W: 401 or 407, no upgrade
        W-->>P: Error, mapped to 502
    end
    R-->>W: 101 Switching Protocols
    W->>R: BINARY handshake {version, host, port, nonce}
    R->>R: parse, isPublicTarget, connect()
    alt version mismatch, bad target or connect error
        R-->>W: TEXT {ok:false, error}
        W-->>P: VersionMismatch / TargetRejected / Handshake
        P-->>C: 502 (504 on timeout)
    end
    R-->>W: TEXT {ok:true}
    W-->>P: Tunnel
    P-->>C: 200 Connection Established
    C->>P: raw bytes
    P->>W: poll_write, one BINARY frame per call
    W->>R: WebSocket binary frames
    R->>T: socket writer, queued writes
    T->>R: socket readable
    R->>W: server.send(value)
    W->>P: poll_read, partial frame payloads
    P->>C: raw bytes
```

The whole CONNECT setup uses the smaller of `connect_timeout_ms` and the relay
`timeout_ms`, and `WsTunnel::open` additionally applies the relay timeout to
both the WebSocket connect and the handshake.

### 4.5 Worker request handling

1. `fetch` routes `/health` and `/fetch` to the shared fetch handler and serves
   `GET /tunnel` with `Upgrade: websocket` as the tunnel (405 for another
   method, 426 without the upgrade). Unknown paths are 404 from the shared
   handler.
2. `authorize` checks `x-relay-auth` against `MAGPIE_RELAY_TOKEN`, or Basic
   `Proxy-Authorization` against `MAGPIE_RELAY_USER`/`MAGPIE_RELAY_PASSWORD`.
   With no credential binding every request is refused (403); wrong token is
   401, wrong Basic is 407.
3. A `WebSocketPair` is accepted and the HTTP side returns 101.
4. `handleSession` reads the first binary frame (5 s, 4096 bytes), parses
   `{version, host, port, nonce}`, rejects a version mismatch or malformed
   fields, applies `isPublicTarget`, then opens `connect()`.
5. On success the Worker sends TEXT `{ok:true}`, pipes socket reads to binary
   WebSocket sends, and queues WebSocket binary messages to the socket writer
   with `writer.ready` backpressure. Close or error tears down both sides.

## 5. Subsystem notes (M3-M7)

- M3 pool core (implemented): endpoint, pool and binding registries; seven
  strategies; sticky/session windows; health monitor with
  `unknown`/`healthy`/`dead`; failover with at most 8 selection attempts;
  per-endpoint concurrency, CONNECT setup budgets and fetch whole-request
  deadlines; legacy response-body deadlines remain partial; pre-egress-only replay.
- M4 fetch relay and Vercel (implemented locally; provider egress disabled and
  FR-011 still planned): `x-relay-target`/`x-relay-path` relay contract,
  authenticated HEAD health, Vercel deploy (fetch-only capability), and
  explicit failure when a CONNECT pool has no tunnel-capable endpoint.
- M5 web UI (implemented locally): Dioxus CSR bundle served by axum, login with JWT in an
  HttpOnly cookie, pools/registry/traffic pages, listeners and bindings pages,
  embedded assets in the binary.
- M6 (implemented locally): one bind with protocol flags, HTTPS termination
  and SOCKS5 CONNECT through the shared opener; per-route payload counters,
  4096-row live connection registry, 1000-entry log buffer (4096-byte messages),
  process-wide logs/filter/download, tunnel diagnostics and restart-only
  proxy/web settings edits. APIs accept sessions by cookie, not bearer.
  Traffic aggregates agree after quiescence only; endpoints shared across
  pools are an independent cut. The buffer captures DEBUG independently of
  stderr `RUST_LOG`, not a promise of dependency TRACE redaction on stderr.
  Daily persistence, proxy-auth rate limiting, JSON logs and the Cloudflare
  deploy UI remain outside M6. Scoped local fixtures are not provider approval.
- M7 (planned): packaging; static x86_64 and aarch64 Linux binaries, checksums,
  `cargo install`, docs, systemd unit.
