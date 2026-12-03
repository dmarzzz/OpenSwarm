# Working on OpenSwarm

OpenSwarm runs independent agents in a shared, continuous world. The documentation
index is `src/docs/README.md`; read `src/docs/STATUS.md` for what is built and proven,
`src/docs/PRODUCT_ROADMAP.md` for the shipping order, `src/docs/RUST_MIGRATION.md` for
the migration's acceptance gates. The Rust
workspace is the primary development product; the Python runtime under `src/openswarm/`
remains a compatibility and security-control reference (its docs: `src/docs/legacy/`).
OpenSwarm is open source under the MIT licence (`LICENSE`).

## Commands

Run Rust commands from `src/rust/` with the isolated build, SDK, cache and evidence
environment described in `src/docs/RUST_STANDARDS.md`. The production compiler
is pinned to 1.94.1; formatting uses the separate `rustfmt-toolchain.toml` pin.

- Rust: `cargo clippy --locked --workspace --all-targets -- -D warnings`,
  `cargo test --locked --workspace`, and `cargo test --locked --doc --workspace`.
- SDK: `uv run --locked --all-packages ruff check py`,
  `uv run --locked --all-packages pyright`, and
  `uv run --locked --all-packages pytest -q -ra py`.
- Legacy Python, from the repository root in its separate environment:
  `uv run --locked pytest` and `uv run --locked ruff check src/openswarm tests`.
- Smithers: use the targets documented in `src/docs/SMITHERS.md`. A legacy-only
  target pass does not establish the Rust gates; check the executed commands.
- `just -l` from `src/rust/` lists the task runner (`check`, `check-fast`, `e2e`,
  `run SPEC`, `guest`); its recipes set the isolated build, SDK and cache paths.

## Prototype and deploy

- **Docker, local, prototyping only** (`src/docs/DOCKER_PROTOTYPE.md`). The README's
  "Local prototype" block is the whole path: `uv sync`, `cargo build -p openswarm -p swarm`,
  `BUILDER=docker just guest`, `openswarm doctor examples/prototype.toml`, then
  `scripts/prototype.py` (run, collector and data API together; `--exit-after-run`,
  `--check-data` with `examples/prototype-models.toml` for mock model calls). The spec
  needs `sandbox.reason`, every run records `securityAcceptance: false`, and only the
  pinned built-in worlds run; custom world files need a native world guest. Mac: Docker
  Desktop 4.95+. Linux: rootless Docker with delegated cgroup v2. Never report a Docker
  result as a security result.
- **A Linux/KVM host, DigitalOcean first** (`src/docs/DEPLOY.md`,
  `src/examples/deploy/digitalocean/README.md`). From a project:
  `openswarm key set openai < KEY` (stdin only), `openswarm run --on do --plan`,
  `openswarm run --on do`, `openswarm ps`, `openswarm logs RUN -f`,
  `openswarm compare runs/ --lab`, `openswarm down --on do`. `--on NAME` runs only a
  plugin allowlisted in `~/.config/openswarm/targets.toml` (copy the DigitalOcean
  example out of the repository as `openswarm-target-do`); `--on ssh://root@HOST` is a
  host you bring. Every lease has a TTL (`--ttl`, default 3h); a host counts as gone only
  after OpenSwarm's own readback, not the plugin's claim. Creating, paying for and
  destroying hosts is outside OpenSwarm; the example plugin has no TTL watcher. Provider
  keys enter through `key set` and never reach a plugin, guest, spec, log or commit.

## Architecture

| Path | Responsibility |
| --- | --- |
| `src/rust/bin/openswarm` | CLI and host-service composition |
| `src/rust/crates/openswarm-proto` | Versioned wire types and bounded protocol contracts |
| `src/rust/crates/openswarm-engine` | Deterministic world reduction and replay semantics |
| `src/rust/crates/openswarm-world-transport` | World-program subprocesses, bounded stdio and call deadlines |
| `src/rust/crates/openswarm-world` | Sequencing, waits, world APIs and journal ownership |
| `src/rust/crates/openswarm-edge` | Infrastructure-bound participant identity and request limits |
| `src/rust/crates/openswarm-gateway` | Model access, secret ownership and accounting |
| `src/rust/crates/openswarm-sandbox` | Provider lifecycle and independently checked teardown |
| `src/rust/crates/openswarm-record` | Bounded records, replay verification and reports |
| `src/rust/guest` | Guest init, agent tools and the guest-side episode loop |
| `src/rust/py/openswarm` | Python world SDK |
| `src/openswarm`, `tests` | Legacy runtime, fourteen worlds and compatibility fixtures |

The engine does not depend on the world-program transport. External `World`
implementations and event sinks remain caller-owned adapters; see
`src/docs/RUST_ENGINE_BOUNDARY.md` for the extraction's scope and remaining gates.

## Working loop

1. Read the relevant module and its tests before changing it. Use the smallest
   change that proves a requirement. Record architectural decisions in `src/docs/`.
2. Run focused tests first, then the relevant Rust/SDK gates and
   `uv run pytest` and `uv run ruff check src/openswarm tests`.
3. Run the real CLI journey when changing a user path. Keep run evidence in `.runs/`.
   A fake provider test proves a contract, never isolation or speed on a real host.
4. Follow the Smithers targets in `src/docs/SMITHERS.md` when available.
5. Describe the evidence and the next concrete step in the pull request.

## Documentation

- Rules: `src/docs/STYLE.md`. One owner per fact; link the owner instead of restating.
  Declarative, no "you" in body text, no em dashes, numbers with their date and host.
- A new verb or flag: the clap doc comment is the documentation. Run `just docs` in
  `src/rust/` to regenerate `src/docs/reference/cli.md`; never edit that file by hand.
- A new spec key: `src/docs/reference/spec.md`, same commit as `spec.rs`. A new file in
  the run directory: `src/docs/reference/run-record.md`. A new word: the glossary.
- A new page under `src/docs/`: link it from `src/docs/README.md`. `python3 -I
  src/docs/check.py` must pass (links, anchors, reachability, the generated page's banner).
- Evidence narratives and dated results go to `src/docs/STATUS.md` and the pull request,
  not into guides. Pages about the retired Python runtime go under `src/docs/legacy/`.

## Testing and code style

- Reuse the existing integration helpers. Give concurrent tests unique owned
  directories, sockets and build outputs; a failed test must still clean up.
- Wait for observable conditions with deadlines. Assert typed or exact errors.
  Preserve the first failure and report skipped prerequisites as not run.
- Use property tests for invariants and fuzzing for parsers and serialization.
  Keep deterministic seeds and minimized regression cases.
- Explain non-obvious behavior and unsafe preconditions beside the code. Keep
  public API/module documentation current and never expose secrets in Debug,
  traces, errors or snapshots.
- Follow `src/docs/RUST_STANDARDS.md` for Rust imports, documentation, errors,
  task ownership, dependency boundaries and the pinned formatter. Keep mechanical
  formatting separate from behavioral changes.
- Use conventional commit subjects and explain the concrete behavior and reason.
  Performance claims need measurements under equivalent conditions. Do not add
  tests that merely search source text or duplicate compiler/linter checks.

These practices adapt selected Reth guidance; attribution and its scoped license
are in `src/third_party/reth/PROVENANCE.md`. OpenSwarm's boundaries below govern.

## Boundaries

- `src/openswarm/worlds/` is deterministic: no clock, filesystem, subprocess, or network.
- The sequencer owns input order and time. Replicas and scorers consume its log.
- The edge owns agent identity. Never accept identity from guest headers or JSON.
- Untrusted agents and world bundles run only in guests. Built-in worlds are trusted,
  pinned source. Never import arbitrary world modules into a host process.
- `rehearsal` is explicitly unsandboxed trusted scripted code, never a security result.
- `firecracker` fails closed. Never fall back to processes or containers.
- Provider keys never enter a guest, command line, run log, or checked-in file.
- Logs are bounded, append-only and validated. Missing evidence is failure.
- No score from guest output. Replay must match every event and the final state.

## Project protocol

Code and documentation sources live under `src/`. Run evidence stays under `.runs/`
and is never committed. Keep each change small, tested and described in its pull
request. Never force-push a shared branch.
