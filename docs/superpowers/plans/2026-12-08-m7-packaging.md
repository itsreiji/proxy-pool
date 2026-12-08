# proxy-pool M7 (Packaging) Implementation Plan

**Goal:** Ship release packaging: static Linux binaries for x86_64 and aarch64, SHA-256 checksums, `cargo install` instructions, a systemd unit example, and the docs that tie them together.

**Architecture:** A POSIX `scripts/release.sh` builds the CLI through `cargo gc` (falling back to plain `cargo` where cargo-gc is not installed) for each musl target, optionally embeds the Dioxus UI bundle, and writes `dist/proxy-pool-v<version>-<target>.tar.gz` plus a `dist/SHA256SUMS`. The systemd unit ships in `packaging/systemd/` and is copied into each archive. CI gains a packaging job that builds the x86_64-musl archive and verifies the checksum and the binary.

**Reference:** `docs/specs/DEPLOYMENT-PLAN.md` (artifacts, build, packaging targets, systemd section), `docs/PLAN.md` milestone M7.

## Global Constraints

- Rust 2024, no `unsafe`. Every task ends with `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` green.
- Builds go through `cargo gc` on hosts that have cargo-gc, so artifacts stay bounded on disk.
- Target triples are decided here: `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`, statically linked. Cross builds need both a rustup target and a matching musl C compiler (`musl-tools` on the native arch; a cross `*-linux-musl-gcc` otherwise) because `ring` compiles C.
- No release is cut, no tag is pushed, and no container/deb/rpm/Homebrew artifact is added (a new decision, per `docs/PLAN.md`).

---

### Task 1: Release script `scripts/release.sh`

**Files:** create `scripts/release.sh`; modify `.gitignore` (`dist/`).

**Interfaces:** `scripts/release.sh [--target <triple>]... [--no-ui] [--out <dir>]`; defaults to both triples and `dist/`. Version comes from `crates/cli/Cargo.toml`. With `dx` on PATH and the wasm target installed, it runs `crates/ui/build.sh` and adds `--features embedded-ui` before `--no-ui` was given.

**Steps:** per target run `cargo gc build --release --target <triple> -p proxy-pool-cli` (plus the UI feature), package `proxy-pool`, `README.md`, both licenses and the systemd unit into `proxy-pool-v<version>-<triple>.tar.gz`, then regenerate `SHA256SUMS` from the archives. Report per-target success/failure and exit non-zero if any requested target failed.

---

### Task 2: systemd unit example

**Files:** create `packaging/systemd/proxy-pool.service`.

**Steps:** `Type=simple`, dedicated `proxy-pool` user, `ExecStart=/usr/local/bin/proxy-pool run --config /etc/proxy-pool/config.toml`, `Restart=on-failure`, `NoNewPrivileges`, `ProtectSystem=strict` with `ReadWritePaths=/etc/proxy-pool` (the console saves the config) and `StateDirectory=proxy-pool`, `PrivateTmp`, `ProtectHome`. Document user creation and `systemctl enable --now` in `DEPLOYMENT-PLAN.md`.

---

### Task 3: CI packaging job

**Files:** modify `.github/workflows/ci.yml`.

**Steps:** on ubuntu-latest add the x86_64-musl rustup target and `musl-tools`, run `scripts/release.sh --target x86_64-unknown-linux-musl --no-ui`, verify `sha256sum -c SHA256SUMS`, extract the archive and run `proxy-pool --version` and `proxy-pool --help`.

---

### Task 4: Reconcile docs and run the gate

**Files:** `README.md`, `docs/PLAN.md`, `docs/specs/DEPLOYMENT-PLAN.md`, `docs/verification.md`.

Update the status line (M7 implemented), the packaging targets (triples decided, prerequisites), the systemd section (shipped path and unit contents), install instructions (`cargo install --path crates/cli`, release archives), and record the verification evidence. Then run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, and the release script for the host target.
