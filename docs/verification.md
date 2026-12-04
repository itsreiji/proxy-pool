# Verification

Manual checks that need a real client or a real provider. Each run gets a row;
the tables stay empty until a check is actually run.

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
