# Production Release and Deploy Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Cut production releases from a tag: both musl archives built in CI with the embedded UI, checksummed, smoke-tested, and published as a GitHub release, plus the documented production install/upgrade/rollback procedure.

**Architecture:** The existing `scripts/release.sh` stays the single packaging path. A tag-driven `.github/workflows/release.yml` builds the UI once, fans out to one job per target (native x86_64 and native aarch64 runners), runs a new `scripts/smoke.sh` against each archive, and publishes the archives plus `SHA256SUMS` with the CHANGELOG entry as release notes. `crates/cli/src/run.rs` learns SIGTERM so the shipped systemd unit stops gracefully.

**Tech Stack:** Rust 2024, POSIX `sh` scripts, GitHub Actions, `gh` CLI, musl static targets, Dioxus CLI (`dx`).

**Spec:** `docs/specs/DEPLOYMENT-PLAN.md`, `docs/specs/OPERATIONS-RUNBOOK.md`, `docs/specs/TEST-PLAN.md`, `docs/PLAN.md` (M7), `docs/superpowers/plans/2026-12-08-m7-packaging.md`.

## Global Constraints

- Rust 2024, no `unsafe`. Builds go through `cargo gc` (plain `cargo` where cargo-gc is absent, such as CI).
- Every task ends with `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` green; worker changes also end with `npm test` in `workers/cloudflare-tunnel`.
- Secrets never appear in logs, errors, test output or release notes. Tokens come from stdin or the environment, never argv.
- Static triples: `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`.
- No container image, deb/rpm or Homebrew artifact. No tag or release is cut while executing this plan; the workflow is tested without publishing.

## Review Focus

- A tag `vX.Y.Z` that does not match `crates/cli/Cargo.toml` would publish an archive named for the wrong version.
- A release built without the embedded UI ships a console that only says "UI not built".
- `systemctl stop` sends SIGTERM: without a handler the process dies without draining.
- The web console has no TLS of its own; binding it publicly exposes session cookies and login credentials.
- `restart` in the health monitor and config-save paths assume `/etc/proxy-pool` is writable under the unit's `ProtectSystem=strict`.
- A release job with the default `GITHUB_TOKEN` permissions cannot create a release (403).
- `SHA256SUMS` regenerated per job would only cover one archive; it must be rebuilt after all artifacts are downloaded.

---

### Task 1: Graceful SIGTERM shutdown

**Files:**
- Modify: `crates/cli/src/run.rs:55-65` (the shutdown future in `run`)
- Test: `scripts/smoke.sh` (Task 3) asserts exit 0 and `shutdown complete`

**Interfaces:**
- Produces: `async fn shutdown_signal()` in `crates/cli/src/run.rs`; resolves on Ctrl-C or, on Unix, SIGTERM.

- [ ] **Step 1: Replace the bare `ctrl_c` await with `shutdown_signal()`**

In `run`, keep `serve_with_path(config, path, no_web, logs, shutdown_signal())`. Implement:

```rust
/// Resolves on Ctrl-C, or SIGTERM on Unix (systemd's stop signal).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(_) => return tokio::signal::ctrl_c().await.unwrap_or(()),
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
```

- [ ] **Step 2: Compile and run the CLI tests**

Run: `cargo gc build -p proxy-pool-cli && cargo test -p proxy-pool-cli`
Expected: builds; tests pass (the shutdown future is injected in `serve_with_path`, so tests are unaffected).

- [ ] **Step 3: Verify by hand until the smoke script exists**

Run: `target/debug/proxy-pool run --bind 127.0.0.1:0` in the background, then `kill -TERM <pid>; wait <pid>; echo $?`
Expected: exit code 0 and a `shutdown complete` log line.

- [ ] **Step 4: Commit**

```bash
git add crates/cli/src/run.rs
git commit -m "fix(cli): drain on SIGTERM like SIGINT"
```

---

### Task 2: Release script guards and prebuilt UI

**Files:**
- Modify: `scripts/release.sh`

**Interfaces:**
- Produces: flags `--ui-prebuilt` (embed `crates/ui/dist` without running `dx`) and `--allow-version-mismatch`; a tag check that fails when `git describe --tags --exact-match HEAD` is not `v$VERSION`.

- [ ] **Step 1: Add the tag check after `VERSION` is read**

```sh
TAG=$(git describe --tags --exact-match HEAD 2>/dev/null || true)
if [ -n "$TAG" ] && [ "$TAG" != "v$VERSION" ] && [ "$ALLOW_MISMATCH" = 0 ]; then
    echo "release: tag $TAG does not match version $VERSION (crates/cli/Cargo.toml)" >&2
    exit 1
fi
```

- [ ] **Step 2: Add `--ui-prebuilt` to the argument loop**

`--ui-prebuilt` sets `PREBUILT_UI=1`. In the UI section: if `WITH_UI=1` and `PREBUILT_UI=1`, require `crates/ui/dist/index.html` and set `FEATURES="--features embedded-ui"` without running `dx`. Otherwise keep the current `dx` behavior.

- [ ] **Step 3: Verify the syntax and both paths**

Run: `sh -n scripts/release.sh`
Run: `scripts/release.sh --target aarch64-unknown-linux-musl --ui-prebuilt`
Expected: builds and writes the archive. Extracting it and `proxy-pool run` serves the console, not the "UI not built" notice.

- [ ] **Step 4: Verify the tag guard**

Run: `git tag v9.9.9 && scripts/release.sh --target aarch64-unknown-linux-musl --ui-prebuilt; echo exit=$?; git tag -d v9.9.9`
Expected: the mismatch message and `exit=1`. Then `--allow-version-mismatch` proceeds.

- [ ] **Step 5: Commit**

```bash
git add scripts/release.sh
git commit -m "feat(release): guard the tag against the version, allow a prebuilt UI"
```

---

### Task 3: Smoke test script

**Files:**
- Create: `scripts/smoke.sh`

**Interfaces:**
- Produces: `scripts/smoke.sh <archive.tar.gz>` - exits 0 only if the packaged binary initializes, validates, serves, proxies and drains.

- [ ] **Step 1: Write the script**

Steps: extract the archive into `$(mktemp -d)`; `HOME` and `XDG_CONFIG_HOME` point inside it; `proxy-pool init >/dev/null`; rewrite the web bind to `127.0.0.1:0`; `proxy-pool check --config ...` must print `config OK`; start `proxy-pool run --bind 127.0.0.1:0` with output to `run.log`; wait up to 15 s for both `proxy listening` and `web console listening` lines; parse the two addresses; assert `curl /healthz` is 200, `curl /` is 200 HTML, and `curl -x http://<proxy> http://example.com` is 407 without credentials; `kill -TERM $pid`; `wait $pid` must be 0; the log must contain `shutdown complete`; any failure prints `run.log` and exits 1.

- [ ] **Step 2: Run it against the local archive**

Run: `scripts/smoke.sh dist/proxy-pool-v0.1.0-aarch64-unknown-linux-musl.tar.gz`
Expected: PASS lines for init, check, listeners, healthz, UI, auth, graceful shutdown.

- [ ] **Step 3: Commit**

```bash
git add scripts/smoke.sh
git commit -m "test(release): smoke the packaged binary end to end"
```

---

### Task 4: Tag-driven release workflow

**Files:**
- Create: `.github/workflows/release.yml`

**Interfaces:**
- Consumes: `scripts/release.sh --target <triple> --ui-prebuilt`, `scripts/smoke.sh <archive>`, `CHANGELOG.md` (Task 5).
- Produces: GitHub release `v<version>` with both archives and `SHA256SUMS`.

- [ ] **Step 1: Write the workflow**

Trigger `push` on tags `v*`; `permissions: contents: write`. Jobs:

1. `ui` (ubuntu-latest): checkout; `dtolnay/rust-toolchain@stable` with `targets: wasm32-unknown-unknown`; `Swatinem/rust-cache@v2`; `cargo install dioxus-cli --locked` (cached; this is the slow step); `sh crates/ui/build.sh`; `actions/upload-artifact@v4` with `name: ui-dist`, `path: crates/ui/dist`.
2. `release` (matrix include `{target: x86_64-unknown-linux-musl, runner: ubuntu-latest}` and `{target: aarch64-unknown-linux-musl, runner: ubuntu-24.04-arm}`): checkout; toolchain with `targets: ${{ matrix.target }}`; `sudo apt-get update && sudo apt-get install -y musl-tools`; download `ui-dist` into `crates/ui/dist`; `./scripts/release.sh --target ${{ matrix.target }} --ui-prebuilt`; `cd dist && sha256sum -c SHA256SUMS`; `./scripts/smoke.sh dist/*.tar.gz`; `actions/upload-artifact@v4` with `name: proxy-pool-${{ matrix.target }}`.
3. `publish` (ubuntu-latest, needs `release`): download all artifacts with `merge-multiple: true` into `dist/`; `(cd dist && sha256sum *.tar.gz > SHA256SUMS)`; extract the CHANGELOG section for `v$VERSION` into `notes.md`; `gh release create "$GITHUB_REF_NAME" dist/*.tar.gz dist/SHA256SUMS --notes-file notes.md --verify-tag` with `GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}`.

Note in the workflow: if `ubuntu-24.04-arm` is unavailable for this repository, replace the aarch64 entry with a cross build (`gcc-aarch64-linux-gnu` plus an aarch64-linux-musl C compiler) and document the prerequisite in `DEPLOYMENT-PLAN.md`.

- [ ] **Step 2: Lint the YAML**

Run: `python3 -c 'import yaml; yaml.safe_load(open(".github/workflows/release.yml"))'` (or `ruby -ryaml -e 'YAML.load_file(...)'`)
Expected: parses without error.

- [ ] **Step 3: Dry-run the publish steps locally**

Rehearse the checksum merge and the changelog extraction (Task 5) against the local `dist/` archives; do not run `gh release create`.
Expected: `SHA256SUMS` lists every local archive and `sha256sum -c` passes; the extracted notes contain the 0.1.0 section.

- [ ] **Step 4: Commit**

```bash
git add .github/workflows/release.yml
git commit -m "ci(release): build, smoke and publish tagged releases"
```

---

### Task 5: Changelog and versioning procedure

**Files:**
- Create: `CHANGELOG.md`
- Modify: `docs/specs/DEPLOYMENT-PLAN.md` (Versioning section)

**Interfaces:**
- Produces: `## [vX.Y.Z] - YYYY-MM-DD` sections; the release workflow extracts the one matching the pushed tag.

- [ ] **Step 1: Write `CHANGELOG.md`** (Keep a Changelog format) with a `## [v0.1.0] - 2026-12-08` entry: the proxy (HTTP/HTTPS/SOCKS5 shared bind, pools, bindings, strategies, failover, health), the console, Vercel/Cloudflare deploy, packaging. No secrets, no internal-only notes.
- [ ] **Step 2: Document the cut in `DEPLOYMENT-PLAN.md`**

Replace "Release tags are the planned version marker; no release has been cut yet." with the procedure: edit `crates/cli/Cargo.toml`'s version and the CHANGELOG; commit `chore(release): vX.Y.Z`; `git tag -a vX.Y.Z -m vX.Y.Z`; `git push origin main vX.Y.Z`. The tag triggers `.github/workflows/release.yml`, which refuses a tag that does not match the version and publishes the archives, `SHA256SUMS` and the changelog entry.

- [ ] **Step 3: Verify the extraction**

Run the exact `awk` used by the workflow against `CHANGELOG.md` with `TAG=v0.1.0`
Expected: it prints the 0.1.0 section and stops at the next `## [` heading.

- [ ] **Step 4: Commit**

```bash
git add CHANGELOG.md docs/specs/DEPLOYMENT-PLAN.md
git commit -m "docs(release): changelog and the tag-driven versioning procedure"
```

---

### Task 6: Production deployment documentation

**Files:**
- Modify: `docs/specs/DEPLOYMENT-PLAN.md`
- Modify: `docs/specs/OPERATIONS-RUNBOOK.md`

**Interfaces:**
- Consumes: the archive layout and unit from `docs/superpowers/plans/2026-12-08-m7-packaging.md`.

- [ ] **Step 1: Production deployment checklist in `DEPLOYMENT-PLAN.md`**

A numbered section, each item with its command: create the `proxy-pool` system user and `/etc/proxy-pool` (0700); install the archive to `/usr/local/bin` after `sha256sum -c`; `proxy-pool init` as the service user; install `proxy-pool.service`; `daemon-reload` and `enable --now`; `proxy-pool check`; probe `curl http://<bind>/healthz` and the proxy auth (407 without credentials). Networking notes: open only the proxy port; keep the console on loopback and reach it through an SSH tunnel, or terminate TLS in a reverse proxy in front of it (the console itself has no TLS). Mention the Tailscale case (bind the proxy to the tailnet address, keep the console on loopback).

- [ ] **Step 2: Upgrade and rollback**

Upgrade: stop the unit; verify the new archive's checksum; replace the binary; start; `check` plus the healthz probe. Rollback: keep the previous archive, stop, restore the old binary, start. The config format is unchanged across patch releases; a config backup is taken before `init --force`-style changes.

- [ ] **Step 3: Mirror the day-2 steps in `OPERATIONS-RUNBOOK.md`**

Add a short "Production deployment" section referring to the checklist and noting `systemctl stop` drains (SIGTERM handled).

- [ ] **Step 4: Commit**

```bash
git add docs/specs/DEPLOYMENT-PLAN.md docs/specs/OPERATIONS-RUNBOOK.md
git commit -m "docs(deploy): production install, upgrade and rollback checklist"
```

---

### Task 7: Verification and document reconcile

**Files:** `docs/PLAN.md`, `docs/verification.md`, `docs/specs/TEST-PLAN.md`

- [ ] **Step 1: Reconcile** the M7 status line and TEST-PLAN open items with what now exists (release workflow, smoke test, SIGTERM), keeping clean-machine and real-systemd start/stop marked as CI/manual evidence.
- [ ] **Step 2: Evidence** in `docs/verification.md`: local smoke run, `sh -n` on both scripts, the YAML parse, the changelog extraction, and the full gate.
- [ ] **Step 3: Gate**

Run: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`
Expected: green. Then `scripts/release.sh --target aarch64-unknown-linux-musl --ui-prebuilt && scripts/smoke.sh dist/*.tar.gz`.

- [ ] **Step 4: Commit**

```bash
git add docs
git commit -m "docs: reconcile M7 release status and verification evidence"
```
