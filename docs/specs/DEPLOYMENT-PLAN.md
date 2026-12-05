# Deployment plan

Scope: how proxy-pool is built and deployed today (M1-M4) and what release packaging will add (M7). No release has been cut yet. Items marked Planned are not in the repo yet.

## Artifacts

- `proxy-pool`: the single Rust binary, built from `proxy-pool-cli` (`crates/cli`).
- `proxy-pool-cloudflare-tunnel`: the Worker in `workers/cloudflare-tunnel/`, deployed separately with wrangler.
- Web UI bundle: built by `crates/ui/build.sh` and embedded in the binary with `--features embedded-ui`, so a release stays one file.
- Vercel fetch adapter: `workers/vercel-fetch/`, packaged and deployed by `proxy-pool deploy vercel`; fetch-only, with provider egress disabled.

## Build

Requirements: Rust 1.88 or newer (workspace `rust-version`), edition 2024, and a Linux host for the Linux targets. The Worker needs Node 22 and `wrangler`; its tests need no npm install. The Dioxus CLI (`dx`) and the `wasm32-unknown-unknown` target are needed only to build the UI bundle.

```sh
cargo build --release
./target/release/proxy-pool --version
```

The release profile is set in the workspace `Cargo.toml`: `lto = "thin"`, `strip = true`. The workspace produces one binary today.

## Packaging targets (M7, Planned)

- Linux binaries for x86_64 and aarch64. `docs/PLAN.md` says static, which points at the `-musl` targets, but the exact target triples and linking strategy are still an open decision.
- SHA-256 checksums published next to each archive.
- `cargo install --path crates/cli` for people who build locally.
- A systemd unit example shipped in the repo and in the docs.
- No container image, deb/rpm or Homebrew formula is planned in `docs/PLAN.md`; adding one is a new decision.

## Worker deployment

Grounded in `docs/relay.md` and `workers/cloudflare-tunnel/README.md`.

```sh
cd workers/cloudflare-tunnel
npx wrangler deploy
npx wrangler secret put MAGPIE_RELAY_TOKEN   # or the two Basic secrets
```

`wrangler.toml` holds the Worker name, entry point and compatibility date. Secrets are set with wrangler, never committed. Configure exactly one auth form: `MAGPIE_RELAY_TOKEN`, or `MAGPIE_RELAY_USER` + `MAGPIE_RELAY_PASSWORD`. With no credential binding the Worker refuses everything with 403; it is never an open relay. Redeploying the script does not change secrets.

## Vercel fetch deployment (M4)

`proxy-pool deploy vercel` implements the CLI part of `docs/PLAN.md` sections 2.4 and 6.5. It does not change deployment protection.

```sh
proxy-pool init                      # first run only; the deploy needs an existing config
export VERCEL_TOKEN=...
proxy-pool deploy vercel --project demo --origin https://api.example
```

- `--origin` is repeatable and each value must be an exact canonical HTTPS origin. `--endpoint-name` defaults to `vercel-<project>`; `--config` defaults to the normal config path.
- The provider token comes from `VERCEL_TOKEN` or, with `--token-stdin`, from stdin. It is never an argv value and is never stored.
- The project is looked up first and created only after a confirmed absence.
- `MAGPIE_RELAY_TOKEN` (encrypted) and `MAGPIE_RELAY_ALLOWED_ORIGINS` (plain JSON array) are upserted for the production target on that project.
- The packaged template (the Vercel adapter, the shared handler, policy and disabled egress under `lib/fetch-relay/`, `vercel.json` and `package.json`) is deployed. The deployment identity is validated against the expected project before any relay credential reaches the deployment URL.
- Readiness is polled to a bounded deadline, then one authenticated `HEAD /health` must answer 204.
- Only then is the local endpoint saved atomically, with capabilities exactly `["fetch"]`, the same `allowed_origins`, and a stable name. A repeated run reuses the endpoint id and the stored relay credential.
- Success prints `endpoint <id> (<name>) at <url>` and then `fetch only`.

It never creates a pool or binding. A protected deployment answers a redirect: the command reports it as protected, forwards no credential through the redirect, and registers nothing. SSO or protection changes are a separate owner decision. Vercel endpoints are fetch-only because serverless functions cannot do WebSocket or raw TCP.

Mock-tested packaging is not live deployment evidence, and fetch egress remains disabled (see `workers/vercel-fetch/README.md`).

## Configuration provisioning

```sh
proxy-pool init                 # writes $XDG_CONFIG_HOME/proxy-pool/config.toml or ~/.config/proxy-pool/config.toml
proxy-pool init --config /etc/proxy-pool/config.toml
proxy-pool check --config /etc/proxy-pool/config.toml
```

`init` prints the web and proxy credentials once, in cleartext, and stores only password hashes. The file is written atomically (temp file plus rename) with mode 0600, and the parent directory is created 0700. `--force` overwrites an existing file, which regenerates credentials and drops any relay or pool settings in the old file, so back it up first.

For a relay, edit the config (or use the console's deploy or endpoint dialog):

```toml
[relay]
enabled = true
url = "https://<worker>.workers.dev"
token = "..."          # or username/password
timeout_ms = 10000
```

Then `proxy-pool check` must print `relay: <host>:443 (tunnel)`. The token is never printed.

For a fetch endpoint (registered by `deploy vercel`, or restored by hand), the same file holds:

```toml
[[endpoints]]
id = "ep_0123456789abcdef"
name = "vercel-demo"
kind = "vercel"
endpoint = "https://demo-abc.vercel.app"
capabilities = ["fetch"]
allowed_origins = ["https://api.example"]
auth = { type = "token", token = "<relay token>" }
```

The relay's `MAGPIE_RELAY_ALLOWED_ORIGINS` must contain the same exact origin; either list alone approves nothing. An endpoint is not a pool: add it to `[[pools]]` and a `[[bindings]]` entry before traffic uses it, and remember that provider egress is still disabled.

## systemd unit (M7, Planned)

`docs/PLAN.md` section 10 calls for a unit example. A planned shape, not shipped today:

```ini
[Unit]
Description=proxy-pool
After=network-online.target

[Service]
User=proxy-pool
ExecStart=/usr/local/bin/proxy-pool run --config /etc/proxy-pool/config.toml
Environment=RUST_LOG=info
Restart=on-failure
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
```

The service needs read access to the config and, once the HTTPS listener exists (M6), to the TLS cert and key. `Restart=on-failure` does not cover a clean Ctrl-C stop.

## Versioning

All workspace crates are version 0.1.0. The binary prints its version through clap (`proxy-pool --version`). The project is pre-1.0: minor bumps may change config or CLI behavior, and the config carries an explicit `schema` number. Release tags are the planned version marker; no release has been cut yet.

## Config schema and migrations

`schema = 1` is the only accepted schema today (`Config::validate` rejects anything else with `UnsupportedSchema { found, expected }`). M1 configs without `[relay]` still load because serde defaults apply. Migrations are Planned: `docs/PLAN.md` section 4.3 says the config is schema-versioned with migrations, but no migration code exists yet. Until then an older binary refuses a newer config rather than misreading it.

## Upgrade procedure

1. Read the release notes for schema or CLI changes.
2. Back up the config (0600) and the current binary.
3. Stop the service (Ctrl-C in the foreground, or `systemctl stop` once the unit exists).
4. Replace the binary.
5. Run `proxy-pool check --config <path>`.
6. Start it and watch the log for `proxy listening on ...`.
7. Send one test request through the proxy.

## Rollback procedure

Keep the previous binary and a copy of the config that matches it.

1. Stop the service.
2. Restore the previous binary.
3. Restore the previous config if the schema changed.
4. Start and run `proxy-pool check`.

A newer config may not load in an older binary; that is why the config backup is part of the rollback pair.

## Environment variables

| Variable | Used by | Purpose |
| --- | --- | --- |
| `RUST_LOG` | proxy-pool | tracing filter, default `info`; `debug` shows CONNECT lines |
| `XDG_CONFIG_HOME` | proxy-pool | config directory override |
| `HOME` | proxy-pool | fallback config directory |
| `MAGPIE_RELAY_TOKEN` | Worker, deploy CLI | Shared token secret; the deploy CLI upserts it and reuses it |
| `MAGPIE_RELAY_USER`, `MAGPIE_RELAY_PASSWORD` | Worker | Basic credentials secret |
| `MAGPIE_RELAY_ALLOWED_ORIGINS` | Worker, deploy CLI | JSON array of exact approved HTTPS origins |
| `MAGPIE_RELAY_BASE_PATH` | Worker | Optional route prefix for `/fetch` and `/health`; the local endpoint URL must carry the same prefix |
| `VERCEL_TOKEN` | deploy CLI | Vercel access token, read once and never stored; `--token-stdin` reads it from stdin instead |

No other environment variables are read by the proxy or CLI today. Proxy and web credentials live in the config file, not the environment.
