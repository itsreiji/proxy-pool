# Vercel fetch adapter

`api/relay.js` implements the documented Web-standard default `fetch(request)`
function signature and delegates to `../fetch-relay`. It has no tunnel route.
`vercel.json` routes `/fetch` and `/health` to that function and pins the path
the function observes with a `request.path` transform. Run `npm test` here for
the shared adapter contract and no-tunnel test.

`proxy-pool deploy vercel` packages this adapter with the shared handler sources
under `lib/fetch-relay/` (the repository import is rewritten), upserts
`MAGPIE_RELAY_TOKEN` and `MAGPIE_RELAY_ALLOWED_ORIGINS`, deploys the template,
waits for readiness, verifies the deployment belongs to the expected project,
requires an authenticated health 204 and only then registers a fetch-only local
endpoint. It never changes deployment protection: a protected deployment answers
a redirect, which is treated as not ready. See `docs/relay.md` for the wire
contract.

**Fetch egress is disabled. Do not register this as a usable fetch deployment.**
The provider connection-time public-address/TLS identity gate remains open.
Authenticated health 204 proves only reachability and credentials. See
[`../fetch-relay/README.md`](../fetch-relay/README.md) for configuration, the
connector contract and the dated provider evidence review.

Mock-tested packaging is not live deployment evidence. No deployment, protection
adjustment or provider call is part of the test suite.
