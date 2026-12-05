# M5 Web UI (Dioxus) Design

Date: 2026-12-05
Status: draft for approval
Milestone: M5
References: `docs/PLAN.md` sections 4.2, 6, 7, 9, 12; `DESIGN.md`; `docs/specs/SRS.md` FR-060 to FR-069, FR-076 to FR-077, FR-082, FR-100 to FR-101; `docs/specs/UI-UX-SPEC.md`.

## Intent and why

proxy-pool is a daemon an operator leaves running. Today the only way to inspect or change it is the TOML file and the CLI. M5 gives it a local web console: one place to see whether traffic flows, which endpoint is failing, manage pools and bindings, rotate credentials, and deploy or register a relay. It is an operator console, not a marketing site (DESIGN.md).

## Goals

- Serve a Dioxus (web, client-side rendering) UI from the axum server on `[web].bind`, embedded in the binary, with login, logout and JWT session handling.
- Pages: login; proxy pools (traffic summary card, endpoint registry, pools, bindings); endpoint detail (overview, traffic, logs); listeners and credentials; settings (minimal: log level display, export/import, about).
- A JSON API behind the browser UI that is also usable by the CLI, fully tested with `tower::ServiceExt` against a temporary config.
- Every data view has empty, loading and error states; both light and dark themes; keyboard-complete dialogs; WCAG AA contrast (DESIGN.md, antislop Delivery Gate).
- The built UI bundle is embedded in the binary so the shipped artifact stays one file.

## Non-goals

- No SSR or hydration: client-side rendering only (PLAN 4.2).
- No traffic/log detail beyond what M5 needs: active-connection and log detail views, byte-accurate per-route counters and persistence are M6.
- No SOCKS5 or HTTPS listener work (M6).
- No Cloudflare deploy automation: the backend does not exist (M4 implemented Vercel deploy only). The M5 "deploy" surface offers the existing Vercel command and manual endpoint registration; a Cloudflare dialog is deferred until a Cloudflare deploy client exists.
- No multi-user accounts, roles, or remote access hardening beyond the documented loopback default and credentials requirement.

## Anti-goals (what would make this a failure even if it works)

- A UI that hides a fetch-only or disabled endpoint, or shows status by color alone.
- A web server that can be started unauthenticated on a non-loopback address.
- Secrets (relay tokens, passwords, JWT) reachable through any API response, log line, or built asset.
- Dead controls: a button that cannot do what it says.

## Constraints

- Rust 2024, no `unsafe`; every task ends with `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.
- The toolchain is not yet present: `dx` (Dioxus CLI) and the `wasm32-unknown-unknown` target must be installed. Network to crates.io is available. This is the main build risk and the plan must install and pin them early.
- Current stable versions at design time: dioxus 0.7.10, dioxus-fullstack 0.7.10, dioxus-router 0.7.10, axum 0.8.9, jsonwebtoken 12.0.0, tower-http 0.7.1. The implementation pins exact versions in the workspace.
- Existing crates: `core`, `proxy`, `transport`, `cli`. M5 adds `server` and `ui`; `cli` embeds the built bundle and starts the server alongside the proxy.
- Config already carries `[web]`: bind, username, password hash, optional JWT secret, TTL. `Config` load/save is atomic with 0600.
- Tests bind loopback only. Browser smoke checks are manual or Playwright-driven when available; the automated gate is the Rust server tests plus `dx build`.

## Approaches considered

1. **Dioxus CSR, axum server, embedded bundle (chosen).** Faithful to PLAN 4.2 and DESIGN.md; Rust types shared through `core`; one binary. Cost: installing `dx` and the WASM target, and a slower UI build.
2. **Axum + server-rendered HTML templates.** Fastest to build and test, no WASM toolchain. Rejected: diverges from the recorded Dioxus decision and loses the shared Rust UI.
3. **Axum API + static vanilla HTML/JS.** No extra toolchain, but no shared types and a second language in the product. Rejected for the same reason; kept only as a fallback if `dx` cannot be installed.

The human partner picked approach 1.

## Design

### Crates and binary

```
crates/
  server/   # axum app: static assets, /api/*, auth, JWT, rate limit, config store
  ui/       # Dioxus web app (CSR): routes, pages, dialogs, design tokens
```

- `proxy-pool-server` exposes `WebServer::bind(WebConfig, AppState) -> io::Result<WebServer>` and `serve(shutdown)`. It owns the axum router and embeds the built UI with `include_dir!` (or `rust-embed`) from `crates/ui/dist`.
- `proxy-pool-ui` is a Dioxus 0.7 web app built by `dx build --release`. `dioxus-router` owns the routes. The bundle is a build artifact: `cargo` alone does not build it; `dx` does. CI and the release gate run `dx build`.
- `crates/cli` `run` starts the proxy listener and the web server concurrently (both with the same shutdown signal) when `[web]` is enabled; `--no-web` disables it. A `web` flag decision is recorded in the plan.

### API contract

Plain JSON over HTTP under `/api`, consumed by the Dioxus UI with `gloo-net`, and available to the CLI. This is a deliberate simplification of PLAN 4.2's "server functions": with CSR-only there is no SSR benefit, and a plain REST contract is testable with `tower::ServiceExt` without a Dioxus runtime. Types live in `core` and are shared by server and UI through serde.

| Method and path | Purpose |
| --- | --- |
| `POST /api/login` | `{username, password}`; verifies the Argon2id hash; sets the JWT cookie |
| `POST /api/logout` | Clears the cookie |
| `GET /api/session` | Current user and expiry |
| `GET /api/overview` | Traffic summary: totals, per-endpoint counters, health |
| `GET /api/endpoints` | Registry rows, with filters `q`, `kind`, `enabled`, `health`, `sort`, `order` |
| `POST /api/endpoints` | Create a manual endpoint (validate like the CLI) |
| `PATCH /api/endpoints/{id}` | Edit; token/pass are write-only ("blank keeps it") |
| `DELETE /api/endpoints/{id}` | Refused with a conflict when a pool or binding uses it |
| `POST /api/endpoints/{id}/test` | Authenticated health probe, latency, error text |
| `POST /api/endpoints/bulk` | Enable/disable/test a set of ids |
| `GET /api/pools` | Pools with members and computed status |
| `POST /api/pools` | Create a pool |
| `PATCH /api/pools/{id}` | Edit strategy, window, members, enabled |
| `DELETE /api/pools/{id}` | Refused while a binding uses it |
| `POST /api/pools/{id}/test` | Bounded fan-out health test over members |
| `GET /api/bindings` | Bindings list |
| `PUT /api/bindings/{client}` | Replace a binding: ordered pool ids, legacy fallback |
| `DELETE /api/bindings/{client}` | Remove a binding |
| `GET /api/settings` | Web and proxy listener summary, log level, version |
| `GET /api/export` | Config export without secrets by default; `?secrets=true` explicitly includes them |
| `POST /api/import` | Import endpoints/pools from a file body |
| `GET /api/connections` | Deferred to M6 (no connection registry exists yet) |
| `GET /api/logs` | Deferred to M6 (no in-memory log buffer exists yet) |
| `GET /healthz` | Unauthenticated liveness for the web server |

Errors are a small JSON envelope `{ "error": "<code>", "message": "<human text>" }`; messages never echo a credential, request URL with query, or raw provider error. Status codes: 400 validation, 401 unauthenticated, 403 forbidden, 404 missing, 409 conflict, 429 rate limited, 500 internal.

### Auth and session

- Login verifies `[web].username` in constant time and `[web].password_hash` with the existing Argon2id helper, exactly like proxy auth.
- On success: HS256 JWT with `sub`, `iat`, `exp` (`jwt_ttl_minutes`, default 720), in an `HttpOnly`, `SameSite=Strict`, `Path=/` cookie; `Secure` is set when the connection is TLS (not in M5; loopback HTTP).
- `jwt_secret`: if `[web].jwt_secret` is absent when the web UI starts, generate 32 random bytes, persist the config atomically (0600), and use it. If the config cannot be written, refuse to start the web UI with a clear error (never run with an ephemeral secret silently).
- Rate limit: in-memory per-client token bucket for login failures (for example 5 failures per minute, then 429 with `Retry-After`), reset on success. Proxy auth failures are already handled by the proxy path; web login is the M5 scope.
- Loopback-only without a password hash: if `[web].password_hash` is none, the server refuses a non-loopback bind (same rule as the proxy listener) and the UI shows a "no login configured" notice.
- CSRF: `SameSite=Strict` plus a same-origin check on state-changing requests (`Origin`/`Referer` when present).

### Config store

- The server mutates the loaded `Config` through one `Arc<RwLock<Config>>` (or a dedicated store) and writes it atomically on every successful mutation; a failed save returns 500 and leaves memory unchanged.
- The proxy runtime is not hot-reloaded in M5: the UI says "changes apply after restart" where that is true. Hot reload is a separate decision for a later milestone.
- Secrets are write-only in responses: `hasToken` / `hasPass`, never the value. Export excludes secrets unless `secrets=true`.

### UI

- Routes (`dioxus-router`): `/login`, `/` (pools, default), `/endpoints/:id`, `/listeners`, `/bindings`, `/settings`.
- Shell: title row, nav, content. DESIGN.md skeleton on every page: title row, optional traffic card, table, dialogs.
- Pools page: traffic summary card (totals and per-endpoint rows from `/api/overview`), endpoint registry table (name, kind, endpoint, status, health, usage, actions), pools table, bindings table.
- Dialogs: add/edit endpoint, add/edit pool, edit binding, deploy Vercel (runs the existing CLI path through the server; token entered in the dialog and used once), test results, delete confirmations that state the consequence.
- Endpoint detail tabs: overview, traffic, logs (M5 minimal versions).
- All states: empty, loading (skeleton rows), error with retry. Fetch-only and disabled badges are always visible.
- Tokens from DESIGN.md: CSS custom properties for light and dark, `prefers-color-scheme` plus a manual toggle persisted in localStorage; system font stack; monospace only for numbers and addresses.
- Strings live in one place in the `ui` crate (English first).

### Testing

- Server: integration tests with `tower::ServiceExt` against a temporary config: login success/failure, rate limit, cookie attributes, JWT expiry/tamper, unauthenticated API, CRUD validation, conflict deletes, write-only secrets, export without secrets, import, CSRF origin check, non-loopback refusal without credentials.
- UI: `dx build` must pass; component-level logic (parsing, filters) unit-tested in `ui` where it does not need a browser; a Playwright smoke test when the browser toolchain is available (login, pools page renders, empty/error states, dialog open/close, keyboard focus). Manual browser checks are recorded in `docs/verification.md` with an empty result table until run.
- Full gate: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `dx build --release` in `crates/ui`, and the antislop Delivery Gate checklist in the final task.

## Decisions made here (builder may adjust)

- Plain JSON REST instead of Dioxus server functions, for testability and because CSR has no SSR benefit. This is a deviation from PLAN 4.2 wording and is recorded.
- M5 includes the Vercel deploy dialog (backend exists) and manual endpoint registration; the Cloudflare deploy dialog waits for a Cloudflare deploy client.
- The traffic card in M5 reads in-memory counters already available from `PoolRuntime`/`EndpointStats`; byte-accurate accounting and log detail stay in M6.
- JWT secret persistence happens on first web start when absent.

## Calls settled after the builder check

These are the builder's calls; each is marked so the human partner can check it while reading.

- **WASM safety of `core`:** the UI depends on `core` types with serde only. If `dx build` pulls `argon2`/`rand`/`toml` into WASM and fails (for example getrandom without a wasm backend), the plan adds the `getrandom` wasm feature first, and splits a types-only module only if that is not enough. Verified early, not after the UI is written.
- **`server` compiles before `dx build`:** a minimal placeholder `crates/ui/dist/index.html` is committed so `cargo` builds from a clean checkout; `dx build --release` overwrites it for the real bundle, and the release gate checks that the embedded bundle was built.
- **Vercel deploy code location:** the deploy module moves out of `crates/cli` into a library crate used by both the CLI command and the server API. No cycle.
- **Health and stats with zero pools:** the server owns shared `HealthState` and per-endpoint `EndpointStats` independently of `PoolRuntime`, so the registry and overview work with the default config.
- **Restart semantics:** every web mutation is persisted and marked "applies after restart"; the UI shows a persistent banner and never pretends a change is live. No optimistic state.
- **Manual tests:** `POST /api/endpoints/{id}/test` and pool tests report the result only. They never write to routing health, so a manual test cannot shift traffic.
- **No web password on loopback:** `/api/*` is open exactly like the proxy listener, and the UI shows a "no login configured" notice. A non-loopback bind without a password is still refused by `Config::validate`.
- **DTOs:** dedicated request/response DTOs (`hasToken`/`hasPass`, no secret serialization) live in `core` beside the config types, shared by server and UI. `Json<Config>` is never returned.
- **Import/export:** export is the full config as TOML without secrets by default; import accepts endpoints, pools and bindings and merges by id, returning 409 on a conflicting id. Secrets are never imported implicitly.
- **End-to-end route test:** out of M5 (it needs a tunnel-capable target and a new endpoint). The UI does not show the control until M6.
- **Binding client keys:** M5 accepts `*` and `http`; other listener ids are rejected with a clear error until the HTTPS/SOCKS5 listeners exist.

## Resolved with the human partner

1. **Traffic card:** M5 ships the reduced card (pool and endpoint attempts, successes, failures, latency, in-flight) and byte-accurate columns wait for M6. SRS FR-100 and UI-UX-SPEC get a recorded deviation; the card never invents byte numbers.
2. **Listeners and credentials page:** read-only in M5. It shows proxy and web binds, listener toggles, credential presence, TLS paths, and a "changes apply after restart" note. Editing and rotation wait for M6 with the HTTPS/SOCKS5 listeners.
3. **Connections and logs:** `/api/connections`, `/api/logs` and the logs tab are deferred to M6. M5 endpoint detail has overview and traffic tabs only.
4. **Cloudflare deploy dialog:** deferred, recorded as a deviation. M5 offers the Vercel deploy dialog (backend exists) and manual endpoint registration. FR-064 is amended accordingly.
5. **Web start:** `proxy-pool run` starts the web server by default; `--no-web` disables it. No new config field.
6. **API style:** plain JSON REST confirmed, replacing the server-function wording in PLAN 4.2 and API-SPEC.

## What is left to the builder

The implementation plan: exact dependency versions, axum router layout, JWT/rate-limit modules, UI component structure, asset embedding mechanism, test fixtures, task order, and the `dx` installation step.
