# High-Level Design

Status: describes M1-M4 as implemented; provider fetch egress is disabled.
Subsystems marked Planned belong to M5-M7. Companion documents: `SAD.md`
(architecture and rationale), `LLD.md` (crate internals), `TDD.md` (mechanism
design).

## 1. Purpose

This document maps the subsystems of proxy-pool and traces the main data flows
end to end: startup, a plain HTTP proxy request, a direct CONNECT, a relayed
CONNECT, and a request handled by the Cloudflare Worker. It also lists the
planned crates and where they attach.

## 2. Subsystem map

```mermaid
flowchart TB
    cli["crates/cli: init, run, check"] --> core["crates/core: config, auth, error"]
    cli --> proxy["crates/proxy: server, connect, http_forward"]
    proxy --> core
    proxy --> transport["crates/transport: tunnel, error"]
    transport --> core
    transport --> worker["workers/cloudflare-tunnel: WS tunnel + connect()"]
    core -. "pool state (M3)" .-> planned["Planned crates: worker, server, ui (M5-M7)"]
```

## 3. Crate responsibilities and interfaces

| Crate | Responsibility | Interface at a glance |
| --- | --- | --- |
| `proxy-pool-core` | Config schema, defaults, validation, atomic persistence; password and Basic auth helpers | `Config::{load, save, validate, default_path}`, `hash_password`, `verify_password`, `parse_basic_auth`, `constant_time_eq` |
| `proxy-pool-proxy` | HTTP/1 listener, per-connection auth, CONNECT and absolute-form handling | `ProxyServer::{bind, bind_with_relay, local_addr, serve}`, internal `handle`, `handle_connect`, `http_forward::handle` |
| `proxy-pool-transport` | Relay WebSocket client and byte-stream adapter | `WsTunnel::open(&RelayConfig, host, port) -> Result<Tunnel, Error>`, `tunnel_url`, `Tunnel: AsyncRead + AsyncWrite` |
| `proxy-pool-cli` | The `proxy-pool` executable | clap subcommands `init`, `run`, `check`; `Error` mapping to exit codes |

Planned interfaces (M5-M7): a `worker` crate for deploy APIs, a `server` crate
for axum plus Dioxus fullstack server functions and JWT, and a `ui` crate for
the Dioxus web app. Pool types (endpoints, pools, bindings, strategies, health)
land in `core` first so CLI, server and UI share them. The M4 Vercel deploy
command currently lives in `crates/cli/src/deploy`.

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
4. `--bind` overrides `proxy.bind`, the config is validated again, then
   `ProxyServer::bind_with_relay` binds the socket (non-blocking) and `serve`
   runs until Ctrl-C.

`check` performs steps 1 and 2 only and prints listener lines, `pool
endpoints: 0` (pool state was added in M3), and the relay host or `relay:
disabled`, never credentials.

### 4.2 HTTP absolute-form request

1. The client sends `GET http://host/path` (or HTTPS absolute-form) to the
   proxy port with optional `Proxy-Authorization`.
2. `handle` authorizes, then sees a non-CONNECT method with a URI scheme and
   routes to `http_forward::handle`.
3. The scheme must be `http` or `https`; hop-by-hop headers named by
   `Connection` and the fixed set (`Proxy-Authorization`, `Connection`, `TE`,
   `Trailer`, `Transfer-Encoding`, `Upgrade`, `Proxy-Connection`, `Keep-Alive`)
   are stripped.
4. hyper's legacy client sends the request upstream under
   `connect_timeout_ms`; the upstream response streams back, or the proxy
   answers 502 (upstream error) or 504 (timeout).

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
  per-endpoint concurrency and whole-request deadlines; pre-egress-only replay.
- M4 fetch relay and Vercel (implemented locally; provider egress disabled and
  FR-011 still planned): `x-relay-target`/`x-relay-path` relay contract,
  authenticated HEAD health, Vercel deploy (fetch-only capability), and
  explicit failure when a CONNECT pool has no tunnel-capable endpoint.
- M5 web UI (planned): Dioxus CSR bundle served by axum, login with JWT in an
  HttpOnly cookie, pools/registry/traffic pages, listeners and bindings pages,
  embedded assets in the binary.
- M6 (planned): SOCKS5 listener, HTTPS listener with user cert/key, traffic and
  log detail views.
- M7 (planned): packaging; static x86_64 and aarch64 Linux binaries, checksums,
  `cargo install`, docs, systemd unit.
