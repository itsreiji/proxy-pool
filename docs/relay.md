# Relay tunnel and fetch relay

proxy-pool carries `CONNECT` through the Cloudflare Worker in
`workers/cloudflare-tunnel/` over a WebSocket. The Rust client is
`proxy-pool-transport` (`WsTunnel`); the Worker opens the target with
`connect()` from `cloudflare:sockets` and pipes bytes both ways.

Explicit HTTPS absolute-form requests use the fetch relay instead: the same
Cloudflare Worker, or the Vercel function in `workers/vercel-fetch/`, served by
the shared handler in `workers/fetch-relay/`. The Rust transport is
`proxy-pool-transport` (`FetchClient`). `CONNECT` stays an opaque tunnel and
the two paths never convert into each other.

## Deploy the Worker

```sh
cd workers/cloudflare-tunnel
npx wrangler deploy
npx wrangler secret put MAGPIE_RELAY_TOKEN   # or the two Basic secrets
```

`wrangler.toml` holds the Worker name and entry point. No npm install is
needed: Node 22 only, no packages.

For the Vercel adapter, use `proxy-pool deploy vercel` (see
`docs/specs/DEPLOYMENT-PLAN.md`): it packages `workers/vercel-fetch/` with the
shared handler, deploys it and registers the fetch-only endpoint.

## Worker environment

| Binding | Purpose |
| --- | --- |
| `MAGPIE_RELAY_TOKEN` | Shared token, sent by the client as `x-relay-auth: <token>` |
| `MAGPIE_RELAY_USER` + `MAGPIE_RELAY_PASSWORD` | Basic credentials, sent as `Proxy-Authorization: Basic <base64(user:pass)>` |
| `MAGPIE_RELAY_ALLOWED_ORIGINS` | JSON array of exact HTTPS origins approved for fetch; empty or invalid approves nothing |
| `MAGPIE_RELAY_BASE_PATH` | Optional route prefix for `/fetch` and `/health` |

Set one form or the other: the client sends `x-relay-auth` when `token` is
configured, otherwise Basic credentials. With no credential binding set every
request is refused with 403; the Worker is never an open relay. Credentials
are compared as SHA-256 digests in constant time and are never logged or
echoed.

## Config

```toml
[relay]
enabled = true
url = "https://magpie-relay-1.example.workers.dev"
token = "..."          # or username/password instead
username = ""
password = ""
timeout_ms = 10000
```

`url` accepts `http`, `https`, `ws` and `wss`; `http` is normalized to `ws`
and `https` to `wss`, and `/tunnel` is appended when the path is empty or `/`.
It must not embed credentials, a query or a fragment. `timeout_ms` (default
10000, minimum 1000) bounds the WebSocket connect and the handshake; `CONNECT`
setup uses the smaller of it and `connect_timeout_ms`. `proxy-pool check`
prints `relay: <host>:<port> (tunnel)`, `relay: <host> (tunnel)` when the
scheme has no known default port, or `relay: disabled`; never the credentials.

`[relay]` is the legacy single-relay path. Fetch endpoints are configured in
`[[endpoints]]` (see `docs/pools.md`): an HTTPS relay URL, credentials,
`capabilities` including `fetch`, and `allowed_origins`. The local approval
list and the relay's own `MAGPIE_RELAY_ALLOWED_ORIGINS` are independent; an
origin must be approved by both to be fetched.

## Protocol

`GET /tunnel` with `Upgrade: websocket` is the tunnel route (plus the fetch and
health routes below). Tunnel auth failures happen before the upgrade: 401 with
`x-relay-auth: required`, or 407 with
`Proxy-Authenticate: Basic realm="proxy-pool"` when Basic was attempted.

The first client frame is BINARY JSON, at most 4096 bytes and within 5 s:

```json
{"version":1,"host":"example.com","port":443,"nonce":"<hex>"}
```

The Worker replies with a TEXT frame:

```json
{"ok":true}
```

or

```json
{"ok":false,"error":"<code>"}
```

| Error code | Meaning |
| --- | --- |
| `version` | Protocol mismatch; the detail names both versions |
| `handshake` | Bad frame type, JSON, size, timeout, host or port |
| `target` | The SSRF guard rejected the target |
| `connect` | The target could not be reached |

After `ok`, BINARY frames carry raw tunnel bytes in both directions and TEXT
frames are reserved for control; a close closes the target socket and both
directions. Reads return partial frame payloads: no whole-tunnel buffering.

## Health route

`HEAD /health` is the probe the pool health monitor sends (see
`docs/pools.md`). It uses the shared fetch-handler authentication and never
opens a target socket; it only proves the Worker is reachable and the
credential works.

- `204` with an empty body when the credential is accepted.
- `401` with `x-relay-auth: required` for a missing or wrong token.
- `407` with `Proxy-Authenticate: Basic realm="proxy-pool"` for a wrong Basic
  credential.
- `403` when the Worker has no credential configured.

Any other method on `/health` is `405`.

M4 health is served by the shared fetch handler (below). Its configuration
must contain exactly one complete credential form; partial or conflicting
forms are 403, and a request carrying both token and Basic headers is 401.
`/tunnel` keeps its existing auth and behavior. Health failures carry a
sanitized `x-relay-error` marker and an empty body.

## Fetch relay (M4)

Cloudflare `/fetch` and `/health`, and the Vercel function routes `/fetch` and
`/health`, are served by `workers/fetch-relay/`. The Vercel adapter has no
tunnel route; `/tunnel` remains Cloudflare-only.

### Routes

| Route | Method | Purpose |
| --- | --- | --- |
| `<base>/fetch` | `GET`, `HEAD`, `POST`, `PUT`, `PATCH`, `DELETE`, `OPTIONS` | One origin request (`HEAD` is an origin request, not a health probe) |
| `<base>/health` | `HEAD` | Authenticated reachability probe, empty `204` |

`<base>` is empty by default. On the relay set `MAGPIE_RELAY_BASE_PATH` (for
example `/relay`); on the local endpoint put the same prefix in the endpoint
URL (`https://relay.example/relay`), because the client appends `/fetch` to
that base. Neither route accepts a query or fragment. `CONNECT`, `TRACE`,
extension methods and protocol upgrades are rejected.

### Wire headers

The local transport sends one request to `<base>/fetch`:

| Header | Value |
| --- | --- |
| `x-relay-target` | Exactly one canonical ASCII HTTPS origin, at most 2048 bytes, with no path, query, fragment or credentials |
| `x-relay-path` | Exactly one escaped path and optional query, at most 8192 bytes, starting with one `/` |
| `x-relay-auth` or `Proxy-Authorization: Basic` | Endpoint credential, matching the configured form |

Duplicate header values are rejected, not merged. Path escapes are preserved
byte for byte; the parser never decodes and rejoins a path. Dot-segment
normalization, authority-bearing paths, an escaped leading slash, backslashes
and escaped control bytes are rejected.

### Approving an origin at both ends

An origin must be approved twice, independently:

1. Local endpoint: `allowed_origins = ["https://api.example"]` in
   `[[endpoints]]`. Empty approves nothing; one invalid entry rejects the
   configuration.
2. Relay: `MAGPIE_RELAY_ALLOWED_ORIGINS='["https://api.example"]'` (a JSON
   array). Empty approves nothing; one invalid entry invalidates the whole
   list.

Both lists use the same exact canonical-origin syntax (lowercase host,
implicit `:443` omitted, non-default ports exact). There is no wildcard,
suffix or subdomain matching. `Authorization` from the client is an origin
header and never authenticates the relay.

### Response handling

- The origin status is returned unchanged, including `3xx` with its
  `Location`; redirects are never followed and there is no retry.
- Both directions remove hop-by-hop and `Connection`-nominated fields, proxy
  credentials and challenges, forwarding identity, `Host`, `Content-Length`
  and every `x-relay-*` header. Origin end-to-end fields are preserved.
- Relay-generated failures have an empty body and a reserved `x-relay-error`
  class: `configuration`, `authentication`, `route`, `method`, `destination`,
  `safety-unavailable` or `upstream`. An origin cannot supply that marker;
  stream errors say only `relay stream failed`.

### Current egress limitation

Production fetch is hard-disabled. `workers/fetch-relay/src/egress.js` has no
resolver, socket or fetch implementation, and no environment setting or
request header enables one. An authorized, approved request returns empty
`502` with `x-relay-error: safety-unavailable` before body access or any
dial. Authenticated health `204` proves reachability and credentials only; it
is not evidence of egress safety.

The provider must enforce validated public destination addresses at
connection time and verify TLS identity for the approved host. That boundary
is not yet verified for Cloudflare Workers or Vercel, so local fake tests
prove the handler contract, not provider safety. The dated provider
documentation review is in `workers/fetch-relay/README.md`. No live
deployment or provider success is claimed.

Local dispatch, the routing matrix, the admission-anchored deadline and
no-replay rules are in `docs/pools.md`. Vercel packaging and deployment are in
`docs/specs/DEPLOYMENT-PLAN.md`.

## Residual risk: DNS rebinding

The SSRF guard inspects the hostname string, not what it resolves to. A public
name can resolve to a private address at connect time (DNS rebinding), so the
Worker is only as strong as Cloudflare's resolver and egress policy.
`localhost`-style names, `*.internal`, `metadata.google.internal` and literal
loopback, private, link-local, CGNAT, ULA or metadata IPs (including
IPv4-mapped IPv6 forms) are rejected, but the guard is not a network boundary
on its own.

The fetch path has the same residual risk plus a stronger requirement: the
provider must bind the connection to validated public addresses and verify TLS
identity for the approved host. A Vercel Node.js connector implementing that
contract exists in `workers/vercel-fetch/src/egress.js`, but it is not enabled:
no deployed runtime has proven the pinned peer address, so production fetch
still refuses before dialing and the limitation is closed by refusal rather
than by the guard.
