# Verification

Manual checks that need a real client or a real provider. Each run gets a row;
the tables stay empty until a check is actually run.

## Automated local results (M4)

Run on 2026-12-04 from the repository root at `8050eed` plus this documentation
change. These are local results only: loopback fixtures, in-process fakes and
mocks. They do not prove provider egress, live deployment or SSO behavior.

| Suite | Command | Result |
| --- | --- | --- |
| Rust workspace | `cargo test` | 260 passed, 0 failed, 0 ignored |
| Formatting | `cargo fmt --check` | clean |
| Lints | `cargo clippy --all-targets -- -D warnings` | clean |
| Cloudflare Worker | `cd workers/cloudflare-tunnel && npm test` | 36 passed, 0 failed |
| Shared fetch handler | `cd workers/fetch-relay && npm test` | 17 contract tests + 2 production-process tests passed, 0 failed |
| Vercel adapter | `cd workers/vercel-fetch && npm test` | 18 passed, 0 failed |
| CLI help | `proxy-pool deploy --help`, `proxy-pool deploy vercel --help` | exit 0; flags match `docs/specs/API-SPEC.md` |
| Packaged template | `cargo test -p proxy-pool-cli --test deploy_vercel packaging_routes_fetch_and_health_and_keeps_egress_disabled` | passed |

## Fetch relay and Vercel deployment (M4)

Automated counterparts are the Rust and Node suites above. These checks need a
real provider and were NOT run. No provider egress connector is enabled, so a
fetch cannot succeed in production yet; a health `204` only proves reachability
and credentials. The Vercel connector in `workers/vercel-fetch/src/egress.js`
is local-test only until a deployed canary proves the pinned peer address.

1. Deploy with a real token:
   `proxy-pool deploy vercel --project <name> --origin https://<approved-origin>`.
2. Confirm the output is `endpoint <id> (<name>) at <url>` followed by
   `fetch only`, that `proxy-pool check` counts the endpoint, and that the
   config is 0600.
3. Add the endpoint to a pool and a `*` binding, then start the proxy with
   `RUST_LOG=debug proxy-pool run`.
4. Send one explicit HTTPS absolute-form request through the proxy to the
   approved origin.
5. Confirm the request succeeds only once a reviewed provider connector
   exists; today the expected answer is 502 with a sanitized relay failure.
6. Confirm no credential appears in the output or logs.
7. Repeat against a protected deployment and confirm it is reported as
   protected, with no credential forwarded and nothing registered locally.

| Date | Deployment URL | Result | Notes |
| ---- | -------------- | ------ | ----- |
|      |                |        |       |

## Real client through the proxy

The automated counterpart is `crates/proxy/tests/real_client.rs` (curl through
both proxy paths).

1. `proxy-pool init` and note the printed proxy user/password, then start the
   proxy with debug logs: `RUST_LOG=debug proxy-pool run`.
2. In the official magpie binary, set the custom proxy to
   `http://127.0.0.1:3333` with the proxy user and password from step 1.
3. Send one provider request over HTTPS.
4. Confirm the request succeeds and `proxy-pool` logs a `CONNECT` for the
   provider host, then a `CONNECT tunnel closed` line with byte counts.

| Date | magpie version | Result | Notes |
| ---- | -------------- | ------ | ----- |
|      |                |        |       |

## Endpoint pools (M3)

The automated counterpart is `crates/proxy/tests/pool_connect.rs` (failover,
fail closed, strategies, concurrency and timeouts against local fake Workers)
plus the strategy and health tests in `crates/core`. See `docs/pools.md` for
the model and `docs/relay.md` for the Worker routes.

1. Configure two tunnel endpoints and one pool with both members, plus a
   `*` binding. `proxy-pool check` must print `pool endpoints: 2`,
   `pools: 1`, `bindings: 1` and no credential.
2. Start the proxy with debug logs: `RUST_LOG=debug proxy-pool run`.
3. Send one provider request through the proxy. Confirm it succeeds and the
   `CONNECT` log names the selected endpoint id.
4. Stop one Worker (or point one endpoint at a dead host), then send another
   request. Confirm it succeeds through the other endpoint, and that the log
   shows the failed attempt on the dead endpoint and the id of the one that
   carried the tunnel.
5. Confirm the health lines: `health probe ok` for the live Worker and
   `health probe failed` for the dead one, each naming the endpoint id and
   never the credential.
6. Remove the binding while keeping the pools, restart, and send a request.
   Confirm `502 no usable pool for this client` and that the target is never
   reached directly.
7. Restore the Worker and the binding.

| Date | Endpoints | Result | Notes |
| ---- | --------- | ------ | ----- |
|      |           |        |       |

## Relay tunnel (M2)

The automated counterpart is `crates/proxy/tests/relay_connect.rs` (CONNECT
through a local fake Worker) plus `crates/transport/tests/ws_tunnel.rs`. See
`docs/relay.md` for the protocol and the Worker setup.

1. Deploy the Worker and set its credential:
   `cd workers/cloudflare-tunnel && npx wrangler deploy`, then
   `npx wrangler secret put MAGPIE_RELAY_TOKEN` (or `MAGPIE_RELAY_USER` /
   `MAGPIE_RELAY_PASSWORD`).
2. In the config set `[relay] enabled = true`, `url = "https://<worker>.workers.dev"`
   and the same token (or username/password). `proxy-pool check` must print
   `relay: <host>:<port> (tunnel)`.
3. Start the proxy with debug logs: `RUST_LOG=debug proxy-pool run`.
4. In the official magpie binary, set the custom proxy to
   `http://127.0.0.1:3333` with the proxy user and password.
5. Send one provider request over HTTPS.
6. Confirm the request succeeds, `proxy-pool` logs a `CONNECT` with
   `transport="relay"`, then a `CONNECT tunnel closed` line with byte counts.

| Date | magpie version | Result | Notes |
| ---- | -------------- | ------ | ----- |
|      |                |        |       |

## Web console (M5)

The automated counterparts are the Rust suites (`crates/server/tests`,
`crates/ui` unit tests, `crates/cli/tests/run_web.rs`), `dx build`, and the
`docs/specs/API-SPEC.md` section 4 contract. The browser checks below need a
real browser and an operator; they were NOT run in this pass.

### Automated local results (M5)

Run on 2026-12-05 from the repository root at `a503f60` plus this
documentation change. Local results only: loopback fixtures and in-process
fakes.

| Suite | Command | Result |
| --- | --- | --- |
| Rust workspace | `cargo test` | 389 passed, 0 failed, 0 ignored |
| Formatting | `cargo fmt --check` | clean |
| Lints | `cargo clippy --all-targets -- -D warnings` | exit 0 (two pre-existing manifest warnings for unused `proxy-pool-ui` and `tower-http` dependencies) |
| UI bundle | `cd crates/ui && dx build --release` | completed, wasm-bindgen and 3 assets copied |
| Cloudflare Worker | `cd workers/cloudflare-tunnel && npm test` | 36 passed, 0 failed |
| Shared fetch handler | `cd workers/fetch-relay && npm test` | 17 contract tests + 2 production-process tests passed, 0 failed |
| Vercel adapter | `cd workers/vercel-fetch && npm test` | 35 passed, 0 failed |

### Manual browser checklist (M5)

Run these against a release-like build with `--features embedded-ui` and a
real browser. Fill one row per check in the table below; leave the table empty
until each check is actually run.

1. Build the bundle with `crates/ui/build.sh`, then
   `cargo run -p proxy-pool-cli --features embedded-ui -- run` (or the packaged
   binary). Open `http://127.0.0.1:8787`.
2. With a web password configured: sign in, reload and stay signed in, sign
   out, and confirm a wrong password shows an inline error and five failures
   return a rate-limit message.
3. Visit every route: `/`, `/endpoints/:id`, `/listeners`, `/bindings`,
   `/settings`, plus a deep link reload on each.
4. Toggle the theme: both light and dark render every page, and the choice
   survives a reload.
5. Keyboard only: Tab reaches nav, filters, table actions and dialog controls;
   focus is visible; a dialog opens, traps focus, closes with Escape, and
   returns focus to its trigger; the tabs in endpoint detail follow the ARIA
   pattern.
6. Empty, loading and error states: use a fresh config for empty, a throttled
   network for loading, and stop the server for the error with Retry.
7. Dialogs: create and edit an endpoint, create and edit a pool, edit a
   binding, deploy a Vercel relay with a real token once, test an endpoint and
   a pool, and every delete confirmation names its consequence. Confirm the
   restart banner appears after every saved mutation.
8. Fetch-only and disabled endpoints are visibly badged and never hidden.
9. Export without secrets, export with secrets (both the query and the
   confirmation header), and import the redacted export (expected: refused
   with a message naming the endpoints without credentials).
10. Narrow width: no horizontal overflow; tables scroll; dialogs stay usable.
11. No console error on any page.

| Date | Browser | Check | Result | Notes |
| ---- | ------- | ----- | ------ | ----- |
| 2026-12-05 | Playwright Chromium (headless, 1280x800 and 375x800) | automated click-through | PARTIAL PASS (17/17 automated checks) | Run against a local embedded-ui build at `98b5c18` (isolated target dir, temp config, loopback only). Covered: login form renders; wrong password shows the inline error; correct login lands on the pools page; session survives a reload; `/listeners`, `/bindings`, `/settings` render and survive deep-link reloads; theme toggles and persists; 375px width has no horizontal overflow; a dialog opens, traps focus, closes on Escape and returns focus; an endpoint is created and the restart banner appears; Vercel shows the Fetch only badge; a disabled endpoint shows the Disabled badge; the endpoint test opens a results dialog; deleting an endpoint used by a pool is refused with the reason; export renders TOML without secrets; no unexpected console errors. NOT covered by this run: sign-out, the five-failure rate limit, `/endpoints/:id` deep link, full Tab traversal and ARIA tabs, loading/error states, binding edit, pool test, deploy with a real token, export with secrets and import refusal. Screenshots were captured outside the repository. |

### antislop Delivery Gate (M5)

Mode: audit (`after`), as directed by the task; no user was available to ask.
Source: `crates/ui` (RSX and `theme.css`), `DESIGN.md`, `docs/specs/UI-UX-SPEC.md`.
Contrast pairs were recomputed independently with the WCAG relative-luminance
formula. R-35 (browser click-through) is NOT ASSESSABLE by the implementer; the
coordinator runs it afterwards.

| Item | Status | Evidence |
| --- | --- | --- |
| R-02 em dash | PASS | `grep "—" crates/ui/src` finds none |
| R-03 mobile and tap targets | PASS | Recomputed from `theme.css` (border-box): `.button`, `.input`, `.segment`, `.tab`, `.nav__link`, `.check` and `a.cell-primary` all carry `min-height: 44px`, so every button, action link, segmented filter, tab, input, select, textarea and checkbox label is at least 44px tall; `.export-output` keeps its 160px minimum. Rows without controls keep the 36px table density. A 600px breakpoint and `.table-wrap { overflow-x: auto }` exist, but real overflow and clipping are NOT ASSESSABLE without a browser |
| R-17 statistics | PASS | Every number comes from `/api/overview` or a loaded row; no hard-coded metric |
| R-18 testimonials | PASS | None rendered |
| R-23 assets | PASS | No logo, avatar or statistic was invented; identity is the product name as text |
| R-24 navigation | PASS | The four nav links map to `Route::Home`, `Listeners`, `Bindings`, `Settings`, all defined in `app.rs` |
| R-25 contrast | PASS | Recomputed: smallest text pair is `--muted-text` on `--pill` at 5.28:1 light and 5.03:1 dark; `--fg` 16.97:1 light, 13.41:1 dark on card; `--on-accent` 6.29:1 light, 8.70:1 dark; raw status colors are non-text only (`--green` 3.62:1 light) |
| R-26 dead controls | PASS | 44 `button` openings, all with `onclick` or a form `onsubmit`; nav uses `Link` |
| R-27 states | PASS | Pools, endpoints, pools, bindings and endpoint detail have empty, loading and error blocks; listeners and settings are singletons with loading and error only (documented in `listeners.rs`) |
| R-28 FAQ | PASS | No FAQ |
| R-32 keyboard | PASS (source) | `:focus-visible` ring, Escape closes dialogs, focus trap in `dialogs/mod.rs`, ARIA tabs with roving tabindex. Browser keyboard is NOT ASSESSABLE |
| R-33 patch scripts | PASS | No source or CSS patch script; all source is hand-written |
| R-34 themes | PASS (source) | Both themes define every token; dark ratios pass. Browser rendering is NOT ASSESSABLE |
| R-35 click-through | PARTIAL PASS | An automated Playwright Chromium pass at `98b5c18` covered 17 checks (login, routes with deep links, theme, narrow width, dialog focus/Escape, endpoint create/edit/test, badges, delete conflict, secret-free export, console); see the table above. The remaining manual items (sign-out, rate limit, ARIA tabs, loading/error states, binding edit, pool test, deploy, secret export and import) are still unrun |
| R-36 fabricated claims | PASS | No security, compliance or performance claim in the UI |
| R-37 design direction | PASS | `DESIGN.md` exists with identity, palette and dials |
| R-38 fabricated content | PASS | Tables show API data or honest empty states |
| R-39 semantics | PASS (source) | Native buttons and links, visible labels, `aria-label` on icon-only and dialog controls, cursor pointer/not-allowed, reduced-motion rule; the dx-built index has `lang="en"`, a title and a zoomable viewport (the gitignored `crates/ui/dist` copy can be stale) |
| R-40 performance | PASS (not applicable) | No image, video, iframe or third-party script; no performance number is reported |
| R-01 gradients | PASS | No gradient or glow in `theme.css` |
| R-04 icons | PASS | No icon set; badges carry text |
| R-06 typography | PASS | System UI stack; monospace only for numbers and addresses, reason in `DESIGN.md` |
| R-07 background | PASS | Flat `--bg`; no grid or texture |
| R-08 arrows | PASS | No arrow glyphs on buttons |
| R-09 badges | PASS | Badges are health, enabled/disabled, fetch-only and kind labels, each functional |
| R-10 glass | PASS | No backdrop filter |
| R-12 shadow | PASS | Only `.dialog` has a shadow; elevation marks an overlay |
| R-13 glow | PASS | No glow |
| R-14 feature cards | PASS | No feature cards; sections are tables and forms |
| R-19 animations | PASS | Transitions only, all disabled under `prefers-reduced-motion` |
| R-22 illustrations | PASS | None |
| Dials declared | PASS | `DESIGN.md`: ENERGY 1 / RHYTHM 1 / MOTION 1 |
| Consistent with dials | PASS | One page skeleton, no autonomous motion, hover and focus transitions only |
| Focal point | PASS | Page title plus the primary table or form on every page |
| Structural whitespace | PASS | One spacing scale separates title, sections and rows; no decorative spacing |
| One accent | PASS | Accent only on the primary button, active nav, links and focus ring |
| Identity motif | PASS | Status pill with text, tabular monospace numerals, one table skeleton |
| Design Read | PASS | Direction taken from `DESIGN.md` (operator console, magpie reference) with dials declared |
| C-1 intentionality | PASS | Every token and layout rule has a reason in `DESIGN.md` |
| C-2 functional completeness | PASS | Every control opens a dialog or calls an API; no placeholder control |
| C-3 content-driven | PASS | Only operator data: traffic, registry, pools, bindings, listeners, settings |
| C-4 resilience | PASS (source); browser NOT ASSESSABLE | States and both themes exist; keyboard support is implemented; breakpoint behavior was not rendered |
| C-5 evidence | PASS | No fabricated claim or number |
| R-05 layout | PASS | Operator tables, not a landing template |
| R-11 radius | PASS | 6px controls, 8px cards, 10px dialogs, 999px only for status pills |
| R-15 CTAs | PASS | Specific verbs: "Deploy relay", "Add endpoint", "Test pool", "Delete pool" |
| R-16 buzzwords | PASS | No marketing words |
| R-20 identity | PASS | Dense quiet operator console, one accent, compact type |
| R-21 dark mode | PASS | Both themes shipped with a toggle; developer tool justifies dark |
| R-29 palette | PASS | Two neutrals, one accent, status colors used only for status |
| R-30 no clone | PASS | magpie is the user's explicit reference, not a popular-product clone |
| R-31 reasons | PASS | Every major choice has a one-line reason in `DESIGN.md` |

### M5 deviations and open findings

Recorded because the code is the ground truth:

- The traffic card is reduced: overall totals and per-endpoint attempts,
  successes, failures, in-flight and latency. There are no per-route rows,
  byte columns or removed-endpoint rows (M6, FR-100), and no dedicated
  Refresh control (FR-066 and PLAN 6.1.4 are partially met).
- The UI has no bulk selection or sort controls; the server API has both.
- The listeners page is read-only and shows TLS presence, not file paths.
- Connections, logs, the logs tab, listener editing and the route test are M6.
- Export and import use a textarea, not a file picker.
- The Cloudflare deploy dialog is deferred; the Vercel dialog is shipped.
- The CSS has one 600px breakpoint and horizontally scrollable tables; the
  sticky name column and the 960/640px layouts from `UI-UX-SPEC.md` are not
  shipped.
- `crates/ui/dist` in a working tree can be stale; a release build must run
  `crates/ui/build.sh` before compiling with `--features embedded-ui`.
