# proxy-pool

Self-hosted proxy pool: one Rust binary that listens as an HTTP/HTTPS/SOCKS5
proxy on your machine (or a server), forwards through Cloudflare Workers or
Vercel relays, and ships a web UI on Linux.

The design is derived from magpie's proxy-pools subsystem. This repository is
independent: magpie is a reference, not a dependency.

Status: M1-M4 are implemented. Production fetch egress stays disabled until a
provider connector passes the connection-time safety gate. M5 (web console:
login, pools, endpoints, bindings, listeners, settings, export/import) is
implemented with the M6 deferrals recorded in `docs/specs/SRS.md`. M6-M7 are
planned.

## Build prerequisites

- Rust 1.88 or newer (Rust 2024 edition; `jsonwebtoken` 12 requires 1.88).
- For the web UI: the `wasm32-unknown-unknown` target and the Dioxus CLI.

```bash
rustup target add wasm32-unknown-unknown
cargo install dioxus-cli --version 0.7.10 --locked
```

Build the UI bundle with `crates/ui/build.sh` (runs `dx bundle --release`
and syncs the output into `crates/ui/dist`). The bundle is embedded only when
the server is built with `--features embedded-ui`; a plain `cargo build`
serves a built-in "UI not built" notice instead.

- Spec: [docs/PLAN.md](docs/PLAN.md)
- UI design direction: [DESIGN.md](DESIGN.md)
- Plans: [docs/superpowers/plans/](docs/superpowers/plans/)
  - [Foundation (M1)](docs/superpowers/plans/2026-12-04-foundation.md)
  - [Cloudflare tunnel (M2)](docs/superpowers/plans/2026-12-04-m2-cloudflare-tunnel.md)
  - [Pool core (M3)](docs/superpowers/plans/2026-12-04-m3-pool-core.md)
  - [Fetch relay (M4)](docs/superpowers/plans/2026-12-04-m4-fetch-relay.md)
  - [Web UI (M5)](docs/superpowers/plans/2026-12-05-m5-web-ui.md)
- License: MIT OR Apache-2.0
