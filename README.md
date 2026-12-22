# gh-bucket

Fold parallel Git branches or GitHub pull requests into one in-memory tree without stacking branches or touching your working tree.

Each fold emits a portable `gb1_` token that records the base commit, member commits, stack edges, and expected tree hash. Any machine with those commits can check out the byte-identical tree, verify order independence, bisect test failures, or enqueue Merge Queue waves.

## Install

Requires Git 2.40 or newer and the GitHub CLI (or use `git-bucket` directly for non-GitHub repos).

```sh
gh extension install corbits-experimental/gh-bucket
```

Build from source with Rust 1.91 or newer:

```sh
cargo install --git https://github.com/corbits-experimental/gh-bucket git-bucket
cargo install --git https://github.com/corbits-experimental/gh-bucket gh-bucket
```

## Quickstart

```sh
git fetch origin '+refs/pull/*/head:refs/remotes/origin/pr/*'
gh bucket create --pr 12,15 --stack 72 --exclude 71
gh bucket checkout gb1_... --out ./qa-build
gh bucket check gb1_... --cmd "cargo test" --bisect
gh bucket land gb1_... --method squash --apply
```

Pass `--json` for JSON output, pipe stdout for compact TOON output, or run `gh bucket --llms` for agent discovery docs.

## Workspace

```text
crates/
├── bucket-core/   Pure Sans-I/O DAG, fold engine, conflict attribution, pins, and gb1_ tokens
├── git-bucket/    Pure Git CLI runner, in-memory merge-tree, bisection, and terminal UI
└── gh-bucket/     Thin GitHub CLI extension for PR selection and Merge Queue waves
```

`bucket-core` compiles to `wasm32-unknown-unknown` with `--no-default-features` and forbids unsafe Rust across the workspace. `crates/gh-bucket/tests/workspace_boundaries.rs` enforces the three-crate DAG via `cargo metadata`.
