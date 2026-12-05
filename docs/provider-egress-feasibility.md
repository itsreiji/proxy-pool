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
| Cloudflare Workers | **Not established** | No documented address pinning or TLS-name control on `connect()`; Gateway can proxy `cf1:network` egress with DNS/HTTP/Network policies, but connected-address and origin-TLS enforcement are not documented for it. |
| Vercel (Node.js runtime) | **Enforceable in Node.js; contingent on a Vercel runtime integration test** | Node's documented `lookup`, TLS `servername`/`checkServerIdentity`/`rejectUnauthorized` and `socket.remoteAddress` allow a pinned, verified single-use connection. Vercel documents full Node.js API support; the guarantee still needs a deployed-runtime test. |

Vercel documents no platform-level egress proxy for this boundary. Cloudflare documents
Gateway as an egress proxy for a `cf1:network` binding, but not as an enforcer of the
connected address or origin TLS identity; see the Gateway evaluation below.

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

Not documented **for unbound global `fetch()`**: any SSRF control, destination allowlist,
address pinning, or connected-address observation. (Workers VPC bindings are different: VPC
Services document that they "enforce that requests are routed to their intended service
without exposing the entire network, securing your workloads and preventing server-side
request forgery (SSRF)" — <https://developers.cloudflare.com/workers-vpc/configuration/vpc-services/>.)
**Inference:** global `fetch()` can satisfy (a) only because the relay enforces its own
exact-origin allowlist, and satisfies neither (b) nor (c) at connection time.

### `cloudflare:sockets` `connect()`

Documented:

- > "The Workers runtime provides the `connect()` API for creating outbound TCP connections
  > from Workers."
- `SocketAddress` has exactly two fields: `hostname` ("The hostname to connect to.
  Example: `cloudflare.com`.") and `port`. There is no address, family, resolver or TLS-name
  parameter.
- TLS is a transport choice, not a configurable identity check:
  > "`secureTransport` \"off\" | \"on\" | \"starttls\" — Defaults to `off` ... Specifies
  > whether or not to use TLS when creating the TCP socket."
  >
  > "`startTls()` : Socket — Upgrades an insecure socket to a secure one that uses TLS,
  > returning a new Socket."
- Workers' Node TLS support does not necessarily honour Node TLS options. The
  `throw_on_not_implemented_tls_options` compatibility flag documents the default of
  silently ignoring them:
  > "When enabled, passing unsupported TLS options (e.g. `checkServerIdentity`) to
  > `tls.connect()` or `new TLSSocket()` throws `ERR_OPTION_NOT_IMPLEMENTED` instead of
  > silently ignoring them"
  >
  > — <https://developers.cloudflare.com/workers/configuration/compatibility-flags/>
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

There is no documented address pinning or TLS-name control: no servername/SNI override, CA
selection, certificate-verification policy, or any way to supply the already-validated
address to `connect()`. **Inference:** `connect()` resolves the hostname itself;
`remoteAddress` can assert the peer only after the connection exists; and because TLS is
configured through `connect()` alone, there is no documented way to dial an IP literal while
presenting the approved host as SNI. The private-address block is a real platform control,
but the docs give "examples", not an exhaustive specification, and it does not address (a) or
(c).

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
literal with `node:net`, then
`tls.connect({ socket, servername: hostname, rejectUnauthorized: true })`. `servername` must
be set explicitly: Node documents that "`tls.connect()` does not enable the SNI (Server Name
Indication) extension by default ... To enable SNI, set the `servername` option in addition
to `host`" (<https://nodejs.org/api/tls.html>), and with the `socket` option "`path`, `host`,
and `port` are ignored, except for certificate validation". Workers documents which Node APIs
exist, not that the Workers implementation honours the Node `lookup` option, the `socket`
option, `servername`, or default hostname verification; the compatibility flag above shows
some TLS options are silently ignored. The Workers pages must be treated as the contract
here; the Node reference describes the API shape, not Workers network semantics.

### Equivalent provider boundary: Cloudflare Gateway

A `cf1:network` VPC Network binding is a documented egress proxy, which matters for the
"equivalent provider boundary" question:

- > "A binding with `network_id: \"cf1:network\"` sends your Worker's traffic to public
  > Internet destinations through Cloudflare Gateway. Gateway enforces your DNS, HTTP, and
  > Network policies and logs the traffic."
  >
  > "Only calls made on the binding go through Gateway. A global `fetch()` does not."
  >
  > "`connect()` supports plaintext TCP only."
  >
  > "`connect()` over VPC Networks currently supports plaintext TCP only. Workers VPC does
  > not establish TLS for `connect()`, so destinations that require implicit TLS ... are not
  > supported. To reach an HTTPS destination, use `fetch()` with an `https://` URL."
  >
  > — <https://developers.cloudflare.com/workers-vpc/configuration/vpc-networks/>

Gateway's documented policy surface (<https://developers.cloudflare.com/cloudflare-one/traffic-controls/>):

- **DNS policies** match `Domain`/`Host` before resolution and `Resolved IP` after
  resolution, with Allow, Block and Override actions
  (<https://developers.cloudflare.com/cloudflare-one/traffic-controls/dns-policies/>).
- **HTTP policies** match `Host`, `Domain`, `URL` and other request attributes with Allow or
  Block. HTTPS inspection requires a Cloudflare root certificate or custom certificate and
  TLS decryption (<https://developers.cloudflare.com/cloudflare-one/traffic-controls/http-policies/>).
- **Network policies** match `Destination IP`, `Destination Port`, `Protocol`, `SNI` and
  `SNI Domain` with Allow or Block
  (<https://developers.cloudflare.com/cloudflare-one/traffic-controls/network-policies/>).

Evaluated against the M4 requirements:

- **(a) approved origin:** partially. An exact `Host`/`Domain`/`URL` Allow policy (plus a
  catch-all Block) restricts the requested origin, and a DNS `Host` policy restricts what
  can resolve. These match names, not the connected address; only a `Destination IP`
  Network policy ties policy to the IP destination, and only an `SNI` policy ties it to the
  TLS server name. The policy set is tenant
  configuration that can change independently of the relay, so the relay's own allowlist
  remains necessary.
- **(b) connected address public:** not established. `Destination IP` is a Network selector
  and `Resolved IP` is a DNS selector, so an operator could block private ranges, but no
  default private-address block for this path is documented, and the HTTP `Destination IP`
  selector is explicitly limited: "Only applies to traffic sent through the Cloudflare One
  Client." Whether HTTP-proxied Worker traffic exposes its actual connected IP to Network
  policy is not documented.
- **(c) TLS identity:** not established. HTTP inspection of HTTPS requires TLS decryption,
  which means Gateway terminates the Worker's TLS. **Inference:** the Worker then verifies
  Gateway's certificate, not the origin's, while Gateway's verification of the origin
  certificate is not documented. Without decryption, `Host`/`URL` HTTP policies cannot
  apply; only SNI-based Network policies can. **Inference:** in that mode the Worker's TLS is
  end-to-end and its own verification is the only origin identity check.

**Inference:** Gateway therefore documents a policy enforcement point and logging, not an
equivalent enforced boundary for (b) and (c). It also cannot host the internal connector
contract: over `cf1:network`, `connect()` is plaintext-only, so an HTTPS exchange must use
`binding.fetch()`, which returns control of the dial and TLS to Gateway.

### Verdict

**Not established.** (a) can be enforced by the relay's own origin allowlist. (b) is
partially addressed by the documented private/localhost block and by configurable Gateway
`Destination IP`/`Resolved IP` policies, but the runtime offers no documented way to bind
the connection to the addresses the relay validated, and the peer is only observable
post-connect. (c) is not documented at all: there is no documented SNI or
certificate-verification contract independent of the connect hostname, and Gateway's HTTPS
inspection model does not leave origin TLS verification with the Worker. The `node:tls` path
is a hypothesis to test, not provider evidence.

### Missing guarantees

1. A way to pass the relay's validated address set to `connect()`/`fetch()` and forbid a
   second resolution.
2. A documented TLS SNI and hostname-verification contract for the approved host,
   independent of the address dialled.
3. An exhaustive, documented public-address-only guarantee (the docs give examples).
4. A Gateway policy guarantee that the actual connected address is public and that origin
   TLS identity is verified for the approved host.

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
  `net` or `tls` (<https://vercel.com/docs/functions/runtimes/edge>). **Inference:** the
  connector therefore requires the Node.js runtime.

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
- For an `https.request`-based variant (not the `tls.connect({ socket })` path), the
  `https.Agent` keeps SNI and verification on the target host by default:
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
  > — <https://github.com/nodejs/undici/blob/main/docs/docs/api/Client.md>

### Egress path on Vercel

Vercel documents static egress addresses, not destination filtering:

- > "Static IP is a service provided by Vercel that assigns a set of fixed outbound IP
  > addresses used for egress traffic from your deployments."
  >
  > "NAT gateway: Traffic exits through a managed NAT gateway for consistent IPs"
  >
  > — <https://vercel.com/docs/networking/static-ips>
- Secure Compute provides "Your own dedicated private network inside a VPC" and "Static IPs
  that won't change, plus a NAT Gateway"
  (<https://vercel.com/docs/networking/secure-compute>). Its isolation language describes
  the private network around the project's functions, not an allowlist of outbound
  destinations.

**Inference:** these controls fix which source address the origin sees; they do not
restrict which destination the function may reach. No documented Vercel egress allowlist or
filtering proxy was found.

### A connector the documented primitives support

1. Resolve once in the relay (`egress.resolve`), reject empty/uncertain/mixed/non-public
   results, and freeze the set.
2. Open with `lookup(hostname, options, callback)` returning **only** that frozen set, never
   calling `dns.lookup` again, and honouring `options.all` (Happy Eyeballs passes
   `all: true`). Then wrap the connected socket with
   `tls.connect({ socket, servername: hostname, rejectUnauthorized: true })`. Set
   `servername` explicitly: "`tls.connect()` does not enable the SNI (Server Name
   Indication) extension by default"; with the `socket` option, "`path`, `host`, and `port`
   are ignored, except for certificate validation" (<https://nodejs.org/api/tls.html>).
   `checkServerIdentity` verifies the certificate against this `servername`.
3. On `secureConnect`, check `socket.remoteAddress` for membership in the frozen address set
   (normalising IPv4-mapped IPv6). On a non-member **or an undefined address**, destroy the
   socket and fail before writing any request bytes.
4. Send exactly one request on that socket, return any 3xx unchanged instead of following
   `Location`, then close the connection after the exchange completes. Never retry, re-resolve
   or reuse the connection (no keep-alive).

**Inference:** composed from these documented primitives, the connector satisfies (a) by the
relay's allowlist, (b) by pinning plus a pre-request peer check, and (c) by explicit SNI plus
the default `checkServerIdentity` against that servername.

### Verdict

**Enforceable in Node.js; contingent on a Vercel runtime integration test.** The mechanism
is documented by Node and Vercel states full Node.js API support. No Vercel-level egress
boundary is documented, so the guarantee is the connector's, not the platform's, and it must
be proven by an integration test on the deployed runtime.

### Missing guarantees

1. No Vercel document states that the Node runtime's DNS/TLS/socket semantics are
   unmodified by the platform; this must be tested, not assumed.
2. No provider egress allowlist exists to fall back on if the connector is bypassed.
3. `remoteAddress` "may be undefined if the socket is destroyed"; the check must fail
   closed when it is unavailable.

## Recommended next step

Keep `workers/fetch-relay/src/egress.js` a `supported: false` stub until a connector is
implemented and independently tested.

1. **Vercel is the only currently documented connector path.** Implement `egress.open` for
   the Vercel Node runtime as above, with a local TLS fixture (pinned address, wrong-host
   certificate, rebinding lookup, redirect response) and a deployed canary that proves
   `socket.remoteAddress` equals the pinned address and that a non-pinned lookup is refused.
   Then have a separate reviewer check the exact diff and evidence.
2. **Do not enable Cloudflare fetch egress.** If Cloudflare is still desired, prototype the
   `node:net` IP-literal plus `node:tls` `servername` path in `workerd` first; it is a
   hypothesis, and only official Workers documentation of those semantics would make it
   provider evidence. A `cf1:network` Gateway design is a separate product decision: it can
   restrict named destinations and log traffic, but does not document connected-address or
   origin-TLS enforcement, and `connect()` through it is plaintext-only.
3. Never replace this with a DNS precheck followed by global `fetch()`; that remains the
   explicitly rejected design.
