# Rust workspace guidance

Read the canonical [AGENTS.md](../../AGENTS.md), the
[migration gates](../docs/RUST_MIGRATION.md), and
[Rust standards](../docs/RUST_STANDARDS.md). This file supplements those
instructions; it does not change the security or publication policy.

Run from this workspace with build, SDK, cache and evidence directories outside
`src/`. Keep the compiler at the `rust-toolchain.toml` pin, 1.94.1. Formatting uses
the separate dated pin in `rustfmt-toolchain.toml`:

```sh
cargo +nightly-2026-04-16 fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo test --locked --doc --workspace
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps
uv run --locked --all-packages ruff check py
uv run --locked --all-packages ruff format --check py
uv run --locked --all-packages pyright
uv run --locked --all-packages pytest -q -ra py
```

Run focused package tests before the full gates. A native prerequisite failure
cannot become a passing test through an early return. The integration owner
applies the initial whole-workspace formatting in its own mechanical commit after
the concurrent semantic slices merge; do not reformat another contributor's work.
