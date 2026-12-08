# Verification

Local automated results and checks that need a real client, provider or human
operator. Retained automated Chromium fixtures are labelled separately from
manual checks. A result is recorded only for a run that actually occurred.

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

### Historical M5 deviations and open findings

These describe M5 at that checkpoint, not current M6 deferrals. The M6 section
below supersedes traffic, connections, logs, listeners and route-test deferrals;
M6.5 ships Cloudflare deployment; bulk/sort, file picker and exact layouts
remain open.

- The traffic card is reduced: overall totals and per-endpoint attempts,
  successes, failures, in-flight and latency. There are no per-route rows,
  byte columns or removed-endpoint rows (M6, FR-100), and no dedicated
  Refresh control (FR-066 and PLAN 6.1.4 are partially met).
- The UI has no bulk selection or sort controls; the server API has both.
- The listeners page is read-only and shows TLS presence, not file paths.
- Connections, logs, the logs tab, listener editing and the route test are M6.
- Export and import use a textarea, not a file picker.
- The Cloudflare deploy dialog was deferred in M5; M6.5 ships it.
- The CSS has one 600px breakpoint and horizontally scrollable tables; the
  sticky name column and the 960/640px layouts from `UI-UX-SPEC.md` are not
  shipped.
- `crates/ui/dist` in a working tree can be stale; a release build must run
  `crates/ui/build.sh` before compiling with `--features embedded-ui`.

## Listeners and observability (M6)

Implemented locally on `feat/m6-listeners-observability`, HEAD
`8ade52a0352f7a564818cc08fb10694be43565b0` plus the existing uncommitted
Tasks 1-16/FIX1 and Task 17 docs. The approved authority is
`docs/superpowers/specs/2026-12-05-m6-listeners-observability-design.md` (draft
header stale, approved per plan/ledger). This section does not approve live
provider egress, deployment or an official magpie client. Prior M4/M5 results
above are historical runs, not reruns or additional current coverage.

### Fresh automated gate (Task 17, 2026-12-06)

Evidence directory `E` below means
`.superpowers/sdd/2026-12-05-m6-listeners-observability/` in this checkout.
It is intentionally retained as ignored local evidence while work is
uncommitted, not a promise these artifacts are tracked or published remotely.

Every command used `PATH=/root/.cargo/bin:$PATH`. Cargo ran from the repository
root; `dx build --release` ran with working directory `crates/ui` (not a shell
`cd` chain). `E/task-17-tools.cjs` retained each exact argv/cwd, numeric exit,
start/end and separate complete stdout/stderr files. A `.log` concatenates
stdout then stderr; it is not an interleaved temporal transcript. Paired JSON
is the exit record even when output is empty. Fresh test failures/flakes: none
observed in this one run; no rerun, filter or concurrency suppression was used.

| Gate | Numeric exit | Actual result | Evidence relative to E |
| --- | ---: | --- | --- |
| `cargo fmt --check` | 0 | clean, no stdout/stderr | `task-17-fmt.json`, `task-17-fmt.log` |
| `cargo clippy --all-targets -- -D warnings` | 0 | completed, no warnings | `task-17-clippy.json`, `task-17-clippy.log` |
| `cargo test` | 0 | 604 passed, 0 failed, 0 ignored, 0 filtered; 44 result groups including seven zero-test doc-test groups (superseded by the fix-wave gate below) | `task-17-cargo-test.json`, `task-17-cargo-test.log`, `task-17-test-summary.json` |
| `dx build --release` | 0 | client build completed, wasm-bindgen and three assets copied to `target/dx/proxy-pool-ui/release/web/public` | `task-17-dx-build.json`, `task-17-dx-build.log` |
| `git diff --check` | 0 | no whitespace errors | `task-17-diff-check.json`, `task-17-diff-check.log` |

The fresh gate supersedes earlier run gates as final M6 evidence; counts are
not summed across tasks/reruns. It runs default workspace features, not a new
embedded-ui/browser acceptance run. UI source was unchanged by Task 17, so
`build.sh` was not rerun: active `crates/ui/dist` remains the Task 16 FIX1
package, not replaced by `dx`'s target-directory output. The exact BEFORE and
final preservation checks include ignored dist, manifests, prior dirty files
outside `.kilo`, and the unchanged index. No Worker files changed, so no Node
Worker suites were rerun. The Node evidence helper is not a Worker suite.
Final whitespace and baseline-relative diff checks are retained with the
Task 17 report/package; the review patch is not the cumulative diff from HEAD.

### Whole-change review fix wave (2026-12-06)

The M6 whole-change review (`final-review-report.md`) found four Important
issues. All four are fixed in the working tree: Worker-supplied error detail is
kept out of `Display` (so stderr and the log buffer/download cannot carry it);
CONNECT authorities must be a reg-name, IPv4 literal or bracketed IPv6 literal;
`max_connections` is bounded to 1..=1,000,000; and `jwt_ttl_minutes` to
1..=10,080 in `Config::validate` (API edits and config loads) and the UI forms.
Regression tests were written first (RED) and now pass: the transport error
test, `rejects_userinfo_uri_delimiters_and_non_ip_brackets` plus the extended
`malformed_authority_is_400`, `worker_target_detail_is_absent_from_connect_buffer_and_formatted_events`,
`fake_worker_fetch_detail_is_absent_from_buffer_and_formatted_events`,
`runtime_limits_accept_boundaries_and_reject_values_outside_them`,
`runtime_limits_are_enforced_when_loading_toml`,
`listener_numbers_are_checked_without_overflow` and
`startup_login_issues_positive_cookie_lifetimes_at_both_ttl_boundaries`.

A fresh re-review of the fix wave found one residual Important issue
(serde parse errors could still echo Worker text through `Error::Json`) and two
end-to-end detail-absence tests that could not fail (no buffer layer, INFO
default, spawned tasks outside the dispatcher). Both are fixed: malformed
handshake replies map to a fixed error and `Json` no longer formats its payload,
and the two tests now attach a DEBUG buffer layer to the proxy's own
`LogBuffer`, run on a current-thread runtime under a thread-wide dispatcher,
and assert a positive control event alongside marker absence. A direct
`ProxyServer::bind_with_options` caller above `Semaphore::MAX_PERMITS` is now
rejected instead of panicking.

A third review pass then found that an unknown Worker error code could still
reach `Display` through a 32-character alphanumeric filter (a token shape), that
endpoint `max_concurrent` was unbounded and could panic `Semaphore::new` on
restart, and that LRU eviction could retire a still-active config secret at the
cap. All three are fixed: unknown codes yield a fixed message, `max_concurrent`
is validated to 1..=65,535 at the config boundary (API and UI included) and
refused before `Semaphore::new`, and active config secrets are pinned against
eviction while a rejected mutation re-pins the running config. The version
mismatch test now asserts against the supplied detail value.

Final locally rerun gate after all fixes: `cargo fmt --check` exit 0, `cargo
clippy --all-targets -- -D warnings` exit 0, `cargo test` exit 0 with 634 passed,
0 failed across 44 result groups, `git diff --check` exit 0, and `sh build.sh`
(dx bundle --release) exit 0. Logs are `final-gate3-fmt.log`,
`final-gate3-clippy.log`, `final-gate3-cargo-test.log` and
`final-gate3-dx-build.log` under the evidence directory; earlier fix-wave logs
are superseded. The four Minor findings are also fixed: the secret registry is
bounded (512 values / 256 KiB) with LRU retirement that re-redacts the ring
first and registration that reaches retained entries; the listener admission
test orders a close-vs-served race through FIFO accept and the held permit
instead of sleeps; deterministic pool CONNECT tests cover the upgrade-failure
and already-latched-shutdown handoffs (attempt, permit and row cleanup); and
barrier-controlled tests observe the redaction publication window plus
nonsensitive Debug reentry. Log targets still have no absolute byte cap, and no
new browser run was performed for these Rust-only changes.

### Cloudflare deploy (M6.5, 2026-12-06)

Cloudflare deploy ships for both relay kinds (WS tunnel and fetch relay) in the
CLI (`deploy cf`), the API (`POST /api/deploy/cloudflare`) and the console
(provider choice in the Deploy relay dialog). The provider token is write-only
and the relay credential is sent only after the workers.dev endpoint is
resolved and an authenticated health 204 is verified. All evidence is local:
fake Cloudflare transports and fixture Workers, never a live account.

Locally rerun gate: `cargo fmt --check` exit 0, `cargo clippy --all-targets --
-D warnings` exit 0, `cargo test` exit 0 with 685 passed, 0 failed across 46
result groups, `git diff --check` exit 0, and `sh build.sh` (dx bundle
--release) exit 0. Logs are `m65-gate-fmt.log`, `m65-gate-clippy.log`,
`m65-gate-cargo-test.log` and `m65-gate-dx-build.log` under the evidence
directory. Representative tests: `the_flow_uploads_enables_resolves_probes_and_registers_in_order`,
`the_tunnel_upload_puts_a_module_bundle_with_the_secret_only_in_metadata`,
`a_health_failure_registers_nothing`,
`a_repeat_deploy_updates_the_same_endpoint_and_reuses_the_stored_credential`,
`deploy_registers_a_tunnel_endpoint_under_the_default_name`,
`the_provider_token_is_never_returned_or_stored`,
`a_valid_cloudflare_fetch_deploy_maps_to_the_request`. No browser click-through
was run for the new dialog; keyboard behavior relies on the shared dialog
implementation.

### Named test evidence

These tests actually appeared as `ok` in the Task 17 604-test run, rather than
being inferred from the test source or earlier milestone counts. The per-suite
counts below are historical; the fix-wave gate section supersedes the total.

| Concern | Suite and count in fresh run | Representative test names |
| --- | --- | --- |
| Shared bind, protocol flags, TLS startup/upgrade/shutdown | `proxy/tests/listeners.rs`, 12 passed | `http_and_tls_share_one_bind_without_consuming_the_first_byte_or_offering_alpn`, `disabled_tls_and_socks_never_fall_through_to_enabled_http`, `https_binding_is_used_for_the_tls_proxy_instead_of_the_http_binding`, `tls_setup_errors_name_paths_without_file_contents` |
| SOCKS5 auth/CONNECT, shared opener and payload lifecycle | `proxy/tests/socks5.rs`, 21 passed | `method_selection_never_downgrades_configured_auth`, `rfc1929_checks_both_credentials_and_accepts_only_the_matching_pair`, `bind_and_udp_and_unknown_commands_are_refused`, `shared_opener_retries_without_replacing_the_dispatch_row`, `copy_errors_finalize_partial_payload_for_http_and_socks5` |
| Live rows, exact tunnel bytes and cap | `proxy/tests/observe.rs`, 16 passed | `an_active_http_row_has_live_payload_bytes_and_survives_upgrade`, `a_closed_tunnel_reports_exact_payload_bytes`, `a_full_http_registry_still_counts_payload_at_close`, `default_capacity_retains_exactly_the_advertised_number_of_rows` |
| Actual known/unknown body frames, direct accounting and failure/cancel | `proxy/tests/pool_fetch.rs`, 46 passed | `known_and_unknown_fetch_bodies_count_payload_and_keep_one_live_row`, `a_partial_upload_send_error_counts_only_submitted_body_frames`, `direct_forwarding_counts_body_frames_in_direct_and_overall`, `registry_overflow_does_not_lose_fetch_totals` |
| API snapshots, aggregate cuts, redacted log list/download and session guard | `server/tests/observability.rs`, 12 passed | `overview_routes_add_up`, `shared_endpoints_and_direct_traffic_are_distinct_cuts`, `removed_endpoints_and_pools_keep_their_traffic_rows`, `repeated_overview_reads_preserve_counter_membership_identity_and_values`, `log_download_is_a_chronological_escaped_redacted_attachment`, `observability_routes_use_the_existing_session_guard` |
| Strict diagnostic tunnel, no state mutation or new DNS guarantee | `server/tests/route_test.rs`, 13 passed | `a_private_target_is_refused_before_dialing`, `disabled_and_dead_endpoints_remain_manually_testable`, `defaults_and_explicit_targets_use_one_exact_endpoint_without_mutation`, `real_tester_opens_one_tunnel_sends_only_metadata_and_drops_it` |
| Restart-only edits, keep/clear/set, atomic failure and cookie/origin auth | `server/tests/settings.rs`, 12 passed | `tls_paths_support_keep_clear_set_and_atomic_https_validation`, `absent_and_empty_credentials_keep_hashes_and_nonempty_rotates_them`, `failed_atomic_saves_leave_disk_memory_and_running_auth_unchanged`, `web_edits_persist_but_login_session_bind_and_ttl_wait_for_restart`, `settings_edits_require_the_session_cookie_and_same_origin` |
| UI formatting, strict route parsing, filters, safe settings and form models | UI unit suite, 44 passed | `bytes_and_durations_format_honestly`, `the_level_filter_is_a_floor`, `log_times_are_exact_unix_seconds_for_every_u64`, `route_targets_require_a_host_and_nonzero_port`, `https_requires_both_tls_paths_before_submit`, `settings_errors_discard_reflected_credentials_and_codes` |
| Buffer masking/filtering and bounded entries/messages | core/CLI/proxy unit suites (included in the Task 17 run, not extra suites) | `log_buffer_registered_secrets_are_redacted_everywhere`, `log_buffer_long_messages_are_truncated_to_the_limit`, `buffer_debug_filter_is_independent_of_the_stderr_env_filter`, `overflow_capture_survives_first_callsite_use_on_an_unsubscribed_thread` |

Task 14's report line 43 overcounts its focused helper run. The actual
`task-14-helpers-green.log` records **six** tests (five new and one existing
filter), not seven/two existing. Its separate 33-UI/592-workspace counts remain
historical, not added to the Task 17 604. Tasks 15 and 16 had intermediate
failures; their reports retain those RED/intermediate logs rather than hiding
them behind final success filenames. The final Task 16 FIX1 gates record
numeric exits; initial Task 16 output-only gates did not all retain exits.

### Retained automated Chromium fixtures

No new browser run was performed in Task 17. The following were actual prior
automated headless Chromium 156.0.8078.4 runs against release WASM and local
loopback Axum fixtures. They are not human manual checks. Read each report's
control/state checklist for its exact scope; these are not a global M5/M6
regression audit. Local injection/interception does not establish provider
egress, real deployment or live-client success.

| Retained scope | Recorded checks, not rerun here | Report and primary evidence relative to E |
| --- | --- | --- |
| Task 14 traffic and connections | 57 main + 8 additional checks, 65 for that scope only. Independent Refresh/Retry, busy/empty/error/zero, row identity, real local auth and action invalidation; light/dark 1440/390px plus 320/768/960px geometry and CSS 200% zoom | `task-14-report.md` Recorded Clicks And States; `task-14-browser-evidence.json`, `task-14-browser-extra-evidence.json`, `task-14-browser-run.log`, `task-14-browser-extra.log`; screenshots `task-14-populated-390-dark.png`, `task-14-zoom-200.png` |
| Task 15 process-wide logs and tunnel route form | 107 main + 19 additional checks, 126 for that scope only. Three tabs and keyboard pattern, all level floors, authenticated attachment, delayed/error/Retry/stale-resource states, strict targets, disabled/dead manual route tests and unchanged real local traffic/health | `task-15-report.md` Browser evidence checklist; `task-15-browser-evidence.json`, `task-15-browser-extra-evidence.json`, `task-15-browser-run3.log`, `task-15-browser-extra-final.log`; screenshot groups `task-15-logs-*`, `task-15-route-*`, `task-15-zoom-*` |
| Task 16 original listener/credential forms | One final 125-check run, not all earlier attempts combined. Real local settings PATCH/persistence, separate forms/drafts, TLS keep/clear/set, write-only passwords, validation, atomic failure/Retry, focus and restart-only auth/bind/TTL; 1440/390 themes plus width/CSS-zoom probes | `task-16-report.md` Browser Evidence checklist; `task-16-browser-evidence.json`, `task-16-browser-delivery.log`; `task-16-saved-390-dark.png`, `task-16-invalid-390-light.png` |
| Task 16 FIX1 navigation regression | 16 focused checks (eight cases for each form), counted once despite repeated GREEN runs. Held real committed responses survive navigation with restart notice; remount reads saved state with blank secret inputs; old success/failure cannot overwrite new drafts/focus; actual failed save and Retry | `task-16-report.md` FIX1 Focused Browser Regressions; `task-16-fix1-navigation-red.log`, `task-16-fix1-navigation-green-final.log`, `task-16-fix1-navigation-green-evidence.json`; `task-16-fix1-proxy-banner-after-navigation.png`, `task-16-fix1-web-banner-after-navigation.png` |

Do not add these counts into a product-wide or unique-regression total. FIX1
supersedes the original form-scoped completion behavior, not a rerun of all
125 original checks. Prior gates are replaced by Task 17's fresh gate above.
Fixture sources/archives remain `task-14-browser-fixtures.tar.gz`,
`task-15-browser-harness.tar.gz`, `task-16-browser-tools.tar.gz`
and `task-16-fix1-navigation.cjs`. No secret fixture
values are reproduced in this document or API/download URLs.

All these final browser records report zero page exceptions, not zero console
errors: expected session-discovery 401 and injected/real 400/500/503 diagnostics
are disclosed in each report (Task 16 original 17 console entries; FIX1 six
expected network errors). They measured sampled contrast, key/ARIA/focus and
geometry on changed surfaces in Chromium only. They do **not** cover Firefox,
WebKit, physical phones/devices, screen readers, native browser zoom, OS
keyboards, full accessibility conformance, every M5 route/control, or provider
acceptance. Zoom used CSS 200%, not browser chrome zoom. Task 16 fixtures did
not start proxy listeners, read real TLS files or perform daemon restarts;
Rust listener/settings tests provide separate local coverage. FIX1 covers
in-app navigation, not browser termination or ambiguous network commits.

### Manual browser checklist (M6, unrun)

These are human/operator checks, separate from the automated fixtures above.
No result cells are filled because no such run was performed in Task 17.

| Check | Date | Browser/device | Result | Notes |
| --- | --- | --- | --- | --- |
| Traffic rows/precision/removed rows and independent Refresh/Retry during real local traffic | | | | |
| Active connection state, live bytes, close/removal and manual snapshot freshness | | | | |
| Process-wide Logs floor, Refresh/Retry, authenticated download and secret-safe sharing | | | | |
| Manual tunnel route test on enabled/disabled/dead endpoints, safe failure, no health/traffic mutation | | | | |
| Proxy/web form save/failure/Retry, TLS keep/clear/set, blank passwords and restart notice after navigation | | | | |
| Controlled daemon restart: saved bind/protocol/auth/TTL and TLS files actually take effect | | | | |
| Both themes, full keyboard traversal and screen-reader announcements across changed and existing routes | | | | |
| Physical mobile keyboard, native browser zoom and Firefox/WebKit behavior | | | | |

### Real-client listener checklist (M6, unrun)

Use a client-trusted proxy certificate and separate proxy credentials over a
protected connection. Configure the official magpie client for each enabled
scheme (`http`, `https`, `socks5`) without putting secret values in a URL or
report. Confirm one provider request, matching listener binding, fail-closed
routing and payload/connection lifecycle. No real provider/client was used here.

| Date | Client/version | Listener scheme | Result | Notes |
| --- | --- | --- | --- | --- |
| | | | | |

### Packaging (M7, 2026-12-08)

`scripts/release.sh` builds the CLI for the musl targets, packages each archive
with the licenses, README and systemd unit, and regenerates `SHA256SUMS`. Run
on this host (`aarch64-unknown-linux-gnu`, rustc 1.100.1) with the UI bundle
embedded:

| Check | Command | Result |
| --- | --- | --- |
| Release build + archive | `scripts/release.sh --target aarch64-unknown-linux-musl` | `dist/proxy-pool-v0.1.0-aarch64-unknown-linux-musl.tar.gz`, `SHA256SUMS` |
| Checksum | `cd dist && sha256sum -c SHA256SUMS` | OK |
| Static binary | `ldd /tmp/m7/proxy-pool` | not a dynamic executable (no `PT_INTERP`) |
| Version | `/tmp/m7/proxy-pool --version` | `proxy-pool 0.1.0` |
| Archive contents | `tar -tzf ...` | `proxy-pool`, `proxy-pool.service`, `README.md`, `LICENSE-MIT`, `LICENSE-APACHE` |
| Unit syntax | `systemd-analyze verify packaging/systemd/proxy-pool.service` | parses; the only unit error is the missing `/usr/local/bin/proxy-pool` on this host |

Not run: the x86_64 archive (this aarch64 host has no x86_64 musl C compiler;
the CI packaging job covers it), a clean-machine `init`/`check` run, starting
or stopping the unit, and any release tag or publication.

### Live relay findings (2026-12-08)

Deploying against a real Cloudflare account and speaking to the deployed Worker
from the real client found three defects the local fixtures could not:

- The Cloudflare API paths lacked `/client/v4`; every call answered 404.
- Multipart module parts carried no `filename`, which Cloudflare uses as the
  module path; the upload was rejected (10021).
- The tunnel Worker never set `server.binaryType = "arraybuffer"`, so the live
  runtime delivered binary frames as `Blob` and both the handshake and the byte
  pipe rejected them. The node harness now emulates the platform's Blob default
  (4 worker tests fail without the fix) and the tests pass with it.

After the fixes, `deploy cf` succeeds for tunnel and fetch Workers, and a
CONNECT through the proxy, a bound pool and the tunnel Worker reaches
`https://github.com` (200). The fetch-only Worker needed a routed default
export (`export default { fetch: handleFetch }`); without it the upload
succeeded but the workers.dev route answered 404.

### Production release (2026-12-08)

| Check | Command | Result |
| --- | --- | --- |
| SIGTERM drain | `timeout -s TERM 4 proxy-pool run --bind 127.0.0.1:0` | `shutdown complete`; before the fix the process exited 143 without draining |
| SIGINT drain | `timeout -s INT 4 proxy-pool run --bind 127.0.0.1:0` | `shutdown complete` |
| Smoke test | `scripts/smoke.sh dist/proxy-pool-v0.1.0-aarch64-unknown-linux-musl.tar.gz` | PASS (init, check, listeners, /healthz 200, UI, proxy 407, graceful shutdown) |
| Prebuilt UI | `scripts/release.sh --target aarch64-unknown-linux-musl --ui-prebuilt` | archive written |
| Tag guard | tag `v9.9.9` on a 0.1.0 tree | `release: tag v9.9.9 does not match version 0.1.0`, exit 1; `--allow-version-mismatch` proceeds |
| Workflow YAML | `yaml.safe_load(.github/workflows/release.yml)` | parses |
| Publish dry run | local archives + `sha256sum -c` + changelog `awk` | checksum OK, notes extracted |

Not run: the release workflow itself, `gh release create`, the aarch64 arm
runner, and systemd start/stop on a real machine.

### Container image (2026-12-08)

| Check | Command | Result |
| --- | --- | --- |
| Image build | `docker build -t proxy-pool:dev .` | built, 30.7 MB |
| Binary | `docker run --rm proxy-pool:dev --version` | `proxy-pool 0.1.0` |
| Health | container with `--bind 0.0.0.0:3333`, web `0.0.0.0:8787` | `/healthz` 200, proxy without credentials 407 |
| Graceful stop | `docker stop` | `shutdown complete` in the log |
| Embedded UI | `docker build --build-arg EMBED_UI=true` | the served page is the real bundle, not the notice |

The image binds loopback by default inside the container, so published ports
only work with `0.0.0.0` binds, as documented.

### Conservative scope and remaining work

- FR-047 remains partial/planned: fetch deadlines are implemented, legacy
  direct-forwarder response-body reads remain unbounded.
- FR-086 remains partial: web-login failures are limited, proxy-auth failures
  are not. FR-095 optional JSON logging remains planned.
- Daily traffic persistence is open, not implemented. Actual known/unknown
  payload frames supersede PLAN's older omission (now reconciled in 6.1.3).
  Overall/direct/pool equality holds only after writers quiesce; endpoints
  shared across pools are an independent cut, not pool-summable rows.
- Registry capacity is 4096 rows; overflow still counts traffic. Logs retain
  1000 entries with 4096-byte messages and an independent DEBUG buffer filter.
  Standard stderr formatting is not this mask; arbitrary dependency TRACE is
  not promised safe. Log targets have no absolute byte cap; the secret registry
  is bounded to 512 values / 256 KiB with LRU retirement, and registration
  re-masks retained entries (evicted values are re-redacted before retirement).
- Settings save for restart only; no hot auth/rebind or secret/path readback.
  TLS presence does not prove startup file loading. Cookie-only sessions,
  not bearer credentials, protect the API (loopback-only open mode unchanged).
- Route diagnostics permit disabled/dead tunnel endpoints but reject invalid
  targets and forbidden local/private literals/names before dialing. They
  change no health/traffic/latency/registry state; DNS resolution remains with
  the provider and the tunnel Worker's DNS-rebinding risk is unchanged.
- Provider fetch egress remains disabled. Bulk/sort UI controls, file picker,
  sticky registry name column and exact 960/640px layouts/full-screen sheets
  remain unimplemented. M7 packaging ships the release script and unit; no
  release was cut or published. Cloudflare deploy (tunnel and
  fetch) ships in M6.5 with local fixtures only; no live Cloudflare account or
  deployment was exercised.
- Retained review gaps remain: Task 6 admission test timing assumptions;
  Task 8 exact upgrade-failure/already-latched handoff schedules have inspection
  rather than deterministic integration coverage; Task 10 registration race
  test does not observe the internal publication interval and nonsensitive
  Debug reentry has no dedicated regression. Task 3's historical log-capture
  flake was fixed in Task 10 and passed fresh; none of these limits was silently
  fixed or broadened into approval by Task 17.
