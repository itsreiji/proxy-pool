# Deployment plan

Scope: how proxy-pool is built, packaged and deployed today (M1-M7). No release has been cut yet. Items marked Planned are not in the repo yet.

## Artifacts

- `proxy-pool`: the single Rust binary, built from `proxy-pool-cli` (`crates/cli`).
- `proxy-pool-cloudflare-tunnel`: the Worker in `workers/cloudflare-tunnel/`, deployed separately with wrangler.
- Web UI bundle: built by `crates/ui/build.sh` and embedded in the binary with `--features embedded-ui`, so a release stays one file.
- Vercel fetch adapter: `workers/vercel-fetch/`, packaged and deployed by `proxy-pool deploy vercel`; fetch-only, with provider egress disabled.
- Release archives: `dist/proxy-pool-v<version>-<target>.tar.gz` and `dist/SHA256SUMS`, produced by `scripts/release.sh` (M7).

## Build

Requirements: Rust 1.88 or newer (workspace `rust-version`), edition 2024, and a Linux host for the Linux targets. The Worker needs Node 22 and `wrangler`; its tests need no npm install. The Dioxus CLI (`dx`) and the `wasm32-unknown-unknown` target are needed only to build the UI bundle.

```sh
cargo build --release
./target/release/proxy-pool --version
```

The release profile is set in the workspace `Cargo.toml`: `lto = "thin"`, `strip = true`. The workspace produces one binary today.

## Release packaging (M7)

The target triples are decided: `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`, statically linked against musl. `scripts/release.sh` builds the CLI through `cargo gc` when cargo-gc is installed (plain `cargo` otherwise), embeds the UI bundle when `dx` and the wasm target are available, and writes to `dist/`:

- `proxy-pool-v<version>-x86_64-unknown-linux-musl.tar.gz`
- `proxy-pool-v<version>-aarch64-unknown-linux-musl.tar.gz`
- `SHA256SUMS` (regenerated from every archive in the output directory)

Each archive holds `proxy-pool`, `proxy-pool.service`, `README.md`, `LICENSE-MIT` and `LICENSE-APACHE`.

```sh
scripts/release.sh                                           # both targets
scripts/release.sh --target aarch64-unknown-linux-musl --no-ui
```

`--no-ui` skips the Dioxus bundle; without it the script embeds the UI when possible and warns when it is not. `--out <dir>` changes the output directory. Prerequisites per target are `rustup target add <triple>` and a musl C compiler for `ring` (`musl-tools` on the native arch, a cross `*-linux-musl-gcc` otherwise). CI builds the x86_64 archive and verifies its checksum.

`cargo install --path crates/cli` remains the local install path.

The repository also carries a `Dockerfile` (a decision made after the original plan): a static musl build in `rust:1.88-alpine`, copied into `alpine` as an unprivileged user. Build and run:

```sh
docker build -t proxy-pool .
sh crates/ui/build.sh && docker build --build-arg EMBED_UI=true -t proxy-pool .
docker volume create proxy-pool-config
docker run --rm -it -v proxy-pool-config:/etc/proxy-pool proxy-pool init
docker run -d --name proxy-pool -p 3333:3333 -p 127.0.0.1:8787:8787 \
    -v proxy-pool-config:/etc/proxy-pool proxy-pool run --bind 0.0.0.0:3333
```

`XDG_CONFIG_HOME=/etc`, so the default config path inside the container is `/etc/proxy-pool/config.toml`, the same file the systemd unit uses.

Or use the bundled `docker-compose.yml`:

```sh
docker compose build
docker compose run --rm proxy-pool init
docker compose up -d
```

It keeps the config in the `proxy-pool-config` volume, starts the proxy on `0.0.0.0:3333`, publishes the console only on the host's `127.0.0.1:8787`, drops all capabilities, sets `no-new-privileges` and reads `.env` when present.

Listeners bound to loopback inside the container are unreachable through published ports, so the container needs `0.0.0.0` binds (allowed because `init` sets credentials): `--bind 0.0.0.0:3333` for the proxy, and `[web] bind = "0.0.0.0:8787"` for the console. Keep the console's host-side publish on `127.0.0.1` (as above) or leave it unpublished and reach it with `docker exec`, because it has no TLS. The image has a `HEALTHCHECK` on `http://127.0.0.1:8787/healthz`, `STOPSIGNAL SIGTERM` (the process drains), and a `docker stop` therefore behaves like `systemctl stop`. The `EMBED_UI` build argument defaults to `false`; `true` requires `crates/ui/dist` from `crates/ui/build.sh` and fails the build if it is missing. No deb/rpm or Homebrew formula exists.

## Worker deployment

Grounded in `docs/relay.md` and `workers/cloudflare-tunnel/README.md`.

```sh
cd workers/cloudflare-tunnel
npx wrangler deploy
npx wrangler secret put MAGPIE_RELAY_TOKEN   # or the two Basic secrets
```

`wrangler.toml` holds the Worker name, entry point and compatibility date. Secrets are set with wrangler, never committed. Configure exactly one auth form: `MAGPIE_RELAY_TOKEN`, or `MAGPIE_RELAY_USER` + `MAGPIE_RELAY_PASSWORD`. With no credential binding the Worker refuses everything with 403; it is never an open relay. Redeploying the script does not change secrets.

Limitation: a Worker cannot open TCP sockets to Cloudflare's own IP ranges (the runtime documents this for `connect()`). Targets hosted on Cloudflare, such as `cloudflare.com` or `1.1.1.1`, therefore fail through a tunnel endpoint with `502 Bad Gateway` (logged as `the worker could not connect to the target`), while other targets work. A client that probes a Cloudflare-hosted URL to discover its public IP (for example `https://www.cloudflare.com/cdn-cgi/trace`) fails through this relay; point it at a non-Cloudflare URL or route that client elsewhere.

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

## systemd unit (M7)

The unit ships at `packaging/systemd/proxy-pool.service` and inside each release archive. It runs the binary as a dedicated `proxy-pool` user with `/etc/proxy-pool/config.toml`, `Restart=on-failure`, and hardening: `NoNewPrivileges`, `ProtectSystem=strict` with `ReadWritePaths=/etc/proxy-pool` (the console saves settings) and `StateDirectory=proxy-pool`, `ProtectHome`, `PrivateTmp`, `PrivateDevices`.

```ini
[Unit]
Description=proxy-pool proxy and web console
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=proxy-pool
Group=proxy-pool
ExecStart=/usr/local/bin/proxy-pool run --config /etc/proxy-pool/config.toml
Environment=RUST_LOG=info
Restart=on-failure
RestartSec=2
ReadWritePaths=/etc/proxy-pool
StateDirectory=proxy-pool
StateDirectoryMode=0700
NoNewPrivileges=true
PrivateTmp=true
PrivateDevices=true
ProtectSystem=strict
ProtectHome=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
RestrictSUIDSGID=true

[Install]
WantedBy=multi-user.target
```

Install:

```sh
sudo useradd --system --home /var/lib/proxy-pool --shell /usr/sbin/nologin proxy-pool
sudo install -d -m 0700 -o proxy-pool -g proxy-pool /etc/proxy-pool
sudo -u proxy-pool proxy-pool init --config /etc/proxy-pool/config.toml
sudo install -m 0644 proxy-pool.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now proxy-pool.service
```

`init` prints the web and proxy credentials once; the unit then reads the config as the `proxy-pool` user. The service needs read access to the TLS cert and key once the HTTPS listener is configured. `Restart=on-failure` does not cover a clean `systemctl stop`; the process drains on SIGTERM.

## Production deployment checklist

On the target host, as root:

1. Download the archive for the host architecture and its `SHA256SUMS` from
   the GitHub release; `sha256sum -c SHA256SUMS` must pass before anything is
   installed.
2. `tar -xzf proxy-pool-v<version>-<triple>.tar.gz` and
   `sudo install -m 0755 proxy-pool /usr/local/bin/proxy-pool`.
3. Create the service user and config directory, then initialize:

   ```sh
   sudo useradd --system --home /var/lib/proxy-pool --shell /usr/sbin/nologin proxy-pool
   sudo install -d -m 0700 -o proxy-pool -g proxy-pool /etc/proxy-pool
   sudo -u proxy-pool proxy-pool init --config /etc/proxy-pool/config.toml
   ```

   Save the printed web and proxy credentials immediately; nothing can
   reveal them later.
4. `sudo install -m 0644 proxy-pool.service /etc/systemd/system/` then
   `sudo systemctl daemon-reload && sudo systemctl enable --now proxy-pool.service`.
5. Verify: `proxy-pool check --config /etc/proxy-pool/config.toml`,
   `curl -s http://127.0.0.1:8787/healthz` (200), and one request through the
   proxy without credentials (407).

Networking:

- The proxy bind is the public surface. Open only that port (default 3333)
  in the firewall and bind it to the address clients reach (`[proxy] bind`,
  or `run --bind`).
- The web console has no TLS of its own. Keep `[web] bind` on loopback and
  reach it through an SSH tunnel (`ssh -L 8787:127.0.0.1:8787 host`), or
  terminate TLS in a reverse proxy in front of it. Never expose port 8787
  directly to an untrusted network.
- On a Tailscale host, bind the proxy to the tailnet address (or 0.0.0.0)
  and leave the console on loopback; clients then use the tailnet IP.

## Versioning

All workspace crates are version 0.1.0. The binary prints its version through clap (`proxy-pool --version`). The project is pre-1.0: minor bumps may change config or CLI behavior, and the config carries an explicit `schema` number.

Cutting a release:

1. Set the version in `crates/cli/Cargo.toml` and add a `## [vX.Y.Z] - YYYY-MM-DD` section to `CHANGELOG.md`.
2. Commit as `chore(release): vX.Y.Z`.
3. `git tag -a vX.Y.Z -m vX.Y.Z` and `git push origin main vX.Y.Z`.

The tag triggers `.github/workflows/release.yml`: it builds the UI bundle, builds and smoke-tests both musl archives, and publishes a GitHub release with the archives, `SHA256SUMS` and the matching CHANGELOG section as release notes. `scripts/release.sh` refuses a tag that does not match `crates/cli/Cargo.toml`.

## Config schema and migrations

`schema = 1` is the only accepted schema today (`Config::validate` rejects anything else with `UnsupportedSchema { found, expected }`). M1 configs without `[relay]` still load because serde defaults apply. Migrations are Planned: `docs/PLAN.md` section 4.3 says the config is schema-versioned with migrations, but no migration code exists yet. Until then an older binary refuses a newer config rather than misreading it.

## Upgrade procedure

1. Read the release notes for schema or CLI changes.
2. Back up the config (0600) and the current binary (keep the previous
   archive: it is the rollback artifact).
3. Verify the new archive's checksum, then stop the service
   (`systemctl stop proxy-pool.service`, or Ctrl-C in the foreground). The process
   drains on SIGTERM.
4. Replace `/usr/local/bin/proxy-pool` with the new binary.
5. Run `proxy-pool check --config <path>`.
6. Start it and watch the log for `proxy listening ...`.
7. Send one test request through the proxy and open the console.

## Rollback procedure

Keep the previous binary (or archive) and a copy of the config that matches it.

1. Stop the service.
2. Restore the previous binary.
3. Restore the previous config if the schema changed.
4. Start and run `proxy-pool check`; the console shows the restored version.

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
