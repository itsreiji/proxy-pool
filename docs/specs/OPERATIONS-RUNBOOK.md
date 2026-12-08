# Operations runbook

Day-2 operations for the person running proxy-pool. Through M6 it implements HTTP/HTTPS/SOCKS5 on one bind, optional Cloudflare WS tunnels, relay pools, local traffic/connections/log inspection, diagnostic route tests and restart-only settings edits. Explicit HTTPS fetch remains provider-gated. `deploy vercel` and browser behavior have local automated evidence, not real-provider/deployment/live-client approval (`../verification.md`).

## Start, stop, restart

Foreground:

```sh
proxy-pool init                 # first run only
proxy-pool run                  # starts enabled proxy protocols and the web console
RUST_LOG=debug proxy-pool run   # verbose
```

- Stop with Ctrl-C. The server stops accepting, signals active tunnels, drains for up to 5 seconds, then aborts what is left.
- Restart by stopping and running again. There is no reload command, so a config change needs a restart.
- `proxy-pool run --bind <addr>` overrides the proxy bind for that run only.
- A systemd unit ships at `packaging/systemd/proxy-pool.service` (install steps in `DEPLOYMENT-PLAN.md`); otherwise use a process supervisor of your choice or the foreground shell.

## Production deployment

The full checklist lives in `DEPLOYMENT-PLAN.md` ("Production deployment
checklist"): checksum, install, service user, `init`, systemd unit,
verification. Keep the web console on loopback behind an SSH tunnel or a
TLS reverse proxy; only the proxy port is public. `systemctl stop` drains
(HTTP, HTTPS, SOCKS5, tunnels) because the binary handles SIGTERM.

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
- `web bind` is the console address. `run` serves the web console there unless `--no-web` is given.
- `http`, `https` and `socks5` lines name the same bind. `run` serves each enabled protocol there. The flags do not create separate ports and a disabled protocol never falls through to HTTP.
- A `proxy-pool status` command is listed in `docs/PLAN.md` but is not implemented.

## Deploying a Vercel fetch endpoint (M4)

`proxy-pool deploy vercel` packages the Vercel adapter, deploys it, verifies it and registers a fetch-only local endpoint. It needs an existing config (`proxy-pool init` first) and a Vercel access token:

```sh
export VERCEL_TOKEN=...      # or pipe the token and pass --token-stdin
proxy-pool deploy vercel --project demo --origin https://api.example
```

- `--origin` repeats for each exact allowed HTTPS origin. The same list is stored on the local endpoint and upserted to the deployment as `MAGPIE_RELAY_ALLOWED_ORIGINS`.
- The token is read once from `VERCEL_TOKEN` or stdin, never from argv, and is not saved.
- Success prints `endpoint <id> (<name>) at <url>` and `fetch only`. It creates no pool or binding, so add the endpoint to a pool and binding before traffic can use it.
- A repeated run reuses the endpoint id and the stored relay credential and updates the endpoint in place.
- Protection is never changed. A protected deployment redirects; the command reports that, forwards no credential and registers nothing.
- If the deployment becomes ready but the config save fails, the remote deployment may exist while nothing was registered locally. The error names the deployment id and leaves the config untouched; fix the path and re-run, which upserts by endpoint name.
- If readiness or health times out, the deployment may exist remotely but is not registered locally. Check the Vercel dashboard before retrying.

Provider fetch egress is disabled: the deployment answers a fetch with `502 x-relay-error: safety-unavailable`, and the local proxy reports it as `502 bad gateway`. Do not treat a health `204` or a successful deploy as usable fetch.

## Logs

Logs go to stderr through `tracing`. The filter comes from `RUST_LOG` and defaults to `info`.

```sh
RUST_LOG=info proxy-pool run
RUST_LOG=debug proxy-pool run
RUST_LOG=proxy_pool_proxy=debug,proxy_pool_transport=debug proxy-pool run
```

- `info`: startup (`proxy listening on ...`) and shutdown (`shutdown complete`).
- `debug`: per-CONNECT lines (`CONNECT`, transport `direct`, `relay` or `tunnel`, pool and endpoint ids, byte counts on close), health probe results, upstream failures, auth and handshake details.
- Application call sites must not emit secrets; config `Debug` output redacts them. The console buffer additionally masks sensitive field names and exact registered secrets of at least eight bytes, before truncation. Registration also re-masks retained entries; the registry is bounded to 512 values / 256 KiB in least-recently-registered order with the current config's values pinned (the caps win if the active set alone exceeds them), and a value evicted at a cap is re-redacted out of the ring before retirement. This is not a promise that the standard stderr formatter redacts all dependency output, especially with `RUST_LOG=trace`. Avoid indiscriminate TRACE logging with real credentials and review stderr before sharing it.
- The `--log-level` flag in the spec is not implemented; use `RUST_LOG`. JSON log output is Planned (`docs/PLAN.md` section 10).
- Endpoint detail's Logs tab is explicitly process-wide, not endpoint-filtered. Its buffer captures DEBUG and higher independently of stderr `RUST_LOG`, retaining 1000 entries with messages capped at 4096 bytes. Log targets have no absolute byte cap; the secret-registration set is bounded as described above. A Trace filter cannot recover events the production buffer did not capture.
- Minimum-level filter and Refresh/Retry read a newest-first snapshot (default 200). Download logs returns all retained matching entries oldest-first as `logs.txt`; it can differ from the displayed 200 rows. No streaming or refresh timer is implied. Restart loses the buffer.
- `/api/logs`, `/api/logs/download` and `/api/connections` use the existing session cookie, not bearer tokens or secret query parameters. Same-origin checks protect mutations; loopback-only unauthenticated mode is unchanged. Never put credentials in URLs, copied logs or incident reports.

## Rotating credentials

Back up the config first: it holds the hashes and relay secrets, and there is no reveal command.

Proxy credentials (HTTP/HTTPS Basic or SOCKS5 RFC 1929):

- Open Listeners and credentials, edit the proxy username and/or enter a new password, then Save proxy settings. Blank password keeps the stored hash; the new value is hashed and never returned. There is no standalone CLI rotation command. Do not use `init --force` for ordinary rotation: it regenerates the whole file.
- Update magpie (or any client) with the new proxy user and password at the same time.
- Restart afterwards.

Web credentials: use the separate web form and Save web settings. Every saved
change, including username/password, bind and JWT TTL, waits for restart. The
current session and running login credentials do not hot-reload. Both forms
show the restart consequence; a successful save's restart notice survives
in-app navigation (Task 16 FIX1), but not browser termination or an ambiguous
network outcome after a possible commit. Remounting reads authoritative saved
settings with blank password/TLS inputs. The JWT secret is not editable through
these forms/API routes; editing it in the protected config and restarting
invalidates existing JWTs. Keep it in backups and never paste it into a report.

## Listener and TLS settings

The proxy form edits bind, HTTP/HTTPS/SOCKS5 flags, username/password, TLS
certificate/key paths, connect timeout and connection limit (1..=1,000,000). The
web form edits its own bind, credentials and session TTL (1..=10,080 minutes). Saves validate schema 1 and atomically
persist before publishing; validation/save failure leaves disk and memory
unchanged. Only the submitting form is busy, and failed requests retain its
draft for explicit retry. Neither form restarts the daemon.

Enable HTTPS only with both PEM certificate and private-key paths. Saved/not-saved
hints report presence, not paths or successful file loading: blank keeps a saved
path, explicit Clear saved path clears it, typed text replaces it. Files are
read once at startup, not during PATCH. Run `check` for config validation, then
restart; a missing/unreadable/invalid pair fails startup with path-only
diagnostics, not file contents. Clients must trust the configured proxy
certificate; no ALPN or HTTP/2 proxy support is offered. Target TLS inside
CONNECT remains opaque. SOCKS5 supports CONNECT only, not BIND or UDP ASSOCIATE.

A public bind requires credentials but credentials do not encrypt HTTP Basic
or SOCKS5 auth. Keep defaults on loopback. If exposing the proxy, use the HTTPS
listener with a client-trusted certificate and disable plaintext HTTP/SOCKS5
on that bind unless they are carried over a separately protected network or
tunnel. Merely enabling HTTPS does not encrypt the other enabled protocols.
The web server has no native TLS listener. Conventional HTTPS reverse proxying
to origin-form HTTP backend requests is not currently compatible with its
same-origin guard: the backend infers HTTP, so the browser's HTTPS Origin
causes login and state-changing requests to fail with 403, even if Host is
preserved. Forwarded scheme headers are not consulted. Do not bypass the CSRF
check or strip/rewrite Origin or Referer to work around this restriction.

For remote access, keep the web bind on loopback and use an encrypted
port-forwarding tunnel, opening `http://127.0.0.1:8787` in the local browser.
This protects the off-host transport while preserving the loopback HTTP
browser origin and matching backend scheme, host and port. It is distinct
from serving the console at an HTTPS browser origin through a TLS terminator.
Restrict tunnel access and use separate web credentials. Proxy-auth failure
rate limiting is not implemented; web-login failure limiting is. This is
operating guidance, not a tested tunnel deployment or deployment audit.

## Relay credential rotation

1. Generate a new token or password.
2. Stop the proxy first; the client sends one credential form (token or Basic), so requests fail during the change window.
3. Set it on the Worker: `cd workers/cloudflare-tunnel && npx wrangler secret put MAGPIE_RELAY_TOKEN` (or the Basic pair).
4. Update `[relay]` in the config to the same value.
5. Start the proxy, run `check`, and confirm one CONNECT succeeds.

Vercel fetch endpoint credentials: the token is stored in the local `[[endpoints]] auth` and in the deployment's `MAGPIE_RELAY_TOKEN`. To rotate, set the new value in the local endpoint, then re-run `proxy-pool deploy vercel` with the same project and origins: it reuses the endpoint id, upserts the new token to the deployment and re-registers the endpoint after health verification. Until provider egress is enabled, a fetch still cannot succeed; health only proves the credential.

## Reading 407, 502 and 504

| Status | Meaning | Where it comes from |
| --- | --- | --- |
| 407 | Proxy authentication required | Missing or wrong `Proxy-Authorization`; the reply carries `Proxy-Authenticate: Basic realm="proxy-pool"` |
| 502 | Bad gateway | Direct upstream refused or unreachable; the tunnel relay refused (auth, target, connect); or a fetch had no eligible member, a bound HTTP target, disabled provider egress (`x-relay-error: safety-unavailable`, reported to the client as `bad gateway`), or an upstream/relay fault |
| 504 | Gateway timeout | Connect/setup or the fetch request deadline expired (default connect 10s; a fetch deadline is anchored at admission to the first endpoint's `timeout_ms`, default 20s) |
| 400 | Bad request | Malformed CONNECT authority; origin-form request sent to a proxy; unsupported URI scheme; invalid fetch destination or method |

407 is about the client's credentials to proxy-pool. 502 and 504 are about proxy-pool's path to the target or relay. Debug logs name the host and port, never the credential. Under a pool binding, the 502 body says which layer failed: `no usable pool for this client`, `no tunnel-capable endpoint in pool`, or `fetch relay is not available`; a relay-side fetch fault is `bad gateway` with the sanitized class only in the debug log.

## Common failures

### Port already in use

Symptom: `run` exits with an address-in-use error. Check the port (`ss -ltnp | grep 3333`), stop the other process, or change `[proxy] bind`.

### No usable pool

Symptom: CONNECT returns 502 with `no usable pool for this client`; the debug log says `CONNECT has no usable pool`. Causes: the client has no binding, every bound pool is disabled or missing, or the binding's pool ids point nowhere. Check the counts from `proxy-pool check` and the `[[bindings]]` and `[[pools]]` sections. A binding with `allow_legacy_fallback = true` falls back to `[relay]` or direct TCP only when no pool is usable.

### No tunnel-capable endpoint

Symptom: CONNECT returns 502 with `no tunnel-capable endpoint in pool`. Causes: the pool has no members, every member or endpoint is disabled, every endpoint is fetch-only (Vercel), or the health monitor marked them all `dead`. Check capabilities, `enabled` flags and the health lines in the debug log.

### Fetch relay is not available

Symptom: an HTTPS absolute-form request returns 502 `fetch relay is not available`. Causes: the client resolves `Unbound`, the pool has no enabled healthy member with the `fetch` capability, or the target origin is not in that endpoint's `allowed_origins`. An HTTP target returns the same status by decision. Check the binding, capabilities, health and both origin lists (local and relay). A Vercel endpoint is fetch-only and never helps CONNECT.

### Fetch provider egress unavailable

Symptom: 502 `bad gateway`; the debug log names a relay failure such as `safety-unavailable`. Production fetch egress is disabled until a provider connector passes the connection-time safety gate. There is no environment or header opt-in, and a health `204` does not mean fetch works.

### Protected Vercel deployment

Symptom: the deploy fails with `deployment ... is protected or redirected`. The command does not change protection and forwarded no credential. Use an unprotected project or make a separate owner decision; do not disable SSO as part of a deploy.

### Vercel deploy readiness or health failure

Symptom: `did not become ready before the deadline` or a health-check error. The remote deployment may exist while nothing was registered locally. Check the Vercel dashboard, fix the cause, and re-run; the endpoint is upserted by name.

### Local registration failed after a Vercel deploy

Symptom: `remote deployment ... was verified but local registration failed`. The config file is untouched. Fix the path or permission problem and re-run. The command reuses the endpoint name and stored credential instead of creating a duplicate.

### Endpoint timeout

Symptom: CONNECT or fetch returns 504 `gateway timeout`, or takes up to the configured budget. The whole CONNECT setup shares one `connect_timeout_ms` budget, and each attempt is capped by the endpoint `timeout_ms`; a slow or silent Worker is recorded as a failure and the next member is tried. A fetch has one absolute deadline anchored at admission to the first attempted endpoint's `timeout_ms`: permit wait, setup, headers and body reads all count, a later endpoint with a larger timeout cannot extend it, and a request that was dispatched is never replayed. Check the Worker URL, the Worker logs and the health probe result.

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

The pools page traffic card shows overall, pool subtotals, direct, endpoints and
retained removed endpoints, with payload upload/download, attempts, known-upload
and complete-download coverage, send failures, cancellations and download errors.
Bytes are actual submitted/read data frames, including unknown-length bodies,
not headers, trailers, listener/Worker handshakes or probes. Values are since
start and reset on restart; daily persistence is still open. Per-route payload
totals finalize at dispatch end; active bytes are in the connections view.

After writers quiesce, overall = direct + all pool subtotals. Live snapshots
can differ transiently across rows/columns. Endpoint rows are an independent cut
because an endpoint can be shared across pools, not a decomposition of any one
pool subtotal. Legacy overview totals exclude direct traffic; the card uses the
new route rows. Used runtime counters survive removal; newly added never-used
ids need not remain after removal.

Refresh traffic and Refresh connections are independent manual requests with
busy/error/Retry states; page actions also invalidate their snapshots, but
there is no timer. Connections list client, listener, target, selected pool and
endpoint ids, dispatch state, live bytes and duration. The registry holds at
most 4096 rows; excess connections continue and count traffic without a row.
Rows disappear when their dispatch owners finish/drop. One connection admission
cap is shared by all protocols; detached tunnels release it after handoff,
while endpoint concurrency limits remain held for their lifetime.

## Diagnostic route test

Endpoint Overview offers Test route only for tunnel-capable endpoints. Enter
`host:port` or `[IPv6]:port` (default `example.com:443`). The server accepts
separate strict host/port fields, rejects URL/userinfo/path/query/control input
and forbidden local/private/metadata literals/names before dialing. Explicit
tests may use disabled/dead tunnel endpoints; that does not enable them.
The test opens/closes one tunnel within the endpoint setup deadline, sends no
application payload, and reports safe ok/latency/error, never raw provider text.
It does not update traffic, health, latency/EWMA, in-flight or connection rows.
It is not an HTTPS response test or real-client/provider acceptance.

The server does not resolve names. The tunnel Worker's host-string guard still
has its documented DNS-rebinding limitation; M6 does not add resolved-address
pinning or claim a new DNS safety boundary. Private/loopback numeric aliases
are refused, while allowed documentation ranges are not proof of routability.

## Backup

The config is the only local state: password hashes, the JWT secret and relay credentials. Back it up (0600, encrypted at rest, off the machine) whenever it changes. `init --force` overwrites it, so keep the backup current.

## Incident checklist

- [ ] Stop or isolate the proxy if credentials may be compromised.
- [ ] Rotate the Worker secret and the relay token in the config, then restart.
- [ ] Rotate proxy and web credentials and the JWT secret (see above).
- [ ] Review Worker deploy history and proxy logs for unexpected targets.
- [ ] Restore the last good config from backup if the file is corrupt.
- [ ] Record what happened, what was rotated, and what is still open.
