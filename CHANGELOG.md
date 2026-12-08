# Changelog

All notable changes to proxy-pool. The format follows
[Keep a Changelog](https://keepachangelog.com/), and the version matches
`crates/cli/Cargo.toml`. Release tags are `vX.Y.Z`; `.github/workflows/release.yml`
refuses a tag that does not match the version.

## [v0.1.0] - 2026-12-08

First release.

### Added

- HTTP, HTTPS and SOCKS5 proxy protocols on one bind, with Basic and RFC 1929
  authentication (hashed passwords) and loopback-by-default binding that
  refuses a non-loopback address without credentials.
- Endpoint pools with bindings, round-robin, weighted round-robin, lowest
  latency and sticky strategies, bounded failover, per-endpoint concurrency
  limits, connect timeouts and a health monitor with backoff.
- Web console (Dioxus, served from the same binary): pools, endpoints,
  bindings, listeners, traffic, connections and logs, with session auth,
  CSRF checks and a login rate limit.
- One-shot deploys: `deploy vercel` (fetch-only adapter) and `deploy
  cloudflare` for Workers tunnels and fetch relays, from the CLI or the
  console.
- Static Linux release archives for `x86_64-unknown-linux-musl` and
  `aarch64-unknown-linux-musl` with `SHA256SUMS`, plus a hardened systemd
  unit.

### Fixed

- Cloudflare API calls use the `/client/v4` base path, module parts carry
  their module path as the multipart filename, and the fetch relay ships a
  routed default export.
- The tunnel Worker requests `ArrayBuffer` frames, so the live runtime's
  `Blob` default no longer breaks the handshake or the byte pipe.
- The health monitor follows endpoints added, edited or removed at runtime.
- SIGTERM drains like SIGINT, so `systemctl stop` shuts down gracefully.

### Security

- Credentials are write-only through the API and never logged; provider
  response bodies are never surfaced, only HTTP status and numeric error
  codes.
- Provider fetch egress stays disabled until a connector passes the
  connection-time safety gate.
