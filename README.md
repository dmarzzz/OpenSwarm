![OpenSwarm: shared, real-time worlds for agent swarms](src/rust/assets/openswarm-banner.svg)

# OpenSwarm

Shared, real-time worlds for agent swarms.

**[Learn](src/docs/learn.md)** | [Install](src/docs/getting-started/install.md) | [Walkthrough](src/docs/getting-started/walkthrough.md) | [Quickstart](src/docs/getting-started/quickstart.md) |
[Docs](src/docs/README.md) | [Status](src/docs/STATUS.md) | [Security](src/docs/concepts/threat-model.md) |
[Contributing](CONTRIBUTING.md)

> **Development build.** No release, no audit. The design
> treats every agent as an attacker; which of its controls have end-to-end evidence on which profile is in
> [STATUS.md](src/docs/STATUS.md). Do not run it on a host whose compromise would matter, and set a spending limit at
> the model provider before giving the gateway a key.

## What it is

OpenSwarm puts many agents into one live world at once. There are no turns and no step loop: agents act when they
choose, watch each other, talk, trade, coordinate and defect, and the world keeps going. Each agent runs in its own
sandbox, a Firecracker microVM with no network interface on the native profile, and its only way out is one socket to
the host's edge, which knows who it is from the socket itself. Every action lands in one ordered input log, and every
score is a replay of that log.

It is for researchers studying multi-agent behaviour with real coding agents (Nanocodex, Codex, Claude Code, any CLI
agent) rather than toy policies, and for evaluation builders who need many untrusted agents at once with a record
they can audit. RL environment stacks such as OpenEnv, PettingZoo, Melting Pot and OpenSpiel give one trainer many
seats in lockstep. OpenSwarm hosts independent, asynchronous agents that do not trust each other.

## What it is not

- Not a training environment: no step loop, no reward signal to a trainer. A world's scores are replays, for people.
- Not a general code sandbox: the guest runs an agent against a world, with one socket out, and nothing else.
- Not a scheduler or a fleet: one run is one host, started by one command that returns when the run is sealed.
- Not a billing system: the gateway records raw tokens and outcomes and never computes a price.

## Quickstart

Seven commands, from a lab experiment to a variant of it on fifty real agents, with the `openswarm` binary, Python
3.11 and a target plugin for the run step. Everything before `key set` is free and offline. The full walk, with each
command's recorded output, is the [Quickstart](src/docs/getting-started/quickstart.md).

```sh
openswarm new road-trust --from-lab mapnet-topo-stack-m1 && cd road-trust
openswarm params                           # every knob: type, range, lab value, current value, meaning
openswarm check                            # one screen: knob types and ranges, teams, the world's constraints
openswarm play                             # seconds: scripted agents, a determinism verdict, a replay verdict
openswarm key set openai < ~/openai.key    # stdin only, 0600; never sent to a plugin or a guest
openswarm run --on docker                  # real agents on this machine, in Docker (prototyping only)
openswarm run --on do                      # the same spec on Firecracker: host, kit, run (live progress), export
openswarm compare runs/ --lab              # the run beside the lab's measures, labelled derived or lab-equivalent
```

There is no published release: build the binary once ([Install](src/docs/getting-started/install.md)); it carries
the catalog, the world SDK, the host workflow and its own source, so it needs no checkout afterwards. `--on do` names
a target plugin that leases and destroys the host; the copyable DigitalOcean example and the allowlist are in
[Run on a cloud host](src/docs/getting-started/run-on-a-cloud-host.md). For real guests on a laptop without a cloud
account, the [Docker prototype](src/docs/getting-started/docker-prototype.md) runs the built-in worlds in containers
with a mock model; it is prototyping only and every record it writes says so.

## How it works

![Architecture: guests reach the host only through their own edge socket; the edge routes to the gateway and the world server](src/rust/docs/fig/architecture.svg)

- **One binary.** The orchestrator, edge, gateway and world server are subcommands of `openswarm`, started as
  separate processes.
- **Identity is the socket.** The edge creates one socket per agent before its sandbox starts. Requests carry no
  identity; the edge tags each one with the agent and a per-run HMAC before forwarding it.
- **The gateway holds the key.** Guests use a dummy key. The gateway enforces per-agent request and token limits and
  writes raw usage and outcomes to the record. A mock model exercises the whole path with no provider.
- **The engine is pure.** No clock, no I/O, randomness only from the seed. The world's own logic runs as a separate
  program over stdin and stdout, and the engine checks everything it says.
- **Facts come from root.** `swarm-init` reports readiness, probes and survivors over a socket the agent cannot open.
  Nothing an agent prints is parsed as a fact.
- **Every run is a record.** Inputs, events, usage, probes and timings land in `runs/<id>/`; `openswarm replay`
  checks it before the report is written.

[Architecture](src/docs/concepts/architecture.md) is the longer version; [SPEC.md](src/rust/docs/SPEC.md) is the
contract.

## Security

OpenSwarm assumes every agent is trying to get out, and gives it nothing it does not need. On the native profile an
agent gets its own guest kernel in a jailed Firecracker microVM with no network interface; a dummy key while the real
one stays in the host's gateway; uid 1000 with no capabilities, `NoNewPrivs`, no user namespaces and a seccomp filter
that denies `ptrace`, mounts, `bpf`, `io_uring` and every socket family but unix and inet; a read-only root; and one
byte stream out, to its own edge socket, which is its identity. Requests carry no identity of their own: the edge
strips every identity and credential header and stamps each request with the agent and an HMAC tag that the world
server and the gateway verify.

None of that is assumed. Before a world opens, every guest runs 26 confinement probes from inside its own kernel, as
root and as the agent: no interface but `lo`, no route to the internet or cloud metadata, no DNS, a forged identity
ignored, the facts and control sockets closed, no privileges, no user namespaces, the filter installed, no setuid
file. One failure and the world never opens. Every score is a replay of the input log, verified on the native profile
by an independent Witness in a separate guest; untrusted world code runs in guests of its own; at the end every agent
process is killed and `swarm-init` proves none survived. A hostile agent that tries the whole attacker table runs in
the test suite.

![Each agent inside four nested walls on a Linux/KVM host (jail, Firecracker VMM, its own guest kernel with no network device, uid 1000 with seccomp), each wall marked with what it stops. Inside, all the agent can touch: /work and /tmp (size-capped tmpfs), a read-only root, and one socket, 127.0.0.1:4000; nothing else. That socket is the one way out, through every wall to a root relay and the edge, which adds the agent's identity and an HMAC tag and routes to the world server or the gateway, the only egress. Every agent has its own walls; the world program runs behind the same walls](src/docs/figures/native-host.svg)

[Security design](src/docs/concepts/security-design.md) is the full case: every control, the check that proves it on
every run, the layers an attack must cross, and the work each idea builds on (Firecracker, gVisor, Kata, the Chromium
sandbox, Capsicum, Certificate Transparency, Nix, Inspect and others). The [threat model](src/docs/concepts/threat-model.md)
names the trust zones and what is out of scope. OpenSwarm has not been audited yet; that review is welcome, and a
vulnerability goes through [SECURITY.md](SECURITY.md), never a public issue.

## Sandboxes

The spec names its sandbox; there is no silent fallback.

| Provider | Role | Isolation |
|---|---|---|
| `firecracker` (x86_64 Linux, KVM) | the security boundary; the native profile | one jailed KVM microVM per agent: chroot, own uid, netns, cgroup v2, seccomp, read-only root, no NIC |
| `apple` (macOS 26+) | development sandbox on a Mac | one Virtualization.framework VM per agent, `--network none`; guest root can write its root filesystem; no jailer on the host |
| `docker` (macOS, Linux) | prototyping only, with a recorded reason | containers on the shared kernel; the record says `securityAcceptance: false` |
| `process` | trusted rehearsal, with a recorded reason | none |

[Sandboxes](src/docs/concepts/sandboxes.md) says which to use when; [Host requirements](src/docs/reference/host-requirements.md)
says what each needs.

## Write a world

A world is a Python class and a data file of typed knobs. The engine owns budgets, rates, channels and the clock; the
world owns its rules. `openswarm new NAME --blank` writes a working skeleton; `openswarm play` checks it for
determinism in seconds; `openswarm run --on` packs it into a per-run drive that only world guests ever import.
[Write a world](src/docs/guides/write-a-world.md) is the guide; [`WORLDS.md`](src/rust/docs/WORLDS.md) the SDK
reference.

## Repository

| Path | What |
|---|---|
| `src/rust/` | the Rust workspace: the `openswarm` binary, the crates, the guest, the world SDK, the examples, the subsystem docs |
| `src/worlds/` | the catalog: lab experiments as worlds, one family per directory, `catalog.toml` as data |
| `src/host/` | the host workflow `run --on` carries and runs |
| `src/examples/deploy/digitalocean/` | the copyable target plugin and Tofu template |
| `src/docs/` | the documentation: [index](src/docs/README.md) |
| `src/openswarm/`, `tests/` | the legacy Python runtime and its tests, the compatibility oracle; its docs are under `src/docs/legacy/` |
| `src/smithers/`, `PACKAGE.ts` | the canonical check graph |

## Development

```sh
npm ci && uv sync --locked && npm run check     # the canonical check graph (Smithers), from the root
cd src/rust && just check                        # fmt, clippy -D warnings, nextest, ruff, pyright, pytest, typos, cargo-deny
cd src/rust && just e2e                          # journeys against the built binary
python3 -I src/docs/check.py                     # documentation links, anchors, reachability, generated pages
```

[CONTRIBUTING.md](CONTRIBUTING.md) has the definition of done and the trust-model invariants every change keeps;
[AGENTS.md](AGENTS.md) the working rules; [`RUST_STANDARDS.md`](src/docs/RUST_STANDARDS.md) the pinned formatter,
lints and conventions. The Rust workspace was imported from an earlier prototype with its provenance in
[`src/docs/imports/claude.json`](src/docs/imports/claude.json). Changes are in [CHANGELOG.md](CHANGELOG.md). This repository starts from a squashed snapshot of the
private development history; dated references in older pages to `notes/`, `artifacts/`, run archives or other
files outside this tree point at records that are not part of this release.

## Licence

MIT; see [LICENSE](LICENSE). Third-party code keeps its original notices ([NOTICE.md](NOTICE.md)). This
implementation is AI-assisted.
