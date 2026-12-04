# Endpoint pools

A pool turns the single relay into a set of Workers: a `CONNECT` is routed by
binding to a pool, the pool picks one healthy tunnel-capable endpoint, and the
tunnel to the target is opened through it. The legacy `[relay]` path stays in
place when no pools are configured. The Rust side is `proxy-pool-core`
(`Registry`, `Strategy`, `HealthState`) and `proxy-pool-proxy`
(`PoolRuntime`, in `crates/proxy`).

## Model

| Term | Meaning |
| --- | --- |
| Endpoint | One Worker deployment: an `https` root URL, credentials, capabilities and limits. Identified by an `ep_` id; generated ids use 16 lowercase hex chars after the prefix. |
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

Endpoint fields (`EndpointConfig`):

| Field | Default | Meaning |
| --- | --- | --- |
| `id` | required | Unique; the `ep_` prefix is required, generated ids use 16 lowercase hex chars after it |
| `name` | required | Human name, unique case-insensitively |
| `kind` | `cloudflare` | `cloudflare` or `vercel`; a Vercel endpoint is fetch-only |
| `endpoint` | required | Worker root URL: `https`, a host, no credentials, query or fragment |
| `capabilities` | required | Non-empty, no duplicates: `tunnel`, `fetch` |
| `auth` | required | `{ type = "token", token = ... }` or `{ type = "basic", user = ..., pass = ... }`; the struct default is an empty token, which validation rejects |
| `allowed_origins` | `[]` | Exact canonical ASCII HTTPS origins, with no path, query, fragment or credentials; default port 443 is omitted, other ports are exact. Invalid entries reject the config. Empty authorizes no fetch; not used by the tunnel path. Fetch dispatch is still planned (M4). |
| `enabled` | `true` | Whether the pool may select it |
| `timeout_ms` | `20000` | Per-attempt cap; at least 1000 |
| `max_retries` | `1` | Extra tries per endpoint, at most 8 |
| `max_concurrent` | `32` | Tunnels allowed through the endpoint at once; at least 1 |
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
| `least-used` | in-flight | Fewest in-flight tunnels; ties rotate |
| `weighted` | member `weight` | Weighted random over the candidates |
| `sticky` | `CONNECT` host | Reuses the endpoint for the same target within `sticky_window_minutes` |
| `session` | peer address | Reuses the endpoint for the same client within the window |
| `latency` | measured latency | Lowest sample; ties rotate; rotates when no candidate has a sample |

`sticky` and `session` remember endpoint ids until they expire. The map is
bounded to 4096 entries: expired entries are pruned on insert and the oldest
entry is evicted when it is still full.

## Resolution and fail closed

For a `CONNECT`, with the listener id `http` as the client key:

1. Use the exact binding for the client, otherwise the `*` binding.
2. Walk the binding's `pool_ids` in order and take the first pool that exists
   and is enabled.
3. A binding with no usable pool answers `502 no usable pool for this client`,
   unless `allow_legacy_fallback = true`, which uses the legacy path instead.
4. No matching binding: the legacy path when no pools are configured,
   otherwise `502`.
5. A bound pool builds candidates from its members where the member and the
   endpoint are enabled, the endpoint has the `tunnel` capability and its
   health is usable. An empty set answers
   `502 no tunnel-capable endpoint in pool`.

Once a pool is bound it never falls back to a direct connection or another
transport. `[relay]` only matters on the legacy path (no pools configured, or
step 3's explicit fallback): when a pool resolves, the pool path is
authoritative for `CONNECT` routing.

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

- At most 8 endpoint attempts per `CONNECT`, across all endpoints.
- One endpoint is tried at most `1 + max_retries` times.
- The whole `CONNECT` setup shares one `connect_timeout_ms` budget (default
  10000), not one per attempt. Each attempt is bounded by the smaller of the
  remaining budget and the endpoint's `timeout_ms`.
- Each endpoint has a `max_concurrent` semaphore. A permit is held for the
  whole tunnel lifetime and released when the tunnel closes. The listener's
  `max_connections` semaphore is separate and bounds accepted connections.
- Only pre-egress failures are retried: once the Worker confirmed the target,
  a failure is never replayed on another endpoint.
- Exhausted attempts answer `504 gateway timeout` when the last failure was a
  timeout, otherwise `502 bad gateway`.

## M3 limitation

Only `CONNECT` (tunnel) traffic is routed through pools. Absolute-form
requests depend on the resolution: `Bound` and `Unbound` answer
`502 fetch relay is not available`, while `Legacy` (no pools configured, or
`allow_legacy_fallback = true` with no usable pool) goes to the direct
`http_forward` path. Fetch routing through endpoints and the Vercel
deployment arrive in M4. A Vercel endpoint is fetch-only, so it is never a
`CONNECT` candidate.
