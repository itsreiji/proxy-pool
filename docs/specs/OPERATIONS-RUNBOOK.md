# Operations runbook

Day-2 operations for the person running proxy-pool. Today (M1-M3) it is an HTTP proxy with an optional Cloudflare WS relay and a pool of relay endpoints. The web UI (M5), SOCKS5 and HTTPS listeners (M6) and traffic inspection (M6) are Planned where noted.

## Start, stop, restart

Foreground:

```sh
proxy-pool init                 # first run only
proxy-pool run                  # starts the HTTP proxy listener
RUST_LOG=debug proxy-pool run   # verbose
```

- Stop with Ctrl-C. The server stops accepting, signals active tunnels, drains for up to 5 seconds, then aborts what is left.
- Restart by stopping and running again. There is no reload command, so a config change needs a restart.
- `proxy-pool run --bind <addr>` overrides the proxy bind for that run only.
- A systemd unit is Planned (M7). Until then use a process supervisor of your choice or the foreground shell.

## Status

`proxy-pool check --config <path>` loads and validates the config and prints:

```
config OK: /path/config.toml
http 127.0.0.1:3333
pool endpoints: 2
pools: 1
bindings: 1
proxy bind: 127.0.0.1:3333
web bind: 127.0.0.1:8787
relay: <host>:<port> (tunnel)     # or "relay: disabled"
```

Read it as: the config parsed; which listeners the config enables; how many pool endpoints, pools and bindings exist; the bind addresses; whether a relay is configured (host only, never the token).

- The three pool counts come from `[[endpoints]]`, `[[pools]]` and `[[bindings]]`. `pools: 0` disables the pool path, so CONNECT uses `[relay]` or direct TCP. With pools configured, a missing or unusable binding fails closed with 502 `no usable pool for this client` unless the binding sets `allow_legacy_fallback`, which routes to `[relay]` or direct. `pool endpoints: 0` can coexist with `pools: 1`: the pool exists but has no members.
- `web bind` is printed, but no web listener runs yet; the web UI is Planned (M5).
- `https` and `socks5` lines appear when enabled in config, but `run` starts only the HTTP listener; those listeners are Planned (M6).
- A `proxy-pool status` command is listed in `docs/PLAN.md` but is not implemented.

## Logs

Logs go to stderr through `tracing`. The filter comes from `RUST_LOG` and defaults to `info`.

```sh
RUST_LOG=info proxy-pool run
RUST_LOG=debug proxy-pool run
RUST_LOG=proxy_pool_proxy=debug,proxy_pool_transport=debug proxy-pool run
```

- `info`: startup (`proxy listening on ...`) and shutdown (`shutdown complete`).
- `debug`: per-CONNECT lines (`CONNECT`, transport `direct`, `relay` or `tunnel`, pool and endpoint ids, byte counts on close), health probe results, upstream failures, auth and handshake details.
- Secrets are redacted by construction: the relay token and password never appear in logs or errors; the config `Debug` output prints `<redacted>`.
- The `--log-level` flag in the spec is not implemented; use `RUST_LOG`. JSON log output is Planned (`docs/PLAN.md` section 10).

## Rotating credentials

Back up the config first: it holds the hashes and relay secrets, and there is no reveal command.

Proxy credentials (Basic auth on the proxy listener):

- There is no rotation command today and no web UI yet (M5). The supported path today is `proxy-pool init --force` (regenerates the whole file, including new proxy and web credentials and JWT secret) followed by re-adding relay settings, or editing `[proxy] password_hash` with a hash you generate with the project's `hash_password` (no CLI helper exists yet).
- Update magpie (or any client) with the new proxy user and password at the same time.
- Restart afterwards.

Web credentials (`[web] password_hash`, `jwt_secret`): the web server is Planned (M5). Rotating `jwt_secret` invalidates every issued JWT once the UI exists.

Relay credentials:

1. Generate a new token or password.
2. Stop the proxy first; the client sends one credential form (token or Basic), so requests fail during the change window.
3. Set it on the Worker: `cd workers/cloudflare-tunnel && npx wrangler secret put MAGPIE_RELAY_TOKEN` (or the Basic pair).
4. Update `[relay]` in the config to the same value.
5. Start the proxy, run `check`, and confirm one CONNECT succeeds.

## Reading 407, 502 and 504

| Status | Meaning | Where it comes from |
| --- | --- | --- |
| 407 | Proxy authentication required | Missing or wrong `Proxy-Authorization`; the reply carries `Proxy-Authenticate: Basic realm="proxy-pool"` |
| 502 | Bad gateway | Upstream refused or unreachable; the relay refused the tunnel (auth, target, connect) |
| 504 | Gateway timeout | Connect or relay setup exceeded the timeout (default 10s; with a relay, the smaller of `timeout_ms` and `connect_timeout_ms`) |
| 400 | Bad request | Malformed CONNECT authority, or an origin-form request sent to a proxy |

407 is about the client's credentials to proxy-pool. 502 and 504 are about proxy-pool's path to the target or relay. Debug logs name the host and port, never the credential. Under a pool binding, the 502 body says which layer failed: `no usable pool for this client`, `no tunnel-capable endpoint in pool`, or `fetch relay is not available`.

## Common failures

### Port already in use

Symptom: `run` exits with an address-in-use error. Check the port (`ss -ltnp | grep 3333`), stop the other process, or change `[proxy] bind`.

### No usable pool

Symptom: CONNECT returns 502 with `no usable pool for this client`; the debug log says `CONNECT has no usable pool`. Causes: the client has no binding, every bound pool is disabled or missing, or the binding's pool ids point nowhere. Check the counts from `proxy-pool check` and the `[[bindings]]` and `[[pools]]` sections. A binding with `allow_legacy_fallback = true` falls back to `[relay]` or direct TCP only when no pool is usable.

### No tunnel-capable endpoint

Symptom: CONNECT returns 502 with `no tunnel-capable endpoint in pool`. Causes: the pool has no members, every member or endpoint is disabled, every endpoint is fetch-only (Vercel), or the health monitor marked them all `dead`. Check capabilities, `enabled` flags and the health lines in the debug log.

### Endpoint timeout

Symptom: CONNECT returns 504 `gateway timeout`, or takes up to `connect_timeout_ms`. The whole CONNECT setup shares one `connect_timeout_ms` budget, and each attempt is capped by the endpoint `timeout_ms`; a slow or silent Worker is recorded as a failure and the next member is tried. Check the Worker URL, the Worker logs and the health probe result. A tunnel that was already confirmed is never replayed.

### Pool health statuses

The monitor probes every endpoint immediately at startup, then on its `health_interval_s` with capped exponential backoff on consecutive failures. `unknown` (no probe result yet) and `healthy` are usable; `dead` is skipped for CONNECT. Health never changes an endpoint's `enabled` flag. Statuses and latency are in memory only: a restart resets them to `unknown` and probes again.

### Relay authentication rejected

Symptom: CONNECT returns 502; the debug log shows a websocket or handshake error. The Worker answers 401 (`x-relay-auth: required`) or 407 for Basic before the upgrade, and 403 when no secret is set. Cause: the config token or password does not match the Worker secret. Set the Worker secret with `wrangler secret put` and update `[relay]` in the config to the same value, then restart.

### Target rejected by the SSRF guard

Symptom: CONNECT returns 502; the transport error is `relay rejected the target`. The Worker refuses loopback, private, link-local, CGNAT, ULA, metadata and similar targets. Use a public target; the Worker has no bypass.

### TLS errors

Symptom: wss handshake fails with a websocket or i/o error. Check the Worker URL scheme (`https` or `wss`), the system clock, and the certificate for `<worker>.workers.dev`. The workspace uses rustls with webpki roots.

### DNS failures

Symptom: 502 in direct mode (`CONNECT upstream failed`) or a `connect` error from the Worker. Check the target name, then the local resolver (direct) or Cloudflare's egress (relay). A lookup failure is not retried past the timeout.

### Config parse errors

Symptom: `check` or `run` exits 1 and names the path and the TOML error. A syntax error is a broken file; unknown fields are rejected (`deny_unknown_fields`); a wrong `schema` number reports the found and expected version. Fix the file and rerun `check`.

### Permission errors on the config

Symptom: `permission denied` reading the file, or a warning that it is readable by other users. It must be 0600 with a 0700 directory. Fix with `chmod 600` on the file and `chmod 700` on the directory.

### Public bind refused

Symptom: `run` refuses `--bind 0.0.0.0:...` without a password. Set a proxy password hash first; the same rule applies to a non-loopback web bind.

## Traffic inspection

Planned (M6): active connections (client, target, pool, endpoint, bytes, duration) and a filterable, redacted log view with text download, plus the traffic card in the web UI (M5). Today use `RUST_LOG=debug` and the CONNECT and tunnel-close lines.

## Backup

The config is the only local state: password hashes, the JWT secret and relay credentials. Back it up (0600, encrypted at rest, off the machine) whenever it changes. `init --force` overwrites it, so keep the backup current.

## Incident checklist

- [ ] Stop or isolate the proxy if credentials may be compromised.
- [ ] Rotate the Worker secret and the relay token in the config, then restart.
- [ ] Rotate proxy and web credentials and the JWT secret (see above).
- [ ] Review Worker deploy history and proxy logs for unexpected targets.
- [ ] Restore the last good config from backup if the file is corrupt.
- [ ] Record what happened, what was rotated, and what is still open.
