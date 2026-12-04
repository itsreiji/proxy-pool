# proxy-pool

Self-hosted proxy pool: one Rust binary that listens as an HTTP/HTTPS/SOCKS5
proxy on your machine (or a server), forwards through Cloudflare Workers or
Vercel relays, and ships a web UI on Linux.

The design is derived from magpie's proxy-pools subsystem. This repository is
independent: magpie is a reference, not a dependency.

Status: M1-M3 are implemented and tested. M4 (fetch relay, Vercel deployment,
fetch dispatch) is implemented locally, but production fetch egress stays
disabled until a provider connector passes the connection-time safety gate.
M5-M7 are planned.

- Spec: [docs/PLAN.md](docs/PLAN.md)
- UI design direction: [DESIGN.md](DESIGN.md)
- Plans: [docs/superpowers/plans/](docs/superpowers/plans/)
  - [Foundation (M1)](docs/superpowers/plans/2026-12-04-foundation.md)
  - [Cloudflare tunnel (M2)](docs/superpowers/plans/2026-12-04-m2-cloudflare-tunnel.md)
  - [Pool core (M3)](docs/superpowers/plans/2026-12-04-m3-pool-core.md)
  - [Fetch relay (M4)](docs/superpowers/plans/2026-12-04-m4-fetch-relay.md)
- License: MIT OR Apache-2.0
