# Endpoint pools

A pool turns the relay set into a routed group: a `CONNECT` is routed by
binding to a pool, and the pool picks one healthy tunnel-capable endpoint. An
explicit HTTPS absolute-form request is routed by the same binding to one
healthy fetch-capable endpoint that approves its exact origin. The legacy
`[relay]` path stays in place when no pools are configured. The Rust side is
`proxy-pool-core` (`Registry`, `Strategy`, `HealthState`) and
`proxy-pool-proxy` (`PoolRuntime`, in `crates/proxy`).

## Model

| Term | Meaning |
| --- | --- |
| Endpoint | One relay deployment (Cloudflare Worker or Vercel function): an `https` root URL, credentials, capabilities and limits. Identified by an `ep_` id; generated ids use 16 lowercase hex chars after the prefix. |
| Pool | An ordered set of endpoint members selected by one strategy. Identified by a `pool_` id; generated ids use 16 lowercase hex chars after the prefix. |
| Member | A reference from a pool to an endpoint, with `enabled` and `weight`. An endpoint may belong to several pools. |
| Binding | Maps a client to an ordered list of pools. `client = "*"` is the default; an exact client (a listener id such as `http`) overrides it. |

Names are unique case-insensitively within their kind. References are
validated at load time: a member must name an existing endpoint, a binding an
existing pool, and each client appears in at most one binding.

## Config

The arrays are additive to schema 1: a config without them loads unchanged
and keeps routing through `[relay]`.

```toml
[relay]
enabled = false
url = ""
token = ""
timeout_ms = 10000

[[endpoints]]
id = "ep_0123456789abcdef"
name = "cloudflare-1"
kind = "cloudflare"
endpoint = "https://magpie-relay-1.example.workers.dev"
capabilities = ["tunnel"]
auth = { type = "token", token = "<worker token>" }
enabled = true
timeout_ms = 20000
max_retries = 1
max_concurrent = 32
health_interval_s = 60

[[endpoints]]
id = "ep_fedcba9876543210"
name = "cloudflare-2"
endpoint = "https://magpie-relay-2.example.workers.dev"
capabilities = ["tunnel"]
auth = { type = "basic", user = "relay", pass = "<worker password>" }

[[pools]]
id = "pool_0123456789abcdef"
name = "default"
strategy = "round-robin"
sticky_window_minutes = 30
enabled = true

[[pools.members]]
endpoint = "ep_0123456789abcdef"
weight = 1

[[pools.members]]
endpoint = "ep_fedcba9876543210"
weight = 2

[[bindings]]
client = "*"
pool_ids = ["pool_0123456789abcdef"]
allow_legacy_fallback = false
```

A fetch endpoint adds an exact origin approval. A Vercel member is fetch-only:

```toml
[[endpoints]]
id = "ep_0011223344556677"
name = "vercel-1"
kind = "vercel"
endpoint = "https://relay.example.vercel.app"
capabilities = ["fetch"]
allowed_origins = ["https://api.example"]
auth = { type = "token", token = "<relay token>" }
```

Endpoint fields (`EndpointConfig`):

| Field | Default | Meaning |
| --- | --- | --- |
| `id` | required | Unique; the `ep_` prefix is required, generated ids use 16 lowercase hex chars after it |
| `name` | required | Human name, unique case-insensitively |
| `kind` | `cloudflare` | `cloudflare` or `vercel`; a Vercel endpoint is fetch-only |
| `endpoint` | required | Worker root URL: `https`, a host, no credentials, query or fragment |
| `capabilities` | required | Non-empty, no duplicates: `tunnel`, `fetch` |
| `auth` | required | `{ type = "token", token = ... }` or `{ type = "basic", user = ..., pass = ... }`; the struct default is an empty token, which validation rejects |
| `allowed_origins` | `[]` | Exact canonical ASCII HTTPS origins, with no path, query, fragment or credentials; default port 443 is omitted, other ports are exact. Invalid entries reject the config. Empty authorizes no fetch; not used by the tunnel path. The relay must independently approve the same origin. |
| `enabled` | `true` | Whether the pool may select it |
| `timeout_ms` | `20000` | Per-attempt cap; at least 1000 |
| `max_retries` | `1` | Extra tries per endpoint, at most 8 |
| `max_concurrent` | `32` | Relay exchanges allowed through the endpoint at once (tunnels or fetch requests); at least 1 |
| `health_interval_s` | `60` | Base probe interval; at least 1 |

Pool fields: `strategy` (default `round-robin`), `sticky_window_minutes`
(default 30), `enabled` (default `true`). A member has `enabled` (default
`true`) and `weight` (default 1, at least 1). A binding has `client` (default
`*`), `pool_ids` (default empty) and `allow_legacy_fallback` (default
`false`).

`proxy-pool check` prints `pool endpoints: <n>`, `pools: <n>` and
`bindings: <n>` for the loaded config, never a credential.

## Strategies

One strategy per pool, set with `strategy`:

| Strategy | Key | Selection |
| --- | --- | --- |
| `round-robin` | - | Cycles the candidates in order |
| `random` | - | Uniform choice |
| `least-used` | in-flight | Fewest in-flight exchanges; ties rotate |
| `weighted` | member `weight` | Weighted random over the candidates |
| `sticky` | `CONNECT` host or fetch origin | Reuses the endpoint for the same target within `sticky_window_minutes` |
| `session` | peer address | Reuses the endpoint for the same client within the window |
| `latency` | measured latency | Lowest sample; ties rotate; rotates when no candidate has a sample |

`sticky` and `session` remember endpoint ids until they expire. The map is
bounded to 4096 entries: expired entries are pruned on insert and the oldest
entry is evicted when it is still full.

## Resolution and fail closed

The listener id `http` is the client key. Resolution is shared by `CONNECT` and
absolute-form requests:

1. Use the exact binding for the client, otherwise the `*` binding.
2. Walk the binding's `pool_ids` in order and take the first pool that exists
   and is enabled.
3. A binding with no usable pool answers `502 no usable pool for this client`,
   unless `allow_legacy_fallback = true`, which uses the legacy path instead.
4. No matching binding: the legacy path when no pools are configured,
   otherwise `502`.

The request kind then decides the capability:

| Request | Eligible member | Otherwise |
| --- | --- | --- |
| `CONNECT host:port` | `tunnel` capability | `502 no tunnel-capable endpoint in pool` |
| Explicit HTTPS absolute-form | `fetch` capability and exact origin approval | `502 fetch relay is not available` |
| HTTP absolute-form, bound | none; rejected before dialing | `502 fetch relay is not available`, zero egress |
| Absolute-form, `Unbound` | none | `502 fetch relay is not available` |
| Absolute-form, `Legacy` | none; the existing direct forwarder runs | upstream status or `502`/`504` |

A Vercel endpoint is fetch-only: it can carry an approved fetch and is never a
`CONNECT` candidate. A bound pool never falls back to a direct connection or
another transport.

HTTP absolute-form targets are rejected by decision: fetch is HTTPS-only, with
no silent HTTP-to-HTTPS rewrite and no direct fallback for a rejected bound
request. The legacy path preserves its implemented behavior, including plain
HTTP forwarding and accepting an `https` URI without adding TLS.

`[relay]` only matters on the legacy path (no pools configured, or step 3's
explicit fallback): when a pool resolves, the pool path is authoritative.

## Health and backoff

The proxy probes each endpoint with `HEAD /health` (see `docs/relay.md`),
using the endpoint's own auth and `timeout_ms`.

- `204` records a success with the measured latency and resets the failure
  count; any other status, a transport error or a timeout records a failure.
- `unknown` is usable, `healthy` is usable, `dead` is skipped by the pool.
- The first failure already marks the endpoint `dead`; a later success brings
  it back to `healthy`.
- After each probe the wait is `health_interval_s * 2^min(failures, 4)`,
  capped at ten intervals: 1, 2, 4, 8, 10, 10, ...
- Health never changes an endpoint's `enabled` flag.

## Attempts, concurrency and timeouts

`CONNECT`:

- At most 8 endpoint attempts, across all endpoints; one endpoint is tried at
  most `1 + max_retries` times.
- The whole setup shares one `connect_timeout_ms` budget (default 10000), not
  one per attempt. Each attempt is bounded by the smaller of the remaining
  budget and the endpoint's `timeout_ms`.
- Only pre-egress failures are retried: once the Worker confirmed the target,
  a failure is never replayed on another endpoint.
- Exhausted attempts answer `504 gateway timeout` when the last failure was a
  timeout, otherwise `502 bad gateway`.

Fetch:

- The same 8-attempt and `1 + max_retries` bounds apply.
- One absolute request deadline is anchored at admission, before any permit
  wait. The first attempted endpoint's `timeout_ms` sets it; a later endpoint
  never resets or extends it, even when its own timeout is larger. Permit
  wait, relay setup and response-body reads all run against it.
- Setup is additionally bounded by the shared `connect_timeout_ms` budget,
  including permit waiting.
- A request is retried only before dispatch and only when its body was already
  empty. An ambiguous disconnect, a partial upload, a partial response or a
  relay fault is terminal and dispatched exactly once.
- Each endpoint has a `max_concurrent` semaphore. For a fetch, the permit and
  the in-flight counter are held until the response body ends, is dropped,
  times out, disconnects or the connection shuts down. The listener's
  `max_connections` semaphore is separate and bounds accepted connections.

## M4 limitations

- Production fetch egress is disabled. An otherwise approved fetch returns
  `502` with `x-relay-error: safety-unavailable` before dialing because no
  provider connector has passed the connection-time safety gate. No setting
  enables it.
- Fetch is HTTPS-only. Bound HTTP targets are rejected with `502` and zero
  egress; there is no rewrite or direct fallback. `CONNECT` stays opaque and
  tunnel-only.
- The legacy direct forwarder still forwards plain HTTP and accepts an `https`
  URI without adding TLS.
- A Vercel endpoint is fetch-only and has no tunnel route. The fetch-only UI
  badge and pool management UI are in the M5 console.
- Health `204` proves reachability and credentials, not egress safety.
