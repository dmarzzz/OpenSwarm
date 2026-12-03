# OpenSwarm documentation

Everything about OpenSwarm, by what the reader is trying to do. A newcomer reads down the first two sections in
order; an operator, a world author or a contributor jumps to their section. Every page in `src/docs/` is linked from
this index, directly or through a section below, and `python3 -I src/docs/check.py` fails when one is not. The
writing rules are [STYLE.md](STYLE.md); what is built and proven is [STATUS.md](STATUS.md).

**New here?** [Learn OpenSwarm](learn.md) is the path from nothing to a real experiment, in order, with what each
step needs and how long it takes.

## Get started

1. [Install](getting-started/install.md): build the one binary from source; it carries everything else.
2. [Walkthrough](getting-started/walkthrough.md): one game start to finish on a laptop: play it, run it, read every
   file it wrote, replay it, serve it over the live API, sweep a seed and compare. No sandbox, no key.
3. [Quickstart](getting-started/quickstart.md): a lab experiment, one knob changed, played in seconds, then run on
   fifty real agents and compared against the lab.
4. [Docker prototype](getting-started/docker-prototype.md): real guests on a laptop with no cloud account, mock
   model calls, the live API. Prototyping only.
5. [Run on a cloud host](getting-started/run-on-a-cloud-host.md): a target plugin, the provider key, `run --on`,
   `compare`, `down`.
6. [Apple sandbox on a Mac](getting-started/apple-sandbox.md): a Virtualization.framework VM per agent, for a Mac
   with macOS 26 and Apple's `container`.

## Guides

- [Write a world](guides/write-a-world.md): from the blank skeleton to a packed world with typed knobs.
- [Tutorial: a public-goods world in seven steps](guides/tutorial-public-goods-world.md): one world built up step by
  step, each step a project that plays: rounds, typed knobs, teams, a determinism mistake caught, a sweep.
- [Rerun a lab experiment](guides/rerun-a-lab-experiment.md): the catalog, lab-equivalent versus derived.
- [Sweeps, compare and repeat](guides/sweeps-and-compare.md): arms with matched seeds, honest labels, variance.
- [Write a client](guides/write-a-client.md): run Codex, Claude Code, pi or any CLI agent as an OpenSwarm agent with
  `client = "command"`: placeholders, the episode loop, the `swarm` tool, the launch row.
- [Observe a live run](guides/observe-a-live-run.md): the collector, the live API, the remote viewer.
- [Troubleshooting](guides/troubleshooting.md): refusals by their text, with the fix.
- [Run a kit on a Linux/KVM host](DEPLOY.md): the host workflow under `run --on`, step by step with its receipts.
- [Docker prototyping](DOCKER_PROTOTYPE.md): the Docker policy in full: host requirements, access and resource
  policy, data API, ownership and recovery, acceptance.
- [The lab experiments as worlds](../worlds/CATALOG.md): every family, what was ported, what could not be.

## Concepts

- [Core concepts](concepts/core-concepts.md): the seven nouns (world, agent, action, view, event, run, replay), each
  with the code that touches it, and the five places the same spec runs.
- [Security design](concepts/security-design.md): what an agent starts with, the 26 probes that check it on every
  run, identity from the socket, replay and the Witness, the layers an attack must cross, and the prior work each
  control builds on. Start here when evaluating OpenSwarm's isolation.
- [Architecture](concepts/architecture.md): the four host processes, the guest, the engine, identity, the record.
- [Threat model](concepts/threat-model.md): trust zones, what the attacker tries and what stops it, what is not
  protected against.
- [Sandboxes](concepts/sandboxes.md): the four providers, which is a boundary, which to use.
- [Determinism and replay](concepts/determinism-and-replay.md): the rule, what `play` checks, what `replay` proves.
- [Where runs go: targets](concepts/targets.md): a neutral core, first-class provider plugins (Google Cloud first),
  the provider's own TTL, capacity found across zones, baked images as a cache.
- [Lifecycle and cleanup](concepts/lifecycle-and-cleanup.md): the seven phases, stop proofs, interruptions, leases.
- [Where OpenSwarm sits](concepts/where-it-sits.md): beside OpenEnv, PettingZoo, the sandbox products, Firecracker
  and the eval frameworks: the question each answers.

## Reference

- [CLI](reference/cli.md): every command and flag, generated from the binary's `--help`.
- [Examples](reference/examples.md): every runnable spec in the repository with what it shows and what it needs,
  generated from the specs.
- [Built-in worlds](reference/worlds.md): the worlds in the SDK, each with its rules, actions, knobs,
  budget, policies and parity fixture, generated from the registry.
- [The swarm spec](reference/spec.md): `openswarm.toml` key by key, with types, ranges and defaults.
- [A project's files](reference/project-layout.md): `openswarm.toml`, `openswarm.lock`, where keys and state live.
- [The run record](reference/run-record.md): every file in `runs/<run>/`, what it proves, the export.
- [Host requirements](reference/host-requirements.md): what each machine needs, with the command that checks it.
- [Agent clients](reference/clients.md): scripted, Nanocodex, `command`; model ids and launch rows.
- [CooperBench adapter](COOPERBENCH.md): private patch submissions, independent grading and experiment evidence.
- [Target plugins](reference/target-plugins.md): the allowlist and the `openswarm.target/1` protocol.
- [Refusals](reference/refusals.md): every code the host workflow refuses with (`run --on`, `ps`, `logs`, `stop`,
  `down`, `openswarm-host`), what each means and the fix; the binary's exit statuses.
- [Environment variables](reference/environment.md).
- [Glossary](reference/glossary.md).
- [FAQ](reference/faq.md).
- [The agent API](../rust/docs/SPEC.md#41-agent-api-guest--edge--world-json-over-http11): the routes a client
  inside a guest calls (`/world/rules`, `/world/view`, `/world/act`, `/world/messages`, `/world/wait`, `/mcp`, `/v1/*`),
  with their limits; owned by the SPEC.
- [The Live API](specs/LIVE_API.md): `openswarm.events/1`, routes and event shapes.
- [The archive contract](specs/ARCHIVE_CONTRACT.md): `openswarm.archive/1`, the four operations any archive service
  implements: register a host, grant an upload, push a run, gate a teardown.
- [Performance data](specs/PERF_DATA.md): `openswarm.perf/2`, the diagnostic records probes write and the samples,
  observations, entities, spans, coverage and benchmark files the collector and gateway leave in a run, with
  [conformance fixtures and a checker](specs/perf-data-fixtures/README.md); draft for the performance work's review.
- [Validation](VALIDATION.md): the shared resolver, typed parameters, profile differences and migrations.
- [Native kits](NATIVE_KITS.md): reusing built artifacts across runs; `pack`, `verify`, `fork`, `plan`, `prepare`.
- [World drives](WORLD_DRIVES.md): how a custom world reaches a native run.
- [Guest images without Docker](GUEST_IMAGES_NIX.md): the Nix flake, reproducibility, the kit's images.
- [Models](MODELS.md): the model gateway's usage records and the retirement of the legacy broker.
- The Rust workspace's own pages, one per subsystem: [`src/rust/docs/`](../rust/docs/README.md): the
  [SPEC](../rust/docs/SPEC.md), [edge](../rust/docs/EDGE.md), [gateway](../rust/docs/GATEWAY.md), [world
  server](../rust/docs/WORLD-SERVER.md), [guest](../rust/docs/GUEST.md), [sandboxes](../rust/docs/SANDBOXES.md),
  [running](../rust/docs/RUNNING.md), [worlds SDK](../rust/docs/WORLDS.md), [benchmarks](../rust/docs/BENCHMARKS.md).

## Status and roadmap

- [STATUS.md](STATUS.md): built, proven and open, by profile and by area, with dated numbers.
- [PRODUCT_ROADMAP.md](PRODUCT_ROADMAP.md): the active shipping order, S0 to S11, and its ledger.
- [ROADMAP.md](ROADMAP.md): the acceptance gates that remain binding, R1 to R10.
- [RUST_MIGRATION.md](RUST_MIGRATION.md): the migration from the Python runtime, gates M0 to M8, the coexistence
  contract, the gate ledger.
- [WORLD_UX.md](WORLD_UX.md): the researcher-path design, its slices and their status.
- [SECURITY_GATES.md](SECURITY_GATES.md): the legacy runtime's control audit, the list the Rust runtime had to match.

## Contributing

- [CONTRIBUTING.md](../../CONTRIBUTING.md): checks, definition of done, trust-model invariants, branches.
- [STYLE.md](STYLE.md): how a page here is written; one owner per fact; the checks.
- [Repository layout](contributing/repo-layout.md): every crate in one sentence, grouped by component; the Python
  trees around the workspace; how a change flows from a branch to `main`.
- [RUST_STANDARDS.md](RUST_STANDARDS.md): the pinned formatter, lints and architecture conventions.
- [SMITHERS.md](SMITHERS.md): the canonical check graph, its targets and receipts.
- [DEPENDENCIES.md](DEPENDENCIES.md): the dependency advisory audit procedure.
- [Imported release notes](../rust/docs/RELEASING.md): an imported donor document kept as input for S7; not an
  active OpenSwarm release procedure.
- [The newcomer end-to-end test](../e2e/newcomer/README.md): the scripted journey and the simulated first-time user.

## Design

Decision records and contracts for contributors. Each carries a status line; the `RUST_*` pages were written as
the migration's slices and record what was decided and why.

- Decisions: [Rust core, Python worlds](../rust/docs/adr/0001-rust-core-python-worlds.md) · [no network in
  guests](../rust/docs/adr/0002-no-network-in-guests.md) · [our own gateway](../rust/docs/adr/0003-own-gateway.md) ·
  the original design note.
- The guest: [RUST_GUEST.md](RUST_GUEST.md) (three identities) · [RUST_WORLD_GUESTS.md](RUST_WORLD_GUESTS.md) ·
  [RUST_SNAPSHOTS.md](RUST_SNAPSHOTS.md) (warm starts, disabled by default).
- The host: [RUST_NATIVE_CONTROLLER.md](RUST_NATIVE_CONTROLLER.md) · [RUST_SERVICE_COMPOSITION.md](RUST_SERVICE_COMPOSITION.md) ·
  [RUST_ADMISSION.md](RUST_ADMISSION.md) · [RUST_LIFECYCLE.md](RUST_LIFECYCLE.md) ·
  [RUST_LIFECYCLE_IMPLEMENTATION.md](RUST_LIFECYCLE_IMPLEMENTATION.md) · [RUST_RECOVERY.md](RUST_RECOVERY.md).
- Records and money: [RUST_RECORDING.md](RUST_RECORDING.md) · [RUST_ACCOUNTING.md](RUST_ACCOUNTING.md).
- Boundaries: [RUST_ENGINE_BOUNDARY.md](RUST_ENGINE_BOUNDARY.md).
- Figures: [`figures/`](figures/) holds the host architecture figure's sources.

## Legacy

The Python runtime's documents, moved to [`legacy/`](legacy/), each with a header naming what replaced it. They
describe `src/openswarm/` and are kept as the compatibility reference: [SANDBOX](legacy/SANDBOX.md) ·
[NETWORK](legacy/NETWORK.md) · [CONTROL](legacy/CONTROL.md) · [CAPACITY](legacy/CAPACITY.md) ·
[SERVICES](legacy/SERVICES.md) · [RUNTIME_BROKER](legacy/RUNTIME_BROKER.md) · [RUNNER](legacy/RUNNER.md) ·
[ADAPTERS](legacy/ADAPTERS.md) · [RECORDING](legacy/RECORDING.md) ·
[RECORDING_TRANSFER](legacy/RECORDING_TRANSFER.md) · [REPLICATION](legacy/REPLICATION.md) · [MTLS](legacy/MTLS.md) ·
[DISTRIBUTED_BRIDGE](legacy/DISTRIBUTED_BRIDGE.md) · [GUEST_WORLDS](legacy/GUEST_WORLDS.md) ·
[PROTOCOLS](legacy/PROTOCOLS.md) · [COMPATIBILITY](legacy/COMPATIBILITY.md) · LAB ·
[KVM_TIMER_ACCOUNTING](legacy/KVM_TIMER_ACCOUNTING.md) · [ROADMAP_LEGACY](legacy/ROADMAP_LEGACY.md) ·
[RELEASING](legacy/RELEASING.md). Provenance of the imported Rust files: [`imports/`](imports/claude.json).
