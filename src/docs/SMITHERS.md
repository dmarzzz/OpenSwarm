# Developing OpenSwarm with Smithers

Smithers runs OpenSwarm's development checks and package builds. The canonical
graph covers both runtimes in this repository: the Rust workspace and Python SDK
under `src/rust/` (the primary product) and the legacy Python runtime under
`src/openswarm/` (the compatibility oracle). Every target calls the same command
a developer can run directly, through one runner, `src/smithers/gate.py`, which
retains a receipt per attempt. An installed OpenSwarm has no Smithers, Node,
pnpm or Effect dependency.

## Install and run

From a checkout, with `npm`, `uv`, `git`, `cargo` (rustup), `typos` and Python
3.9+ on `PATH` (`//:docs` needs `python3` to be 3.11 or newer, since
`build-examples.py` reads TOML; a stock macOS `python3` is 3.9, so put a newer
one first on `PATH`):

```sh
npm ci                                       # pinned Smithers tooling in node_modules (Node 26.4.0, pnpm 11.25.0)
uv sync --locked                             # the legacy runtime's environment (.venv)
python3 src/smithers/gate.py --fetch-advisory-db   # the one network step: the pinned advisory database
npm run check:plan                           # render //:evidence and everything it gates on
npm run check                                # //:evidence: every routine target, no cache, receipts retained
npm run check:final                          # the two final targets, on the acceptance host
```

`npm ci` installs Node 26.4.0 inside `node_modules` through the pinned `node`
package; npm scripts put it on `PATH`. The developer dependencies are exact pins
in `package.json` and integrity-locked in `package-lock.json`: `@smthrs/build-cli`
and `@smthrs/targets` 1.0.0-rc.4, Effect 4.0.0-rc.115, Node 26.4.0 and pnpm
11.25.0. `uv.lock` at the root is the legacy runtime's dependency authority;
`src/rust/uv.lock` is the SDK's.

Rust targets need the toolchains `src/rust/rust-toolchain.toml` pins (compiler
and Clippy 1.94.1, selected by rustup from `src/rust/`), the rustfmt nightly
channel (`nightly-2026-04-16`, see below), `cargo-nextest` 0.9.148, `cargo-deny`
0.20.2 and `typos` 1.51.1. The SDK targets need Python 3.12.13 (uv installs it).

One target: `node node_modules/@smthrs/build-cli/src/main.js ci //:rust-test
--no-cache --jobs 1`, or `python3 src/smithers/gate.py rust-test` (the same
command and receipt), or `just rust-test` (the same command, streaming, no
receipt). `python3 src/smithers/gate.py --show rust-test` prints a target's
working directory, environment and steps; `--list` names every gate.

## Where targets write

Nothing under `src/` is written by any target. `gate.py` sets, for every Rust and
SDK target, `CARGO_TARGET_DIR=<root>/.build/target` (`build-rust-sdk` uses the
revision-specific `<root>/.build/rust/<commit>/target`), `OPENSWARM_DEV_ROOT=<root>/src/rust`,
`OPENSWARM_PYTHON=<root>/.venv-rust-sdk/bin/python`, `UV_PROJECT_ENVIRONMENT=<root>/.venv-rust-sdk`,
`UV_CACHE_DIR=<root>/.build/uv`, `RUFF_CACHE_DIR=<root>/.build/ruff`,
`PYTHONDONTWRITEBYTECODE=1`, pytest `-p no:cacheprovider`, and
`OPENSWARM_EVIDENCE_DIR=<root>/.runs/rust-migration/evidence/<run-id>/<gate>`
for the journeys. Python launched under `src/` runs with `-IB`. `.build/`,
`.venv-rust-sdk/` and `.runs/` are pruned from Smithers discovery
(`.smithers/WORKSPACE.ts`) and must be ignored by Git. `src/rust/justfile`
defaults the same variables, so its recipes never create `target/`, `.venv/`
or `output/` there either.

The receipt helper hashes every file under `src/`, `tests/`, `.smithers/` and
`.github/` plus the root manifests before and after each command and refuses
the attempt when the bytes differ, and refuses outright when `target/`, `.venv/`,
`.pytest_cache/`, `.ruff_cache/` or `output/` appear under `src/rust/`. The
digest has no exclusion: bytecode a command writes under `src/` or `tests/`
fails the attempt, and the import verifier (`migration-check`) refuses any
`__pycache__` under `src/rust/` whenever it was written. Python launched by a
test with `-I` ignores `PYTHONDONTWRITEBYTECODE`, so such launches use `-IB`.

## The graph

`.smithers/WORKSPACE.ts` declares the toolchain, host executables, local cache
and discovery exclusions. `PACKAGE.ts` declares these targets; each `gate.py`
target runs from the directory shown with the environment above.

| Target | Directory | Command |
| --- | --- | --- |
| `//:lint` | root | `uv run --locked ruff check src/openswarm tests` |
| `//:test` | root | `uv run --locked pytest` |
| `//:cooperbench-operator` | root | `uv run --locked ruff check src/e2e/cooperbench`, then `uv run --locked pytest -c /dev/null -p no:cacheprovider -q src/e2e/cooperbench` (free operator checks; no model or guest launches) |
| `//:demo` | root | `uv run --locked python -m openswarm.cli demo` |
| `//:build` | root | `uv build --no-sources` (legacy wheel and sdist into `dist/`) |
| `//:rust-fmt` | `src/rust` | `cargo +nightly-2026-04-16 fmt --all -- --check` |
| `//:rust-clippy` | `src/rust` | `cargo clippy --workspace --all-targets --locked -- -D warnings` |
| `//:rust-test` | `src/rust` | `uv sync --locked --python 3.12.13`, then `cargo nextest run --workspace --locked --retries 0 --no-tests=pass --status-level skip` (`cargo test --workspace --locked` without nextest) |
| `//:rust-doctest` | `src/rust` | `cargo test --locked --doc --workspace` |
| `//:rust-doc` | `src/rust` | `RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps` |
| `//:rust-deny` | `src/rust` | pinned advisory database, then `cargo deny --config .build/deny/deny.toml --locked check licenses bans sources` and `… --locked --offline check advisories` |
| `//:typos` | `src/rust` | `typos` |
| `//:sdk-ruff` | `src/rust` | `uv run --locked --python 3.12.13 ruff check py` |
| `//:sdk-format` | `src/rust` | `uv run --locked --python 3.12.13 ruff format --check py` |
| `//:sdk-pyright` | `src/rust` | `uv run --locked --python 3.12.13 pyright` |
| `//:sdk-pytest` | `src/rust` | `uv run --locked --python 3.12.13 --all-packages pytest -q -ra -p no:cacheprovider` |
| `//:build-rust-sdk` | `src/rust` | `cargo build --release --locked -p openswarm -p swarm` into `.build/rust/<commit>/target`, `uv build --no-sources --python 3.12.13 --package openswarm --out-dir .build/rust/<commit>/dist`; SHA-256 of both binaries, the wheel and the sdist in the receipt and in `.build/rust/<commit>/build.json` |
| `//:integration-process` | root | `python3 -IB src/migration/check.py rehearsal` (gates on `build-rust-sdk`) |
| `//:smoke-installed` | root | `python3 -IB src/migration/installed_smoke.py --binary … --swarm … --wheel … --build-json … --evidence … --python 3.12.13`, every path taken from the validated build record (gates on `build-rust-sdk`; `OPENSWARM_DEV_ROOT` unset) |
| `//:migration-check` | root | `python3 -IB src/migration/check.py verify` |
| `//:docs` | root | `python3 -I src/docs/check.py` (links, anchors, reachability, commands against the CLI reference, spec keys, snippets, generated banners), then `python3 -I src/docs/build-llms.py --check` |
| `//:sdk-parity-reference` | `src/rust` | the `sdk-pytest` command with `OPENSWARM_REQUIRE_LAB=1` and `OPENSWARM_LAB_HARNESS` set; fails when the reference is absent or any test skips |
| `//:rust-pinned-client` | `src/rust` | `cargo nextest run -p openswarm --test nanocodex_loop --locked --retries 0 --run-ignored ignored-only --no-tests fail --status-level skip` with `NANOCODEX_BIN` set to the validated binary; fails when `OPENSWARM_PINNED_NANOCODEX` is not an executable file with the approved sha256 for this host |
| `//:evidence` | root | `python3 src/smithers/gate.py verify`: every routine receipt against current inputs |

`evidence` gates on every routine target. The two final targets
(`sdk-parity-reference`, `rust-pinned-client`) need the pinned lab reference
and the pinned client binary of the acceptance host, where they are mandatory:
`npm run check:final` runs them, `gate.py verify sdk-parity-reference
rust-pinned-client` verifies them. `npm run check` and `check:plan` select
`//:evidence`; `check:plan:all` renders `//...`. `rust-test` never passes
`--run-ignored`; only `rust-pinned-client` does, for one test binary.
`rust-pinned-client` validates `OPENSWARM_PINNED_NANOCODEX` against the
approved sha256 for the host (`PINNED_NANOCODEX` in `gate.py`: Linux x86_64,
nanocodex nightly `30b36413…`, sha256 `1edec6ab…7869`, archive
`d51260fe…97da`), then sets `NANOCODEX_BIN` to exactly that path; other hosts
are unsupported until pinned there. It depends on root's change to
`bin/openswarm/tests/nanocodex_loop.rs` (an explicit `#[ignore]` test that
panics on a missing binary and runs `--local run` against the mock gateway);
until that lands, the donor test returns early without a binary and
`rust-test` still executes it as an ordinary test.

`rust-deny` pins the RustSec advisory database and never fetches: the explicit
`python3 src/smithers/gate.py --fetch-advisory-db` step lets `cargo deny fetch
db` clone it under `.build/advisory-db/` when absent and checks out the
revision recorded in `ADVISORY_DB` (`6aed84668c23d7f535077a9fe918bf1fa0f6a5bc`).
The gate generates `.build/deny/deny.toml` from `src/rust/deny.toml` with that
`db-path`, verifies the clone is at the pinned revision, and runs the
advisories check offline; a missing or wrong-revision database fails the
target. `rust-fmt` reads the channel from `src/rust/rustfmt-toolchain.toml`
(`[toolchain].channel`); a missing or channel-less file fails the target, and
CI installs the rustfmt toolchain from the same file.

`integration-process` is labelled `UNSANDBOXED TRUSTED REHEARSAL` in its output
and evidence: `openswarm run` of a three-agent `process` spec whose `command`
agents call the mock gateway, and of `examples/rehearsal-50.toml`, asserting
exit 0, a matching replay, every agent accounted for with zero survivors, the
record files present and (for the three) mock spend booked for every agent. It
is a semantics check and makes no isolation claim. A third journey,
`process-3-interrupted`, starts a real three-agent run, sends SIGINT to the
CLI once the world is open, requires the CLI to finish its own shutdown within
120 s, and reads back from the run's record: `manifest.json` `outcome.why`
"interrupted by the operator", three `stops` whose recorded provider process
groups answer ESRCH, no `stopErrors`, and `hostStops` showing every host
service reaped. It never kills by UID or unverified pid.

**Process-group limitation.** The gate runner, `check.py` and the e2e conftest
own only the process group of the command they start. `openswarm run` places
its host services (world, edge, gateway) and every process-provider runner in
process groups of their own; if the CLI is ended before its graceful shutdown
(20 s outer grace against an endgame of 15 s plus stops plus 15 s per
service), those groups are out of the outer kill's reach. The run's own stop
proofs are the only evidence they are gone, and the run does not record host
service process groups, so the `integration-process` receipt's
`nested_groups` field stays `not proven` (provider groups read back empty;
service groups unrecorded) until the run records them. No "full installed
cleanup" claim is made while that field says so. `migration-check` proves
`src/rust/` is exactly the donor snapshot in `src/docs/imports/claude.json`
(immutable), overlaid by `claude-t12.json` when present, plus the adaptations in
`claude-local.json` (adapted, added, removed or moved, each with its original
digest and a reason); it refuses unlisted files, changed bytes or modes,
symlinks and path escapes. `python3 -IB src/migration/check.py adopt --reason
"…" <paths>` (or `just adopt`) records an adaptation after editing.

## Receipts

Each attempt writes `.flows/openswarm-evidence/<gate>/<run-id>/receipt.json` and
`output.log` (the `$ (cd … && …)` line of every step, then its output), and the
latest receipt at `.flows/openswarm-evidence/<gate>.json`. A receipt (schema 2)
records the steps, working directory and declared environment, Git HEAD, the
source digest before and after, start and finish times, the exit code and the
log digest, plus what the gate measured: the advisory-database revision and
clone, the build artifacts and their digests, the lab reference or pinned
client used. A pending receipt is written before the first command; an
interrupted attempt cannot be mistaken for a completed one.

Test gates also record `counts`: `passed`, `failed`, `skipped` (a declared
absent prerequisite), `ignored` (Rust `#[ignore]` on an ordinary host) and
`native_not_run` (the `openswarm-sandbox` apple, docker and firecracker
journeys, which need Apple Virtualization or KVM). Ignored and native-not-run
tests are not evidence of anything; a gate whose log has no summary to count
fails, and the reference gate fails on any skip. nextest runs with `--retries 0`
(the donor `ci` profile's retry is overridden) so the first failure stands.

`verify` refuses missing, failed, pending, stale (source or HEAD changed) or
altered receipts and writes `verified.json` with the verified gate list and
whether it was complete. Starting any gate invalidates the previous summary.
Receipts and logs are local development evidence under the checkout owner's
control, not signed attestations. These are trusted development commands run
with Smithers' `none` sandbox and the developer's host authority; a passing
graph proves nothing about OpenSwarm's agent isolation.

## What ran where

Historical: the rest of this section is the import baseline at `568c80d`. Its
references to pending root changes and failures describe that revision, not
current main, and it is not maintained. [STATUS.md](STATUS.md) owns what current
main has proven; dated gate runs and their receipts are recorded in
`notes/LOG.md`.

On the shared macOS development machine (2026-10-13, base `568c80d`, compiler
1.94.1, rustfmt `nightly-2026-04-16`, nextest 0.9.148, cargo-deny 0.20.2, typos
1.51.1, uv 0.11.17, Python 3.12.13), these targets passed through `gate.py`:
`rust-clippy`, `rust-doctest`, `rust-deny` (after `--fetch-advisory-db`,
database at the pinned revision), `typos`,
`sdk-ruff`, `sdk-format`, `sdk-pyright`, `build-rust-sdk`, `integration-process`
(2 journeys, 37 assertions) and `migration-check` (175 donor files, 4
adaptations). `rust-test` ran all 223 workspace tests green (3 ignored, 5
native not run) but its receipt is refused on a clean tree: the engine parity
test launches `$OPENSWARM_PYTHON -I`, which writes bytecode under
`src/rust/py/openswarm/`, so the digest changes during the gate; it passes once
that launch uses `-IB` (root's change to `crates/openswarm-engine/tests/parity.rs`).
`rust-fmt` passed `cargo +nightly-2026-04-16 fmt --all -- --check` while the
channel came from a placeholder; it now fails on this tree until root commits
`src/rust/rustfmt-toolchain.toml`, by design. `rust-doc` failed on two donor
`rustdoc::private-intra-doc-links` errors (`crates/openswarm-engine/src/py.rs:34`,
`crates/openswarm-sandbox/src/firecracker.rs:211`): a red baseline to fix in the
sources, not waived here. `smoke-installed` now runs this lane's
`src/migration/installed_smoke.py` (root's 3662c10 script with process-group
ownership and build-record validation of its inputs); on this host it fails
because the binary built from this tree still resolves the world through the
checkout (`via` is `dev`, `manifest.git.source` is `checkout`) until root's
`run.rs::repo()` change lands. `integration-process` passes on this base but
goes red, with the exact reason in `summary.json`, once C2's rejection of a
configured gateway without a typed ledger summary lands, until C3/C9 wire that
summary; the gate must not be changed to accept that failure. Consequently
`ci-success` stays red until the `rust-doc` baseline, the parity test's `-IB`,
the nested pytest ini, the formatter pin, `repo()` and the ledger summary land. `sdk-pytest` passed its 29 SDK tests with 3 declared
lab-reference skips but, without root's nested `[tool.pytest.ini_options]`
(`testpaths = py/openswarm/tests`), also collected `tests/e2e`, whose 8 journeys
error without a built binary; the command is root's and needs that
configuration. `smoke-installed` fails until root's `installed_smoke.py` is
present; `sdk-parity-reference` and `rust-pinned-client` fail on this host
because it has neither the lab reference nor the pinned client, which is their
intended behaviour. No Apple Virtualization, Docker or KVM journey ran.

## Working with agents

Use one bounded requirement per change: describe the public behavior and failure
cases, identify the owning module, implement it, run the real CLI or HTTP journey,
and retain evidence. Give concurrent agents disjoint files or isolated worktrees.
The root `AGENTS.md` is the entry point; `RUST_MIGRATION.md` gives the migration's
acceptance gates, and module docs explain current contracts. Before calling a
change ready, inspect the real command results and relevant failure cases, update
current documentation, run the affected gates without cache, and review the diff.
The local build graph has no publish, merge, credential provisioning, or
paid-model action; no target calls a model provider.

## Research and provenance

Research was performed on 2026-10-13 against primary sources:

- [Smithers source at `39cd7bfd4b2f`](https://github.com/smithersai/smithers/tree/39cd7bfd4b2fabccd30be5bd63535ff0b18f9abb),
  MIT licensed. The pinned npm package ships its own documentation
  (`node_modules/@smthrs/targets/docs/`) and is the API authority for this
  integration; older indexed JSX examples describe a retired API.
- [Build CLI quickstart](https://github.com/smithersai/smithers/blob/39cd7bfd4b2fabccd30be5bd63535ff0b18f9abb/packages/smithers/build/build-cli/docs/quickstart.md)
  and [execution boundaries](https://github.com/smithersai/smithers/blob/39cd7bfd4b2fabccd30be5bd63535ff0b18f9abb/packages/smithers/build/build-cli/docs/concepts/execution.md):
  native build confinement does not substitute for an untrusted-agent sandbox.
- [Smithers contributing guide](https://github.com/smithersai/smithers/blob/39cd7bfd4b2fabccd30be5bd63535ff0b18f9abb/CONTRIBUTING.md):
  declared gates, source-owned documentation, and release evidence.
- [RustSec advisory-db](https://github.com/RustSec/advisory-db), pinned by
  commit in `src/smithers/gate.py`; cargo-deny's own `fetch db` names the clone.
- [Nanocodex at `30b36413d773`](https://github.com/dmarzzz/nanocodex/tree/30b36413d7734c2b5946a8829a7c472d042807ee),
  MIT OR Apache-2.0: its development instructions favour real CLI journeys,
  reproducible evidence and clear ownership, which inform this graph. The same
  revision is the pinned client `rust-pinned-client` expects.

Smithers' MIT license and Nanocodex's dual license are their own; OpenSwarm itself
is MIT-licensed (see `LICENSE`).
