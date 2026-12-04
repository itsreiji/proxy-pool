# proxy-pool

Self-hosted proxy pool: one Rust binary that listens as an HTTP/HTTPS/SOCKS5
proxy on your machine (or a server), forwards through Cloudflare Workers or
Vercel relays, and ships a web UI on Linux.

The design is derived from magpie's proxy-pools subsystem. This repository is
independent: magpie is a reference, not a dependency.

- Plan: [docs/PLAN.md](docs/PLAN.md)
- License: MIT OR Apache-2.0
