# Repository layout

A map of the repository for a contributor: every Rust crate with the one sentence that says what it owns,
grouped by the component it belongs to, then the Python trees around the workspace, then how a change moves
from a branch to `main`. The sentence here is the summary; the documentation of a crate is the `//!` comment at
the top of its `src/lib.rs` (what it owns, where it sits, its main path, its types, the trust boundary it sits on
and the invariants it keeps), rendered by `cargo doc`. The picture these crates implement is
[Architecture](../concepts/architecture.md); the protocols between them are
[SPEC §3 and §4](../../rust/docs/SPEC.md#3-architecture-one-box).

```sh
cd src/rust
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps --open
```

## The Rust workspace

[`src/rust/`](../../rust/README.md) is one Cargo workspace ([`Cargo.toml`](../../rust/Cargo.toml)): nineteen
library crates under `crates/`, two guest binaries under `guest/` and the one host binary under `bin/`. The
dependency direction is fixed and the crate documentation names it: `openswarm-proto`, `openswarm-json`,
`openswarm-admission` and `openswarm-service-auth` depend on nothing in the workspace; the engine depends on
`proto` only and never on a transport; the Witness imports the world guest and never the reverse; nothing but
`openswarm` depends on everything.

```text
  openswarm (bin)
  ├── edge ──────────────┐           ├── collector ◄── provider
  ├── gateway ───────────┼── service-auth
  ├── world ── world-guest ── world-transport ── engine ── proto
  ├── witness ── record ──┘  (+ lifecycle, json)
  ├── sandbox ── admission        lifecycle ── sandbox, admission, bundle
  └── recovery ── record, engine  bundle ── json, proto
  swarm-init (guest) ── proto, bundle        swarm (guest) ── proto
```

### Host processes

Each is a subcommand of `openswarm` and a process of a run; they talk over local unix sockets.

- [`src/rust/crates/openswarm-edge`](../../rust/crates/openswarm-edge/src/lib.rs): the one door out of every
  guest; one listener per agent, identity from the socket, the HMAC tag, per-agent limits, routing to the world
  server and the gateway.
- [`src/rust/crates/openswarm-gateway`](../../rust/crates/openswarm-gateway/src/lib.rs): the model proxy and
  the only holder of the provider key; the request policy, the durable usage journal, `spend.jsonl`, the mock
  model.
- [`src/rust/crates/openswarm-world`](../../rust/crates/openswarm-world/src/lib.rs): the world server, the live
  process around the engine; the sequencer and clock, waits and wakes, the agent API and MCP, the control and
  observer APIs, the input and event logs.
- [`src/rust/crates/openswarm-world-transport`](../../rust/crates/openswarm-world-transport/src/lib.rs): the
  world protocol as a line carrier for a world program, over a child process's stdio or a connected stream, with
  every answer validated and every call under a deadline.
- [`src/rust/crates/openswarm-collector`](../../rust/crates/openswarm-collector/src/lib.rs): the live API's
  collector; follows a run's record files and builds the ordered `openswarm.events/1` stream, row and snapshot
  under `<run>/live/`.
- [`src/rust/crates/openswarm-provider`](../../rust/crates/openswarm-provider/src/lib.rs): the live API's
  provider; serves what the collector wrote, read-only, on loopback TCP or a unix socket.

### The core

The trusted, pure parts, and the record they produce.

- [`src/rust/crates/openswarm-proto`](../../rust/crates/openswarm-proto/src/lib.rs): the wire types every
  process shares; records, the world protocol, the identity tag, the swarm spec, canonical JSON.
- [`src/rust/crates/openswarm-json`](../../rust/crates/openswarm-json/src/lib.rs): strict JSON on the raw text
  (no duplicate keys, bounded depth and size, finite numbers, nothing trailing), the one parser for everything
  validated on a trust boundary.
- [`src/rust/crates/openswarm-engine`](../../rust/crates/openswarm-engine/src/lib.rs): the deterministic
  engine; budgets, rates, channels, timers, the input log and the event stream around one `World`; no clock, no
  I/O, no randomness.
- [`src/rust/crates/openswarm-record`](../../rust/crates/openswarm-record/src/lib.rs): the run directory; safe
  reads, the recording format, the trusted world registry, replay, durable publication, the manifest and
  `report.md`.
- [`src/rust/crates/openswarm-witness`](../../rust/crates/openswarm-witness/src/lib.rs): the independent
  history and replay-verification service of a native run; journals every input and event before the world
  server applies it, verifies a fresh replay, publishes `world-verdict.json`.

### The native profile

What a Linux/KVM host adds: root registration, one unix user per service, Firecracker guests, world guests.

- [`src/rust/crates/openswarm-sandbox`](../../rust/crates/openswarm-sandbox/src/lib.rs): the sandbox providers
  (`firecracker`, `apple`, `docker`, `process`); start a guest that reaches exactly its edge socket, stream its
  facts, stop it with proof.
- [`src/rust/crates/openswarm-lifecycle`](../../rust/crates/openswarm-lifecycle/src/lib.rs): the bounded
  protocol between the root lifecycle helper (`openswarm-lifecycle-helper`) and the unprivileged services that
  ask it to start and stop VMs; ownership records, templates, receipts.
- [`src/rust/crates/openswarm-admission`](../../rust/crates/openswarm-admission/src/lib.rs): the capacity
  admission planner; verified host facts and per-guest recipes in, fixed cgroup limits or a typed refusal out,
  and the readback checks after start and stop.
- [`src/rust/crates/openswarm-recovery`](../../rust/crates/openswarm-recovery/src/lib.rs): a private replica
  of a run's committed prefix, rebuilt from an authenticated read adapter and verified through a fresh world.
- [`src/rust/crates/openswarm-service-auth`](../../rust/crates/openswarm-service-auth/src/lib.rs): kernel
  peer-UID checks for every local service connection, and the reader for root-sealed secret and descriptor
  files.
- [`src/rust/crates/openswarm-world-guest`](../../rust/crates/openswarm-world-guest/src/lib.rs): a world whose
  code runs in a guest microVM, as the world server sees it; the registered slot, the relayed connection, the
  Witness round-trip around every call.
- [`src/rust/crates/openswarm-bundle`](../../rust/crates/openswarm-bundle/src/lib.rs): the world bundle
  document and the raw drive that carries a custom world to its guests; strict, bounded, digest-identified.

### The guest

One OCI image, `openswarm-guest`, built from [`guest/Dockerfile`](../../rust/guest/Dockerfile) or the Nix flake
under [`nix/`](../../rust/nix/flake.nix) ([Guest images without Docker](../GUEST_IMAGES_NIX.md)), holding two
static binaries:

- [`src/rust/guest/swarm-init`](../../rust/guest/swarm-init/src/main.rs): root inside every guest; mounts,
  the facts listener, the forwarder to the edge, cgroups, probes, the runner, the cohort kill and its proof.
- [`src/rust/guest/swarm`](../../rust/guest/swarm/src/main.rs): the agent's tool (`rules`, `view`, `act`,
  `say`, `messages`, `wait`), the runner (`swarm run`), the host rehearsal loop and the hostile client.

### The binary

- [`src/rust/bin/openswarm`](../../rust/bin/openswarm/src/main.rs): the one host binary; every host process
  and every researcher verb is a subcommand, the orchestrator (`run`), the native composition and the host
  workflow hand-off live here, and its clap doc comments generate the [CLI reference](../reference/cli.md).

### Beside the crates

- [`src/rust/docs/`](../../rust/docs/README.md): the workspace's own pages, the SPEC first.
- `src/rust/tests/`: the end-to-end journeys against the built binary (`e2e/`), the parity recordings against
  the lab's Python engine (`parity/`) and their fixtures.
- `src/rust/examples/`: reference specs (`market-8.toml`, `prototype.toml`, `rehearsal-50.toml`, ...).
- `src/rust/scripts/`: the guest and rootfs builders, the Docker prototype runner, the CLI reference generator,
  the performance extractors.
- [`justfile`](../../rust/justfile), `deny.toml`, `typos.toml`, `rust-toolchain.toml` and
  `rustfmt-toolchain.toml`: the task runner and the pins ([Rust standards](../RUST_STANDARDS.md)).

## `src/host/`: the host workflow

The Python tool `openswarm` carries and hands `run --on`, `ps`, `logs`, `stop`, `down` and `key set` to
([Run a kit on a Linux/KVM host](../DEPLOY.md)). `openswarm-host` is the entry point; `oswhost/` holds the
verbs (`build-kit`, `setup`, `run`, `view`, `export`, `close`, `status`, `simulate`), the resumable workflow
with one receipt per step, SSH with a pinned host key, the target plugins, and a scripted fake host for tests;
`worker/` holds what runs on the host itself (the kit build, the host check, the registration renderer, the
cleanup check).

## `src/worlds/`: the catalog

The lab experiments as world bundles, one directory per family (`allocator`, `mapnet`, `market`, `pixels`,
`recall-memory`, `spinup`), each with its specs and a README, indexed by `catalog.toml` and described in
[CATALOG.md](../../worlds/CATALOG.md). These are guest bundles, not built-in worlds: a built-in world is
trusted code in the SDK wheel.

## `src/rust/py/openswarm`: the world SDK

The Python package a world is written against ([Writing a world](../../rust/docs/WORLDS.md)): `world.py` (a
world is a class with the lab's `Task` methods), `host.py` (runs one world as a world program on stdin and
stdout), `det.py` (the deterministic random source, the same on every platform), `params.py` and
`param_schemas.json` (typed knobs shared as data with the Rust planner), `bundle.py`, `observer.py` (a read-only
client for the observer API), `testing.py` (an in-process driver for tests), and `worlds/`, the built-in worlds
(`market`, `commons`, `echo` and the lab ports).

## `src/openswarm/`: the legacy runtime

The Python runtime the Rust workspace replaced, kept as the compatibility and security-control reference with its
fourteen worlds and fixtures; its tests are the root `tests/`, its documents are under
[`src/docs/legacy/`](../legacy/SANDBOX.md), and the gates it had to be matched against are
[RUST_MIGRATION.md](../RUST_MIGRATION.md). Nothing new is built here.

## `src/smithers/`, `src/e2e/`, `src/examples/`

- `src/smithers/gate.py`: the pinned check graph `npm run check` runs from the repository root; every target
  retains a receipt tied to the exact source bytes ([SMITHERS.md](../SMITHERS.md)).
- [`src/e2e/newcomer/`](../../e2e/newcomer/README.md): the newcomer end-to-end test, a scripted five-minute
  journey on a fresh cloud host and a simulated first-time user.
- `src/examples/`: [`deploy/digitalocean`](../../examples/deploy/digitalocean/README.md), the copyable target
  plugin and host template, and `guest-market`, a custom world as a guest bundle.

## Other directories

`src/docs/` is this documentation, indexed by [README.md](../README.md) and checked by `check.py`.
`src/native/` holds the host's systemd units, registration example and bootstrap for the native profile;
[`src/native-fixture/`](../../native-fixture/README.md) and
[`src/native-lifecycle-diagnostics/`](../../native-lifecycle-diagnostics/README.md) are operator fixtures that
read host evidence and launch diagnostic guests without establishing a gate. `src/migration/` holds the import
scripts for the donor repositories, `src/ops/` Grafana, `src/runtime/` the retired LiteLLM configuration, and
[`src/third_party/reth/`](../../third_party/reth/PROVENANCE.md) the provenance of the guidance adapted from
reth.

## How a change flows

The rules are [CONTRIBUTING.md](../../../CONTRIBUTING.md) and [AGENTS.md](../../../AGENTS.md); this is the
order they produce.

1. Read [SPEC.md](../../rust/docs/SPEC.md) and the module and its tests before changing behaviour. A change to
   Rust behaviour changes the SPEC in the same commit; a new verb or flag is documented by its clap comment and
   `just docs`; a new spec key lands in [the spec reference](../reference/spec.md) with `spec.rs`.
2. Work on a branch in a worktree of its own. Keep the change centred on one roadmap point or slice, and keep
   build directories, SDK environments and run output outside `src/` (`.build/`, `.venv-rust-sdk/`, `.runs/`),
   or the Smithers receipts are invalid.
3. Add tests for the behaviour and for the failure cases that affect correctness or isolation. Prove
   user-visible behaviour through the real binary or socket path, never through mocks of our own code; a fake
   provider proves a contract, never isolation.
4. Run the checks: `just check-fast` while iterating, `just check` before the hand-off (fmt, clippy with
   warnings denied, nextest, ruff, pyright, pytest, typos, cargo-deny), `just e2e` when behaviour visible through
   the binary changed, `python3 -I src/docs/check.py` for the documentation, and `npm run check` for the
   Smithers graph from the repository root.
5. Record in the pull request the exact commands, the receipt paths, declared skips and remaining limits. Mocked checks, trusted
   rehearsals and real guest tests are named separately; a macOS skip or a fake provider never completes a
   native gate.
6. Commit with a conventional subject (`feat(engine): ...`, `fix(edge): ...`, `docs: ...`) and the concrete
   behaviour and reason in the body. Tested commits are published directly to `main`; a trust-boundary change
   has a reviewer who is not the author; a pull request is opened only when the owner asks. Security issues go
   through [SECURITY.md](../../../SECURITY.md), never an issue or a pull request.
