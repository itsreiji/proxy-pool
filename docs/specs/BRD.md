# BRD: proxy-pool

| Field | Value |
| --- | --- |
| Document | Business Requirement Document |
| Product | proxy-pool |
| Scope | The repository at milestones M1-M4, plus the planned M5 to M7 scope in `docs/PLAN.md`; provider fetch egress remains gated |
| Status | Draft for review |
| Audience | The operator who runs magpie and deploys relays, and anyone maintaining this repository |

## 1. Problem

magpie's official binary can be pointed at an HTTP proxy through its ordinary proxy fields. A single relay behind that address is a single point of failure and a single credential: when it dies, traffic stops, and the operator has no view of health or usage. Operators who deploy relays on Cloudflare Workers or Vercel need a pool they can trust, with several endpoints, known health, ordered bindings, and one local proxy address magpie already knows how to use. proxy-pool exists to be that pool, as a separate daemon the operator runs.

## 2. Who is affected

The primary user is one operator on Linux, often on a laptop or a small server (DESIGN.md), who runs magpie and deploys the relays. The magpie binary is the intended client: it is configured with `http://127.0.0.1:3333` and proxy credentials, and it is never modified. Cloudflare and Vercel carry the relayed traffic and are external dependencies whose capabilities limit what the product can do. Developers maintaining this repository are affected by the documented contracts: the config schema, the relay protocol, and the requirement IDs in the SRS.

## 3. Business objectives

1. Give magpie one local proxy address backed by a pool of relay endpoints, so one failing relay does not stop the operator.
2. Require no change to magpie: integration is magpie's ordinary proxy configuration.
3. Make pool state (health, usage, failures) visible and manageable from a web UI on Linux.
4. Keep relay and login secrets out of logs, API responses, and the repository.
5. Ship as one Rust binary that is easy to run on a single machine.

## 4. Scope

### In scope

- HTTP proxy listener with absolute-form forwarding and CONNECT, plus Basic proxy auth (implemented).
- Cloudflare Worker WebSocket tunnel relay with a versioned handshake (implemented).
- SOCKS5 and HTTPS listeners (planned M6).
- Pool model: endpoints, pools, bindings, strategies, health, failover (implemented M3).
- Fetch relay and Vercel deployment (implemented locally M4; provider egress disabled and FR-011 still planned).
- Dioxus web UI for administration (planned M5).
- Config schema with 0600 atomic writes and Argon2id password hashes (implemented, schema 1).
- Packaging for Linux (implemented M7: static musl archives with checksums and a systemd unit).

### Out of scope

- Any change to magpie's code or release.
- TLS interception or a trusted CA: CONNECT carries raw bytes end to end.
- Relay vendors other than Cloudflare and Vercel; Deno and Netlify are recorded as excluded in PLAN section 2.4.
- A hosted or multi-tenant service. This is a self-hosted tool for one operator.
- Non-Linux distribution targets; M7 packages static Linux binaries.

## 5. Constraints

- No magpie code changes. magpie is a reference, not a dependency (README).
- CONNECT must carry raw bytes. The relay cannot terminate TLS, so the vendor must support WebSocket plus outbound TCP; in scope, only Cloudflare Workers can (PLAN section 3).
- Rust 2024, no unsafe (AGENTS.md).
- Secrets at rest: config 0600, passwords as Argon2id hashes, relay credentials write-only.
- Loopback binds by default; a non-loopback listener requires credentials.
- Every milestone ends with `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` green.

## 6. Stakeholders

| Role | Interest | Influence |
| --- | --- | --- |
| Operator | Working traffic, visible health, safe credentials | Sets priorities and runs the daemon |
| magpie client | A standards-compliant proxy at the configured address | Cannot be changed; its behavior is a constraint |
| Cloudflare, Vercel | Relay runtimes for deployed endpoints | Their capabilities set what is possible |
| Repository maintainers | Stable contracts for config, protocol, and requirements | Own the documentation and tests |

## 7. Success criteria

These are outcomes, not metrics. The repository defines no benchmark, customer target, or uptime number.

- The operator points magpie at proxy-pool with ordinary proxy settings and completes an HTTPS request through a deployed Cloudflare relay, observed in logs as a CONNECT with `transport="relay"` and byte counts (docs/verification.md).
- With the relay disabled, the same request works through a direct CONNECT.
- A bound pool with no usable endpoint produces an explicit failure, never a silent direct connection.
- `proxy-pool check` catches an invalid config before the daemon starts.
- No relay token, proxy password, or JWT secret appears in logs, error text, or the API.
- Once M5 ships, the operator manages endpoints, pools, and bindings from the browser instead of editing TOML.

## 8. Decision: standalone Rust daemon

The build is a standalone daemon, not an extension of magpie. The recorded reasons are:

- magpie's relay protocol is header based (`x-relay-target`, `x-relay-path`), while magpie now connects to proxy-pool as an ordinary proxy and sends HTTPS as CONNECT, which needs a raw byte tunnel (PLAN section 2.4 and section 3).
- The binding owner is the listener or client in proxy-pool's config, not an upstream API key inside magpie.
- Credentials are separate for proxy and web login, with a relay token or user/pass.
- Keeping magpie untouched means the pool can be administered and upgraded independently.

The decided stack is a Rust core plus a Dioxus web UI with client-side rendering (PLAN section 4.2). The accepted tradeoff is that the operator runs two processes and configures magpie's proxy field.

## 9. Risks

- Vendor concentration: only Cloudflare can serve CONNECT in scope, so a Cloudflare outage or policy change blocks HTTPS relay traffic. The pool can hold several Workers, and failures are explicit.
- Credential exposure: one config file holds relay tokens and login hashes. 0600 permissions, redaction, and write-only API fields limit the blast radius.
- Open proxy or SSRF: a public bind without credentials, or a weak Worker guard, exposes the host network. Loopback defaults, credential checks, and Worker SSRF guards reduce it; DNS rebinding remains a documented residual risk (docs/relay.md).
- Protocol drift: a Worker and client built from different versions could hang. The versioned handshake turns that into a clear error.
- Scope and parity: the magpie parity checklist is broad. Milestones keep each step shippable, but M5 is the largest.
- Adoption friction: the operator must deploy a Worker and edit magpie's proxy setting. Clear docs and `init` output reduce it.

## 10. Open decisions

PLAN section 13 records the open ones: strategy subset, traffic persistence, Worker script language, embedded versus external UI assets, tunnel framing, and whether the HTTPS listener ships early or in M6. The UI stack is decided (Dioxus web, client-side rendering). This document does not resolve them.
