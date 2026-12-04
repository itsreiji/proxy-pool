# Relay tunnel

proxy-pool carries `CONNECT` through the Cloudflare Worker in
`workers/cloudflare-tunnel/` over a WebSocket. The Rust client is
`proxy-pool-transport` (`WsTunnel`); the Worker opens the target with
`connect()` from `cloudflare:sockets` and pipes bytes both ways.

## Deploy the Worker

```sh
cd workers/cloudflare-tunnel
npx wrangler deploy
npx wrangler secret put MAGPIE_RELAY_TOKEN   # or the two Basic secrets
```

`wrangler.toml` holds the Worker name and entry point. No npm install is
needed: Node 22 only, no packages.

## Worker environment

| Binding | Purpose |
| --- | --- |
| `MAGPIE_RELAY_TOKEN` | Shared token, sent by the client as `x-relay-auth: <token>` |
| `MAGPIE_RELAY_USER` + `MAGPIE_RELAY_PASSWORD` | Basic credentials, sent as `Proxy-Authorization: Basic <base64(user:pass)>` |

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

## Protocol

`GET /tunnel` with `Upgrade: websocket` is the tunnel route (plus the health
and disabled fetch route below). Tunnel auth failures happen before
the upgrade: 401 with `x-relay-auth: required`, or 407 with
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

M4 Task 2 makes health authenticate first. Its configuration must contain
exactly one complete credential form; partial or conflicting forms are 403,
and simultaneous token and Basic request headers are 401. `/tunnel` keeps its
existing auth and behavior. Health failures now carry a sanitized
`x-relay-error` marker and empty body.

## Fetch handler, disabled provider egress (M4 Task 2)

Cloudflare `/fetch` and the Vercel function adapter use
`workers/fetch-relay/`. They authenticate before body access, apply their own
exact HTTPS-origin approvals, and fail with 502 `safety-unavailable` before
any resolution or dial because no provider connector has passed the safety
gate. No setting enables production fetch. HEAD health remains 204 and must
not be treated as proof of usable fetch. Local fake tests cover streaming,
header isolation, no redirects, public-address classification and cancellation;
they do not prove provider enforcement. Configuration and the current provider
blocker are detailed in `workers/fetch-relay/README.md`. Proxy fetch dispatch
and Vercel deployment remain later M4 tasks.

## Residual risk: DNS rebinding

The SSRF guard inspects the hostname string, not what it resolves to. A public
name can resolve to a private address at connect time (DNS rebinding), so the
Worker is only as strong as Cloudflare's resolver and egress policy.
`localhost`-style names, `*.internal`, `metadata.google.internal` and literal
loopback, private, link-local, CGNAT, ULA or metadata IPs (including
IPv4-mapped IPv6 forms) are rejected, but the guard is not a network boundary
on its own.
