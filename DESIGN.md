# DESIGN.md: proxy-pool web UI direction

This is the design direction the antislop filter applies on top of. The UI
milestone (M5) must read this file first, then the antislop skill, and pass
the Delivery Gate before it ships.

## Identity

proxy-pool is an operator console: a daemon you leave running on a machine,
watching traffic move through relays you deployed. The UI is not a marketing
site and not a dashboard toy. It is a dense, quiet control surface where the
tables are the product: pools, endpoints, traffic, active connections.

The visual language is inherited from magpie's proxy-pools page (the user's
explicit reference): compact type, card and table layouts, pill filters,
status dots, one indigo accent, light and dark themes.

One-line reason for every major choice is recorded in this file (antislop
R-31).

## Audience and jobs

- Owner/operator on Linux, usually one person, often on a laptop or a small
  server, checking health, deploying a relay, rotating credentials.
- Jobs, in order: see whether traffic is flowing, see which endpoint is
  failing, deploy or register a relay, manage pools, edit credentials.

## Dials

Dial: ENERGY 1 / RHYTHM 1 / MOTION 1.

- ENERGY 1: the tool stays out of the way. No hero, no glow, no gradient.
- RHYTHM 1: pages share one skeleton (title row, optional traffic card,
  table, dialogs). Predictability is the feature for an operator tool.
- MOTION 1: hover, focus and state transitions only. Nothing animates on
  its own; live counters update in place.

## Palette

Light (default) and dark, both shipped and both verified (antislop R-34).
Tokens are the same names magpie uses, so a pool page can be ported mentally.

| Token | Light | Dark | Use |
| --- | --- | --- | --- |
| `--bg` | `#f4f4f6` | `#1a1a1e` | page background |
| `--card` | `#ffffff` | `#232327` | cards, table rows, dialogs |
| `--pill` | `#f1f1f4` | `#2d2d33` | filters, segmented controls |
| `--line` | `#e3e3e8` | `#333339` | borders, separators |
| `--fg` | `#1c1c21` | `#ededf1` | primary text |
| `--muted` | `#85858d` | `#9c9ca6` | secondary text |
| `--accent` | `#4f46e5` | `#a5b4fc` | primary action, selection, focus ring |
| `--accent-soft` | `#eeedfd` | `#2b2c47` | selected rows, soft badges |
| `--green` | `#189a58` | `#6fd99b` | healthy |
| `--amber` | `#b45309` | `#f2b544` | degraded, fetch-only warning |
| `--red` | `#d64545` | `#f28b82` | dead, error |

Rules: two neutrals plus one accent, plus status colors used only for status
(antislop R-29). Status is never carried by color alone: every dot has a text
label or an adjacent count.

Derived tokens (M5, reconciled from `crates/ui/src/theme.css`). The raw
palette above does not meet WCAG AA for small text in every theme, so four
derived tokens carry text and boundaries while the raw status colors stay
non-text only:

| Token | Light | Dark | Use |
| --- | --- | --- | --- |
| `--muted-text` | `#63636b` | `#9c9ca6` | secondary text (5.95:1 light, 5.76:1 dark on `--card`) |
| `--red-text` | `#b42323` | `#f28b82` | error text (6.55:1 light on `--card`) |
| `--control-line` | `#85858d` | `#9c9ca6` | input and button boundaries (3.66:1 light, 5.76:1 dark: WCAG 1.4.11 non-text) |
| `--on-accent` | `#ffffff` | `#1a1a1e` | text on an accent fill (6.29:1 light, 8.70:1 dark) |

`--green` (3.62:1 on `--card` in light), `--amber`, and the raw `--red` and
`--muted` are non-text only: status dots, borders and soft fills, each paired
with a text label. Text uses `--fg`, `--muted-text`, `--red-text` or
`--accent` (6.29:1 light, 7.85:1 dark on `--card`).

## Typography

- UI text: system stack `-apple-system, "Segoe UI", system-ui, sans-serif`,
  12px base, 11px for table meta, 13px for section titles, 16px for the page
  title. Compact, like magpie.
- Numbers and addresses (byte counts, ports, URLs, latency): `ui-monospace,
  "SF Mono", Menlo, Consolas, monospace`, tabular where available. The only
  monospace use, and it has a reason: columns of numbers must align.
- No display face. No uppercase tracking labels except column headers, which
  are 11px and `letter-spacing: .02em` because a table header is a label, not
  a headline.

## Layout language

- Page skeleton: title row (h1 + actions), optional traffic card, content
  table, dialogs. Same skeleton on every page.
- Cards: 1px `--line` border, 8px radius, no shadow except dialogs (elevation
  is meaningful only for overlays, antislop R-12).
- Table rows: 36px min height, hover `--pill`, selected `--accent-soft`.
- Radius scale: 6px controls, 8px cards, 10px dialogs, 999px only for status
  pills.
- Forms in dialogs: label above field, 11px label, field full width, inline
  error text in `--red` under the field.
- Filters: segmented pills plus a search input, matching magpie's pool page.

## States (antislop R-27)

Every data view ships, and the plan's tests cover:

- Empty: one sentence saying what is missing plus the action that fixes it
  ("No pools yet. Deploy a relay or add an endpoint.").
- Loading: skeleton rows matching the final column widths, no spinner-only
  blank.
- Error: the message, a retry button, and the endpoint or file it concerns.
- Disabled and fetch-only endpoints: visibly marked, never hidden.

## Copy rules

- Verb-first buttons naming the effect: "Deploy relay", "Add endpoint",
  "Test pool", "Delete pool".
- Confirmations state the consequence: "Delete pool `default`? Bindings that use it stop routing."
- No marketing words. No em dashes. Errors say what failed and what to do next.

## Accessibility

- WCAG AA contrast in both themes (antislop R-25), checked with the
  antislop-human contrast checker. The M5 ratios are recorded in
  `crates/ui/src/theme.css` and `docs/verification.md`.
- Keyboard complete: tables, dialogs (Escape closes), menus (antislop R-32).
- Focus ring: 2px `--accent` with 1px offset, never removed.
- `prefers-reduced-motion` respected for every transition.

## What this UI is not

No gradient hero, no glassmorphism, no glow, no bento grid, no decorative
icons, no fake stats, no testimonials. If a section does not hold real
operator data, it does not exist (antislop R-05, R-17, R-18, R-36).
