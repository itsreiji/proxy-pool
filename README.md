# proxy-pool

Self-hosted proxy pool: one Rust binary that listens as an HTTP/HTTPS/SOCKS5
proxy, forwards through Cloudflare Workers or Vercel relays, and serves its
own web console.

The design is derived from magpie's proxy-pools subsystem. This repository is
independent: magpie is a reference, not a dependency.

## Quick start

```sh
cargo install --path crates/cli     # or use a release archive
proxy-pool init                    # writes the config and prints the credentials once
proxy-pool run                     # proxy on 127.0.0.1:3333, console on 127.0.0.1:8787
```

Point a client at the proxy:

```sh
curl -x http://proxy:<password>@127.0.0.1:3333 https://example.com
```

Both listeners bind loopback by default and refuse a non-loopback address
without credentials. `init` prints the web login and the proxy credentials;
only hashes are stored. `proxy-pool check --config <path>` validates a config,
and `--bind <addr>` overrides the proxy bind for one run.

`init` reads `JWT_TOKEN`, `INITIAL_USER`, `INITIAL_PASS`, `PROXY_USER` and
`PROXY_PASS` from the environment when set; `.env.example` documents every
variable the binary and scripts read.

## Features

- HTTP, HTTPS and SOCKS5 on one bind, with Basic and RFC 1929 authentication.
- Endpoint pools with bindings, round-robin, weighted round-robin, lowest
  latency and sticky strategies, bounded failover and a health monitor.
- Web console for pools, endpoints, bindings, listeners, traffic, connections
  and logs, with session auth and CSRF checks.
- One-shot deploys: `deploy vercel` (fetch adapter) and `deploy cloudflare`
  (Workers tunnel or fetch relay), from the CLI or the console.

## Building

- Rust 1.88 or newer (Rust 2024 edition).
- For the web UI: the `wasm32-unknown-unknown` target and the Dioxus CLI.

```sh
rustup target add wasm32-unknown-unknown
cargo install dioxus-cli --version 0.7.10 --locked
sh crates/ui/build.sh               # writes crates/ui/dist
cargo build --release -p proxy-pool-cli --features embedded-ui
```

Without `--features embedded-ui` the binary serves a built-in "UI not built"
notice instead of the console.

## Releases

`scripts/release.sh` writes static musl archives to `dist/`:
`proxy-pool-v<version>-{x86_64,aarch64}-unknown-linux-musl.tar.gz` plus
`SHA256SUMS`. Each archive carries the binary, the systemd unit
(`proxy-pool.service`), the README and both licenses. `scripts/smoke.sh
<archive>` exercises the packaged binary end to end. A `v*` tag runs
`.github/workflows/release.yml`, which builds, smokes and publishes the
release.

Or build the container image:

```sh
docker build -t proxy-pool .
sh crates/ui/build.sh && docker build --build-arg EMBED_UI=true -t proxy-pool .
```

## Status

M1-M7 are implemented locally: the full proxy, the console, the deploy
commands and release packaging. Local automated results are in
[docs/verification.md](docs/verification.md); they are not live
provider/client approval. Production fetch egress stays disabled until a
provider connector passes the connection-time safety gate. Remaining work
and open decisions are tracked in [docs/PLAN.md](docs/PLAN.md) and
[docs/specs/SRS.md](docs/specs/SRS.md).

## Documentation

- Project spec: [docs/PLAN.md](docs/PLAN.md)
- Specifications (BRD through runbook): [docs/specs/](docs/specs/)
- Verification evidence: [docs/verification.md](docs/verification.md)
- UI design direction: [DESIGN.md](DESIGN.md)
- Implementation plans: [docs/superpowers/plans/](docs/superpowers/plans/)
- Security policy: [SECURITY.md](SECURITY.md)

## License

MIT OR Apache-2.0
