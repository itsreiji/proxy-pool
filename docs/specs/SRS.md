# SRS: proxy-pool

| Field | Value |
| --- | --- |
| Document | Software Requirement Specification |
| Product | proxy-pool |
| Status | Baseline for M1-M5 behavior and planned M6-M7 scope; production provider fetch egress remains gated |
| Sources | `docs/PLAN.md`, `docs/relay.md`, `DESIGN.md`, `AGENTS.md` |

## 1. Purpose and conventions

This document states functional requirements (FR-xxx) and non-functional requirements (NFR-xxx) for proxy-pool. IDs are stable and grouped by subsystem; each subsystem heading cites the PLAN section it traces to.

- Priority: must (required for the milestone to ship), should (expected, may slip with a recorded reason), may (optional).
- Status: implemented (present in the tree at M1-M4) or planned (a named later milestone or an open gate). A requirement may record partial coverage instead of claiming the whole.
- Verification: test (automated unit or integration), inspection (code, config, or document review), manual check (real client or provider, recorded in `docs/verification.md`).

"Implemented" describes the current tree, not the whole documented design. Planned requirements are not behavior claims.

## 2. Proxy listeners and auth (PLAN sections 4, 9)

| ID | Requirement | Priority | Status | Verification |
| --- | --- | --- | --- | --- |
| FR-001 | Serve an HTTP proxy on `[proxy] bind` (default 127.0.0.1:3333) and forward absolute-form requests. The legacy direct forwarder accepts an `https` URI but adds no TLS, so it fails upstream. Under a bound pool, explicit HTTPS fetch is dispatched separately (FR-011). | must | implemented | test |
| FR-002 | Accept CONNECT `host:port`, including bracketed IPv6 literals, and reject a malformed authority with 400. | must | implemented | test |
| FR-003 | Serve an HTTPS proxy listener with the configured TLS cert and key when `[proxy] https = true`. | must | planned M6 | test |
| FR-004 | Serve SOCKS5 with RFC 1929 user/pass when `[proxy] socks5 = true`. | must | planned M6 | test |
| FR-005 | Require Basic proxy auth when `[proxy] password_hash` is set, and answer 407 with `Proxy-Authenticate: Basic realm="proxy-pool"` otherwise. | must | implemented | test |
| FR-006 | Compare the proxy username in constant time and verify the password with Argon2id, running both checks. | must | implemented | inspection |
| FR-007 | Allow unauthenticated use only on loopback; refuse a non-loopback bind without a password hash. | must | implemented | test |
| FR-008 | Cap concurrent connections per listener with `max_connections` (default 512). | must | implemented | inspection |
| FR-009 | On shutdown, stop accepting, drain for up to 5 seconds, then abort remaining connections. | should | implemented | inspection |
| FR-010 | Strip hop-by-hop, proxy, and connection headers from forwarded absolute-form requests. | must | implemented | inspection |
| FR-011 | Approved 2026-12-04: all upstream targets for the LLM gateway relay path are HTTPS. Route explicit HTTPS absolute-form requests through an eligible fetch-capable relay only for operator-approved origins. Reject bound HTTP targets with 502 and zero egress, without silent HTTP-to-HTTPS rewrite or direct fallback for rejected bound requests. Conventional HTTPS through an HTTP proxy remains CONNECT over the existing Cloudflare tunnel; fetch-only providers cannot transparently carry CONNECT. Preserve implemented legacy HTTP forwarding. M4 implements the proxy dispatch, shared handler and Vercel deployment, but this stays planned until provider egress and acceptance evidence exist; production fetch egress is disabled. | should | planned M4 | test |
| FR-012 | Return 400 for requests that are neither CONNECT nor absolute-form. | must | implemented | inspection |
| FR-013 | When a CONNECT's selected pool has no tunnel-capable endpoint, fail with an explicit error instead of hanging. | must | implemented | test (`vercel_only_pool_is_rejected`) |

## 3. Relay tunnel (PLAN section 5, `docs/relay.md`)

| ID | Requirement | Priority | Status | Verification |
| --- | --- | --- | --- | --- |
| FR-020 | Validate `[relay]`: timeout at least 1000 ms; a username when a password is set; when enabled, a URL with scheme http, https, ws, or wss, a host, and no credentials, query, or fragment. Missing credentials are not a config error; the CONNECT then fails with 502. | must | implemented | test |
| FR-021 | Accept only `GET /tunnel` with a WebSocket upgrade, and answer 404, 405, or 426 otherwise. | must | implemented | manual check |
| FR-022 | Authenticate before the upgrade, never act as an open relay, and answer 401 with `x-relay-auth: required` or 407 Basic. | must | implemented | manual check |
| FR-023 | Exchange a versioned handshake: binary JSON with version, host, port, and nonce, at most 4096 bytes, within 5 seconds; reply with a text JSON ok or error. | must | implemented | test |
| FR-024 | On a version mismatch, fail with a message naming both versions. | must | implemented | test |
| FR-025 | After ok, carry raw bytes in binary frames both ways; reads may be partial; close closes the target socket and both directions. | must | implemented | test |
| FR-026 | Reject loopback, private, link-local, CGNAT, ULA, and metadata IPs, plus local and metadata hostnames, for IPv4 and IPv6 including mapped forms. | must | implemented | inspection, manual check |
| FR-027 | Compare Worker credentials as SHA-256 digests in constant time, and never log or echo them. | must | implemented | inspection |
| FR-028 | Cap CONNECT setup at min(`connect_timeout_ms`, relay `timeout_ms`) when relaying. | must | implemented | test |
| FR-029 | Map relay connect failures to 502 and timeouts to 504. | must | implemented | test |
| FR-030 | Implement the fetch relay contract: `x-relay-target` and `x-relay-path`, authenticated HEAD health returning 204, no redirects, private hosts refused. | must | implemented | test (`shared destination fixtures pin syntax and approval independently`, `authenticated health is empty and does not test egress safety`, `strips both directions and preserves origin credentials, status and redirects`, `public-only resolution, pinned dial and TLS gate precede body`) in the shared handler and both adapters; manual provider check not run |

## 4. Pool routing (PLAN sections 2, 4.3)

| ID | Requirement | Priority | Status | Verification |
| --- | --- | --- | --- | --- |
| FR-040 | Model endpoints with stable `ep_` ids, case-insensitive unique names, kind cloudflare or vercel, URL, capabilities, token or basic auth, allowed origins, enabled, timeout, retries, concurrency, and health interval. | must | implemented | test (`pool_config_defaults_load`, `full_pool_toml_loads_and_validates`) |
| FR-041 | Model pools with `pool_` ids, strategy, sticky window (default 30 minutes), weighted members, and enabled. | must | implemented | test (`full_pool_config_roundtrips`, `pool_member_weight_must_be_positive`) |
| FR-042 | Model bindings from a client or listener id to ordered pool ids, with a legacy fallback flag. | must | implemented | test (`binding_clients_must_be_unique`, `exact_binding_wins_over_wildcard`) |
| FR-043 | Support the strategies round-robin, random, least-used, weighted, sticky, latency, and session, subject to the open decision on the first-release subset. | should | implemented | test (`round_robin_cycles_through_candidates`, `random_always_returns_a_candidate`, `least_used_prefers_the_lowest_in_flight_and_round_robins_ties`, `weighted_never_picks_a_zero_weight_member`, `latency_prefers_the_lowest_sample`, `sticky_keeps_a_target_for_the_window_and_expires`, `session_is_stable_per_client_and_independent_across_clients`) |
| FR-044 | Select only enabled, healthy, capability-matching endpoints, with at most 8 attempts. | must | implemented | test (`dead_endpoint_is_skipped`, `disabled_member_is_skipped`, `vercel_only_pool_is_rejected`, `all_endpoints_refusing_is_502`, `global_attempt_cap_is_eight`, `mixed_pool_filters_members_by_capability`, `fetch_origin_is_approved_per_endpoint_exactly`, `per_endpoint_and_global_attempt_caps_are_pinned`) |
| FR-045 | Fail closed: a missing, disabled, or unusable bound pool never becomes a direct connection. | must | implemented | test (`no_binding_with_pools_is_502_and_never_direct`, `legacy_fallback_connects_directly`, `bound_http_target_is_rejected_without_egress`, `unbound_absolute_form_fails_closed_without_egress`, `bound_pool_without_a_fetch_member_fails_closed_without_egress`) |
| FR-046 | Retry only pre-egress failures; never replay an ambiguous relay failure, a streamed partial reply, or a non-replayable request. | must | implemented | test (`fails_over_to_the_second_endpoint`, `a_pre_dispatch_refusal_fails_over_to_an_approved_member`, `an_ambiguous_disconnect_before_headers_is_one_dispatch`, `a_partial_upload_is_one_dispatch`, `a_partial_response_is_streamed_then_terminated_once`, `a_relay_generated_error_is_not_replayed`, `post_dispatch_disconnect_is_terminal_even_for_get`), inspection (no replay after `WsTunnel::open` succeeds) |
| FR-047 | Enforce a whole-request deadline per endpoint (default 20 seconds) covering connect, headers, and body reads. | must | planned | partial: fetch deadline is admission-anchored and tested (`deadline_bounds_slow_setup_before_dispatch`, `deadline_bounds_stalled_upload_after_dispatch`, `deadline_bounds_delayed_response_headers`, `deadline_terminates_stalled_response_body_without_polling`, `deadline_does_not_reset_for_trickled_response_data`, `a_smaller_first_deadline_is_not_extended_by_a_larger_later_timeout`, `a_stalled_stream_deadline_releases_the_permit`); legacy direct-forwarder body reads remain unbounded |
| FR-048 | Monitor health with an immediate pass then an interval with backoff; statuses are unknown, healthy, dead; health never flips enabled. | must | implemented | test (`backoff_doubles_until_it_caps`, `probes_each_endpoint_immediately_with_interval_and_backoff`) |
| FR-049 | Cap concurrency per endpoint (default 32). | must | implemented | test (`max_concurrent_serializes_tunnels`) |
| FR-050 | Keep a target host or client session on one endpoint for the sticky window. | should | implemented | test (`sticky_keeps_a_target_for_the_window_and_expires`, `session_is_stable_per_client_and_independent_across_clients`) |
| FR-051 | Create Vercel endpoints as fetch only, label them in the UI (M5), and skip them for CONNECT. | must | implemented M4 (creation and CONNECT skip); the M5 UI shows the fetch-only badge | test (`vercel_only_pool_is_rejected`, `reuses_an_existing_project_and_registers_a_verified_endpoint`) |

## 5. Web UI and auth (PLAN sections 6, 7, `DESIGN.md`)

| ID | Requirement | Priority | Status | Verification |
| --- | --- | --- | --- | --- |
| FR-060 | Serve the web UI on `[web] bind` (default 127.0.0.1:8787) from a Dioxus client-side-rendered bundle embedded in the binary. | must | implemented M5 (embedding behind the `embedded-ui` feature) | test (`root_serves_the_ui_entry_point`, `unknown_non_api_path_serves_the_ui_entry_point`, `web_server_binds_loopback_and_serves_healthz`, `serve_starts_the_web_server_by_default`, `web_bind_is_respected`), manual check (embedded bundle in a browser) |
| FR-061 | Authenticate with Argon2id and issue an HS256 JWT in an HttpOnly, SameSite=Strict cookie with `jwt_ttl_minutes` (default 720); support logout and rate-limit failures. | must | implemented M5 | test (`login_sets_httponly_samesite_cookie`, `the_cookie_is_httponly_strict_and_scoped`, `wrong_password_is_401_without_detail`, `five_failures_then_429_with_retry_after`, `expired_and_tampered_jwt_are_401`, `logout_clears_the_cookie`) |
| FR-062 | Provide routes for login, proxy pools (default), endpoints detail, listeners and credentials, bindings, and settings. | must | implemented M5; browser route check pending | manual check (`docs/verification.md`; routes `/login`, `/`, `/endpoints/:id`, `/listeners`, `/bindings`, `/settings` in `crates/ui/src/app.rs`) |
| FR-063 | Registry table: name, kind, endpoint, status, health, usage, actions; filters q, kind, enabled, health, sort, order; row detail; bulk actions; refuse delete while referenced. | must | partial M5: the server implements every filter and the bulk endpoint, and the UI ships search, the enabled filter, row detail and row actions; the UI exposes no bulk selection or sort controls | test (`list_filters_and_never_returns_secrets`, `delete_is_409_while_a_pool_or_binding_uses_it`, `bulk_enable_disable`, `the_endpoint_filter_matches_text_and_status`) |
| FR-064 | Deploy dialogs for Cloudflare and Vercel that use tokens once and never store them, plus a manual endpoint dialog with HTTPS and credential validation. | must | amended M5: Vercel deploy and manual endpoint dialogs implemented; the Cloudflare dialog is deferred until a Cloudflare deploy client exists | test (`deploy_uses_the_token_once_and_never_returns_it`, `create_validates_like_the_cli`, `endpoint_form_rejects_a_non_https_url_before_submit`), manual check (Vercel token path) |
| FR-065 | Provide endpoint health test, bounded pool test, and end-to-end route test. | should | implemented M5 for endpoint and pool tests; the end-to-end route test is planned M6 (needs a tunnel-capable target) | test (`endpoint_test_reports_without_touching_health`, `pool_test_reports_each_member_without_touching_health`, `bulk_test_reports_missing_and_still_probes_the_rest`) |
| FR-066 | Traffic card with per-route counters, a manual refresh, and busy and error states; totals reset on restart and exclude health tests. | must | partial M5 (reduced card): totals plus per-endpoint attempts, successes, failures, in-flight and latency from `/api/overview`; per-route rows, byte columns and a dedicated Refresh control are planned M6. Totals are in-memory and reset on restart; manual tests never write them | test (`overview_totals_match_stats`, `endpoint_test_reports_without_touching_health`), manual check (card busy and error states) |
| FR-067 | Every data view has empty, loading, and error states. | must | implemented M5; browser states check pending | manual check (`docs/verification.md`; singleton views such as listeners and settings have loading and error only, as documented in `crates/ui/src/pages/listeners.rs`) |
| FR-068 | Meet DESIGN.md: magpie-like tables, light and dark themes, WCAG AA contrast, and full keyboard use. | must | implemented M5; contrast passes the computed ratios (`theme.css`); keyboard and theme checks in a browser are pending | manual check (`docs/verification.md`; dialogs handle Escape and trap focus, tabs follow the ARIA pattern) |
| FR-069 | Keep web login credentials separate from proxy credentials. | must | implemented M5 | test (`api_requires_session_when_password_is_set`, `login_sets_httponly_samesite_cookie`), inspection (web auth reads only `[web]`; proxy auth reads only `[proxy]`) |

## 6. Configuration and storage (PLAN section 4.3)

| ID | Requirement | Priority | Status | Verification |
| --- | --- | --- | --- | --- |
| FR-070 | Load TOML schema 1 with `[web]`, `[proxy]`, `[relay]`, defaults for absent fields, and rejection of unknown fields. | must | implemented | test |
| FR-071 | Support `[[endpoints]]`, `[[pools]]`, and `[[bindings]]` arrays. | must | implemented | test (`full_pool_toml_loads_and_validates`, `m2_toml_without_pool_arrays_still_loads`) |
| FR-072 | Resolve the config from `--config`, else `XDG_CONFIG_HOME`, else `~/.config/proxy-pool/config.toml`. | must | implemented | inspection |
| FR-073 | Write atomically (temp file plus rename) with 0600 on the file and 0700 on the directory; warn when a loaded file is more permissive. | must | implemented | test |
| FR-074 | Reject unsupported schema versions with the found and expected values. | must | implemented | test |
| FR-075 | Validate listeners, usernames, TLS cert and key, timeouts, connection caps, and relay fields. | must | implemented | test |
| FR-076 | Expose relay and login secrets as write-only API fields (`hasToken`, `hasPass`). | must | implemented M5 | test (`response_has_no_token_or_pass`, `list_filters_and_never_returns_secrets`, `settings_never_returns_secrets`, `endpoint_summary_never_carries_secrets`) |
| FR-077 | Export and import config with secrets excluded unless explicitly included. | should | implemented M5 (secrets require both `?secrets=true` and `X-Export-Secrets: confirm`) | test (`export_excludes_secrets_by_default`, `export_secrets_require_both_the_query_and_the_header`, `import_merges_by_id_and_409_on_conflict_without_partial_write`) |
| FR-078 | Migrate older schema files to the current schema. | should | planned | test |

## 7. Security (PLAN section 9)

| ID | Requirement | Priority | Status | Verification |
| --- | --- | --- | --- | --- |
| FR-080 | Bind loopback by default and refuse a non-loopback listener without credentials. | must | implemented | test |
| FR-081 | Hash proxy and web passwords with Argon2id, compare the proxy username in constant time, and verify the proxy password with Argon2id. | must | implemented | test |
| FR-082 | Generate the JWT secret on first run, store it 0600, use a short TTL, and keep the cookie HttpOnly. | must | implemented M5 (TTL defaults to 720 minutes) | test (`missing_jwt_secret_is_generated_and_persisted`, `startup_fails_when_the_jwt_secret_cannot_be_persisted`, `login_sets_httponly_samesite_cookie`, `saved_config_is_0600`) |
| FR-083 | Never log relay credentials. | must | implemented | test |
| FR-084 | On the Worker: authenticate before the upgrade, enforce SSRF guards, and never echo credentials. | must | implemented | inspection, manual check |
| FR-085 | Never operate the Worker as an open relay. | must | implemented | manual check |
| FR-086 | Rate-limit web login and proxy auth failures. | should | partial: web login is rate-limited (five failures per minute, then 429); proxy auth failures are not limited yet | test (`five_failures_then_429_with_retry_after`) |
| FR-087 | Serve the HTTPS listener from user-provided cert and key, and document that a public bind belongs behind TLS. | must | planned M6 | inspection |
| FR-088 | Contain no unsafe Rust. | must | implemented | inspection |
| FR-089 | Strip forwarding and relay headers on the fetch relay path. | must | implemented | test (`strips both directions and preserves origin credentials, status and redirects`, `basic_auth_is_injected_without_forwarding_caller_credentials`) |

## 8. Reliability and limits (PLAN section 10)

| ID | Requirement | Priority | Status | Verification |
| --- | --- | --- | --- | --- |
| FR-090 | Apply the whole-CONNECT setup budget, pre-egress-only retries, and the 8-attempt selection bound. | must | implemented | test (`one_shared_setup_budget_bounds_all_attempts`, `all_endpoints_refusing_is_502`, `global_attempt_cap_is_eight`) |
| FR-091 | Cap concurrency per listener (default 512). | must | implemented | inspection |
| FR-092 | Support graceful shutdown with connection drain. | must | implemented | inspection |
| FR-093 | Run the health monitor with backoff and the unknown, healthy, dead statuses. | must | implemented | test (`probes_each_endpoint_immediately_with_interval_and_backoff`, `backoff_doubles_until_it_caps`) |
| FR-094 | Emit structured logs through tracing with an environment filter. | should | implemented | inspection |
| FR-095 | Offer an optional JSON log format. | should | planned | inspection |

## 9. Observability (PLAN sections 6.1, 6.10, 10)

| ID | Requirement | Priority | Status | Verification |
| --- | --- | --- | --- | --- |
| FR-100 | Count traffic per route: overall, pool subtotal, direct, each endpoint, and removed endpoints by id, with the columns in PLAN section 6.1.2. | must | partial M5 (reduced card: overall totals and each endpoint's attempts, successes, failures, in-flight and latency); per-route rows, byte columns and removed endpoints are planned M6 | test (`overview_totals_match_stats`) |
| FR-101 | Count unknown-length bodies as attempts without bytes, exclude health tests, reset on restart, and optionally persist daily totals (open decision). | should | planned M6 (byte-accurate accounting and persistence; M5 counters are in memory and exclude manual tests) | test |
| FR-102 | Show active connections: client, target, pool, endpoint, bytes up and down, duration. | should | planned M6 | test |
| FR-103 | Provide a log view with level filter, redacted secrets, and text download. | should | planned M6 | test |
| FR-104 | Log byte counts when a tunnel closes. | should | implemented | manual check |

## 10. Non-functional requirements

| ID | Requirement | Priority | Status | Verification |
| --- | --- | --- | --- | --- |
| NFR-001 | No secret appears in logs, errors, test output, or the repository. | must | implemented | inspection, test |
| NFR-002 | Direct credential comparisons are constant time: the proxy username, and the Worker's SHA-256 digests. The proxy password is verified with Argon2id. | must | implemented | inspection |
| NFR-003 | CONNECT payloads are never terminated or inspected. | must | implemented | inspection |
| NFR-004 | Tunnels stream without whole-body buffering. | must | implemented | test |
| NFR-005 | Accepted connections are bounded by a per-listener semaphore (`max_connections`). Upgraded CONNECT tunnels run as detached tasks and are not counted against it. | must | implemented | inspection |
| NFR-006 | Rust 2024, no unsafe, and fmt, clippy with -D warnings, and tests green. | must | implemented | inspection |
| NFR-007 | Static Linux binaries for x86_64 and aarch64. | must | planned M7 | manual check |
| NFR-008 | Config migrations keep older schema files loadable. | should | planned | test |
| NFR-009 | WCAG AA contrast in both themes and complete keyboard operation. | must | implemented M5 in source (computed contrast passes); browser check pending | manual check |
| NFR-010 | One binary with the embedded UI. | should | implemented M5 behind the `embedded-ui` feature | inspection |
| NFR-011 | Structured logs with levels and secret redaction. | should | implemented | inspection |
| NFR-012 | README, PLAN, relay, and verification docs stay current with shipped behavior (M3 reconciled the PLAN status line and the README plan links; M4 reconciles the fetch, pool, Vercel and verification docs; later milestones update theirs as they ship). | should | planned | inspection |
| NFR-013 | No secret appears in API reads. | must | implemented M5 | test (`response_has_no_token_or_pass`, `settings_never_returns_secrets`, `endpoint_summary_never_carries_secrets`) |
| NFR-014 | Ship a systemd unit example. | should | planned M7 | inspection |

## 11. Traceability and evidence

Subsystem headings cite the PLAN sections, so the SRS does not restate the plan. Automated verification is the repository test suite (`cargo test`), static verification is `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`, and manual verification is recorded row by row in `docs/verification.md`, whose tables stay empty until a check is run. Requirements marked planned have no complete evidence yet and change status only when their test or check lands; a row may record partial coverage without flipping the whole requirement. Provider egress safety has no acceptance evidence, so it is never inferred from local mocks or health 204.
