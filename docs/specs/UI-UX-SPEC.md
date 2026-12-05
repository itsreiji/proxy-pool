# UI/UX specification

Status: Implemented M5 (`crates/ui` Dioxus web app, `crates/server` axum API),
with the deviations recorded below. It is grounded in DESIGN.md and
docs/PLAN.md (sections 4.2, 6 and 7).

M5 delivered with these deviations from the target spec:

- The API is plain JSON REST under `/api`, not Dioxus server functions; the
  UI uses `gloo-net` (see `docs/specs/API-SPEC.md` section 4).
- The listeners and credentials page is read-only: listener state,
  credential presence and TLS presence (not file paths) are shown as text,
  with a "changes apply after restart" note. Editing and rotation are M6.
- Connections, logs and the endpoint detail logs tab are deferred to M6;
  endpoint detail has overview and traffic tabs only.
- Export and import use a read-only textarea, not a file picker.
- The Cloudflare deploy dialog is deferred until a Cloudflare deploy client
  exists; the Vercel deploy dialog and manual endpoint dialog are shipped.
- The traffic card is the reduced card: overall totals plus per-endpoint
  attempts, successes, failures, in-flight and latency. It has no per-route
  or byte columns, no removed-endpoint rows and no dedicated Refresh control
  (it refreshes after a mutation and through the error Retry). The busy and
  error states are the shared loading and error blocks.
- Bulk selection and sort controls are not in the UI (the server endpoints
  exist); filters are search plus enabled.
- The end-to-end route test is deferred to M6.
- The shipped CSS has one 600px breakpoint, horizontally scrollable tables
  and the 44px tap targets described below; the sticky name column is not
  shipped.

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
| Endpoints detail | Inspect one endpoint: overview and traffic (logs are M6). |
| Listeners and credentials | Control where the proxy listens and who may use it. |
| Bindings | Decide which pool each client or listener uses, in priority order. |
| Settings | Theme, log level, export/import, about/version. |

Navigation lists these pages persistently. The active page is marked with
`--accent-soft` plus a text label, never color alone.

## Pools page (reference page)

This page is the reference for every other page: title row with page actions,
traffic card, registry table, dialogs.

### Traffic card

M5 ships the reduced card; PLAN 6.1.1, 6.1.2 and 6.1.4 are M6.

- Rows: overall totals plus one line per endpoint (M5). Pool subtotal,
  direct and removed endpoints by id are M6.
- Columns: attempts, successes, failures, in-flight and mean latency (M5).
  The byte and upload/download columns are M6 and are never invented.
- Totals are since start and reset on restart. Health tests are not counted
  (PLAN 6.1.3).
- There is no timer and no dedicated Refresh button in M5: the card reloads
  after a mutation, and a failed load shows the error with Retry
  (PLAN 6.1.4 is partially met).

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

M5 ships Vercel deploy, manual endpoint create/edit, pool create/edit and
binding edit. The Cloudflare tile is deferred with the rest of its dialog
until a Cloudflare deploy client exists.

### Dialogs

- Deploy Cloudflare (PLAN 6.4): deferred to M6; no Cloudflare deploy client
  exists. The dialog is not rendered, so there is no dead control.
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
  selected endpoint to a known HTTPS target) is deferred to M6; M5 renders no
  control for it.

## Component inventory

| Component | Use and states |
| --- | --- |
| Table | Registry, pools, bindings, members and traffic endpoints. Hover `--pill`, selected `--accent-soft`, 36px minimum row height. Active connections are M6. |
| Traffic card | Metrics grid with a header, snapshot time and the shared loading and error states. No Refresh action in M5. |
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
- Errors use the alert role. The traffic counters update on load and after a mutation, not on a tick.

## Accessibility

- WCAG AA contrast in both themes, verified with the antislop-human contrast checker. Both themes ship.
- Keyboard complete: every control, table action, menu and dialog is reachable and operable.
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

- 960px and wider: full table, all columns, dialogs at most 560px wide.
- Below 960px: the registry table keeps its columns and becomes a horizontally scrollable region with a sticky name column and a visible scrollbar. Row detail expands below the row instead of beside it. This is a table-first product, so it does not become a card list.
- Below 640px: filters wrap to multiple lines, the traffic card stacks its columns, page actions move under the title, and dialogs become full-screen sheets with a close button.
- Dialogs scroll internally; the page behind does not scroll while a dialog is open.
- Tap targets are at least 44 by 44 CSS pixels.

## Non-goals

From DESIGN.md: no gradient hero, no glassmorphism, no glow, no bento grid, no decorative icons, no fake stats, no testimonials. No marketing pages. No timer-driven traffic refresh (PLAN 6.1.4 specifies a Refresh button). If a section does not hold real operator data, it does not exist.

## UI states by page

| Page | Empty | Loading | Error | Disabled |
| --- | --- | --- | --- | --- |
| Login | n/a | Submit busy | "Sign in failed. Check the username and password." | Submit disabled until both fields are filled |
| Proxy pools | "No pools yet. Deploy a relay or add an endpoint." | Skeleton traffic rows and table rows | Message, Retry, and the failing endpoint | Fetch-only rows marked; actions disabled while a test runs |
| Endpoints detail | "No traffic recorded yet." | Skeleton cards per tab | Tab-scoped message and Retry | The route test is M6 and has no control |
| Listeners and credentials | n/a, the summary is a singleton | Skeleton block | Message and Retry | Read-only: listener state, credential presence and TLS presence as text |
| Bindings | "No bindings yet. Bind a pool to a listener." | Skeleton table | Message and Retry | Legacy fallback disabled when no fallback pool is bound |
| Settings | n/a | Skeleton block | Message and Retry | Import disabled while the pasted TOML is empty or an import is running |

## Assumptions for M5

- Breakpoints (960px, 640px), the 44px touch target and the sticky name column are spec decisions, not values from DESIGN.md or docs/PLAN.md.
- The M5 routes are `/login`, `/`, `/endpoints/:id`, `/listeners`, `/bindings` and `/settings` (`crates/ui/src/app.rs`); the page names above follow docs/PLAN.md section 7.
