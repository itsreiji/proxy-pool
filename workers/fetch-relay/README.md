# Shared fetch handler (M4 Task 2)

The shared handler and both provider adapters are implemented and tested locally.
**Production fetch egress is disabled.** `src/egress.js` has no resolver, socket
or fetch implementation, and no environment setting enables it. An authorized,
approved fetch request returns empty 502 with
`x-relay-error: safety-unavailable` before accessing the body or doing I/O.
Successful fake exchanges are contract evidence only, not provider safety evidence.

## Configuration and wire contract

- Configure exactly one credential form: `MAGPIE_RELAY_TOKEN`, or both
  `MAGPIE_RELAY_USER` and `MAGPIE_RELAY_PASSWORD`. Missing, partial or conflicting
  configuration is 403. Credential conflicts in a request are 401. Token failure
  is 401 with `x-relay-auth: required`; attempted Basic failure is 407 with the
  Basic proxy challenge. Origin `Authorization` never authenticates the relay.
- `MAGPIE_RELAY_ALLOWED_ORIGINS` is a JSON array of canonical HTTPS origins.
  Missing/empty approves nothing; any invalid entry invalidates the entire list.
  This approval is independent of the local proxy's approval list.
- Optional `MAGPIE_RELAY_BASE_PATH` is a slash-separated path of ASCII letters,
  digits, underscore and hyphen, with no trailing slash. Default is empty.
  Routes are `<base>/fetch` and `<base>/health`; no query on either route.
- Auth runs before body access or destination resolution. HEAD health returns
  empty 204 without contacting an origin, including while fetch is disabled.
  It is not an enablement or deployment-readiness check.
- Fetch target/path and methods follow `tests/fixtures/fetch-contract.json`.
  HEAD fetch is an origin request. No CONNECT, upgrades, HTTP rewrite or fallback.
  Duplicate wire values merged by Headers contain a comma plus space and are
  rejected by the strict syntax rules. The parser never decodes/rejoins paths.
- The handler removes hop-by-hop and Connection-nominated headers, proxy
  credentials/challenges, forwarding identity, Host, Content-Length and all
  `x-relay-*` in both directions. The connector derives authority and framing.
  Origin authorization, content type and other end-to-end fields are preserved.
- Origin 3xx is returned unchanged with its Location; there is no second request.
  Relay-generated responses have an empty body and reserved `x-relay-error`
  class: `configuration`, `authentication`, `route`, `method`, `destination`,
  `safety-unavailable` or `upstream`. An origin cannot supply this marker.
  Stream errors use only `relay stream failed`, never the underlying error.

## Internal connector contract, not a provider API

Only code can supply this interface. Tests replace the egress module using a
test-only module loader; production accepts no injected connector from a caller,
environment binding or request header.

1. `supported` is false until the implementation and documented provider boundary
   are independently reviewed. A boolean from configuration is not evidence.
2. `resolve(hostname, signal)` returns all candidate IP address strings. The
   handler rejects empty, uncertain, non-public or mixed results before opening.
   Classification is conservative: IPv4 special-use blocks, all IPv6 outside
   global unicast, special-purpose/documentation/6to4 ranges and mapped forms are
   denied. Local/metadata names and unsafe literals are denied before resolution.
3. `open({hostname, port, addresses, signal})` must connect **only** to the given
   validated addresses, without another DNS lookup, proxy, host override or
   fallback. It must validate TLS certificate identity for the approved hostname
   before returning a channel. It must release partial resources on rejection.
4. `channel.send({url, method, headers, body, redirect, signal})` performs exactly
   one request on that bound connection, with redirects disabled (`manual`), no
   retries, and authority/framing derived from the approved URL and streamed
   body. No automatic decoding that invalidates retained response headers.
   It returns a status, Headers and ReadableStream (or null).
5. `channel.close()` releases the exchange. Abort must terminate setup and I/O
   even when no consumer is polling. The handler propagates downstream cancel,
   request abort, body EOF and either stream's errors, without buffering or replay.

## Provider gate review (2026-12-04)

Official documentation was queried through Context7, read-only:

- [Workers Request](https://developers.cloudflare.com/workers/runtime-apis/request):
  `resolveOverride` selects an alternate DNS hostname with same-zone restrictions.
  This does not establish validated-address pinning for arbitrary approved LLM
  origins. The documented `manual` redirect mode is suitable, but unrelated to
  connection-time address enforcement.
- [Workers TCP sockets](https://developers.cloudflare.com/workers/runtime-apis/tcp-sockets):
  the retrieved `connect`/TLS documentation did not establish the complete
  validated-IP plus independent approved-host TLS identity boundary required by
  this contract. This is a missing verification, not a claim of impossibility.
- [Vercel Functions API](https://vercel.com/docs/functions/functions-api-reference)
  and [Functions](https://vercel.com/docs/functions): the Web-standard default
  `{ fetch(request) }` adapter and streaming response are documented. The retrieved
  documentation did not establish connection-time public-only enforcement for
  a global fetch call.

The Vercel Node.js connector now exists in `../vercel-fetch/src/egress.js`
(pinned lookup, explicit SNI, peer-address check, single exchange) and is
covered by loopback tests, but it is not wired into this handler and no
provider runtime has been verified. The blocker remains a documented,
independently tested connector on the deployed runtime, or an equivalent
enforced provider boundary. DNS preflight followed by independent
`fetch(url)` is not acceptable. Health 204 is not evidence of
that boundary. No live provider requests, credentials, deployments or protection
changes were used. Vercel packaging/routing and deployment CLI belong to Task 6.

## Local verification

Run `npm test` in this directory, `../cloudflare-tunnel` and `../vercel-fetch`.
There are no installed dependencies. The same behavioral suite runs against the
shared handler and both adapters. Recording egress is wholly in process; address
fixtures are inert. A separate process with the production egress module verifies
both shipped adapters remain disabled, even with attempted header/env overrides.
