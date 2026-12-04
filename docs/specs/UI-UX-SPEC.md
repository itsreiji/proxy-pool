# UI/UX specification

Status: Planned (M5). No UI code exists in the repository today: there is no
`crates/ui` or `crates/server` in the workspace, and Dioxus is not a
dependency. This document specifies the operator console for the M5
implementation. It is grounded in DESIGN.md and docs/PLAN.md (sections 4.2, 6
and 7).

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
| Endpoints detail | Inspect one endpoint: overview, traffic, logs. |
| Listeners and credentials | Control where the proxy listens and who may use it. |
| Bindings | Decide which pool each client or listener uses, in priority order. |
| Settings | Theme, log level, export/import, about/version. |

Navigation lists these pages persistently. The active page is marked with
`--accent-soft` plus a text label, never color alone.

## Pools page (reference page)

This page is the reference for every other page: title row with page actions,
traffic card, registry table, dialogs.

### Traffic card

- Rows (PLAN 6.1.1): overall, pool subtotal, direct (not through a pool),
  each endpoint, removed endpoints by id.
- Columns (PLAN 6.1.2): route, submitted upload, read download, attempts,
  known uploads/attempts, complete downloads/attempts, send failures,
  cancelled downloads, download errors.
- Totals are since start and reset on restart. Unknown-length bodies count as
  attempts without bytes. Health tests are not counted (PLAN 6.1.3).
- One Refresh button, no timer. The button shows a busy state while the
  request runs, and a failed refresh shows the error with a retry
  (PLAN 6.1.4).

### Registry table

- Columns (PLAN 6.2.1): name, kind, endpoint, status, health, usage, actions.
- Row detail (PLAN 6.2.2): endpoint line truncated with a title tooltip,
  health badge, latency, attempts, success rate, in-flight.
- Filters and sort (PLAN 6.2.3): `q`, kind, enabled, health, sort, order.
  Filters are segmented pills plus a search input.
- Actions (PLAN 6.2.4): test, edit, delete, enable/disable, and bulk
  enable/disable/test.
- Delete is refused while a pool member or binding uses the endpoint, and the
  dialog states the reason (PLAN 6.9.1). Deleting a pool is refused while a
  binding uses it (PLAN 6.9.2).
- Empty state: "No pools yet. Deploy a relay or add an endpoint." with the
  Deploy relay and Add endpoint actions (DESIGN.md states, PLAN 6.2.5).

### Add menu

Our version of the magpie menu (PLAN 6.3.2): Cloudflare, Vercel, Existing,
Pool group, Manual endpoint. A saved-proxy entry does not exist here because
the listener is the local proxy.

### Dialogs

- Deploy Cloudflare (PLAN 6.4): Account ID, API token (used once, never
  stored), Worker name. Hint: create the token under My Profile, API Tokens,
  Custom Token, Account, Workers Scripts, Edit. Callout: deploying creates a
  remote service that may incur charges, and the relay host handles request
  content. Optional relay username/password. On success: endpoint URL shown,
  pool created, health check run.
- Deploy Vercel (PLAN 6.5): access token and project name. The token is never
  stored, an existing project is reused, the env var is upserted, and SSO
  protection is disabled because a protected deployment answers 302. The
  dialog and the resulting row carry the fetch-only badge.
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
  members with a per-member outcome. A route test opens a tunnel through the
  selected endpoint to a known HTTPS target and reports the status.

## Component inventory

| Component | Use and states |
| --- | --- |
| Table | Registry, traffic, members, active connections. Hover `--pill`, selected `--accent-soft`, 36px minimum row height. |
| Traffic card | Metrics grid with a header, Refresh action, busy and error states. |
| Status dot with text label | Health: Unknown, Healthy, Dead. Always a dot plus a word or adjacent count, never color alone. |
| Pill filters | Segmented kind, enabled and health filters. The selected pill uses `--accent-soft` and stays readable in both themes. |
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
- Keyboard flow: Tab follows reading order; filters, table row actions and dialog controls are all real focusable elements. A focused table row opens with Enter and its action menu with Space. Bulk selection uses checkboxes with a tri-state header box.
- Focus management: opening a dialog focuses its first field; closing returns focus to the trigger; a route change focuses the page h1; a failed submit focuses the first invalid field. The dialog traps focus while open and is labelled by its title.
- Errors are announced through a polite live region. Traffic counters are polite too, but announced on Refresh, not on every tick.

## Accessibility

- WCAG AA contrast in both themes, verified with the antislop-human contrast checker. Both themes ship.
- Keyboard complete: every control, table action, menu and dialog is reachable and operable.
- Focus ring: 2px `--accent` with 1px offset, never removed.
- `prefers-reduced-motion` is respected for every transition.
- Status is never carried by color alone: dots have text labels or adjacent counts.
- Dialogs use `role="dialog"`, `aria-modal="true"` and `aria-labelledby`. Form errors use `aria-invalid` and `aria-describedby`.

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
| Endpoints detail | "No traffic recorded yet." | Skeleton cards per tab | Tab-scoped message and Retry | Route test disabled for fetch-only endpoints, with the reason |
| Listeners and credentials | n/a, defaults are shown | Skeleton form | "Config could not be loaded." and Retry | HTTPS toggle disabled until cert and key paths are set |
| Bindings | "No bindings yet. Bind a pool to a listener." | Skeleton table | Message and Retry | Legacy fallback disabled when no fallback pool is bound |
| Settings | n/a | Skeleton form | Message and Retry | Import disabled until a file is chosen |

## Assumptions for M5

- Breakpoints (960px, 640px), the 44px touch target and the sticky name column are spec decisions, not values from DESIGN.md or docs/PLAN.md.
- Exact route paths are decided with `dioxus-router` in M5; the page names above follow docs/PLAN.md section 7.
