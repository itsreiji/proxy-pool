# API specification

Status: proxy client API and Worker relay protocol implemented (M1-M4); CLI
partly implemented (`deploy vercel` exists); web API planned (M5). Planned
behavior is labeled `Planned (M5-M7)` and is not available today. Production
provider fetch egress is disabled (section 2.7).

## 1. Proxy client API (implemented)

### 1.1 Listener and request forms

The HTTP proxy listens on `[proxy].bind` (default `127.0.0.1:3333`), HTTP/1.1
with keep-alive and a `max_connections` semaphore. The HTTPS and SOCKS5
listeners are `Planned (M6)`; `run` serves the HTTP listener only.

| Form | Example | Handling |
| --- | --- | --- |
| CONNECT | `CONNECT example.com:443 HTTP/1.1` | Opens a TCP or relay tunnel, replies 200, copies bytes |
| Absolute-form, legacy path | `GET http://example.com/path HTTP/1.1` | Forwarded directly as an HTTP request |
| Absolute-form, bound pool | `GET https://api.example/v1 HTTP/1.1` | HTTPS fetch through an eligible member; HTTP targets are 502 with zero egress |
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
| `400 Bad Request` | `invalid fetch destination\n` | Bound HTTPS target or path fails the shared wire contract (section 2.6) |
| `400 Bad Request` | `unsupported fetch method\n` | Bound request method is not GET, HEAD, POST, PUT, PATCH, DELETE or OPTIONS, or it is an upgrade |
| `407 Proxy Authentication Required` | empty | Missing or bad credentials |
| `502 Bad Gateway` | `bad gateway\n` | Upstream connect or request failed |
| `502 Bad Gateway` | `no usable pool for this client\n` | Pools are configured and the client binding resolves to no usable pool |
| `502 Bad Gateway` | `no tunnel-capable endpoint in pool\n` | The bound pool has no enabled, healthy endpoint with the tunnel capability |
| `502 Bad Gateway` | `fetch relay is not available\n` | Bound HTTP target, bound HTTPS fetch with no eligible member, or unbound absolute-form |
| `504 Gateway Timeout` | `gateway timeout\n` | Connect or request deadline expired |

### 1.4 Forwarding and CONNECT behavior

Legacy absolute-form requests (no pools configured, or an explicit legacy
fallback) are forwarded with a plain HTTP/1 client over a direct TCP
connector. Hop-by-hop headers are stripped: tokens named by `Connection`,
plus `Proxy-Authorization`, `Connection`, `TE`, `Trailer`, `Transfer-Encoding`,
`Upgrade`, `Proxy-Connection` and `Keep-Alive`. The request up to the response
headers is bounded by `connect_timeout_ms`; streamed body reads are not
bounded. No TLS connector is configured, so an `https` absolute-form URI is
accepted by the scheme check but is not given TLS by this forwarder.

With a pool binding in effect, absolute-form dispatch goes through the fetch
path instead (`crates/proxy/src/fetch.rs`). Only explicit HTTPS targets are
accepted; an HTTP target is `502 fetch relay is not available` with zero
egress, never a rewrite or direct fallback. The target origin must be approved
by the selected endpoint and by the relay, and the member must declare the
`fetch` capability. The request deadline is anchored at admission to the first
attempted endpoint's `timeout_ms`; a later endpoint never resets or extends
it, and setup also shares the `connect_timeout_ms` budget. A request is retried
only before dispatch and only when its body was already empty; an ambiguous
disconnect, partial upload, partial response or relay fault is terminal and
never replayed. See `docs/pools.md`.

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
the `[relay]` path above still applies.

## 2. Worker relay protocol (implemented)

### 2.1 Endpoint and route responses

Cloudflare serves `GET /tunnel` with a WebSocket upgrade, `HEAD /health` and
the fetch route. Vercel serves only `/health` and `/fetch`; it has no
`/tunnel`.

Tunnel (`/tunnel`, Cloudflare only):

| Condition | Status | Headers | Body |
| --- | --- | --- | --- |
| Method is not GET | `405` | none | `method not allowed` |
| `Upgrade` is not `websocket` (case-insensitive) | `426` | `Upgrade: websocket` | `expected a websocket upgrade` |
| No credential binding configured | `403` | none | `relay credentials are not configured` |
| `x-relay-auth` present but wrong or unconfigured | `401` | `x-relay-auth: required` | `unauthorized` |
| Basic attempted but wrong or unconfigured | `407` | `Proxy-Authenticate: Basic realm="proxy-pool"` | `proxy authentication required` |
| No auth header at all | `401` | `x-relay-auth: required` | `unauthorized` |
| `Proxy-Authorization` with a non-Basic scheme | `401` | `x-relay-auth: required` | `unauthorized` |

Health and fetch (`/health`, `/fetch`) use the shared handler (section 2.7).
Every failure there has an empty body and an `x-relay-error` class:

| Condition | Status | Headers |
| --- | --- | --- |
| `HEAD /health` with a valid credential | `204` | none |
| Any other method on health | `405` | `x-relay-error: method` |
| Unknown route, or a query/fragment on the route | `404` | `x-relay-error: route` |
| Missing, partial or conflicting credential configuration | `403` | `x-relay-error: configuration` |
| Missing or wrong token, or conflicting request credentials | `401` | `x-relay-auth: required`, `x-relay-error: authentication` |
| Attempted Basic failure | `407` | `Proxy-Authenticate: Basic realm="proxy-pool"`, `x-relay-error: authentication` |
| Invalid target/path syntax | `400` | `x-relay-error: destination` |
| Unapproved origin or private host | `403` | `x-relay-error: destination` |
| Unsupported method or upgrade | `405` | `x-relay-error: method` |
| Approved request while egress is disabled | `502` | `x-relay-error: safety-unavailable` |
| Upstream or stream failure | `502` | `x-relay-error: upstream` |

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

### 2.6 Fetch destination primitives (M4)

The core syntax and approval policy, the shared provider handler, the Rust
transport and the local proxy dispatch are implemented. Production provider
egress remains disabled (section 2.7). Shared examples are in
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

### 2.7 Shared fetch handler (M4, provider egress disabled)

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

Vercel packaging is implemented. `workers/vercel-fetch/vercel.json` routes
`/fetch` and `/health` to `/api/relay`, which delegates to the shared handler;
there is no tunnel route. `proxy-pool deploy vercel` packages the adapter and
shared sources, upserts the protected environment values, verifies the
deployment identity and an authenticated health 204, then registers a
fetch-only local endpoint (section 3). No live-provider success is claimed. The
dated provider documentation review and remaining gate are in
`workers/fetch-relay/README.md`.

Local proxy dispatch is in section 1.4: explicit HTTPS absolute-form through a
bound pool, an admission-anchored deadline and no replay after dispatch.

## 3. CLI surface

### 3.1 Implemented

| Command | Flags | Behavior |
| --- | --- | --- |
| `proxy-pool init` | `--config <path>`, `--force` | Refuses an existing file without `--force`; generates 16-character passwords for web and proxy, a 32-byte hex JWT secret, saves hashes, prints the plaintext passwords once |
| `proxy-pool run` | `--config <path>`, `--bind <addr>` | Loads and validates config, overrides the proxy bind, serves until Ctrl-C, drains connections for up to 5 seconds |
| `proxy-pool check` | `--config <path>` | Loads and validates config, prints a summary; it does not test endpoints today |
| `proxy-pool deploy vercel` | `--config <path>`, `--project <name>`, `--origin <https-origin>` (repeatable), `--endpoint-name <name>`, `--token-stdin` | Packages and deploys the Vercel fetch adapter, verifies deployment identity and health, then registers a fetch-only local endpoint |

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

`deploy vercel` requires an existing config (run `init` first). It reads the
provider token from `VERCEL_TOKEN` or, with `--token-stdin`, from stdin; never
from argv. On success it prints two lines, for example
`endpoint ep_0123456789abcdef (vercel-demo) at https://demo-abc.vercel.app` and
`fetch only`, and never a credential. It creates no pool or binding. A repeated
run reuses the endpoint id and stored relay credential. A protected deployment
(redirect) is refused without forwarding a credential or registering locally.
A readiness timeout or failed health check leaves a possible remote deployment
unregistered. A failed config save reports the deployment id and reason and
leaves the config untouched.

Exit codes: 0 on success; 1 on failure, with `proxy-pool: <error>` on stderr.
Logging uses `RUST_LOG` through `EnvFilter`, default `info`.

### 3.2 Planned

| Command | Purpose |
| --- | --- |
| `proxy-pool deploy cf` | Deploy a Cloudflare Worker |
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
