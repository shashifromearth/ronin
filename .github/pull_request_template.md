## What and why

<!-- One or two sentences: what this changes and the problem it solves. Link the issue: Fixes #… -->

## How it was tested

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets --locked -- -D warnings`
- [ ] `cargo test --workspace --locked`
- [ ] Desktop (if changed): `cargo clippy --all-targets -- -D warnings` and `cargo test` in `desktop/`

## Checklist

- [ ] Tests added or updated for the changed behaviour
- [ ] README or `docs/` updated
- [ ] No guarantee in SAFETY.md weakened (drafts only, human approval, no force-push, budgets)
