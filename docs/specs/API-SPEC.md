# API specification

Status: proxy client API and Worker relay protocol implemented (M1-M3); CLI
partly implemented; web API planned (M5). Planned behavior is labeled
`Planned (M4-M7)` and is not available today.

## 1. Proxy client API (implemented)

### 1.1 Listener and request forms

The HTTP proxy listens on `[proxy].bind` (default `127.0.0.1:3333`), HTTP/1.1
with keep-alive and a `max_connections` semaphore. The HTTPS and SOCKS5
listeners are `Planned (M6)`; `run` serves the HTTP listener only.

| Form | Example | Handling |
| --- | --- | --- |
| CONNECT | `CONNECT example.com:443 HTTP/1.1` | Opens a TCP or relay tunnel, replies 200, copies bytes |
| Absolute-form | `GET http://example.com/path HTTP/1.1` | Forwarded as an HTTP request |
| Origin-form, other method | `GET /path HTTP/1.1` | 400 |

### 1.2 Authentication

Auth applies to every request when `[proxy].password_hash` is set; when it is
none (loopback only), requests pass without credentials. The only accepted
header is `Proxy-Authorization: Basic <base64>`.

Parsing rules (`parse_basic_auth`):

- The scheme is case-insensitive (`basic`, `Basic`, `BASIC`).
- Header is split at one literal space into scheme and encoded value; the
  encoded value must be non-empty.
- Base64 is decoded as standard with padding, then retried without padding.
- The decoded bytes must be UTF-8.
- User is everything before the first colon; password is the rest, so a
  password may contain colons. A missing colon or an empty user is rejected.
- The username is compared in constant time and the password is verified
  with Argon2id; both checks always run.

Failure response:

| Status | Headers | Body |
| --- | --- | --- |
| `407 Proxy Authentication Required` | `Proxy-Authenticate: Basic realm="proxy-pool"` | empty |

### 1.3 Responses

| Status | Body (exact; text bodies end in `\n`) | When |
| --- | --- | --- |
| `200 OK` | empty | CONNECT tunnel established |
| `400 Bad Request` | `absolute-form request required (configure this as an HTTP proxy)\n` | Request has no scheme and is not CONNECT |
| `400 Bad Request` | `malformed CONNECT authority\n` | CONNECT authority is not `host:port` |
| `400 Bad Request` | `unsupported URI scheme\n` | Absolute-form scheme is not `http` or `https` |
| `407 Proxy Authentication Required` | empty | Missing or bad credentials |
| `502 Bad Gateway` | `bad gateway\n` | Upstream connect or request failed |
| `502 Bad Gateway` | `no usable pool for this client\n` | Pools are configured and the client binding resolves to no usable pool |
| `502 Bad Gateway` | `no tunnel-capable endpoint in pool\n` | The bound pool has no enabled, healthy endpoint with the tunnel capability |
| `502 Bad Gateway` | `fetch relay is not available\n` | Absolute-form request while a pool binding is in effect (fetch relay is M4) |
| `504 Gateway Timeout` | `gateway timeout\n` | Connect or request deadline expired |

### 1.4 Forwarding and CONNECT behavior

Absolute-form requests are forwarded with a plain HTTP/1 client over a direct
TCP connector. Hop-by-hop headers are stripped: tokens named by `Connection`,
plus `Proxy-Authorization`, `Connection`, `TE`, `Trailer`, `Transfer-Encoding`,
`Upgrade`, `Proxy-Connection` and `Keep-Alive`. The request up to the response
headers is bounded by `connect_timeout_ms`; streamed body reads are not
bounded (a whole-request deadline covering body reads is still planned). With a
pool binding in effect, absolute-form requests fail closed with 502. No relay is
used for absolute-form requests today; the fetch relay is `Planned (M4)`, and
no TLS connector is configured, so an `https` absolute-form URI is accepted by
the scheme check but is not given TLS by this client.

CONNECT authority parsing: `host:port`, with IPv6 literals bracketed
(`[::1]:443`). The host must be non-empty and contain no whitespace or `/`; the
port must be `1..=65535` (0 is rejected). Setup is bounded by
`connect_timeout_ms`, or by the smaller of it and `relay.timeout_ms` when the
relay is enabled. With `[relay].enabled = true` the upstream is a `WsTunnel`,
otherwise a direct `TcpStream`. A relay or TCP timeout is 504, any other
failure is 502. After the 200 reply, bytes are copied in both directions until
either side closes or shutdown is signalled.

With `[[pools]]` configured, CONNECT is routed by binding
(`resolve("http")`): a bound pool selects among its enabled, healthy,
tunnel-capable members, sharing one `connect_timeout_ms` budget across at most
8 attempts and at most `1 + max_retries` tries per endpoint. A failure before
the Worker confirms the target may fail over; a confirmed tunnel is never
replayed. An unbound or unusable pool is 502, never a direct connection, unless
the binding sets `allow_legacy_fallback = true`. When no pools are configured
the `[relay]` path above still applies. Absolute-form requests under a pool
binding fail closed with 502 until the fetch relay (M4).

## 2. Worker relay protocol (implemented)

### 2.1 Endpoint and pre-upgrade responses

`GET /tunnel` with a WebSocket upgrade and `HEAD /health` are accepted.
The table below describes the M3 tunnel behavior; M4 health/fetch changes are
specified in section 2.7.

| Condition | Status | Headers | Body |
| --- | --- | --- | --- |
| Path is neither `/tunnel` nor `/health` | `404` | none | `not found` |
| Method is not GET on `/tunnel`, or not HEAD on `/health` | `405` | none | `method not allowed` |
| `Upgrade` is not `websocket` (case-insensitive) | `426` | `Upgrade: websocket` | `expected a websocket upgrade` |
| `HEAD /health` with a valid credential | `204` | none | empty |
| No credential binding configured | `403` | none | `relay credentials are not configured` |
| `x-relay-auth` present but wrong or unconfigured | `401` | `x-relay-auth: required` | `unauthorized` |
| Basic attempted but wrong or unconfigured | `407` | `Proxy-Authenticate: Basic realm="proxy-pool"` | `proxy authentication required` |
| No auth header at all | `401` | `x-relay-auth: required` | `unauthorized` |
| `Proxy-Authorization` with a non-Basic scheme | `401` | `x-relay-auth: required` | `unauthorized` |

`/health` now uses the shared fetch handler (section 2.7); a successful probe
remains `204` with an empty body.

### 2.2 Credentials

The Worker accepts either configured form; the client sends one: the token when
`[relay].token` is non-empty, otherwise Basic when a username or password is
set.

- Token: `x-relay-auth` must equal `MAGPIE_RELAY_TOKEN`.
- Basic: the value after `basic` (case-insensitive, whitespace tolerated) is
  base64-decoded; the part before the first colon is the user, the rest is the
  password (no colon means the whole value is the user and the password is
  empty). Both are compared against `MAGPIE_RELAY_USER` and
  `MAGPIE_RELAY_PASSWORD`.
- Comparisons hash both sides with SHA-256 and compare the digests in constant
  time. Credentials are never logged or echoed.

### 2.3 Handshake

The first client frame is BINARY JSON, at most 4096 bytes, within 5 seconds on
the Worker and `relay.timeout_ms` on the client.

| Field | Type | Rule |
| --- | --- | --- |
| `version` | integer | Must equal 1 (`PROTOCOL_VERSION`) |
| `host` | string | Non-empty, no whitespace or `/` |
| `port` | integer | `1..=65535` |
| `nonce` | string | Client sends a hex timestamp for log correlation; the Worker does not validate it |

The Worker replies with one TEXT frame:

| Reply | Meaning |
| --- | --- |
| `{"ok":true}` | Target socket opened; data phase starts |
| `{"ok":false,"error":"<code>","detail":"..."}` | Refused; `detail` is optional |

| Error code | Meaning | Detail |
| --- | --- | --- |
| `version` | Protocol mismatch | `client <n>, worker 1` |
| `handshake` | Bad frame type, JSON, size, timeout, host or port | none |
| `target` | SSRF guard rejected the host | none |
| `connect` | Target could not be reached | none |

The client maps `version` to a version-mismatch error, `target` to a
target-rejected error, and every other code to a handshake error naming the
code.

### 2.4 Data and close

- After `ok`, BINARY frames carry raw tunnel bytes in both directions. TEXT is
  reserved for control and ignored after `ok` by the client; the Worker ignores
  string messages after the handshake.
- Reads return partial frame payloads; the client never buffers a whole tunnel.
- Client writes become one binary frame per call, capped at 64 KiB; the
  WebSocket buffers are bounded (64 KiB write buffer, 1 MiB maximum, 16 MiB
  message and frame size).
- Ping and pong are handled by the WebSocket layer.
- A close closes the target socket and both directions.

### 2.5 Target guard

The Worker rejects `localhost`-style names, `*.internal`, numeric host forms,
and literal addresses in the ranges it treats as non-public. Rejected IPv4:
`0/8`, `10/8`, `127/8`, `169.254/16`, `172.16/12`, `192.168/16`, `100.64/10`,
and `>= 224/8`. Rejected IPv6: `::`, `::1`, `fc00::/7`, `fe80::/10`, `ff00::/8`,
and IPv4-compatible, IPv4-mapped, IPv4-translated and NAT64 forms embedding a
rejected IPv4 address. Other special-use ranges (for example TEST-NET-1) are not rejected.
The guard inspects the hostname string, not its resolution, so DNS rebinding
remains a residual risk (`docs/relay.md`).

### 2.6 Fetch destination primitives (M4 Task 1)

The core syntax and approval policy exist; provider handlers now implement the
disabled contract in section 2.7. Fetch transport and proxy dispatch remain planned. Shared examples are in
`tests/fixtures/fetch-contract.json`.

- `x-relay-target`: exactly one canonical ASCII HTTPS origin, at most 2048
  bytes, without path, query, fragment or credentials. Lowercase canonical
  hosts and implicit default port 443 are required; a non-default port is part
  of the exact origin. No wildcard, suffix or subdomain approval matching.
- `x-relay-path`: exactly one escaped path and optional query, at most 8192
  bytes. It starts with one `/`. Escapes and repeated query fields preserve
  their original bytes. Fragments, malformed escapes, raw non-ASCII or unsafe
  characters, dot-segment normalization, authority-bearing paths, escaped
  leading slash, backslashes and escaped control bytes are rejected.
- Config approvals use the same canonical origin syntax. An invalid entry
  rejects the configuration; an empty list loads but authorizes no fetch.
- The fetch route is `/fetch` appended under the configured endpoint base,
  alongside `/health`. Target HEAD uses `/fetch`, not the health route.
  Allowed target methods are GET, HEAD, POST, PUT, PATCH, DELETE and OPTIONS.
  CONNECT, TRACE, extension/control methods and upgrades are rejected.
- Real fetch requires a fetch-capable HTTPS relay endpoint with a non-empty
  token or both Basic fields. These prerequisites do not prove provider safety.
  The relay must independently enforce public-only destination addresses at
  connection time and verify TLS identity; syntax approval is not that boundary.

### 2.7 Shared fetch handler (M4 Task 2, provider egress disabled)

Both adapters use `workers/fetch-relay/`. Only Cloudflare keeps `/tunnel`,
unchanged. Fetch and health authenticate before body access or resolution.
Exactly one complete token or Basic configuration is required (otherwise 403).
Conflicting request credentials are 401. Other token and Basic failures retain
401/407 challenges. Origin Authorization is distinct from relay auth.

`MAGPIE_RELAY_ALLOWED_ORIGINS` is a JSON array of exact origins; absent/empty
authorizes none and any invalid entry invalidates the list. Optional
`MAGPIE_RELAY_BASE_PATH` places fetch and health beneath a configured base.
See `workers/fetch-relay/README.md` for its restricted syntax.

Authenticated HEAD health returns empty 204 without origin I/O. Other health
methods are 405. Fetch uses section 2.6; invalid syntax is 400, unauthorized
destinations 403, invalid methods/upgrades 405, unknown routes 404. No HTTP
rewrite, CONNECT interception or direct fallback is introduced.

Production fetch returns empty 502 `x-relay-error: safety-unavailable` for an
otherwise approved request. There is no resolver or connector in the shipped
egress module and no environment opt-in. Provider connection-time public-address
and TLS identity enforcement is not yet verified. Health cannot establish it.

Shared handler tests exercise a constrained in-process connector, never a
provider: streamed request/response, no redirects/retry, bodyless methods and
statuses, cancellation/EOF, denied mixed/private/reserved addresses, TLS failure,
and header stripping. Both directions remove hop-by-hop/Connection-nominated
headers, proxy credentials/challenges, forwarding identity, Host, Content-Length
and all `x-relay-*`; allowed end-to-end headers and origin status are preserved.
The internal connector derives authority/framing from the approved URL.
Origin 3xx is returned without a second request. Relay errors have empty bodies
and reserved sanitized `x-relay-error` classes; origin-supplied markers are removed.

Vercel source packaging/routes and deployment remain Task 6. No live-provider
success is claimed. The dated provider documentation review and remaining gate
are in `workers/fetch-relay/README.md`.

## 3. CLI surface

### 3.1 Implemented

| Command | Flags | Behavior |
| --- | --- | --- |
| `proxy-pool init` | `--config <path>`, `--force` | Refuses an existing file without `--force`; generates 16-character passwords for web and proxy, a 32-byte hex JWT secret, saves hashes, prints the plaintext passwords once |
| `proxy-pool run` | `--config <path>`, `--bind <addr>` | Loads and validates config, overrides the proxy bind, serves until Ctrl-C, drains connections for up to 5 seconds |
| `proxy-pool check` | `--config <path>` | Loads and validates config, prints a summary; it does not test endpoints today |

`--config` defaults to the config path in section "Config store" of
`docs/specs/DDD.md`. A missing file on `run` reports
``cannot read <path>: <io>; run `proxy-pool init` first``.

`check` output: `config OK: <path>`, one line per enabled listener
(`http <bind>`, `https <bind>`, `socks5 <bind>`), `pool endpoints: <n>`,
`pools: <n>`, `bindings: <n>` (counts from the loaded config),
`proxy bind:`, `web bind:`, and one relay line: `relay: <host>:<port>
(tunnel)`, `relay: <host> (tunnel)`, `relay: disabled`, or, as a defensive
branch, `relay: invalid url (tunnel)` (unreachable through the CLI because
config validation rejects the URL first). Credentials are never printed.

Exit codes: 0 on success; 1 on failure, with `proxy-pool: <error>` on stderr.
Logging uses `RUST_LOG` through `EnvFilter`, default `info`.

### 3.2 Planned (M4-M7)

| Command | Purpose |
| --- | --- |
| `proxy-pool deploy cf` | Deploy a Cloudflare Worker |
| `proxy-pool deploy vercel` | Deploy a Vercel function |
| `proxy-pool pool list\|add\|remove\|test` | Manage and test pools |
| `proxy-pool status` | Endpoint health summary |
| `proxy-pool import <file>` | Import endpoints and pools |

PLAN 8 also lists `--no-web`, `--log-level` and `--json`; these are not
implemented today.

## 4. Web API (planned, M5)

The axum server will listen on `[web].bind` (default `127.0.0.1:8787`) and serve
the Dioxus client-side bundle plus JSON server functions. Exact paths and
payloads are not specified in `docs/PLAN.md`, so they are deliberately not
fixed here.

| Aspect | Contract |
| --- | --- |
| Login | Verify `[web].username` and `[web].password_hash`; rate limit failures |
| Session | JWT (HS256) in an `HttpOnly`, `SameSite=Strict` cookie, TTL `jwt_ttl_minutes` (default 720); logout clears it |
| Resources | JSON for pools, endpoints, bindings, traffic, logs, deploy and test results, export/import, settings |
| Endpoint filters | `q`, `kind`, `enabled`, `health`, `sort`, `order` (PLAN 6.2.3) |
| Secrets | Write-only: responses expose `hasToken` / `hasPass`, never the value |
| Conflicts | Delete of a referenced endpoint or pool returns a conflict response with the reason |
| Errors | No error envelope is defined yet; do not assume one |
