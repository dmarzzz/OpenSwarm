# Contributing

> Imported donor document (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616). Claims of
> isolation, security or release status are not authoritative for canonical OpenSwarm until the corresponding
> gate in [src/docs/RUST_MIGRATION.md](../docs/RUST_MIGRATION.md) passes.
> Security and reporting policy for canonical OpenSwarm is the root [SECURITY.md](../../SECURITY.md); the front
> door is the [root README](../../README.md).

OpenSwarm is in private preview. Read [`docs/SPEC.md`](docs/SPEC.md) (the contract) before changing behaviour, and
[`docs/ROADMAP.md`](docs/ROADMAP.md) for what is being built now. [`AGENTS.md`](AGENTS.md) holds the same rules in the
form coding agents read.

## Set up

You need Rust (the version in `rust-toolchain.toml`), [`just`](https://github.com/casey/just),
[`uv`](https://github.com/astral-sh/uv), `cargo-nextest`, `cargo-deny`, `typos`, and for guest builds `cargo-zigbuild`.

```sh
uv sync
just -l            # every recipe
```

## Checks

| Command | What it runs | When |
|---|---|---|
| `just check-fast` | fmt, clippy and tests for the crates and Python you touched | before every hand-off |
| `just check` | everything CI runs: fmt, clippy `-D warnings`, nextest, ruff, pyright, pytest, typos, cargo-deny | before a PR |
| `just e2e` | the journeys in `tests/e2e/` against the built binary; evidence under `$OPENSWARM_EVIDENCE_DIR/e2e/` (default `.runs/rust-migration/evidence/<stamp>/`) | when behaviour visible through the binary changed |
| `sh scripts/install-selftest.sh` | the installer against fake release trees, offline | when `scripts/install.sh` changed |
| `actionlint` | the workflows | when `.github/workflows/` changed |

## Definition of done

1. The behaviour is proved end to end through the real binary (`tests/e2e/`), not with mocks of our own code. Unit
   tests are for pure logic: the engine, parsing, booking.
2. The PR says what was run, what was expected, what was observed, and where the record is.
3. `docs/SPEC.md` changes in the same PR as the behaviour it describes; superseded text is removed.
4. `just check` passes.
5. A user-visible change has a line under `## Unreleased` in [`CHANGELOG.md`](CHANGELOG.md).

## Trust-model invariants

These hold in every change. The principles behind them are in [`docs/SECURITY.md`](docs/SECURITY.md).

- Every request from a guest is hostile. Parse with explicit size limits; never trust a header, name or path that came
  from a guest; fail closed.
- Never add a network path into a guest. Its only way out is its own edge socket.
- An agent is the socket it connects through. Identity is never read from a request.
- The provider key lives in the gateway process only.
- Facts come only from root in the guest, over the facts channel. Nothing an agent prints is parsed as a fact.
- The engine is pure: no clock, no I/O, no randomness except `det` from the seed, no hash-map order in anything that
  reaches an event. Replay matches byte for byte.
- No silent fallback: `docker` and `process` run only with `sandbox.reason`, and the record says so.

## Tests

Wait on conditions, never sleep. Assert exact errors. Use the compiler, lints and type checks for static contracts;
do not test source text or private layouts.

## Dependencies

Workspace dependencies only, pinned by `Cargo.lock` and `uv.lock`. Justify each new one in the commit message. A new
dependency on the trust boundary (edge, gateway, world server, guest) needs a reason in the PR. Actions are pinned by
full commit SHA with a `# vX` comment.

## Commits

Conventional subjects (`feat(engine): …`, `fix(edge): …`, `docs: …`). Work on your own branch; never force-push
someone else's work.

## Security issues

Not in issues or PRs. See [`SECURITY.md`](SECURITY.md).
