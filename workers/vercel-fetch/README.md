# Vercel fetch adapter

`api/relay.js` implements the documented Web-standard default `fetch(request)`
function signature and delegates to the shared handler in `../fetch-relay`.
It has no tunnel route. `vercel.json` routes `/fetch` and `/health` to that
function and pins the path the function observes with a `request.path`
transform; the packaged template leaves `MAGPIE_RELAY_BASE_PATH` empty.

| Route | Method | Purpose |
| --- | --- | --- |
| `/fetch` | GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS | One approved HTTPS origin request |
| `/health` | HEAD | Authenticated reachability probe, empty 204 |

Run `npm test` here for the shared adapter contract, the no-tunnel test and the
egress connector suite. Configuration (exactly one credential form,
`MAGPIE_RELAY_ALLOWED_ORIGINS`, optional base path) and the wire contract are in
`docs/relay.md` and [`../fetch-relay/README.md`](../fetch-relay/README.md).

## Egress connector (not enabled)

`src/egress.js` is the Vercel Node.js connector from the reviewed design in
`docs/provider-egress-feasibility.md`. It resolves once and refuses any
non-public or mixed answer, dials only through a pinned `lookup` that never
re-resolves, sets TLS `servername` explicitly with `rejectUnauthorized: true`,
checks `socket.remoteAddress` by set membership before any request byte, and
performs exactly one HTTP exchange with no redirect following and no retry.

It is **not wired into the adapter**: `../fetch-relay/src/egress.js` remains
`supported: false`, so production fetch still answers 502
`safety-unavailable`. The connector's `supported` export is false as well.
Enabling it requires a deployed Vercel canary proving that the runtime reports
the pinned peer address and refuses non-pinned lookups; local loopback tests
cannot prove provider behavior.

## Deploy

`proxy-pool deploy vercel` packages this adapter with the shared handler
sources under `lib/fetch-relay/` (the repository import is rewritten), upserts
`MAGPIE_RELAY_TOKEN` and `MAGPIE_RELAY_ALLOWED_ORIGINS`, deploys the template,
waits for readiness, verifies the deployment belongs to the expected project,
requires an authenticated health 204 and only then registers a fetch-only local
endpoint.

```sh
proxy-pool init                     # first run only; the deploy needs an existing config
export VERCEL_TOKEN=...
proxy-pool deploy vercel --project demo --origin https://api.example
```

The provider token is read from `VERCEL_TOKEN` or, with `--token-stdin`, from
stdin; it is never an argv value and is never stored in the config. `--origin`
is repeatable and must be an exact canonical HTTPS origin. `--config` defaults
to the normal config path. `--endpoint-name` defaults to `vercel-<project>`.

Success prints two lines and no credential:

```
endpoint ep_0123456789abcdef (vercel-demo) at https://demo-abc.vercel.app
fetch only
```

It never creates a pool or binding. A repeated run reuses the endpoint id and
the stored relay credential, updates the endpoint in place and reports the same
id.

## Protection and failure recovery

The command never changes deployment protection. A protected deployment
answers a redirect; that is reported as protected, with no credential
forwarded and no local registration. Weakening protection is a separate owner
decision.

- A missing or invalid local config is a local load error; no provider call is
  made.
- An existing endpoint with the same name that is not Vercel, or that uses a
  different credential form, is refused before any provider mutation.
- A deployment URL must be HTTPS on Vercel's domain and match the expected
  project. A TLS-valid URL for another project gets no relay credential and no
  health probe.
- A readiness timeout or failed health check leaves the remote deployment
  possibly existing but registers nothing locally.
- If the config save fails after remote verification, the command reports the
  deployment id and reason; the config file is untouched. Re-run after fixing
  the path; the endpoint is upserted by name.
- Back up the config before deploying; there is no reveal command for stored
  credentials.

**Fetch egress is disabled. Do not register this as a usable fetch deployment.**
The provider connection-time public-address/TLS identity gate remains open.
Authenticated health 204 proves only reachability and credentials. See
[`../fetch-relay/README.md`](../fetch-relay/README.md) for configuration, the
connector contract and the dated provider evidence review.

Mock-tested packaging is not live deployment evidence. No deployment,
protection adjustment or provider call is part of the test suite.
