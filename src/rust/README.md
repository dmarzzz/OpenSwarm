# Imported Rust workspace

This directory is the Rust implementation of OpenSwarm, imported from
the earlier Rust prototype (`openswarm-prototype`, not published) at the commit pinned in
[`src/docs/imports/claude.json`](../docs/imports/claude.json) (`146fd68fe3ccb7b07bfd5cb4513556a89a314616`; the
runtime is unchanged from `ab35aae`, the newer commit adds the handoff). That manifest records the donor tree, every
imported path and its SHA-256. The donor history is retained under `refs/imports/openswarm-prototype/146fd68`.
The donor's later T12 merge, `534b4011ea8812725d68bef15b02506d6726c935`, is retained as
`refs/imports/openswarm-prototype/534b4011`. Its reviewed hostile/benchmark delta was imported through the separate
[`claude-t12.json`](../docs/imports/claude-t12.json) manifest. The initial import pin remains unchanged.

It is the primary product of canonical OpenSwarm as a labelled development build. The front door is the
[root README](../../README.md); the plan, gates and coexistence rules are in
[`src/docs/RUST_MIGRATION.md`](../docs/RUST_MIGRATION.md). Current remaining work is in
[`ROADMAP.md`](../docs/ROADMAP.md).

## Reading the documents here

`CHANGELOG.md`, `CONTRIBUTING.md`, `SECURITY.md`, `CODE_OF_CONDUCT.md` and everything under `docs/` are donor
documents, kept as attributed reference. Where they claim a release candidate (`v0.1.0-rc.1`), an installer, published
binaries, GitHub workflows, an audit, or that a sandbox, probe or control proves isolation, those are the donor's
historical claims and are not authoritative for canonical OpenSwarm. A claim becomes authoritative only when the
corresponding gate in the migration roadmap passes and its evidence is recorded in the gate ledger.
Each file under `docs/`, and `CHANGELOG.md`, `CONTRIBUTING.md` and `SECURITY.md` here, carries a banner saying so.

Specifically:

- There are no releases, release workflows or an installer in this repository. Build from source (root README,
  Quickstart).
- The workspace version in `Cargo.toml` is `0.1.0-dev.0`, an explicit development version.
- `.github/`, `.smithers/` and the donor `AGENTS.md`/`CLAUDE.md` were not imported. Canonical
  [`AGENTS.md`](../../AGENTS.md) and the canonical Smithers graph apply.
- Security and reporting policy is the canonical root [`SECURITY.md`](../../SECURITY.md).

## Commands

Run from this directory with the toolchain in `rust-toolchain.toml`, `uv` and `just` (`just -l` lists recipes). These
are development commands. The canonical [Smithers graph](../docs/SMITHERS.md) also covers Rust/SDK checks,
builds, installed smoke and cross-runtime journeys; each result retains its own source and scope:

```sh
uv sync --locked
just check        # fmt, clippy -D warnings, nextest, ruff, pyright, pytest, typos, cargo-deny
just e2e          # journeys against the built binary
just run examples/market-8.toml
```

Keep `CARGO_TARGET_DIR`, the SDK environment and run output outside `src/`, as the roadmap's coexistence contract
requires. Later local edits to imported files are recorded separately; the import manifest is immutable provenance.
