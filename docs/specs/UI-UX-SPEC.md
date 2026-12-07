# UI/UX specification

Status: Implemented locally through M6 (`crates/ui` Dioxus web app, `crates/server` axum API),
with the deviations recorded below. It is grounded in DESIGN.md and
docs/PLAN.md (sections 4.2, 6 and 7).

M6 Task 14 replaces the reduced traffic card with per-route payload counters
and adds the active connections table below it. Each has an independent
load, Refresh and error Retry using the authenticated API. Both reload after
page actions; neither uses a timer. Retained automated Chromium fixture evidence
is recorded in `docs/verification.md`, not real-provider or human-manual approval.

M6 Task 15 adds the endpoint Logs tab and manual route test. Logs are explicitly
process-wide, not filtered to the selected endpoint. The native minimum-level
select, manual Refresh/Retry and authenticated Download use the same severity
floor; the table preserves the API's newest-first order (up to 200 entries),
while Download includes all retained matching entries oldest-first. Times are
exact Unix seconds with three decimal places, labelled as UTC epoch time rather
than local time, including the full unsigned 64-bit timestamp range.

M6 Task 16 replaces the read-only listener summary with independent proxy and
web forms. Proxy edits cover bind, HTTP/HTTPS/SOCKS5, username, password, TLS
certificate/key paths, connect timeout and connection limit. Web edits cover
bind, username, password and JWT session TTL, never the JWT secret. The saved
timeout and TTL come from the safe settings summary, not client defaults.

All edits apply after restart, including web credentials and TTL. The running
listeners, login and current session remain unchanged until then. Each successful
PATCH updates only its still-mounted submitting form from the returned summary
and clears that form's password. Request completion and restart notification
belong to the app root, so a successful save still shows the existing restart
banner after navigation unmounts the form. This owner retains only the browser
request and safe completion, not plaintext DTOs, drafts or form callbacks. Old
completion cannot update a remounted form. There is no post-save GET or automatic
refresh to race with a sibling's dirty draft or in-flight save. Navigating away
discards drafts; remounted forms read authoritative saved settings with blank
passwords and TLS path inputs.

Passwords are empty, masked, `autocomplete="new-password"` inputs. Blank keeps
the stored hash; failures retain the draft for retry. TLS inputs start empty
with an honest saved/not-saved hint because the API never exposes paths. Blank
keeps a path, the explicit Clear saved path checkbox clears it, and typed text
replaces it. HTTPS validation uses the effective saved/new/cleared pair. Bind
parsing remains server-side. Client numbers use checked unsigned integer parsing;
the connection limit is bounded to 1..=1,000,000 and the session TTL to
1..=10,080 minutes, matching server validation.
Settings request errors discard server text and codes, retain safe method/path/
status context and give generic retry guidance. Bind and username bytes are
sent unchanged rather than silently normalized. Validation focuses the first
invalid field; request progress/outcomes are announced and focused unless the
operator has moved outside the submitting form, so sibling typing is not
interrupted by a late response. Busy disables
only the submitting form and retains its Save action label. Initial loading and
failure/Retry use the shared states. Relay information remains read-only.

The Overview route form defaults to `example.com:443`, accepts a public
`host:port` or `[IPv6]:port`, and rejects URLs, userinfo, malformed names and
ports outside 1..=65535. Only tunnel-capable endpoints have a submit control;
others show the unavailable reason, including fetch-only endpoints. Disabled
or dead tunnel endpoints remain manually testable. The form retains its action
label while busy, renders an ok/latency or safe failure result, and explicitly
does not update routing health or traffic. Changing endpoint discards pending
tab requests/results; changing the log floor cancels the prior resource future
and hides stale results. Already-sent HTTP requests may still finish on the
server. Hidden tab panels retain their state, so a route test survives a tab
switch, but not endpoint navigation. There is no automatic refresh timer.

Remaining deviations from the target spec after M6:

- The API is plain JSON REST under `/api`, not Dioxus server functions; the
  UI uses `gloo-net` (see `docs/specs/API-SPEC.md` section 4).
- Export uses a read-only textarea; import accepts pasted TOML, not a file picker.
- The Deploy relay dialog asks the provider first: Cloudflare (tunnel or fetch
  relay) or Vercel (fetch only). Both are shipped with the manual endpoint
  dialog.
- Bulk selection and sort controls are not in the UI (the server endpoints
  exist); filters are search plus enabled.
- The shipped CSS has one 600px breakpoint, horizontally scrollable tables
  and the 44px tap targets described below; the sticky name column is not
  shipped. The exact 960/640px layouts and full-screen dialog sheets remain
  unimplemented; the responsive section below distinguishes targets from source.

## Principles inherited from DESIGN.md

proxy-pool is an operator console, not a marketing site and not a dashboard
toy. It is a daemon left running on a machine, watching traffic move through
relays the operator deployed. Tables are the product.

- Audience: one owner/operator on Linux, usually on a laptop or a small
  server.
- Jobs, in order: see whether traffic is flowing, see which endpoint is
  failing, deploy or register a relay, manage pools, edit credentials.
- ENERGY 1: the tool stays out of the way. No hero, no glow, no gradient.
- RHYTHM 1: every page shares one skeleton (title row, optional traffic card,
  table, dialogs). Predictability is the feature.
- MOTION 1: hover, focus and state transitions only. Nothing animates on its
  own; live counters update in place.
- Visual language inherited from magpie's proxy-pools page: compact type,
  card and table layouts, pill filters, status dots, one indigo accent, light
  and dark themes.

## Information architecture

The six pages come from docs/PLAN.md section 7. The app is a Dioxus web app
(client-side rendering per section 4.2) behind a login.

| Page | Primary job |
| --- | --- |
| Login | Establish the operator session. |
| Proxy pools (default) | See traffic and health, then manage endpoints and pools. |
| Endpoints detail | Inspect endpoint facts/traffic, test its tunnel and read process-wide logs. |
| Listeners and credentials | Control where the proxy listens and who may use it. |
| Bindings | Decide which pool each client or listener uses, in priority order. |
| Settings | Theme, log level, export/import, about/version. |

Navigation lists these pages persistently. The active page is marked with
`--accent-soft` plus a text label, never color alone.

## Pools page (reference page)

This page is the reference for every other page: title row with page actions,
traffic card, registry table, dialogs.

### Traffic card

M6 Task 14 consumes `Overview.routes` directly, not legacy endpoint totals.

- Rows: overall, pool subtotals, direct, endpoints and retained removed
  endpoints in API order. Labels and IDs are both visible; removed endpoints
  carry a Removed badge. Keys use route kind and ID, stable across renames
  and endpoint removal, not labels or array positions.
- Columns: route, upload, download, attempts, known uploads/attempts,
  complete downloads/attempts, send failures, cancelled and download errors.
  Coverage is a count ratio, including `0/0`, never an invented percentage.
- Byte values use binary units through EiB, truncated to one decimal without
  overflow. Durations retain subsecond milliseconds and otherwise truncate
  to whole seconds, with days/hours/minutes as needed. Native title attributes
  expose exact bytes or milliseconds; the note states the truncation.
- Totals are since start and reset on restart. Health tests are not counted
  (PLAN 6.1.3).
- Refresh traffic reads `/api/overview` once. Refresh connections reads
  `/api/connections` once. Each retains its action label plus a loading word
  and is disabled until its own request settles. Failures use the shared
  error block with the failing API path and Retry. During refresh the prior
  successful snapshot remains visible alongside the shared loading block.
- No timer: both snapshots reload on load, manual refresh/retry and after
  save, delete, deploy or manual endpoint/pool test actions.

### Connections table

- The independent `/api/connections` resource renders client, listener,
  target, pool ID, endpoint ID, up, down and duration. The client cell also
  shows stable connection ID and dispatch state. Null route IDs say
  "Not selected", never imply direct routing while still connecting.
- Empty: "No active connections." Loading and errors use the shared state
  blocks. A traffic failure never hides connections, or vice versa.
- Both observability views use native tables with column and row headers,
  and focusable, named horizontal scroll regions. Overflow is contained to
  each table at narrow widths, not the page. Long identities wrap.

### Registry table

- Columns (PLAN 6.2.1): name, kind, endpoint, status, health, usage, actions.
- Row detail (PLAN 6.2.2): endpoint line truncated with a title tooltip,
  health badge, latency, attempts, success rate, in-flight.
- Filters and sort (PLAN 6.2.3): the server supports `q`, kind, enabled,
  health, sort and order. The M5 UI ships the enabled segmented pills and the
  search input; kind, health and sort controls are not in the UI.
- Actions (PLAN 6.2.4): the M5 UI offers test, edit and delete per row. The
  enable/disable and bulk enable/disable/test actions exist only in the server
  API (`POST /api/endpoints/bulk`), not in the UI.
- Delete is refused while a pool member or binding uses the endpoint, and the
  dialog states the reason (PLAN 6.9.1). Deleting a pool is refused while a
  binding uses it (PLAN 6.9.2).
- Empty state: "No pools yet. Deploy a relay or add an endpoint." with the
  Deploy relay and Add endpoint actions (DESIGN.md states, PLAN 6.2.5).

### Add menu

Our version of the magpie menu (PLAN 6.3.2): Cloudflare, Vercel, Existing,
Pool group, Manual endpoint. A saved-proxy entry does not exist here because
the listener is the local proxy.

M5 shipped Vercel deploy; M6.5 adds Cloudflare deploy (tunnel and fetch relay),
with manual endpoint create/edit, pool create/edit and binding edit unchanged.

### Dialogs

- Deploy Cloudflare (PLAN 6.4): account ID, Worker name, relay type (tunnel or
  fetch), fetch-only approved origins, optional endpoint name and API token. The
  token is used once and never stored; the result names the endpoint id, name,
  URL and whether it was updated.
- Deploy Vercel (PLAN 6.5): project name, approved origins and access token.
  The token is used once and never stored, an existing project is reused, and
  the resulting row carries the fetch-only badge. The dialog renders a
  deploy result with the endpoint id, name, URL and whether it was updated.
- Add existing relay or manual endpoint (PLAN 6.6): endpoint (HTTPS URL),
  relay type, allowed origins, token or user/pass. Validation: HTTPS, no
  credentials, query or fragment, public DNS hostname, token of at least 32
  characters or user plus pass.
- Edit endpoint or pool (PLAN 6.7): endpoint fields are name, endpoint,
  origins, token, user/pass, health interval, timeout, max retries, max
  concurrent, enabled. Pool fields are name, strategy, sticky window, members
  (add existing, enabled, weight), enabled. Secrets are write-only: the field
  shows "saved; blank keeps it".
- Test (PLAN 6.8): endpoint health is an authenticated HEAD expecting 204,
  with latency and error text. A pool test is a bounded fan-out over enabled
  members with a per-member outcome. The route test (a tunnel through the
  selected endpoint to a target host/port) ships in M6 Task 15. It opens and
  closes the tunnel only, not an HTTPS request, and never writes routing health.

## Component inventory

| Component | Use and states |
| --- | --- |
| Table | Registry, pools, bindings, members, traffic routes and active connections. Hover `--pill`, selected `--accent-soft`, 36px minimum row height. |
| Traffic card | Route table, snapshot time, Refresh traffic and independent shared loading/error states (M6 Task 14). |
| Status dot with text label | Health: Unknown, Healthy, Dead. Always a dot plus a word or adjacent count, never color alone. |
| Pill filters | Segmented enabled filter plus a search input (M5). The selected pill uses `--accent-soft` and stays readable in both themes. |
| Dialog | Deploy, add, edit, test, delete. 10px radius, shadow only here (elevation is meaningful only for overlays). |
| Form field with inline error | 11px label above the field, full-width input, `--red` error text below, tied to the field. |
| Badge | Fetch only (Vercel), plus soft badges for kind and status. |
| Empty state | One sentence saying what is missing plus the action that fixes it. |
| Loading state | Skeleton rows matching the final column widths, never a spinner-only blank. |
| Error state | The message, a retry button, and the endpoint or file it concerns. |

## Interaction patterns

- Navigation: one persistent page list; the browser back button and deep links work because routes are real URLs under `dioxus-router`.
- Dialogs: Escape closes non-destructive dialogs. A destructive confirmation can be cancelled with Escape or Cancel, but never runs from a backdrop click.
- Destructive confirmations state the consequence and repeat the verb on the confirm button: "Delete pool `default`? Bindings that use it stop routing." with buttons Cancel and Delete pool. Never OK/Yes.
- Busy actions keep their label and add a busy word ("Testing..."), stay disabled until the request settles, and report the outcome in place.
- Keyboard flow: Tab follows reading order; filters, table row actions and dialog controls are all real focusable elements. Bulk selection (the tri-state header checkbox) is not shipped in M5; the server bulk endpoint exists.
- Focus management: opening a dialog moves focus into it, Tab and Shift+Tab are trapped, and closing returns focus to the trigger. A failed submit shows inline errors tied to their fields. Focus-on-route-change is not implemented.
- Errors use the alert role. Traffic and connections update on load, explicit refresh/retry and after page actions, not on a tick.

## Accessibility

- WCAG AA contrast and complete keyboard operation are design requirements.
  Both themes ship. Tasks 14-16 retain sampled computed contrast, native-control,
  keyboard/focus and reflow assertions for the changed surfaces in local Chromium.
  This is not a whole-product WCAG or cross-browser certification; screen-reader
  sessions, Firefox/WebKit, physical devices and native browser zoom were unrun.
- Endpoint Overview/Traffic/Logs tabs use roving tabindex, wrapping left/right
  arrows and Home/End selection. Recorded keyboard checks are scoped to the
  controls/checklists in `docs/verification.md`, not every M5 control.
- Focus ring: 2px `--accent` with 1px offset, never removed.
- `prefers-reduced-motion` is respected for every transition.
- Status is never carried by color alone: dots have text labels or adjacent counts.
- Dialogs use `role="dialog"`, `aria-modal="true"` and an `aria-label` from the dialog title. Form errors are tied to their field by `aria-describedby` (`{html_for}-error`).

## Copy rules

- Verb-first buttons naming the effect: "Deploy relay", "Add endpoint", "Test pool", "Delete pool" (DESIGN.md).
- Confirmations state the consequence, as above.
- No marketing words and no em dashes. Errors say what failed and what to do next.
- Status words are plain: Unknown, Healthy, Dead, Fetch only, Enabled, Disabled.
- Empty states name the missing thing and the fix, for example "No bindings yet. Bind a pool to a listener."

## Responsive behavior

The operator may use a laptop, so the layout must survive narrow widths without hiding data.
The following three width-specific rules are target layouts, not implemented
breakpoints; shipped CSS still has one 600px breakpoint and contained table
scrolling. M6 Chromium width sweeps do not establish these exact target layouts.

- 960px and wider: full table, all columns, dialogs at most 560px wide.
- Below 960px: the registry table keeps its columns and becomes a horizontally scrollable region with a sticky name column and a visible scrollbar. Row detail expands below the row instead of beside it. This is a table-first product, so it does not become a card list.
- Below 640px: filters and traffic headers wrap, observability table columns stay in their own scroll regions, page actions move under the title, and dialogs become full-screen sheets with a close button.
- Dialogs scroll internally; the page behind does not scroll while a dialog is open.
- Tap targets are at least 44 by 44 CSS pixels.
- M6 observability tables retain every column inside keyboard-focusable
  scroll regions at all widths, with a shrinkable page grid to prevent
  min-content table widths from causing page overflow.

## Non-goals

From DESIGN.md: no gradient hero, no glassmorphism, no glow, no bento grid, no decorative icons, no fake stats, no testimonials. No marketing pages. No timer-driven traffic refresh (PLAN 6.1.4 specifies a Refresh button). If a section does not hold real operator data, it does not exist.

## UI states by page

| Page | Empty | Loading | Error | Disabled |
| --- | --- | --- | --- | --- |
| Login | n/a | Submit busy | "Sign in failed. Check the username and password." | Submit disabled until both fields are filled |
| Proxy pools | "No pools yet. Deploy a relay or add an endpoint." | Skeleton traffic rows and table rows | Message, Retry, and the failing endpoint | Fetch-only rows marked; actions disabled while a test runs |
| Endpoints detail | No traffic, no logs at the selected floor, or no route result yet | Skeleton cards per tab; disabled busy actions | Tab-scoped message and Retry; route failures can be retried with Test route | Non-tunnel route test shows its unavailable reason; disabled/dead tunnel endpoints can be tested |
| Listeners and credentials | n/a, the summary is a singleton | Skeleton block; per-form Saving status | Safe message and Retry; labelled validation errors | Only the submitting form is disabled; saved edits wait for restart |
| Bindings | "No bindings yet. Bind a pool to a listener." | Skeleton table | Message and Retry | Legacy fallback disabled when no fallback pool is bound |
| Settings | n/a | Skeleton block | Message and Retry | Import disabled while the pasted TOML is empty or an import is running |

## Assumptions for M5

- Breakpoints (960px, 640px), the 44px touch target and the sticky name column are spec decisions, not values from DESIGN.md or docs/PLAN.md.
- The M5 routes are `/login`, `/`, `/endpoints/:id`, `/listeners`, `/bindings` and `/settings` (`crates/ui/src/app.rs`); the page names above follow docs/PLAN.md section 7.
