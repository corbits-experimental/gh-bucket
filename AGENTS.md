# AGENTS.md

## Mission
`gh-bucket` folds parallel Git branches and GitHub pull requests into one in-memory tree with portable `gb1_` tokens.

## Boundaries
- Keep the strict three-crate DAG: `bucket-core` (pure Sans-I/O, WASM-safe) -> `git-bucket` (pure Git CLI, zero `gh` calls) -> `gh-bucket` (thin GitHub CLI extension).
- Never mutate the user working tree during fold, inspect, or check operations.

## Rules
- Follow workspace lints: forbid `unsafe`, deny `unwrap`, `expect`, `panic`, `todo`, `unimplemented`, `dbg!`, and wildcard imports.
- Keep diffs small, direct, and free of dead code or personal paths.

## Verification
Run `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace` before handoff.
