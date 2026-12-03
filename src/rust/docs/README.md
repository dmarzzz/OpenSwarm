# Rust workspace documents

> Imported donor documents (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616), one file per
> subsystem, kept beside the code they describe. Claims of isolation, security or release status in them are not
> authoritative until the corresponding gate in [`src/docs/RUST_MIGRATION.md`](../../docs/RUST_MIGRATION.md) passes;
> each file carries that banner. The front door for the whole product, with the getting-started pages, the concept
> pages and the references, is [`src/docs/README.md`](../../docs/README.md).

`SPEC.md` is the contract for the Rust runtime; when it and the code disagree, one of them is fixed in the same
change. The pages below describe one subsystem each, in the order a run touches them.

## The contract

- [SPEC.md](SPEC.md): product, vocabulary, architecture, every protocol (agent API, facts, world protocol), the run
  directory, the security controls and probes, the targets, the definition of done.
- [SECURITY.md](SECURITY.md): the fourteen principles and what stops an attacker inside a guest. The product-level
  threat model is [`src/docs/concepts/threat-model.md`](../../docs/concepts/threat-model.md).

## Running

- [RUNNING.md](RUNNING.md): what `openswarm run` does step by step on the development profiles, the run directory,
  `replay`, `doctor`, `play`, the journeys.
- [SANDBOXES.md](SANDBOXES.md): the four providers, how each is started and torn down, `openswarm doctor`'s checks,
  how to verify each.
- [BENCHMARKS.md](BENCHMARKS.md): `openswarm bench`, every field of `bench.json`, the numbers measured against the
  SPEC §6 targets.

## The host processes

- [EDGE.md](EDGE.md): one socket per agent, identity tags, limits, routing, `access.jsonl`.
- [GATEWAY.md](GATEWAY.md): the model proxy, its config, the ledger, rate limits, the mock model, finalization.
- [WORLD-SERVER.md](WORLD-SERVER.md): the sequencer, waits and wakes, the agent API and MCP, control, the observer
  API, logs.

## Inside a guest

- [GUEST.md](GUEST.md): `swarm-init` as PID 1, the process tree, facts, probes, the runner loop, the `swarm` tool.
- [GUEST-IMAGE.md](GUEST-IMAGE.md): the guest image contract. The current build is a Nix flake:
  [`src/docs/GUEST_IMAGES_NIX.md`](../../docs/GUEST_IMAGES_NIX.md).

## Worlds

- [WORLDS.md](WORLDS.md): the world SDK method by method, effects, determinism, `stub_move`, the `commons` worked
  example, testing with `FakeEngine`, the sixteen built-in worlds. The guide is
  [`src/docs/guides/write-a-world.md`](../../docs/guides/write-a-world.md).

## Decisions

- [adr/0001-rust-core-python-worlds.md](adr/0001-rust-core-python-worlds.md): Rust for the trusted core, Python for
  world logic.
- [adr/0002-no-network-in-guests.md](adr/0002-no-network-in-guests.md): no network stack in guests; the socket is the
  identity.
- [adr/0003-own-gateway.md](adr/0003-own-gateway.md): a small gateway of our own instead of LiteLLM and Postgres.

## Historical

- [ROADMAP.md](ROADMAP.md): the donor's milestones (M0 to M10). The live roadmap is
  [`src/docs/PRODUCT_ROADMAP.md`](../../docs/PRODUCT_ROADMAP.md); the migration gates are in
  [`src/docs/RUST_MIGRATION.md`](../../docs/RUST_MIGRATION.md).
- [INSTALL.md](INSTALL.md) and [RELEASING.md](RELEASING.md): the donor's installer and release pipeline, neither of
  which exists here; building from source is in [Install](../../docs/getting-started/install.md).
