# Contributing

OpenSwarm is one Rust workspace (`src/rust/`), a world catalog (`src/worlds/`), a host workflow (`src/host/`) and a
legacy Python runtime kept as the compatibility oracle (`src/openswarm/`). Start with [AGENTS.md](AGENTS.md) for the
working rules, [`src/docs/STATUS.md`](src/docs/STATUS.md) for what is built and proven, and
[`src/docs/PRODUCT_ROADMAP.md`](src/docs/PRODUCT_ROADMAP.md) for the shipping order. Read
[`src/rust/docs/SPEC.md`](src/rust/docs/SPEC.md) before changing Rust behaviour and change it in the same commit as
the behaviour.

## Checks

The canonical checks run through the pinned Smithers graph from the repository root. The graph covers the Rust
workspace, the Python SDK, the legacy runtime, the package builds and the cross-runtime journeys, and retains a
receipt per target ([`SMITHERS.md`](src/docs/SMITHERS.md)):

```sh
npm ci
uv sync --locked
npm run check
```

The same Rust and SDK checks run directly from `src/rust/` with the toolchain `rust-toolchain.toml` pins, `uv`,
`just`, `cargo-nextest`, `cargo-deny` and `typos`:

```sh
cd src/rust
uv sync --locked --all-packages
just check-fast   # fmt, clippy and tests for what changed against main
just check        # fmt, clippy -D warnings, nextest, ruff, pyright, pytest, typos, cargo-deny
just e2e          # journeys against the built binary; evidence under $OPENSWARM_EVIDENCE_DIR
just docs         # regenerate the CLI reference from the built binary, then check every document
```

Legacy runtime, from the root: `uv run pytest` and `uv run ruff check src/openswarm tests`. Keep build directories,
SDK environments and run output outside `src/` (`.build/`, `.venv-rust-sdk/`, `.runs/`); a `target/` or virtual
environment under `src/rust/` invalidates Smithers receipts.

## Definition of done

Keep a change centred on one roadmap point or slice. Add tests for the behaviour and for the failure cases that
affect correctness or isolation. Prove user-visible behaviour through the real binary or socket path, not through
mocks of our own code. Preserve source attribution when porting. Keep runtime dependencies separate from development
orchestration. Record the exact commands, receipt paths, declared skips and remaining limits in the pull request.

Report the source revision, command, environment and result. Name mocked checks, trusted rehearsals and real guest
tests separately. A security or performance claim needs evidence for that specific boundary or workload; a macOS skip
or a fake provider never completes a native gate.

## Documentation

Documentation ships with the change that makes it true, in the same commit. The rules are in
[`src/docs/STYLE.md`](src/docs/STYLE.md); the ones that most often bite:

- Every fact has one owner page; link it instead of restating it. A command's flags are owned by the generated
  [CLI reference](src/docs/reference/cli.md), a spec key by [the spec reference](src/docs/reference/spec.md), a file
  in the run directory by [the run record](src/docs/reference/run-record.md).
- A new verb or flag: the clap doc comment is the documentation. Run `just docs` in `src/rust/` to regenerate
  `src/docs/reference/cli.md`; never edit it by hand.
- A new spec key: add it to [`reference/spec.md`](src/docs/reference/spec.md) with its type, default, range and one
  paragraph, in the same change as `spec.rs`.
- A new page under `src/docs/`: link it from [`src/docs/README.md`](src/docs/README.md). `python3 -I
  src/docs/check.py` fails on an unlinked page, a broken link or a missing anchor.
- Numbers carry their date and host. Evidence narratives go to `src/docs/STATUS.md` or the pull request, not into guides.
- A page that describes the retired Python runtime lives under `src/docs/legacy/` with the header the others have.

## Trust-model invariants

These hold in every change; the principles behind them are in [`src/rust/docs/SECURITY.md`](src/rust/docs/SECURITY.md),
the threat model in [`src/docs/concepts/threat-model.md`](src/docs/concepts/threat-model.md) and the boundaries in
[AGENTS.md](AGENTS.md).

- Every request from a guest is hostile. Parse with explicit size limits; never trust a header, name or path that came
  from a guest; fail closed.
- Never add a network path into a guest. Its only way out is its own edge socket.
- An agent is the socket it connects through. Identity is never read from a request.
- The provider key lives in the gateway process only; it never enters a guest, command line, log, plugin or
  checked-in file.
- Facts come only from root in the guest, over the facts channel. Nothing an agent prints is parsed as a fact.
- The engine is pure: no clock, no I/O, no randomness except from the seed. Replay matches byte for byte, and no
  score comes from guest output.
- No silent fallback: `docker` and `process` run only with a recorded `sandbox.reason`, and the record says so.
  `firecracker` fails closed.
- No price anywhere: raw tokens and outcomes are recorded; nothing is converted to money.

## Commits, branches and licence

Conventional subjects (`feat(engine): …`, `fix(edge): …`, `docs: …`), with the concrete behaviour and the reason in
the body. Work on your own branch and open a pull request; trust-boundary changes need a reviewer who is not the author. Do not
change the licence, publish packages or add release jobs as part of an implementation change. Contributions are
accepted under the MIT licence in [LICENSE](LICENSE).

Security issues go through [SECURITY.md](SECURITY.md), never an issue or a pull request.
