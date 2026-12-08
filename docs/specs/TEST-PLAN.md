# Test plan

Scope: how proxy-pool is tested today (M1-M4) and what each later milestone adds. The project spec is `docs/PLAN.md` section 11; this file turns it into a plan a contributor or operator can run.

## Strategy and levels

- Unit tests live beside the code (`#[cfg(test)]` modules) and cover pure logic: config validation, password hashing and parsing, authority parsing.
- Integration tests live in `crates/*/tests/` and drive real sockets on loopback ephemeral ports: proxy listeners, fake upstreams, a fake Worker.
- End-to-end with a real client: `curl` through the proxy in absolute-form and forced CONNECT, skipped when curl is absent.
- Worker harness: Node's built-in test runner against the real Worker module, with the Workers runtime faked by a loader hook.
- Manual verification: a real magpie binary and a real provider, recorded in `docs/verification.md`.

Tests assert behavior and bounded timeouts, never throughput or benchmark numbers.

## What exists today

The workspace has seven members: `proxy-pool-core`, `proxy-pool-proxy`,
`proxy-pool-transport`, `proxy-pool-cli`, `proxy-pool-server`,
`proxy-pool-ui` and `proxy-pool-deploy` (`Cargo.toml`). The M4 fetch relay,
both provider adapters and the Vercel deploy CLI have local suites; the M5 web
server and UI have local suites too. No suite proves provider fetch egress:
production egress is disabled.

### core

`crates/core/src/config.rs` unit tests cover: the default config validates; a non-loopback proxy bind needs a password; the HTTPS listener needs cert and key; at least one listener must be enabled; an unknown schema is rejected; TOML roundtrip; relay defaults, URL validation (scheme, host, embedded credentials, query, fragment), timeout floor, username/password pairing, M1 configs without `[relay]`; relay `Debug` redaction; 0600 on a preexisting temp file. Pool config tests cover defaults, an M2 TOML file without the pool arrays, full roundtrip, endpoint auth `Debug` redaction, and every validation rule (id prefixes and uniqueness, case-insensitive names, HTTPS URL without credentials/query/fragment, non-empty capabilities, Vercel fetch-only, auth fields, timeout/concurrency/health/retry limits, member references and weights, binding references and duplicate clients).

`crates/core/src/fetch.rs` unit tests drive the shared JSON fixture: 34 destination cases (4 accepted, 30 rejected) and 12 methods, for exact-origin and escaped-path preservation, approval independent of syntax, header byte bounds, method/upgrade policy, relay URL base joining, and redacted target errors.

`crates/core/src/pool.rs` unit tests cover binding resolution: exact over `*`, disabled pool fall-through, all-disabled `Unbound`, legacy fallback only when no pool is usable, missing pool ids skipped, member ordering, and generated id shape.

`crates/core/src/strategy.rs` and `stats.rs` unit tests cover all seven strategies (round-robin per pool, random, least-used with round-robin ties, weighted with zero-weight exclusion, latency with fallback, sticky window expiry, session per client), the bounded sticky map, EWMA latency, in-flight and attempt counters.

`crates/core/src/health.rs` unit tests cover backoff 1, 2, 4, 8, 10, 10 intervals, success reset with latency, immediate dead on failure, and unknown/healthy/dead usability.

`crates/core/src/auth.rs` unit tests cover password hashing then verification, malformed hashes, Basic parsing (a password may contain a colon, bad headers are rejected), and constant-time comparison including length edge cases.

`crates/core/tests/config_file.rs` covers save/load roundtrip, 0600 on save, invalid TOML, a missing file, and XDG versus HOME path resolution.

### proxy

`crates/proxy/src/connect.rs` unit tests cover CONNECT authority parsing: IPv6 brackets, port range, malformed input.

`crates/proxy/tests/auth.rs`: 407 with the `proxy-pool` challenge for missing or wrong credentials on CONNECT and absolute-form; a correct password tunnels; a password containing a colon works.

`crates/proxy/tests/connect.rs`: CONNECT tunnels bytes both ways; a refused upstream is 502; a malformed authority is 400; IPv6 literal targets (skipped if `::1` is unavailable); client disconnect closes the upstream; shutdown closes an active tunnel and drains.

`crates/proxy/tests/forward.rs`: absolute-form GET and POST body; unreachable upstream is 502; origin-form is 400 with the documented message; keep-alive reuses a connection; a silent upstream is 504 after the connect timeout; hop-by-hop and proxy headers are stripped.

`crates/proxy/tests/real_client.rs`: curl in absolute-form and forced CONNECT, plus wrong-password rejection in both modes (skipped when curl is absent; the password is redacted from failure messages).

`crates/proxy/tests/relay_connect.rs`: CONNECT through a fake Worker echoes; a Worker refusal is 502; relay disabled falls back to direct TCP.

`crates/proxy/tests/pool_connect.rs` (self-contained fake Workers that also answer health probes): failover to the second endpoint, all endpoints refusing is 502, an unbound client with pools configured is 502 with no direct connection, legacy fallback connects directly, a fetch-only pool is rejected, a dead endpoint is skipped, `max_concurrent = 1` serializes tunnels, an unanswered handshake is 504 at the endpoint timeout, one shared setup budget bounds all attempts, absolute-form fails closed with a bound pool and when unbound, round-robin alternates endpoints, sticky keeps a target on one endpoint, and the M2 relay path still works.

`crates/proxy/tests/pool_fetch.rs` (a local authenticated TLS relay plus inert sentinels): the fetch eligibility matrix (mixed, fetch-only and tunnel-only pools; disabled member and endpoint; dead health; exact origin approval per endpoint; one invalid origin entry), explicit HTTPS through one approved member with the exact wire metadata, proxy auth before any dispatch, bound HTTP with zero egress, unbound and no-fetch-member zero egress, disabled/dead/unapproved members never dialed, origin status passthrough with one dispatch, one dispatch for an ambiguous disconnect, partial upload and partial response, failover only on a proven pre-dispatch refusal, per-endpoint and global attempt caps, concurrency one gating the next request until body end, stalled-stream deadline releasing the permit, permit wait and setup bounded by the shared connect budget, unequal endpoint timeouts in both failover orders never extending the admission deadline, genuine legacy fallback, and a relay-generated error not replayed. `crates/proxy/src/fetch.rs` unit tests pin the admission-anchored deadline and overflow handling.

`crates/proxy/src/health.rs` unit tests cover the monitor: an immediate probe, the interval and backoff, healthy then dead transitions, the shutdown signal, and the endpoint config staying unchanged.

### transport

`crates/transport/src/health.rs` unit tests cover the HTTP probe: `HEAD /health` with token and with Basic auth, a 500 returned as its status, a URL ending in `/health` probed once, a malformed status line, a silent server timing out, an oversized response head rejected, and an https probe to a closed port reported as an I/O error.

`crates/transport/tests/ws_tunnel.rs` (with `tests/common/mod.rs`, a fake Worker): URL normalization and rejection; open and echo with handshake fields (`version`, `host`, `port`, hex nonce); wrong token; Basic auth; version mismatch message; target rejected; handshake timeout; 2 MiB streaming; partial reads return the frame remainder; wss TLS is compiled in; ping is answered with pong; text after the handshake is ignored; shutdown sends close.

`crates/transport/tests/fetch.rs` (a local TLS relay with a test trust root): invalid requests rejected before dispatch without polling the body; the shared destination contract; streamed upload with an origin redirect passed through; Basic injection without forwarding caller credentials; HEAD as an origin request; wrong trust root rejected before HTTP or credentials; typed pre-dispatch refusal; post-dispatch disconnect terminal even for GET; reserved relay error classes never passed as origin statuses; deadlines for slow setup, stalled upload, delayed headers, stalled response body without polling, and trickled data without reset; dropping or cancelling releases the connection.

### cli

`crates/cli/tests/cli.rs`: `init` writes 0600 and refuses overwrite without `--force`; init prints exactly four lines and credentials only by shape; `check` accepts a generated config; `check` prints only the relay host, never the token; `check` prints pool counts and never an endpoint token; `check` rejects broken TOML with exit 1; `deploy vercel --help` lists the required flags and has no token argument; a non-HTTPS origin is rejected before reading a token; a missing provider token fails without network; the token is read from stdin without being echoed; `run` without a config points at `init`; `run --bind 0.0.0.0` without credentials is refused.

`crates/cli/tests/deploy_vercel.rs` (recording provider and health fakes, temporary config, no network): ordered project lookup, reuse or create, idempotent environment upserts, template deployment, readiness and one authenticated health probe; project creation only after a confirmed absence; access denied, ambiguous create/upsert/deploy, invalid URL and protected redirect handling; wrong-project deployment with valid TLS gets zero relay credentials and no probe; bounded readiness and transient health retries; a failed config save leaves no partial registration; a missing config is a local error; same-named non-Vercel or Basic endpoint conflicts are refused; repeated deploy reuses the endpoint id and stored credential; provider requests use fixed authority paths and only the provider token; provider redirects are never followed; packaged routes and the disabled egress module are pinned.

### Worker

`workers/cloudflare-tunnel/test/worker.test.mjs` runs with `npm test` (Node 22, no npm install): no credentials configured is 403; missing auth is 401; token wrong/right; Basic wrong (407) and right; `HEAD /health` with token and Basic is 204 with an empty body, a wrong token is 401, a wrong Basic password is 407, no credential is 403, `POST /health` is 405, and `HEAD /tunnel` keeps its method check; version mismatch; oversized handshake; private and metadata targets rejected without connecting; `isPublicTarget` for IPv4, IPv6, CGNAT, ULA, mapped, NAT64 and non-canonical numeric forms; happy-path echo; 1 MiB streaming in order.

`workers/fetch-relay/test/contract.mjs` runs the same behavioral suite against the shared handler and both adapters (17 tests per entrypoint): auth before body, DNS or egress; authenticated health 204 without proof of egress safety; the shared destination fixtures with syntax and approval independent; wire limits, deny-empty and invalid operator approvals; route and method policy distinguishing HEAD fetch from health; public-only resolution, pinned dial and TLS gate before body; approved local names and literals still cannot egress; two-way header stripping with origin credentials, status and redirect preserved; bodyless requests and responses; phased upload and slow download with cancellation; backpressure; disconnect and origin errors sanitized; Basic fetch keeping origin Authorization separate; upload backpressure and both EOFs; stream faults; malformed resolution and aborted setup; abort during resolution preventing a later dial. `production.mjs` (2 tests) runs the shipped adapters in a separate process and proves request headers or environment cannot enable egress. `workers/vercel-fetch/test/adapter.test.mjs` adds the no-tunnel route test, and `workers/cloudflare-tunnel/test/fetch.test.mjs` binds the same contract to the Cloudflare entrypoint.

The Cloudflare tunnel harness fakes the runtime and backs `connect()` with `node:net`; `echo.test` resolves only in the shim, and the Worker has no bypass flag.

## Planned tests by milestone

- M4 (fetch relay and Vercel): locally covered by the suites above (fetch request shaping with `x-relay-target`/path, two-way header stripping, redirects not followed, inert SSRF refusal, Vercel fetch-only capability gating, CONNECT with no tunnel endpoint failing explicitly, admission-anchored deadlines and no replay). Remaining and not run: a reviewed provider connector enforcing connection-time public-address binding plus TLS identity, a live deployment/fetch check, and the manual rows in `docs/verification.md`.
- M5 (UI): delivered: the JSON API via `tower::ServiceExt`, JWT login and rate limit, UI unit tests for parsing, filters, forms and rendered-state guards, and `dx build`. The browser smoke test is still pending; its checklist is in `docs/verification.md`.
- M6 (SOCKS5, HTTPS, traffic): SOCKS5 CONNECT and RFC 1929 auth, HTTPS listener with a test cert, traffic counters, log redaction and export.
- M7 (packaging): delivered: `scripts/release.sh` builds a static musl archive, `SHA256SUMS` verifies, and `scripts/smoke.sh` runs `init` and `check` from a clean directory, serves the console and proxy on ephemeral ports, asserts the 407 proxy auth, and asserts a graceful SIGTERM drain; the unit parses under `systemd-analyze verify`. The release workflow runs the smoke test per architecture. Still open: starting/stopping the unit on a real machine.

## Fuzz targets (Planned)

`docs/PLAN.md` section 11 names two targets: the WS frame decoder and the handshake parser. Both are Planned; no fuzz target exists in the repo today. When added they should run with `cargo fuzz`, keep a seed corpus from the transport tests, and treat panics, hangs and unbounded allocation as failures. Fuzzing is not a CI gate.

## CI gates

`.github/workflows/ci.yml` runs on every push and pull request on ubuntu-latest with the stable toolchain: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`. The Worker harness is not in CI today. `cargo audit` is listed as optional in `docs/PLAN.md` and is not wired up.

A change is mergeable only when all three Rust gates pass locally as well (AGENTS.md).

## Running suites locally

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test                                  # all Rust suites
cargo test -p proxy-pool-proxy               # one crate
cargo test -p proxy-pool-proxy --test auth   # one integration binary
cd workers/cloudflare-tunnel && npm test     # Worker harness (Node 22)
cd workers/fetch-relay && npm test           # shared fetch handler + both adapters
cd workers/vercel-fetch && npm test          # Vercel adapter contract + no tunnel
```

Manual checks that need a real client or provider are in `docs/verification.md`; each run gets a row with date, version, result and notes.

## Flakiness policy

Timing-sensitive suites are `forward.rs` (504 after a 1s connect timeout), `connect.rs` (shutdown drain with 2s and 5s bounds), `relay_connect.rs`, `pool_connect.rs` (concurrency window and shared setup budget), the proxy health monitor tests, the transport health probe tests and `ws_tunnel.rs` (10s waits). Rules:

- Every wait has an upper bound; a failure prints the elapsed time where possible.
- Tests bind port 0 and never share a fixed port.
- No fixed sleeps to "wait for" a server; readiness comes from the bind or a channel.
- A failure is rerun at least three times before it is called flaky; a flaky test is fixed or quarantined with an issue, never ignored.
- Environment skips (no curl, no IPv6 loopback) print their reason and do not pass silently.
- CI runs the full suite; a repeatable failure is a real bug.

## Secrets in tests

- Tests use fixed placeholder credentials only; no real token, password or relay secret is committed.
- Failure messages redact passwords (the curl test replaces the credential before printing stderr).
- The config redaction tests assert that secrets never appear in `Debug` output.
- The Worker harness uses fake env bindings; real Worker secrets are set with `wrangler secret put` and never written to `wrangler.toml` or test files.
- If a test must assert a credential, it asserts its shape, not its value.

## Exit criteria per milestone

- Every milestone: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` green; the Worker harness green when the Worker changed; docs updated.
- M1 and M2 are met: config, auth, HTTP proxy, relay tunnel and the Worker have the suites above.
- M3 is met: pool config and registry, all seven strategies, health, failover, fail-closed routing, per-endpoint concurrency and the shared setup budget are covered by the suites above.
- M4 local: fetch relay and Vercel capability gating are covered by the Rust and Node suites above; provider egress acceptance remains open because production fetch is disabled.
- M5: UI API tests, UI unit tests and `dx build` pass. The browser smoke test and the manual checklist in `docs/verification.md` remain open.
- M6: SOCKS5, HTTPS and traffic detail covered.
- M7: the release archive builds and its checksum and binary were verified locally (`docs/verification.md`); a clean-machine `init`/`check` run and unit start/stop remain open, and `docs/verification.md` rows for real magpie and real Worker runs stay empty.
