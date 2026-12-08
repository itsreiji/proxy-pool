# proxy-pool

Self-hosted proxy pool: one Rust binary that listens as an HTTP/HTTPS/SOCKS5
proxy on your machine (or a server), forwards through Cloudflare Workers or
Vercel relays, and ships a web UI on Linux.

The design is derived from magpie's proxy-pools subsystem. This repository is
independent: magpie is a reference, not a dependency.

Status: M1-M6 are implemented locally. M6 adds HTTP/HTTPS/SOCKS5 on one shared
bind, payload traffic/active connections, buffered logs with download, diagnostic
route tests and restart-only listener/credential edits. Local automated results
are in [docs/verification.md](docs/verification.md), not live provider/client approval.
Production fetch egress stays disabled until a provider connector passes the
connection-time safety gate. M7 packaging is implemented: static Linux musl
archives with checksums, a release script and a systemd unit. The legacy body deadline
remains partial/planned, proxy-auth rate limiting partial, and JSON logs planned;
daily traffic persistence is open. M6.5 adds Cloudflare deploy (CLI, API, UI); bulk/sort UI controls, file picker
and exact 960/640px layouts remain unimplemented (`docs/specs/SRS.md`,
`docs/specs/UI-UX-SPEC.md`).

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

## Install

From a checkout:

```bash
cargo install --path crates/cli
```

Release archives are built by `scripts/release.sh` into `dist/`:
`proxy-pool-v<version>-{x86_64,aarch64}-unknown-linux-musl.tar.gz` plus
`SHA256SUMS`. They are statically linked and contain the binary, the systemd
unit (`proxy-pool.service`), the README and both licenses; see
[docs/specs/DEPLOYMENT-PLAN.md](docs/specs/DEPLOYMENT-PLAN.md) for the unit

Or build the container image: `docker build -t proxy-pool .` (add
`--build-arg EMBED_UI=true` after `crates/ui/build.sh` to embed the console);
the deployment plan covers running it.
install steps.

- Spec: [docs/PLAN.md](docs/PLAN.md)
- UI design direction: [DESIGN.md](DESIGN.md)
- Plans: [docs/superpowers/plans/](docs/superpowers/plans/)
  - [Foundation (M1)](docs/superpowers/plans/2026-12-04-foundation.md)
  - [Cloudflare tunnel (M2)](docs/superpowers/plans/2026-12-04-m2-cloudflare-tunnel.md)
  - [Pool core (M3)](docs/superpowers/plans/2026-12-04-m3-pool-core.md)
  - [Fetch relay (M4)](docs/superpowers/plans/2026-12-04-m4-fetch-relay.md)
  - [Web UI (M5)](docs/superpowers/plans/2026-12-05-m5-web-ui.md)
  - [Listeners and observability (M6)](docs/superpowers/plans/2026-12-05-m6-listeners-observability.md)
  - [Packaging (M7)](docs/superpowers/plans/2026-12-08-m7-packaging.md)
- License: MIT OR Apache-2.0
