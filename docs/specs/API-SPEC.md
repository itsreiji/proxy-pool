# API specification

Status: proxy client API and Worker relay protocol implemented (M1-M4, listeners M6); CLI
implemented for `init`, `run`, `check` and `deploy vercel`; web API implemented
(M5-M6, section 4). Remaining planned behavior is labeled below.
Production provider fetch egress is disabled (section 2.7).

## 1. Proxy client API (implemented)

### 1.1 Listener and request forms

HTTP, HTTPS and SOCKS5 share `[proxy].bind` (default `127.0.0.1:3333`), each
gated by its protocol flag with no fallthrough when disabled. HTTP/HTTPS use
HTTP/1.1 with keep-alive; HTTPS terminates TLS with the configured cert/key
and no ALPN. One `max_connections` semaphore covers admission, negotiation and
setup. Detached CONNECT tunnels release admission only after HTTP upgrade or
the SOCKS5 success reply and handoff. Negotiation and pending SOCKS5 work are
bounded and shutdown-aware.

| Form | Example | Handling |
| --- | --- | --- |
| CONNECT | `CONNECT example.com:443 HTTP/1.1` | Opens a TCP or relay tunnel, replies 200, copies bytes |
| Absolute-form, legacy path | `GET http://example.com/path HTTP/1.1` | Forwarded directly as an HTTP request |
| Absolute-form, bound pool | `GET https://api.example/v1 HTTP/1.1` | HTTPS fetch through an eligible member; HTTP targets are 502 with zero egress |
| Origin-form, other method | `GET /path HTTP/1.1` | 400 |

### 1.2 Authentication

HTTP auth applies to every request when `[proxy].password_hash` is set; when it is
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

SOCKS5 requires offered method 2 (RFC 1929) when a password hash is configured,
otherwise offered method 0. No compatible method gets [5,255] and close; it
never downgrades configured auth. RFC 1929 compares the username in constant
time and runs Argon2id verification regardless of the username result. Failure
gets [1,1] and close. CONNECT accepts IPv4, safe nonempty ASCII domains (passed
unchanged to the Worker without local resolution), and IPv6, with a nonzero
port. BIND/UDP/unknown commands get reply 7; unsupported address types get 8;
malformed requests and route failures get 1, except setup timeouts get 6.
CONNECT success gets 0. Request replies use bound address `0.0.0.0:0` and the
same `socks5` binding, fail-closed routing and shared retry pipeline as HTTP.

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
(`resolve(listener.id())`; detection supplies `http`, `https` or `socks5`): a bound
pool selects among its enabled, healthy,
tunnel-capable members, sharing one `connect_timeout_ms` budget across at most
8 attempts and at most `1 + max_retries` tries per endpoint. A failure before
the Worker confirms the target may fail over; a confirmed tunnel is never
replayed. An unbound or unusable pool is 502, never a direct connection, unless
the binding sets `allow_legacy_fallback = true`. When no pools are configured
the `[relay]` path above still applies.

Binding clients accepted by the management API are `*`, `http`, `https` and
`socks5`. Accepting a binding id does not enable that listener protocol.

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
| `proxy-pool run` | `--config <path>`, `--bind <addr>`, `--no-web` | Loads and validates config, overrides the proxy bind, starts the proxy and the web console on `[web].bind` (unless `--no-web`), serves until Ctrl-C, drains both for up to 5 seconds |
| `proxy-pool check` | `--config <path>` | Loads and validates config, prints a summary; it does not test endpoints today |
| `proxy-pool deploy vercel` | `--config <path>`, `--project <name>`, `--origin <https-origin>` (repeatable), `--endpoint-name <name>`, `--token-stdin` | Packages and deploys the Vercel fetch adapter, verifies deployment identity and health, then registers a fetch-only local endpoint |
| `proxy-pool deploy cf` | `--config <path>`, `--account <id>`, `--worker <name>`, `--kind tunnel\|fetch`, `--origin <https-origin>` (repeatable, fetch only), `--endpoint-name <name>`, `--token-stdin` | Uploads the Cloudflare Worker module bundle (WS tunnel or fetch relay), resolves the workers.dev endpoint, verifies an authenticated health 204, then registers a tunnel or fetch endpoint |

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
| `proxy-pool pool list\|add\|remove\|test` | Manage and test pools |
| `proxy-pool status` | Endpoint health summary |
| `proxy-pool import <file>` | Import endpoints and pools |

PLAN 8 also lists `--log-level` and `--json`; these are not implemented
today. `--no-web` is implemented.

## 4. Web API (implemented M5, observability and settings edits M6)

The axum server listens on `[web].bind` (default `127.0.0.1:8787`) and serves
the Dioxus client-side bundle plus a JSON API under `/api`. `proxy-pool run`
starts it with the proxy; `--no-web` disables it. The contract is plain JSON
REST, a recorded deviation from the server-function wording in PLAN 4.2:
client-side rendering has no SSR benefit, and REST is testable with
`tower::ServiceExt` without a Dioxus runtime. The CLI can use the same API.

### 4.1 Authentication and session

- `POST /api/login` takes `{username, password}`, compares `[web].username`
  in constant time and verifies `[web].password_hash` with Argon2id.
- On success it sets a `pp_session` cookie: an HS256 JWT with `sub`,
  `iat` and `exp`, `HttpOnly`, `SameSite=Strict`, `Path=/`, TTL
  `jwt_ttl_minutes` (default 720). `POST /api/logout` clears it.
- `[web].jwt_secret` is generated on first start when absent and persisted
  atomically with 0600; if it cannot be saved the web server refuses to start.
- Five login failures per minute per client address are allowed, then 429
  with `Retry-After`; a success resets the count.
- State-changing requests are checked for same origin (`Origin`/`Referer`
  when present).
- `/api/*` is open only when `[web].password_hash` is none AND the bind is
  loopback. A non-loopback bind without a password is refused at startup.
  `/healthz` is always unauthenticated.

### 4.2 Routes

| Method and path | Purpose |
| --- | --- |
| `POST /api/login` | Log in and set the session cookie |
| `POST /api/logout` | Clear the session cookie |
| `GET /api/session` | Current user and expiry (`SessionInfo`) |
| `GET /api/overview` | Legacy endpoint totals and full since-start traffic route rows |
| `GET /api/connections` | Live dispatches, ordered by connection id |
| `GET /api/logs` | Redacted in-memory logs, newest first, minimum level and limit filters |
| `GET /api/logs/download` | Chronological redacted logs as a text attachment |
| `GET /api/endpoints` | Registry rows; filters `q`, `kind`, `enabled`, `health`, `sort`, `order` |
| `POST /api/endpoints` | Create a manual endpoint |
| `PATCH /api/endpoints/{id}` | Edit; blank auth keeps the stored secret |
| `DELETE /api/endpoints/{id}` | 409 while a pool or binding uses it |
| `POST /api/endpoints/{id}/test` | Manual health probe; reports only |
| `POST /api/endpoints/{id}/route-test` | Open and close one diagnostic tunnel; reports only |
| `POST /api/endpoints/bulk` | Enable, disable or test a set of ids |
| `GET /api/pools` | Pools with members |
| `POST /api/pools` | Create a pool |
| `PATCH /api/pools/{id}` | Edit strategy, window, members, enabled |
| `DELETE /api/pools/{id}` | 409 while a binding uses it |
| `POST /api/pools/{id}/test` | Bounded fan-out test over members |
| `GET /api/bindings` | Bindings list |
| `PUT /api/bindings/{client}` | Replace a binding (ordered pool ids, legacy fallback) |
| `DELETE /api/bindings/{client}` | Remove a binding |
| `GET /api/settings` | Listener, credential presence, relay and version summary |
| `PATCH /api/settings/proxy` | Save proxy listener and credential edits for restart |
| `PATCH /api/settings/web` | Save web listener and credential edits for restart |
| `GET /api/export` | Config as TOML; secrets only when explicitly confirmed |
| `POST /api/import` | Merge endpoints, pools and bindings from TOML |
| `POST /api/deploy/vercel` | Deploy the Vercel fetch relay and register the endpoint |
| `POST /api/deploy/cloudflare` | Deploy a Cloudflare tunnel or fetch relay and register the endpoint |
| `GET /healthz` | Unauthenticated liveness |

Connections, logs and log downloads use the same session guard as the other
protected API routes, including the loopback-only open mode. Bearer-only
requests do not authenticate: the existing guard accepts the session cookie.

### 4.3 Resources and DTOs

- DTOs live in `proxy_pool_core::api`, shared by server and UI. `Json<Config>`
  is never returned.
- `EndpointSummary` is `{id, name, kind, endpoint, capabilities,
  allowed_origins, enabled, health, in_flight, attempts, successes, failures,
  latency_ms, hasToken, hasPass}`. `hasToken`/`hasPass` are presence flags;
  no credential is ever serialized.
- `GET /api/endpoints` filters: `q` matches name, id or URL case-insensitively;
  `kind` is `cloudflare` or `vercel`; `enabled` is `true` or `false`; `health`
  is `unknown`, `healthy` or `dead`; `sort` is `name`, `id`, `kind` or `health`;
  `order` is `asc` or `desc`. An invalid value is a 400.
- Binding clients accepted: `*`, `http`, `https` and `socks5`. Any other client is a 400
  naming the accepted set.
- `POST /api/endpoints/bulk` takes `{ids, action}` with `action` `enable`,
  `disable` or `test`, and returns one `{id, status, latency_ms, error}` per
  id.
- Manual tests return `EndpointTestReport {status, latency_ms, error}` or
  `PoolTestReport {pool_id, members: [{endpoint_id, endpoint_name, status,
  latency_ms, error}]}`. A pool test probes at most four members at a time.
  Both never write routing health.
- `POST /api/endpoints/{id}/route-test` accepts
  `RouteTestRequest {host?: string, port?: u16}` as a JSON object. Omitted or
  null fields default independently to `example.com` and `443`. The host is
  an ASCII DNS hostname (labels of 1..=63 alphanumeric/hyphen characters,
  no leading/trailing hyphen, at most 253 bytes excluding one optional final
  dot), IPv4 literal, or IPv6 literal (bare or bracketed). It is not a URL or
  authority: credentials, paths, query/fragment, explicit port in `host`,
  whitespace, controls, zone ids and non-ASCII input are refused. Port zero,
  invalid JSON/types, duplicate or unknown fields return non-reflecting 400
  envelopes.
- Route tests require a known endpoint (otherwise 404) with `tunnel`
  capability (otherwise 400). Like the manual health test, an explicit test
  may use a disabled or unhealthy endpoint, independently of pool eligibility;
  it never enables the endpoint. The target guard refuses localhost and its
  subdomains case-insensitively, including a final dot, local-only names under
  `local`, `home.arpa` and `internal`, metadata names (`metadata`,
  `metadata.google`, `instance-data` and their subdomains),
  and the tunnel Worker's rejected IP ranges and numeric aliases (section 2.5).
  Metadata/platform addresses `168.63.129.16` and `192.0.0.192` are also refused.
  The same IPv4 policy applies to mapped, compatible, translated and NAT64 IPv6
  forms. Documentation ranges, including `203.0.113.10` and `2001:db8::/32`,
  remain allowed; this is not the fetch policy's stricter public-address test.
- A valid route test returns HTTP 200 with
  `RouteTestReport {ok: bool, latency_ms: u64, error: string | null}`, including
  when the tunnel fails or times out. It opens exactly one `WsTunnel` through
  the selected endpoint, using its unchanged URL, credentials and `timeout_ms`
  as a deadline covering the whole setup, then drops the tunnel without sending
  application payload. There are no retries, failover or direct fallback.
  Success has a null error; failures use fixed sanitized messages, never raw
  provider text, URLs or credentials. No health, traffic, latency/EWMA,
  in-flight, pool counters or connection-registry entries are written.
- Route tests use the existing session-cookie and same-origin guards, including
  loopback-only open mode. The server does not resolve target hostnames. The
  Worker/provider remains responsible for DNS and connection-time destination
  enforcement; the tunnel Worker's hostname-only guard has the residual DNS
  rebinding risk described in section 2.5. This API does not establish a new
  DNS safety guarantee.
- The Vercel deploy request is `DeployVercelRequest {project, origins,
  endpoint_name, token}`. The token is used once, never stored in the config
  and never returned; `Debug` redacts it. The response is
  `DeployVercelResponse {endpoint_id, endpoint_name, endpoint_url, updated}`.
- `GET /api/settings` returns `SettingsSummary {version, log_level, web,
  proxy, relay}`. Credentials and TLS files appear as presence flags
  (`has_password`, `has_token`, `has_pass`, `has_tls_cert`, `has_tls_key`),
  never as values or paths.
- The safe listener summaries also include saved `proxy.connect_timeout_ms`
  and `web.jwt_ttl_minutes`, so editable fields do not invent defaults. The
  shared PATCH DTOs serialize only present fields; kept passwords and paths
  are omitted by the UI.
- Both settings PATCH routes return that same safe `SettingsSummary` for the
  saved config. Proxy input fields are `bind`, `http`, `https`, `socks5`,
  `username`, `password`, `tls_cert`, `tls_key`, `connect_timeout_ms`, and
  `max_connections`. Web input fields are `bind`, `username`, `password`, and
  `jwt_ttl_minutes`. All fields are optional; omitted or null fields keep their
  stored values. `max_connections` must be 1..=1,000,000 and `jwt_ttl_minutes`
  1..=10,080, enforced by `Config::validate` for API edits and config loads. An empty password keeps the hash; a nonempty value is hashed
  with Argon2id and is never returned. Empty TLS path strings clear the path;
  nonempty strings set it. TLS files are loaded on restart, not during the edit.
- Settings inputs reject unknown fields, including `jwt_secret` and
  `password_hash`, with a non-reflecting 400. Malformed JSON, invalid field
  types and invalid IP socket addresses also return non-reflecting 400 envelopes.
  The resulting schema-1 config is validated and atomically saved before it is
  published in memory. Validation or save failure leaves disk and memory
  unchanged; save failures return a non-reflecting 500.
- All listener edits, including web credentials and session TTL, apply only
  after restart. The running listener and auth state are not refreshed: current
  sessions remain valid, and login continues to use the startup credentials
  until restart. The stored JWT secret is unchanged by these edits.
- `ImportReport {imported_endpoints, imported_pools, imported_bindings}`.
- `Overview` retains `totals`, `endpoints` and `generated_at`, and adds
  `routes: Vec<TrafficRow>`. Legacy `totals` still sum retained endpoint stats,
  with the mean of sampled endpoint latencies; they do not include direct traffic.
- `TrafficRow` is `{route, kind, id, upload_bytes, download_bytes, attempts,
  known_upload_attempts, complete_download_attempts, send_failures,
  cancelled_downloads, download_errors}`. Counters are unsigned 64-bit integers.
  Rows are ordered: `Overall` (`kind: "overall"`, null id), the union of
  configured and retained pool rows sorted by id
  (`Pool <configured-name-or-id>`, `kind: "pool"`), `Direct`
  (`kind: "direct"`, null id), configured endpoints in configuration order
  (their name, `kind: "endpoint"`), then retained endpoint ids absent from config
  sorted by id (`Removed <id>`, `kind: "removed"`). Pool and endpoint ids are
  non-null; removed pool counters remain pool rows. Overview reads never mutate
  shared counter registries: configured ids missing runtime counters render
  zero snapshots without inserting entries. Existing runtime entries survive
  removal; never-used dynamic ids need not persist as removed rows. All counters
  reset on restart.
- Route counters are separate cuts: after writers quiesce, overall equals
  direct plus all retained pool subtotals. Endpoint rows are not a pool sum:
  an endpoint may be shared by several pools. Active snapshots are not an
  atomic transaction across rows or columns.
- `ConnectionSummary` is `{id, client, listener, target, pool, endpoint, state,
  duration_ms, up_bytes, down_bytes}`. Targets are already sanitized host:port,
  never credential-bearing URLs. Connecting and active dispatches are listed;
  dropping the dispatch owner removes its row. Route ids are initially null.
  The registry holds at most 4096 dispatches. Overflow omits a row and increments
  the dropped-entry counter, but never blocks the connection or its traffic counts.
- `LogEntrySummary` is `{timestamp_ms, level, target, message}`. `timestamp_ms`
  is Unix milliseconds; entries come from the shared redacted buffer, newest
  first. `level` is a case-insensitive minimum threshold: `trace`, `debug`,
  `info`, `warn` or `error`. Omitted level includes all buffered levels.
  `limit` defaults to 200; unsigned integer values are clamped to 1..=1000.
  Invalid levels or limits return a non-reflecting 400 error envelope.
- Log download accepts the same level filter and renders all matching retained
  entries, oldest first, without the JSON listing's default 200 limit. Fields
  containing CR/LF are escaped as `\\r`/`\\n`. It returns
  `Content-Type: text/plain; charset=utf-8` and
  `Content-Disposition: attachment; filename="logs.txt"`. Empty buffers yield an
  empty JSON array or empty attachment respectively.
- The shared buffer retains 1000 entries with messages capped at 4096 bytes.
  Its tracing layer captures DEBUG and higher independently of stderr's
  `RUST_LOG` (default info); selecting Trace cannot recover uncaptured events.
  Sensitive field names and registered secret values are masked in the buffer,
  not by the standard stderr formatter. Do not infer that arbitrary dependency
  TRACE diagnostics on stderr are scrubbed. No credentials belong in query
  parameters or download URLs; these APIs authenticate with the session cookie.

### 4.4 Export and import

`GET /api/export` returns the full config as `application/toml` with
`Cache-Control: no-store` and every secret redacted by default (web and proxy
password hashes, JWT secret, relay token and password, endpoint token or
password).

Secrets are included only when both conditions hold:

1. the query is `?secrets=true` (absent and `false` redact; any other value is
   a 400), and
2. the request carries `X-Export-Secrets: confirm`.

`?secrets=true` without the header is a 400. The redacted export keeps the
non-secret shape, including endpoint ids, names and Basic usernames.

`POST /api/import` accepts a TOML body (the same shape as an export). It
merges endpoints, pools and bindings by id and returns 409 on a duplicate id,
name or binding client without writing anything. It never applies imported
`[web]`, `[proxy]` or `[relay]` sections. An endpoint with empty credentials
is refused with a 400 that names the endpoint, because a redacted export
cannot be imported as is. Binding clients are checked against the current
allowlist.

### 4.5 Errors

Every error is `{ "error": "<code>", "message": "<human text>" }` with no
credential, request URL with query, or raw provider error in the message.

| Status | Code | When |
| --- | --- | --- |
| 400 | `bad_request` | Invalid body, filter value, config or TOML |
| 401 | `unauthorized` | No valid session |
| 403 | `forbidden` | Refused action, or a foreign origin |
| 404 | `not_found` | Unknown resource or API route |
| 409 | `conflict` | Delete or import conflicts with existing state |
| 429 | `rate_limited` | Login rate limit; carries `Retry-After` |
| 500 | `internal` | A failure on the server side |

### 4.6 M6 console scope and remaining work

- The listeners and credentials view edits proxy/web settings and rotates
  write-only passwords. Every edit applies after restart, not as hot auth or
  live rebind. TLS certificate/key presence is returned, never path readback.
- `/api/connections`, `/api/logs` and `/api/logs/download` are implemented in M6
  Task 11. The connections UI ships in M6 Task 14; the process-wide endpoint
  Logs tab and authenticated, minimum-level Download ship in Task 15.
- The route-test API is implemented in M6 Task 13. Task 15 adds the console
  control for tunnel-capable endpoints, including disabled/dead endpoints;
  its result does not update routing health or traffic counters.
- The M6 Task 14 traffic card consumes the full route rows from Task 11
  (see `docs/specs/SRS.md` FR-066 and FR-100), with manual refresh, no timer.
- Local implementation and automated fixtures do not approve a real provider,
  deployment or live magpie client. Provider fetch egress remains disabled;
  proxy-auth rate limiting, JSON logs, the legacy body deadline and daily
  persistence remain deferred/partial/open as recorded in the SRS and
  verification document.
