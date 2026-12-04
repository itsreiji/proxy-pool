# Vercel fetch adapter

`api/relay.js` implements the documented Web-standard default `fetch(request)`
function signature and delegates to `../fetch-relay`. It has no tunnel route.
Run `npm test` here for the shared adapter contract and no-tunnel test.

**Fetch egress is disabled. Do not register this as a usable fetch deployment.**
The provider connection-time public-address/TLS identity gate remains open.
Authenticated health 204 proves only reachability and credentials. See
[`../fetch-relay/README.md`](../fetch-relay/README.md) for configuration, the
connector contract and the dated provider evidence review.

This is a source adapter, not a standalone deployable bundle: it imports the
shared handler in the sibling directory. Task 6 will package shared sources and
route `/fetch` and `/health` (or an explicitly configured base) to this function.
No deployment, protection adjustment or CLI integration is part of Task 2.
