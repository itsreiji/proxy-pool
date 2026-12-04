# Provider egress feasibility for connection-time enforcement

**Status:** research only. **Date:** 2026-12-04. **Scope:** the M4 fetch relay provider gate
(Decision 2 of `docs/superpowers/plans/2026-12-04-m4-fetch-relay.md`). No provider request,
credential, deployment or account change was used. All sources are current official
documentation fetched read-only on 2026-12-04.

## The question

The relay may only carry fetch traffic when the runtime can prove, at connection time, that:

- **(a)** the destination is an operator-approved origin;
- **(b)** the address actually connected to is public (not loopback, private, link-local,
  metadata or otherwise special);
- **(c)** TLS identity is verified for the approved host.

A DNS precheck followed by an independent `fetch(url)` is not evidence of any of this.
Redirects must stay manual. Per the task rules, **"not documented" is recorded as "not
established", never as "safe"**, and this document distinguishes quoted facts from
inference.

## Verdicts

| Provider | Verdict | Basis |
| --- | --- | --- |
| Cloudflare Workers | **Not established** | `connect()` takes a hostname only; no address pinning, no documented SNI/certificate controls, no egress allowlist. The documented private-address block is real but not the full boundary. |
| Vercel (Node.js runtime) | **Enforceable at connection time in application code**, with no documented provider egress boundary | Node's documented `lookup`, TLS `servername`/`checkServerIdentity`/`rejectUnauthorized` and `socket.remoteAddress` allow a pinned, verified single-use connection. Vercel documents full Node.js API support. Requires an integration test on the deployed runtime. |

Neither provider has a documented platform-level egress proxy that could enforce the
boundary instead of the connector.

## Cloudflare Workers

### `fetch()`

Documented:

- `fetch(resource, options)` is URL-based. The Fetch and Request references document no
  parameter that selects, pins or reports the resolved address.
- `resolveOverride` is the only documented DNS-related override, and it is zone-bound:
  > "Directs the request to an alternate origin server by overriding the DNS lookup. The
  > value of `resolveOverride` specifies an alternate hostname which will be used when
  > determining the origin IP address, instead of using the hostname specified in the URL.
  > ... However, `resolveOverride` will only take effect if both the URL host and the host
  > specified by `resolveOverride` are within your zone. If either specifies a host from a
  > different zone / domain, then the option will be ignored for security reasons."
  >
  > — <https://developers.cloudflare.com/workers/runtime-apis/request/>
- `global_fetch_strictly_public` is about zone routing, not address filtering:
  > "When the `global_fetch_strictly_public` compatibility flag is enabled, the global
  > `fetch()` function will strictly route requests as if they were made on the public
  > Internet."
  >
  > "This means requests to a Worker's own zone will loop back to the \"front door\" of
  > Cloudflare and will be treated like a request from the Internet, possibly even looping
  > back to the same Worker again."
  >
  > — <https://developers.cloudflare.com/workers/configuration/compatibility-flags/>
- Redirect control is documented:
  > "With `manual`, it returns the redirect response without following it."
  >
  > — <https://developers.cloudflare.com/workers/runtime-apis/fetch/>

Not documented: any SSRF control, destination allowlist, address pinning, or connected-address
observation for `fetch()`. **Inference:** `fetch()` can satisfy (a) only because the relay
enforces its own exact-origin allowlist, and satisfies neither (b) nor (c) at connection time.

### `cloudflare:sockets` `connect()`

Documented:

- > "The Workers runtime provides the `connect()` API for creating outbound TCP connections
  > from Workers."
- `SocketAddress` has exactly two fields: `hostname` ("The hostname to connect to.
  Example: `cloudflare.com`.") and `port`. There is no address, family, resolver or TLS-name
  parameter.
- TLS is a boolean-ish transport choice:
  > "`secureTransport` \"off\" | \"on\" | \"starttls\" — Defaults to `off` ... Specifies
  > whether or not to use TLS when creating the TCP socket."
  >
  > "`startTls()` : Socket — Upgrades an insecure socket to a secure one that uses TLS,
  > returning a new Socket."
- The connected peer is reported only after connecting:
  > "`remoteAddress` string | undefined — The address of the remote peer the socket is
  > connected to. May not always be set."
  >
  > "`opened` `Promise<SocketInfo>` — This promise is resolved when the socket connection is
  > established and is rejected if the socket encounters an error."
- The platform documents some egress restrictions:
  > "Outbound TCP sockets to Cloudflare IP ranges are blocked."
  >
  > "Your socket is connecting to an address that was disallowed. Examples of a disallowed
  > address include Cloudflare IPs, `localhost`, and private network IPs."
  >
  > (also: outbound port 25 is prohibited by default)
  >
  > — <https://developers.cloudflare.com/workers/runtime-apis/tcp-sockets/>

Not documented: a servername/SNI override, CA selection, certificate-verification policy, or
any way to supply the already-validated address to `connect()`. **Inference:** `connect()`
resolves the hostname itself; `remoteAddress` can assert the peer only after the connection
exists; and because TLS is configured through `connect()` alone, there is no documented way to
dial an IP literal while presenting the approved host as SNI. The private-address block is a
real platform control, but the docs give "examples", not an exhaustive specification, and it
does not address (a) or (c).

### `node:net` and `node:tls` compatibility

Documented:

- > "These functions use `connect` functionality from the built-in `cloudflare:sockets`
  > module."
  >
  > "Note that the `net.Server` class is not supported by Workers."
  >
  > — <https://developers.cloudflare.com/workers/runtime-apis/nodejs/net/>
- > "The following APIs are available: `connect`, `TLSSocket`, `checkServerIdentity`,
  > `createSecureContext`."
  >
  > "The full `node:tls` API is documented in the Node.js documentation for `node:tls`."
  >
  > — <https://developers.cloudflare.com/workers/runtime-apis/nodejs/tls/>

This creates a plausible candidate that is **not established**: connect to a validated IP
literal with `node:net`, then `tls.connect({ socket, servername, rejectUnauthorized: true })`.
Workers documents which Node APIs exist, not that the Workers implementation honours the
Node `lookup` option, the `socket` option, `servername`, or default hostname verification.
The Workers pages must be treated as the contract here; the Node reference describes the API
shape, not Workers network semantics.

### Equivalent provider boundary

- Workers VPC is documented as private-network connectivity:
  > "Workers VPC allows you to connect your Workers to your private APIs, services, and
  > databases in external clouds (AWS, Azure, GCP, on-premise, and others) that are not
  > accessible from the public Internet."
  >
  > "VPC Networks support HTTP via fetch() and raw TCP via connect() for non-HTTP services"
  >
  > — <https://developers.cloudflare.com/workers-vpc/>
- No documented egress allowlist or filtering proxy for Worker traffic was found in the
  Workers documentation reviewed. The documented Worker egress controls are the
  private/Cloudflare-IP blocks above and VPC attachment.

### Verdict

**Not established.** (a) can be enforced by the relay's own origin allowlist. (b) is
partially addressed by the documented private/localhost block, but the runtime offers no
documented way to bind the connection to the addresses the relay validated, and the peer is
only observable post-connect. (c) is not documented at all: there is no documented SNI or
certificate-verification contract independent of the connect hostname. The `node:tls` path is
a hypothesis to test, not provider evidence.

### Missing guarantees

1. A way to pass the relay's validated address set to `connect()`/`fetch()` and forbid a
   second resolution.
2. A documented TLS SNI and hostname-verification contract for the approved host,
   independent of the address dialled.
3. An exhaustive, documented public-address-only guarantee (the docs give examples).
4. A provider egress allowlist or proxy that could enforce (a)-(c) instead.

## Vercel (Node.js runtime)

### Documented facts

- The Node.js runtime is fully documented as Node-compatible:
  > "Complete Node.js compatibility: The Node.js runtime offers access to all Node.js APIs"
  >
  > "Vercel Functions using the Node.js runtime support all Node.js APIs, including standard
  > Web APIs such as the Request and Response Objects."
  >
  > — <https://vercel.com/docs/functions/runtimes/node-js>
- TCP sockets are part of the documented runtime resource model:
  > "Vercel Functions have a limit of 1,024 file descriptors shared across all concurrent
  > executions."
  >
  > "File descriptors are used for: Open files; Network connections (TCP sockets, HTTP
  > requests); Database connections; File system operations"
  >
  > — <https://vercel.com/docs/functions/limitations>
- The Edge runtime cannot run this connector: it provides "a subset of Web APIs such as
  `fetch`, `Request`, and `Response`", and its compatible Node modules list does not include
  `net` or `tls` (<https://vercel.com/docs/functions/runtimes/edge>). The connector therefore
  requires the Node.js runtime.

The Node.js primitives needed for connection-time enforcement are documented:

- Custom resolution for HTTP requests:
  > "`lookup` <Function> Custom lookup function. Default: `dns.lookup()`."
  >
  > — <https://nodejs.org/api/http.html>
- The same option on sockets, including the multi-address case:
  > "`lookup` <Function> Custom lookup function. Default: `dns.lookup()`."
  >
  > "`autoSelectFamily` <boolean>: ... The `all` option passed to lookup is set to `true` and
  > the sockets attempts to connect to all obtained IPv6 and IPv4 addresses, in sequence,
  > until a connection is established."
  >
  > "`socket.remoteAddress` ... The string representation of the remote IP address. ...
  > Value may be undefined if the socket is destroyed"
  >
  > — <https://nodejs.org/api/net.html>
- TLS identity for a host that is not the dialled address:
  > "`servername` <string> Server name for the SNI (Server Name Indication) TLS extension. It
  > is the name of the host being connected to, and must be a host name, and not an IP
  > address."
  >
  > "`checkServerIdentity(servername, cert)` <Function> A callback function to be used
  > (instead of the builtin `tls.checkServerIdentity()` function) when checking the server's
  > host name (or the provided servername when explicitly set) against the certificate."
  >
  > "`rejectUnauthorized` <boolean> If not `false`, the server certificate is verified
  > against the list of supplied CAs. An `'error'` event is emitted if verification fails;
  > `err.code` contains the OpenSSL error code. Default: `true`."
  >
  > "`socket` <stream.Duplex> Establish secure connection on a given socket rather than
  > creating a new socket. ... If this option is specified, `path`, `host`, and `port` are
  > ignored, except for certificate validation."
  >
  > — <https://nodejs.org/api/tls.html>
- Keeping the approved hostname as the target keeps SNI and verification on that host
  (`https.Agent` options):
  > "`servername` <string> the value of Server Name Indication extension to be sent to the
  > server. ... Default: host name of the target server, unless the target server is
  > specified using an IP address, in which case the default is `''` (no extension)."
  >
  > — <https://nodejs.org/api/https.html>
- The `fetch()`/undici route also documents a custom connector; the docs show an example
  labelled "Custom DNS lookup":
  ```js
  const client = new Client('https://example.com', {
    connect: { lookup (hostname, options, callback) { /* pin here */ } }
  })
  ```
  > — <https://undici.nodejs.org/#/docs/api/Client> (page source:
  > `docs/docs/api/Client.md` in `nodejs/undici`)

### Egress path on Vercel

Vercel documents static egress addresses, not destination filtering:

- > "Static IP is a service provided by Vercel that assigns a set of fixed outbound IP
  > addresses used for egress traffic from your deployments."
  >
  > "NAT gateway: Traffic exits through a managed NAT gateway for consistent IPs"
  >
  > — <https://vercel.com/docs/networking/static-ips>
- Secure Compute provides "Your own dedicated private network inside a VPC", "Static IPs
  that won't change, plus a NAT Gateway", and "Complete isolation, so only your specified
  resources can reach your Vercel Functions"
  (<https://vercel.com/docs/networking/secure-compute>).

These controls fix which source address the origin sees. They do not restrict which
destination the function may reach, and no documented Vercel egress allowlist or filtering
proxy was found.

### A connector the documented primitives support

1. Resolve once in the relay (`egress.resolve`), reject empty/uncertain/mixed/non-public
   results, and freeze the set.
2. Open with `lookup(hostname, options, callback)` returning **only** that frozen set, never
   calling `dns.lookup` again, and honouring `options.all` (Happy Eyeballs passes
   `all: true`). Keep the approved hostname as `host` so SNI and `checkServerIdentity`
   default to it; set `rejectUnauthorized: true` explicitly.
3. On `connect`/`secureConnect`, compare `socket.remoteAddress` with the pinned address
   (normalising IPv4-mapped IPv6) and destroy the socket before writing any request bytes on
   mismatch.
4. Send exactly one request on that socket, return any 3xx unchanged instead of following
   `Location`, and never retry or re-resolve.

This satisfies (a) by the relay's allowlist, (b) by pinning plus a pre-request peer check, and
(c) by SNI plus default certificate hostname verification.

### Verdict

**Enforceable at connection time in application code on the Node.js runtime.** The
mechanism is documented by Node and Vercel states full Node.js API support. No Vercel-level
egress boundary is documented, so the guarantee is the connector's, not the platform's, and
it must be proven by an integration test on the deployed runtime.

### Missing guarantees

1. No Vercel document states that the Node runtime's DNS/TLS/socket semantics are
   unmodified by the platform; this must be tested, not assumed.
2. No provider egress allowlist exists to fall back on if the connector is bypassed.
3. `remoteAddress` "may be undefined if the socket is destroyed"; the check must fail
   closed when it is unavailable.

## Recommended next step

Keep `workers/fetch-relay/src/egress.js` a `supported: false` stub until a connector is
implemented and independently tested.

1. **Vercel is the only currently documented path.** Implement `egress.open` for the Vercel
   Node runtime as above, with a local TLS fixture (pinned address, wrong-host certificate,
   rebinding lookup, redirect response) and a deployed canary that proves
   `socket.remoteAddress` equals the pinned address and that a non-pinned lookup is refused.
   Then have a separate reviewer check the exact diff and evidence.
2. **Do not enable Cloudflare fetch egress.** If Cloudflare is still desired, prototype the
   `node:net` IP-literal plus `node:tls` `servername` path in `workerd` first; it is a
   hypothesis, and only official Workers documentation of those semantics would make it
   provider evidence.
3. Never replace this with a DNS precheck followed by global `fetch()`; that remains the
   explicitly rejected design.
