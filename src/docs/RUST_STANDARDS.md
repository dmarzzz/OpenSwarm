# Rust development standards

These standards adapt selected practices from Reth at
`44958846936ed9ff4748ecfc1ac6d68af9e88af4` to OpenSwarm's trust boundaries and
size. [Attribution and license](../third_party/reth/PROVENANCE.md) identify the
source material. They supplement the canonical [AGENTS.md](../../AGENTS.md) and
[migration gates](RUST_MIGRATION.md). Adopting conventions does not establish
Reth's maturity or satisfy OpenSwarm's security gates.

The formatter configuration, pin and small baseline lint set are defined here.
The first whole-workspace reformat is a separate mechanical change after the
concurrent import slices merge. Architectural changes listed below remain work
for their named milestones; this document does not mark them implemented.

## Toolchains and command environment

Run Rust commands from `src/rust/`. `rust-toolchain.toml` keeps the production
compiler at **1.94.1**. `rustfmt-toolchain.toml` separately pins
**nightly-2026-04-16**, verified as rustfmt 1.9.0-nightly at Rust commit
`e8e4541ff19649d95afab52fdde2c2eaa6829965`. The nightly is a formatting tool only.
Do not build releases with it or replace either pin with a mutable channel.

Reth uses some nightly-only formatting options. OpenSwarm adopts 100-column
formatting, imports grouped by crate, wrapped comments, field-init shorthand and
formatted documentation examples. Formatter style edition 2021 is intentional;
the Rust language edition remains 2024. Run:

```sh
rustup toolchain install nightly-2026-04-16 --profile minimal --component rustfmt
cargo +nightly-2026-04-16 fmt --all -- --check
```

The formatter pin file is metadata for the check wrapper; Cargo does not discover
it automatically. The wrapper must read `toolchain.channel` and pass that exact
toolchain to `cargo +<channel> fmt`. Use `--check` during review. The integration
owner runs formatting without `--check` only for the separate formatting commit.

The check environment must explicitly assign absolute paths outside `src/` for
`CARGO_TARGET_DIR`, `UV_PROJECT_ENVIRONMENT`, `UV_CACHE_DIR`, `RUFF_CACHE_DIR`,
pytest's `cache_dir`, and native/E2E evidence. Set
`PYTHONDONTWRITEBYTECODE=1` and point `OPENSWARM_PYTHON` to the isolated SDK
interpreter. Give concurrent contributors distinct Cargo target directories;
release candidates use revision-specific outputs with recorded binary hashes.
Use `.build/`, `.venv-rust-sdk/` and `.runs/rust-migration/` under the repository
root. Do not put generated state inside the source workspace. Run legacy Python
checks in its own environment, without the SDK's `UV_PROJECT_ENVIRONMENT`.

The M0 checks owner maintains the Smithers wrapper and CI integration. Its gate
bodies include:

```sh
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo test --locked --doc --workspace
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps
uv run --locked --all-packages ruff check py
uv run --locked --all-packages ruff format --check py
uv run --locked --all-packages pyright
uv run --locked --all-packages pytest -q -ra py
```

When nextest runs the unit/integration suite, retain the separate doctest gate;
nextest does not execute doctests. Gate receipts record the actual tool versions,
source digest, commands and outcomes. A command being documented is not proof
that its CI or native acceptance job has run.

## Code organization and documentation

- Follow the surrounding module's grouping and keep changes focused. Put the
  primary type before supporting types and private helpers; place constructors
  early in an implementation. Preserve meaningful existing ordering.
- Put module documentation at the top of its file with `//!`. Put item `///`
  comments before attributes such as `derive`, `cfg` and `inline`.
- Keep imports at module scope unless conditional compilation requires otherwise.
  Group `use` items together and separate public reexports. Declare a local module
  before reexporting it. Keep test-only imports inside the test module; group
  conditional imports by their full conditions after unconditional imports.
- Prefer a single `let ... else` for an early exit and an `if let` chain for
  related guards. Use map entry APIs instead of repeated lookups. Let the compiler
  infer types when the result stays clear. Do not obscure fallible operations to
  satisfy a stylistic preference.
- Explain non-obvious invariants and unsafe preconditions where the code needs
  them. Write complete comments, preserve LF/newline conventions and use rustdoc
  links for public concepts. Public APIs document bounds, failure and cancellation
  behavior; examples must compile or explain why they cannot run.
- Keep behavior/API documentation current. M6 owns generated CLI help references;
  once generated, regenerate them from the binary rather than editing output.

## Lints and unsafe code

Workspace members inherit the lint configuration. The initial enforced set keeps
`unsafe_code = "deny"`, adds `unsafe_op_in_unsafe_fn = "deny"` and
`unused_must_use = "deny"`, denies broken rustdoc links, and enables selected
Clippy checks for debug macros and erroneous path/buffer operations. Clippy runs
with warnings denied. Discarding a result explicitly is not permission to ignore
durability, accounting, authorization or cleanup failures.

Unsafe operations belong only in reviewed syscall/FFI modules with narrow safe
interfaces. Each block documents why pointers, lifetimes, ownership and syscall
preconditions hold; every result is handled. Do not expand a module's unsafe
allowance to silence a warning. Unsupported platforms fail closed where their
security primitives are required.

Add public documentation, restricted visibility, redacted Debug implementations
and further Clippy checks in bounded slices. Do not enable a broad lint group
then suppress the imported tree. A lint exception needs a local reason and owner.
Do not derive Debug on secrets, credentials or sensitive payloads; the existing
gateway secret's redaction is a contract to preserve.

## Crate and runtime boundaries

The intended direction is protocol/types to deterministic engine, then adapters
and services, then CLI composition. Keep CLI argument types out of lower-level
interfaces. Pure engine logic owns neither clocks nor I/O; the sequencer supplies
ordered inputs and time. Do not create Reth-sized crate hierarchies or generic
frameworks without an actual boundary or consumer.

Use typed error variants at library trust boundaries so callers can distinguish
refusal, incomplete evidence, unknown outcome and cleanup failure without parsing
strings. Preserve source errors and safe context. `anyhow` remains appropriate
at executable composition boundaries; converting an error into a string must not
lose a decision the caller needs to make safely.

Every asynchronous operation has an owner, bound and shutdown path. Retain task
handles; observe failures and cancellation. Keep blocking filesystem and process
work off async executor threads. Use bounded queues and admission limits. With
release `panic = "abort"`, independent host supervision must still reclaim owned
guest/service resources after a child aborts; catching task panics cannot provide
that guarantee.

Filesystem helpers retain operation, path and source context, while enforcing
the record/helper boundary's regular-file, no-follow, ownership, size and
durability requirements. A general `std::fs` wrapper does not prove safe handling
of untrusted paths. Never log credentials or return private host details to a
guest through an error.

## Tests and performance

Test public behavior and invariants. Reuse existing unit/integration/E2E helpers
and extend those helpers when a real need appears. Use unique owned directories
and short socket paths. Wait on observable conditions with deadlines and assert
typed or exact errors. Snapshots may redact only genuinely variable fields.

Use property tests for replay/accounting invariants and bounded fuzzing for
parsers, frames and serialization. Retain failing seeds and minimized regressions.
Test tools belong in development dependencies or explicit test features, not the
production dependency graph. A source-text assertion is not a substitute for a
compiler check, runtime test or kernel observation.

Keep the first failing result. A retry is another retained attempt, not grounds
to erase a flaky security result. Missing prerequisites are explicitly skipped or
failed; a mandatory native gate fails if no workload assertions ran. Real guest
tests remain distinct from process rehearsals and fake provider contracts.

Measure hot paths before optimizing them. Reuse buffers and borrow when useful,
but preserve bounds, ordering, durability and cancellation semantics. Report
sample counts and latency/throughput/resource measurements under matched
conditions. Formatting and compiler language choice are not performance evidence.

## Dependencies and release checks

Declare shared dependencies centrally, preserve lockfiles and use locked
resolution. Narrow per-crate features when supported by tests. Inspect dependency
graphs for unused libraries, unexpected sources and test-only dependencies in
production builds. Add feature-propagation checks when optional features exist;
do not import Reth's Ethereum feature matrix or its dependency exceptions.

Keep `publish = false` and the MIT licence. Record any advisory exception with its exact scope, reason, owner and
expiry. Pin advisory input revisions, CI actions and check-tool versions. Do not
adopt Reth's mutable CI toolchains, automatic retries or public publishing jobs.

M6/M7 own clean installed-binary/SDK checks and reproducible release artifacts:
fixed inputs, path/timestamp normalization, hashes from independent clean builds,
SBOM/provenance and actual canonical revision identity. Do not replace real
revision fields with synthetic cache identities in acceptance receipts.

## Remaining implementation ownership

| Milestone owner | Required work, still pending |
| --- | --- |
| M0 checks contributor (C4), integrated by Codex | Read the formatter pin; wire formatting, Clippy, rustdoc and separate doctest receipts; run the initial mechanical format after semantic lanes merge. |
| M1 recording/replay contributor | Typed replay/record errors and shared bounded durable-file operations; strict malformed-record and publication-failure tests. |
| M2 gateway/accounting contributor | Typed ledger/unknown-outcome errors, durable reservations and settlement invariants; no ignored accounting writes. |
| M3 lifecycle/guest contributor | Typed lifecycle refusals, owned bounded tasks, safe syscall interfaces and independent cleanup after process failure. |
| M4 world/compatibility contributor | The process adapter is extracted into `openswarm-world-transport`; preserve the [engine dependency boundary](RUST_ENGINE_BOUNDARY.md) and golden replay while completing world compatibility and guest isolation. |
| M6/M7 integration and independent reviewers | Public documentation/feature gates, installed compatibility, reproducibility, and the source-pinned native acceptance campaign. |

Codex assigns concrete contributors and reviews integration; trust-boundary code
requires a reviewer other than its author. Completion belongs in the migration
ledger and retained test evidence, not in a standards checklist alone.
