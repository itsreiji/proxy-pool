# Cloudflare WS tunnel

A Cloudflare Worker that upgrades `GET /tunnel` to a WebSocket and streams bytes
to a target TCP socket with `connect()` from `cloudflare:sockets`. It is the
relay half of proxy-pool's M2 tunnel; `proxy-pool-transport` is the client.

## Deploy

```sh
cd workers/cloudflare-tunnel
npx wrangler deploy
npx wrangler secret put MAGPIE_RELAY_TOKEN
```

Use either a token or Basic credentials:

| Binding | Purpose |
| --- | --- |
| `MAGPIE_RELAY_TOKEN` | Shared token, sent as `x-relay-auth: <token>` |
| `MAGPIE_RELAY_USER` + `MAGPIE_RELAY_PASSWORD` | Basic credentials, sent as `Proxy-Authorization: Basic <base64(user:pass)>` |

With no credential binding set, every request is refused with 403: the Worker is
never an open relay. Credentials are compared as SHA-256 digests in constant
time and are never logged or echoed.

## Protocol

| Route | Method | Auth | Success |
| --- | --- | --- | --- |
| `/tunnel` | `GET` with `Upgrade: websocket` | required | `101` upgrade |
| `/health` | `HEAD` | required | `204`, empty body |

Every other request is 404 (unknown path), 405 (wrong method) or 426 (missing
upgrade). `HEAD /health` goes through the same credential check as `/tunnel`, so
it answers 401/407 on bad credentials and 403 when the Worker has none
configured.

| Direction | Frame | Payload |
| --- | --- | --- |
| client -> worker | binary | Handshake, at most 4096 bytes and within 5 s: `{"version":1,"host":"example.com","port":443,"nonce":"<hex>"}` |
| worker -> client | text | `{"ok":true}`, or `{"ok":false,"error":"<code>"}` with an optional `detail` |
| both | binary | Raw tunnel bytes after `ok` |
| both | text | Reserved for control; ignored after `ok` |
| close | - | Closes the target socket and both directions |

Error codes: `version` (protocol mismatch), `handshake` (bad frame, size,
timeout, host or port), `target` (SSRF guard), `connect` (target unreachable).
Auth failures happen before the upgrade: 401 with `x-relay-auth: required`, or
407 with `Proxy-Authenticate: Basic realm="proxy-pool"` when Basic was attempted.

The SSRF guard rejects `localhost`-style names, `*.internal`,
`metadata.google.internal`, and literal IPv4/IPv6 addresses that are loopback,
unspecified, private, link-local, CGNAT, ULA, multicast or reserved, including
IPv4-mapped IPv6 forms.

## Residual risk: DNS rebinding

The guard inspects the hostname string, not what it resolves to. A public name
can resolve to a private address at connect time (DNS rebinding), so the Worker
is only as strong as Cloudflare's resolver and egress policy. The metadata
hostname and literal metadata IP are blocked explicitly; do not treat the guard
as a network boundary on its own.

## Tests

`npm test` runs the Node test suite. No npm install is needed (Node 22 only).

The harness fakes the Workers runtime (`WebSocketPair`, `Response`, `env`, the
`cloudflare:sockets` module via a loader hook) and backs `connect()` with
`node:net`. The happy-path and 1 MiB streaming tests use the hostname
`echo.test`, which only the test sockets shim resolves to the local echo
server: the full production path (auth, handshake, guard, connect, pipe) runs
with no test hook in the Worker. The only export beyond the default handler is
the pure `isPublicTarget` predicate, which is unit-tested directly; there is no
bypass flag.

`node --test test/` does not scan a directory on Node 22, hence the
`test/*.test.mjs` glob in the script.
