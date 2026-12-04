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
