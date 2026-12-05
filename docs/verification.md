# Verification

Manual checks that need a real client or a real provider. Each run gets a row;
the tables stay empty until a check is actually run.

## Automated local results (M4)

Run on 2026-12-04 from the repository root at `8050eed` plus this documentation
change. These are local results only: loopback fixtures, in-process fakes and
mocks. They do not prove provider egress, live deployment or SSO behavior.

| Suite | Command | Result |
| --- | --- | --- |
| Rust workspace | `cargo test` | 260 passed, 0 failed, 0 ignored |
| Formatting | `cargo fmt --check` | clean |
| Lints | `cargo clippy --all-targets -- -D warnings` | clean |
| Cloudflare Worker | `cd workers/cloudflare-tunnel && npm test` | 36 passed, 0 failed |
| Shared fetch handler | `cd workers/fetch-relay && npm test` | 17 contract tests + 2 production-process tests passed, 0 failed |
| Vercel adapter | `cd workers/vercel-fetch && npm test` | 18 passed, 0 failed |
| CLI help | `proxy-pool deploy --help`, `proxy-pool deploy vercel --help` | exit 0; flags match `docs/specs/API-SPEC.md` |
| Packaged template | `cargo test -p proxy-pool-cli --test deploy_vercel packaging_routes_fetch_and_health_and_keeps_egress_disabled` | passed |

## Fetch relay and Vercel deployment (M4)

Automated counterparts are the Rust and Node suites above. These checks need a
real provider and were NOT run. No provider egress connector is enabled, so a
fetch cannot succeed in production yet; a health `204` only proves reachability
and credentials. The Vercel connector in `workers/vercel-fetch/src/egress.js`
is local-test only until a deployed canary proves the pinned peer address.

1. Deploy with a real token:
   `proxy-pool deploy vercel --project <name> --origin https://<approved-origin>`.
2. Confirm the output is `endpoint <id> (<name>) at <url>` followed by
   `fetch only`, that `proxy-pool check` counts the endpoint, and that the
   config is 0600.
3. Add the endpoint to a pool and a `*` binding, then start the proxy with
   `RUST_LOG=debug proxy-pool run`.
4. Send one explicit HTTPS absolute-form request through the proxy to the
   approved origin.
5. Confirm the request succeeds only once a reviewed provider connector
   exists; today the expected answer is 502 with a sanitized relay failure.
6. Confirm no credential appears in the output or logs.
7. Repeat against a protected deployment and confirm it is reported as
   protected, with no credential forwarded and nothing registered locally.

| Date | Deployment URL | Result | Notes |
| ---- | -------------- | ------ | ----- |
|      |                |        |       |

## Real client through the proxy

The automated counterpart is `crates/proxy/tests/real_client.rs` (curl through
both proxy paths).

1. `proxy-pool init` and note the printed proxy user/password, then start the
   proxy with debug logs: `RUST_LOG=debug proxy-pool run`.
2. In the official magpie binary, set the custom proxy to
   `http://127.0.0.1:3333` with the proxy user and password from step 1.
3. Send one provider request over HTTPS.
4. Confirm the request succeeds and `proxy-pool` logs a `CONNECT` for the
   provider host, then a `CONNECT tunnel closed` line with byte counts.

| Date | magpie version | Result | Notes |
| ---- | -------------- | ------ | ----- |
|      |                |        |       |

## Endpoint pools (M3)

The automated counterpart is `crates/proxy/tests/pool_connect.rs` (failover,
fail closed, strategies, concurrency and timeouts against local fake Workers)
plus the strategy and health tests in `crates/core`. See `docs/pools.md` for
the model and `docs/relay.md` for the Worker routes.

1. Configure two tunnel endpoints and one pool with both members, plus a
   `*` binding. `proxy-pool check` must print `pool endpoints: 2`,
   `pools: 1`, `bindings: 1` and no credential.
2. Start the proxy with debug logs: `RUST_LOG=debug proxy-pool run`.
3. Send one provider request through the proxy. Confirm it succeeds and the
   `CONNECT` log names the selected endpoint id.
4. Stop one Worker (or point one endpoint at a dead host), then send another
   request. Confirm it succeeds through the other endpoint, and that the log
   shows the failed attempt on the dead endpoint and the id of the one that
   carried the tunnel.
5. Confirm the health lines: `health probe ok` for the live Worker and
   `health probe failed` for the dead one, each naming the endpoint id and
   never the credential.
6. Remove the binding while keeping the pools, restart, and send a request.
   Confirm `502 no usable pool for this client` and that the target is never
   reached directly.
7. Restore the Worker and the binding.

| Date | Endpoints | Result | Notes |
| ---- | --------- | ------ | ----- |
|      |           |        |       |

## Relay tunnel (M2)

The automated counterpart is `crates/proxy/tests/relay_connect.rs` (CONNECT
through a local fake Worker) plus `crates/transport/tests/ws_tunnel.rs`. See
`docs/relay.md` for the protocol and the Worker setup.

1. Deploy the Worker and set its credential:
   `cd workers/cloudflare-tunnel && npx wrangler deploy`, then
   `npx wrangler secret put MAGPIE_RELAY_TOKEN` (or `MAGPIE_RELAY_USER` /
   `MAGPIE_RELAY_PASSWORD`).
2. In the config set `[relay] enabled = true`, `url = "https://<worker>.workers.dev"`
   and the same token (or username/password). `proxy-pool check` must print
   `relay: <host>:<port> (tunnel)`.
3. Start the proxy with debug logs: `RUST_LOG=debug proxy-pool run`.
4. In the official magpie binary, set the custom proxy to
   `http://127.0.0.1:3333` with the proxy user and password.
5. Send one provider request over HTTPS.
6. Confirm the request succeeds, `proxy-pool` logs a `CONNECT` with
   `transport="relay"`, then a `CONNECT tunnel closed` line with byte counts.

| Date | magpie version | Result | Notes |
| ---- | -------------- | ------ | ----- |
|      |                |        |       |
