# PRD: proxy-pool

| Field | Value |
| --- | --- |
| Document | Product Requirement Document |
| Product | proxy-pool |
| Status | Describes implemented M1-M5 behavior and planned M6-M7 scope; provider fetch egress remains gated |
| Product spec | `docs/PLAN.md` (sections referenced per item) |
| UI direction | `DESIGN.md` |

## 1. Target user and jobs

The user is one operator on Linux, usually one person on a laptop or a small server (DESIGN.md). They run magpie, deploy relays on Cloudflare Workers or Vercel, and need traffic to keep flowing.

Jobs, in the operator's order of urgency:

1. See whether traffic is flowing.
2. See which endpoint is failing.
3. Deploy or register a relay.
4. Manage pools and bindings.
5. Edit credentials and settings.

magpie's official binary is the intended proxy client. The browser UI is for administration, not for proxying.

## 2. Product principles

- Fail closed. A bound pool that is missing, disabled, or unusable never silently becomes a direct connection (PLAN section 2.3).
- One binary. The proxy and the embedded UI ship together; the UI bundle is built with `dx` and embedded in `cli/` (PLAN section 4.2).
- Capability honesty. Vercel endpoints are fetch only and labeled as such; a CONNECT with no tunnel endpoint fails explicitly, never hangs (PLAN section 3).
- Secrets are write-only. The API reports `hasToken` and `hasPass`, never values; logs redact them.
- Operator first. Dense tables, no marketing surface, light and dark themes (DESIGN.md).
- Each milestone is working, tested software on its own (AGENTS.md).

## 3. Feature set by milestone

| Area | Feature | Status |
| --- | --- | --- |
| M1 Foundation | Workspace crates core, proxy, transport, cli; config schema 1 load/save (0600, atomic); Argon2id hashing; HTTP proxy absolute-form and direct CONNECT; CLI init, run, check | Implemented M1 |
| M2 Cloudflare tunnel | Worker template in `workers/cloudflare-tunnel`; WS tunnel; versioned handshake; CONNECT through one Worker | Implemented M2 |
| M3 Pool core | Endpoints, pools, bindings; all seven strategies; health monitor; failover; per-endpoint concurrency; timeouts | Implemented M3 |
| M4 Fetch relay and Vercel | `x-relay-target` / `x-relay-path` protocol; Vercel deploy; capability gating | Implemented locally M4; provider fetch egress disabled |
| M5 Web UI | Dioxus setup; login and JWT; pools page with traffic card and registry; deploy, test, and manage dialogs; listeners and bindings pages; embedded bundle | Implemented M5 (connections, logs, listener editing, byte-accurate traffic and the route test are M6) |
| M6 SOCKS5, HTTPS, detail | SOCKS5 listener; HTTPS listener; traffic and log detail | Implemented locally M6 |
| M7 Packaging | Static Linux binaries (x86_64, aarch64), checksums, `cargo install`, docs, systemd unit | Implemented M7 (`scripts/release.sh`, `packaging/systemd/`); no release cut |

The config surface in schema 1 is `[web]`, `[proxy]`, `[relay]`, and the `[[endpoints]]`, `[[pools]]`, and `[[bindings]]` arrays.

## 4. Implemented user flows

### 4.1 init

`proxy-pool init [--config PATH] [--force]`

- Refuses to overwrite an existing config unless `--force` is passed.
- Generates 16-character proxy and web passwords and a 32-byte hex JWT secret.
- Stores Argon2id hashes and writes the TOML atomically with mode 0600.
- Prints both credentials once and warns that only hashes are saved.

### 4.2 run

`proxy-pool run [--config PATH] [--bind ADDR]`

- Loads and validates the config. A missing file tells the operator to run `proxy-pool init` first.
- `--bind` overrides `[proxy] bind`.
- Binds the HTTP proxy listener (default `127.0.0.1:3333`) and serves until Ctrl-C.
- On shutdown, drains connections for up to 5 seconds, then aborts the rest.
- The SOCKS5 and HTTPS listeners (M6) are not started today, even when their config flags are set. The HTTP listener is served, and `run` also starts the web console on `[web].bind` unless `--no-web` is given.

### 4.3 check

`proxy-pool check [--config PATH]`

- Validates the config and exits non-zero on failure.
- Prints enabled listener lines, proxy and web bind addresses, `pool endpoints: <n>`, `pools: <n>`, `bindings: <n>`, and the relay host and port or `relay: disabled`.
- Never prints relay credentials or the full relay URL.

### 4.4 Proxy authentication

- When `[proxy] password_hash` is set, every request needs `Proxy-Authorization: Basic`.
- Missing or wrong credentials get 407 with `Proxy-Authenticate: Basic realm="proxy-pool"`.
- Both checks always run: the username is compared in constant time and the password is verified with Argon2id.
- When no hash is set, the listener has no auth; config validation refuses a non-loopback bind in that case.

### 4.5 Proxy requests

- CONNECT `host:port` (IPv6 in brackets) goes through the relay WS tunnel when `[relay] enabled`, otherwise through a direct TCP connection. Setup uses `connect_timeout_ms`, or the smaller of it and the relay timeout when relaying.
- With `[[pools]]` configured, CONNECT is routed by binding: the client resolves to a pool, the pool selects one healthy tunnel-capable endpoint by its strategy, and the whole setup shares one `connect_timeout_ms` budget across at most 8 attempts. A missing, disabled, or unusable pool fails closed with 502; it never becomes a direct connection unless the binding sets `allow_legacy_fallback = true`.
- Failures return 502 for an unreachable upstream or relay error, 504 for a timeout.
- On success the proxy answers 200 and copies raw bytes both ways, logging byte counts when the tunnel closes.
- Absolute-form requests on the legacy path are forwarded directly, with hop-by-hop and proxy headers stripped. An `https` absolute-form URI is accepted there but has no TLS connector, so it fails upstream. With a pool binding, an explicit HTTPS request is carried by an eligible fetch member for an exactly approved origin; an HTTP target is 502 with zero egress (no rewrite or direct fallback), and an unbound client is 502. The fetch deadline is anchored at admission and a dispatched request is never replayed.
- Anything else gets 400 with "absolute-form request required".

### 4.6 Relay

- `[relay]` holds enabled, URL, token or username/password, and `timeout_ms` (default 10000, minimum 1000).
- The Cloudflare Worker accepts `GET /tunnel` with a WebSocket upgrade, checks the credential before upgrading, and is never an open relay. It also serves authenticated `HEAD /health` and `/fetch` through the shared handler; the Vercel adapter serves only health and fetch.
- `proxy-pool deploy vercel` deploys and verifies the Vercel fetch adapter, then registers a fetch-only endpoint. It prints the endpoint id/name/URL and `fetch only`; it never creates a pool or binding and never changes deployment protection.
- The client sends a binary JSON handshake (version, host, port, nonce; at most 4096 bytes); the Worker enforces a 5 second handshake budget and the client waits up to `relay.timeout_ms`. The Worker replies with a text JSON `{"ok":true}` or an error code: version, handshake, target, or connect.
- After `ok`, binary frames carry raw tunnel bytes both ways. See `docs/relay.md`.

## 5. Non-goals

- No magpie fork, patch, or plugin.
- No TLS interception for CONNECT; the proxy never sees plaintext HTTPS.
- No Deno or Netlify relay support.
- No hosted, multi-tenant, or team service.
- No native desktop UI; the web UI is Dioxus web with client-side rendering.

## 6. Product acceptance criteria

- With a config from `init` and a deployed Worker, magpie configured with the proxy address and credentials completes one HTTPS provider request; logs show a CONNECT with `transport="relay"` and byte counts (`docs/verification.md`).
- With the relay disabled, the same request works through a direct CONNECT.
- `check` exits zero on a valid config and non-zero on an invalid one.
- Wrong proxy credentials get 407; correct ones proceed.
- No credential appears in `check` output or logs.
- M3: a bound pool with no healthy endpoint fails closed with an explicit error, never direct.
- M4: a Vercel endpoint is fetch only, and a CONNECT that needs a tunnel skips it. Local fetch dispatch is tested for approved HTTPS origins with an admission-anchored deadline and no replay. Provider fetch egress remains disabled, so a live provider request is not an acceptance result yet.
- M5: login, pools, endpoints, listeners, bindings and settings are served by the console; the API and UI logic are covered by the Rust suites and `dx build`, with the browser checklist pending in `docs/verification.md`.
- M6: SOCKS5 and HTTPS listeners pass the same auth and routing checks as HTTP.
- M7: a release binary runs on Linux x86_64 and aarch64 and serves the UI from the single file.

## 7. Release plan

Milestones ship in dependency order. M1-M5 are implemented. M4 (fetch relay and Vercel) has provider fetch egress still disabled by the safety gate; M5 (UI) shipped with the M6 deferrals recorded in `docs/specs/SRS.md`; M6 (listeners and detail views) depends on M3 and M5; M7 packages the result. Each milestone leaves a working binary with its tests green. No release dates are committed in this document; implementation plans live under `docs/superpowers/plans/`.

## 8. References

- `docs/PLAN.md` sections 2, 3, 4.2, 4.3, 5, 6, 7, 8, 12, 13
- `DESIGN.md` for UI direction
- `docs/relay.md` for the tunnel protocol
- `docs/verification.md` for manual checks
