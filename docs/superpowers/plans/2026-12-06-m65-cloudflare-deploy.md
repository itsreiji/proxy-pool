# proxy-pool M6.5 (Cloudflare deploy) Implementation Plan

**Goal:** Deploy the Cloudflare relay Workers (WS tunnel and fetch relay) from the CLI, the web API and the console, with tokens used once and never stored, and register the resulting endpoint locally.

**Architecture:** A Cloudflare provider client in `crates/deploy` mirrors the Vercel module: fixed `api.cloudflare.com` HTTPS transport, an injectable API, packaged Worker sources, an orchestrator that verifies the deployment before sending the endpoint credential, and local registration generalized over endpoint kind and capability. The CLI, the server route and the Dioxus dialog consume the same library. The console's Deploy relay dialog first asks the provider (Cloudflare or Vercel).

**Reference:** magpie `internal/pooldeploy/cloudflare.go` (Cloudflare API upload shape) and `internal/gui/assets/pools.js` (provider choice dialog). proxy-pool keeps its own Worker sources in `workers/cloudflare-tunnel` and `workers/fetch-relay`.

**Spec:** `docs/PLAN.md` sections 6.4/6.5, `docs/specs/API-SPEC.md` section 4, `docs/specs/UI-UX-SPEC.md`, `docs/specs/SRS.md` FR-064.

## Global Constraints

- Rust 2024, no `unsafe`. Every task ends with `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and the crate's tests green; UI tasks also run `sh build.sh` in `crates/ui`.
- Provider tokens are write-only: never in the config, logs, errors, API responses or test output. The relay credential goes only to a deployment whose identity was verified.
- The Cloudflare API host is fixed at compile time; tests use injected transports and local fixtures, never a real deployment.
- Tests bind `127.0.0.1:0` only.

---

### Task 1: Cloudflare provider client and orchestration in `crates/deploy`

**Files:** create `crates/deploy/src/cloudflare/{mod,api,transport,template,orchestrate,cli}.rs`; modify `crates/deploy/src/{lib,args,registration,error}.rs`.

**Interfaces:**
- `CloudflareApi` over the injectable `Transport` (fixed host `api.cloudflare.com`, port 443, `Method::{Get,Post,Put}`).
- `CloudflareRequest { account_id, worker_name, kind: RelayKind, origins, endpoint_name, relay_token, readiness_timeout, poll_interval }` with `RelayKind::{Tunnel, Fetch}`.
- `deploy_cloudflare(&mut api, &mut health, config_path, &request) -> DeployReport`.
- Registration generalized: `register_endpoint` takes the endpoint kind, capability and default name prefix (`cloudflare-<worker>` for Cloudflare).

**Steps:** upload `PUT /accounts/{id}/workers/scripts/{name}` multipart (`metadata` JSON with `main_module: "index.js"`, `compatibility_date`, `secret_text` binding `MAGPIE_RELAY_TOKEN`, optional `MAGPIE_RELAY_ALLOWED_ORIGINS`; module parts for the packaged Worker sources), enable the `workers.dev` subdomain best effort, resolve it with `GET /accounts/{id}/workers/subdomain`, derive `https://{name}.{subdomain}.workers.dev`, verify authenticated health (`HEAD /health` → 204), then register.

---

### Task 2: CLI `proxy-pool deploy cf`

**Files:** `crates/deploy/src/args.rs`, `crates/cli/src/main.rs`; tests in `crates/deploy/tests/`.

**Interfaces:** `deploy cf --config --account --worker --kind tunnel|fetch --origin (repeatable, fetch) --endpoint-name --token-stdin`; token from `CLOUDFLARE_API_TOKEN` or stdin.

---

### Task 3: Server route `POST /api/deploy/cloudflare`

**Files:** `crates/core/src/api.rs` (`DeployCloudflareRequest` with redacted `Debug`), `crates/server/src/api/deploy.rs`, `crates/server/src/lib.rs`, `crates/server/tests/deploy_cloudflare.rs`.

**Interfaces:** `CloudflareDeployer` injection mirroring `VercelDeployer`; response reuses the registered endpoint fields; validation errors are non-reflecting 400s; scratch-config registration is applied under the store lock.

---

### Task 4: UI provider choice and Cloudflare form

**Files:** `crates/ui/src/api.rs`, `crates/ui/src/dialogs/deploy.rs`, `crates/ui/src/theme.css`.

**Steps:** first step asks Cloudflare or Vercel; Cloudflare form covers account id, worker name, relay type, origins (fetch), endpoint name and API token; validate locally; keep busy/result/error states and the restart-free registration note.

---

### Task 5: Reconcile docs and run the gate

**Files:** `docs/PLAN.md`, `docs/specs/{API-SPEC,SRS,UI-UX-SPEC,LLD,DDD,OPERATIONS-RUNBOOK}.md`, `README.md`, `docs/verification.md`.

Update FR-064 and the deferral notes, record the new tests, and run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `sh build.sh`.
