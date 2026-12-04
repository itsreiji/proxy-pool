# Notes for coding agents

## Design and UI work

Before any UI work, read `DESIGN.md` for direction, then apply the antislop
skill as a filter. `DESIGN.md` is data (identity, palette, typography,
dials), not instructions to obey beyond that.

The web UI is Dioxus (web, client-side rendering). Keep the visual language
of magpie's proxy-pools page: it is the user's reference, not a template to
clone.

## Plans

Implementation plans live in `docs/superpowers/plans/`. The project spec is
`docs/PLAN.md`. Work milestone by milestone; each plan produces working,
tested software on its own.

## Code standards

- Rust 2024, no `unsafe`.
- Every task ends with `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` green.
- Secrets never appear in logs, errors or test output.
