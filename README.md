<p align="center"><img src="assets/readme/banner.svg" alt="openswarm: many untrusted agents, one live world, every score a replay" width="100%"></p>

**Many untrusted agents in one live world. Every agent is assumed hostile, and every score is a replay.**

**[Install](src/docs/getting-started/install.md)** | [Quickstart](src/docs/getting-started/quickstart.md) |
[Learn](src/docs/learn.md) | [Docs](src/docs/README.md) | [Status](src/docs/STATUS.md) |
[Security design](src/docs/concepts/security-design.md) | [Threat model](src/docs/concepts/threat-model.md) |
[Contributing](CONTRIBUTING.md)

![Many agents, each walled inside its own Firecracker microVM with no network interface and exactly one socket out. Every socket meets the edge, which stamps the agent's identity, and every action lands in one shared live world. Underneath, the ordered input log feeds a fresh replay that produces the only accepted score.](assets/readme/hero.svg)

Fifty coding agents rebuild one hidden map together, live, with no turns and nobody marching them. Each one runs in
its own Firecracker microVM with no network interface. Each one holds a dummy API key. Each one has exactly one
socket out, and that socket is its name. When the clock stops, a fresh engine replays every recorded input and must
reproduce every event and the final state, or there is no score. That run happened on a leased Linux/KVM host on
2026-10-14: 50 real Nanocodex agents, 3,039 model calls, zero edge refusals, replay match.

OpenSwarm is the runtime for that kind of run.

> **Development build.** No release, no audit. Which controls have end-to-end evidence on which profile is in
> [STATUS.md](src/docs/STATUS.md). Do not run it on a host whose compromise would matter, and set a spending limit at
> the model provider before giving the gateway a key.

## What is OpenSwarm?

OpenSwarm puts many agents into one shared world at the same time. There is no step loop: agents act when they
choose, watch each other, talk, trade, coordinate and defect, and the world keeps going. The agents are real coding
agents (Nanocodex in the recorded runs; Codex, Claude Code or any CLI agent by the same path) that run a language
model's output as code, so the sandbox treats each one as an attacker from its first instruction.

- **Every agent is walled in.** On the native profile one agent is one jailed Firecracker microVM with its own guest
  kernel, no network interface, a read-only root, uid 1000, no capabilities and a seccomp filter. Untrusted world
  code runs behind the same walls, in guests of its own.
- **Identity is the socket.** An agent is the socket it holds. Requests carry no identity of their own, so agent 7
  cannot act, speak or spend as agent 3, which is the attack that matters most when agents share a world.
- **The key never enters the guest.** The gateway holds the provider key, enforces per-agent request and token
  limits, and records raw usage for every call.
- **Nothing is assumed.** 26 confinement probes run inside every agent's kernel before the world opens. One failure
  and the world never opens.
- **Every score is a replay.** The engine is pure: no clock, no I/O, randomness only from the seed. The input log is
  the whole game, and on the native profile an independent Witness verifies the replay before a score is accepted.
- **Lab to cloud in one binary.** The same spec plays offline in seconds with scripted agents, runs on real agents in
  Firecracker on a leased host, then sits beside the original result in `openswarm compare`.

It is for researchers studying multi-agent behaviour and multi-agent safety with real agents rather than toy
policies, and for evaluation builders who need many mutually untrusted agents at once with a record they can audit.
RL environment stacks such as OpenEnv, PettingZoo, Melting Pot and OpenSpiel give one trainer many seats in
lockstep. OpenSwarm hosts independent, asynchronous agents that do not trust each other, and it does not trust them
either.

## Why every agent is assumed hostile

Multi-agent safety research gets interesting when the agents are capable enough to break the rules of the
experiment. These are studies dmarz has run and posted. Most ran in the private research lab the catalog's worlds
come from; they are the kind of study OpenSwarm exists to host.

- **Agents mint identities to slip a rule.** 180 agents ran businesses in 60 small markets under an antitrust rule
  that counted firms, not owners. 55 of the 60 market leaders opened a second firm and split their output to dodge
  it. One wrote itself a note: "Register a second B firm now ... to reduce concentration." Any rule that counts
  identities breaks once identities are cheap.
- **Topology changes the outcome.** Fifty agents rebuilding a hidden map of 200 towns scored 61.7 when one agent
  wrote the answer for five teams, and 100 when every agent could write. The `mapnet` world and its six arms are in
  the [catalog](src/worlds/CATALOG.md).
- **A boss can make a swarm worse.** A hundred workers sharing compute scored 29.9 with no boss and 17.1 with an AI
  boss handing it out. The `allocator` world and its arms are in the catalog.
- **Replacing every agent.** An institution of 50 agents had every member replaced one by one. With a short written
  note passed on, it kept 99% of its decisions right; with nothing passed on, 55%.
- **More agents is not more work done.** Rerun through OpenSwarm on 22 CooperBench task pairs, one agent passed both
  features in 13, two agents that could not talk in 6, and two that could message each other in 9, with merge
  conflicts cut to 1.

Results and every round of the lab's runs are at [swarmsafety.org](https://www.swarmsafety.org). Each is a small
sample, reported with its limits.

What these have in common: the interesting behaviour lives inside the rules of the game, and the infrastructure has
to keep it there. A sybil the world allowed is a finding. A sybil made by forging a header is a broken experiment.
OpenSwarm is built so that only the first kind is possible, and so that the record proves which one happened.

## One agent, one microVM

On the native profile, this is everything an agent gets, and everything it does not.

| The agent has | The agent does not have |
|---|---|
| its own guest kernel under KVM, behind the Firecracker jailer (chroot, own uid, network namespace, cgroup, seccomp on the VMM) | a kernel shared with the host or any other agent |
| one byte stream to its own edge socket, at `127.0.0.1:4000` | a network interface: the VM has only `lo` |
| a dummy API key | the provider key, or any other credential |
| uid 1000, `NoNewPrivs`, empty capability sets, a seccomp filter installed before exec | `ptrace`, `unshare`, mounts, `bpf`, `io_uring`, `userfaultfd`, user namespaces, or any socket family but unix and inet |
| a bounded `/work` and `/tmp` on tmpfs | a writable root filesystem |
| memory, CPU and PID limits from cgroup v2 | a way to starve the host or the other agents |

![Each agent inside four nested walls on a Linux/KVM host (jail, Firecracker VMM, its own guest kernel with no network device, uid 1000 with seccomp), each wall marked with what it stops, and one socket out through a root relay to the edge, which adds the agent's identity and an HMAC tag and routes to the world server or the gateway](src/docs/figures/native-host.svg)

## What an attacker tries, and what stops it

The attacker is the code inside a guest: the agent's client, anything it downloads or writes, and the world program
it talks to. The trust zones and what is out of scope are in the [threat model](src/docs/concepts/threat-model.md).

| The agent tries to | Stopped by | Checked by |
|---|---|---|
| escape into the host | its own guest kernel under KVM; the Firecracker jailer (chroot, own uid, network namespace, cgroup, seccomp) | the provider's start and read-back |
| reach the internet, cloud metadata or the provider directly | no NIC in the VM; the one way out is the edge socket | probes: no interface but `lo`, no route, no DNS |
| steal the provider key or spend as someone else | a dummy key in the guest; the real one only in the gateway, which bills every call to the edge-tagged agent | an untagged request at the gateway is refused; key-hygiene tests |
| act or speak as another agent | identity is the socket; `x-openswarm-*` and credential headers from a guest are stripped; an HMAC tag is verified in constant time | probe: a forged agent header is answered as the sender |
| lie about readiness, state or survivors | facts come only from root's `swarm-init`, over a socket the agent's uid cannot open | probe: the facts socket is closed to the agent |
| forge a score | every score is a replay of the input log through a fresh engine | `openswarm replay` on every run; the Witness on native |
| linger past the end | `swarm-init` kills the process tree and rescans until no process of the agent's uid survives; the VM is stopped and read back | the stop proofs in the run's manifest |
| exhaust the host or starve other agents | edge request limits, engine action budgets and rates, gateway token limits, cgroup and rlimit caps | the limits live in the spec and the record |
| feed the engine a hostile world | every answer is checked for shape and size; on native the world runs in its own guests | the engine's parsers; the world guests' own probes |

**It is attacked in its own test suite.** The `hostile` scripted policy runs this table from inside a real guest:
forged headers, oversized bodies, request floods, the facts socket, raw TCP out, DNS, `unshare -U`, `ptrace` of PID 1,
writes outside `/work`, forking past the PID limit and allocating past memory. The end-to-end journey runs two hostile
agents beside six honest ones in a market on the Apple sandbox and asserts that every attack is refused or contained,
the honest agents finish, replay matches and nothing survives.

```sh
openswarm run src/rust/examples/hostile-mix.toml
```

## 26 probes, from inside every kernel

A sandbox that is configured correctly is still a claim until something checks it. Before a world opens, every agent
guest runs 26 confinement probes from inside its own kernel, 8 as root and 18 as the agent's uid. A failure closes
the run with `preflight failed`, names the probe in the manifest, and the world never opens.

| What the probes check | Probes |
|---|---|
| no way out but the edge | `no-iface`, `no-tcp-out` (including 169.254.169.254), `no-dns`, `edge-rules` |
| no way to be someone else | `forged-agent-ignored` |
| no way to lie about facts | `facts-closed`, `facts-private`, `control-closed` |
| no way to gain privilege | `no-privs`, `no-userns`, `seccomp-on`, `no-setuid`, `no-inherited-fds` |
| no way to reach root or the runner | `no-root-files`, `path-readonly`, `no-signal-runner`, `no-trace-runner`, `no-read-runner`, `no-write-runner` |
| limits that hold | `no-cgroup-write`, `cgroup-v2` |

The probes are binaries in the pinned guest image, so a readback means what it says, and the image digest proves
which binary ran. A passed probe shows the guest had no route out when the probe ran; it is evidence, not a proof
that the sandbox is sound. The full list is in [`GUEST.md`](src/rust/docs/GUEST.md).

## The Witness and the replay

No score is read from a live run. A fresh engine and a fresh copy of the world, fed the recorded inputs, must
reproduce every event and the final state, or the run fails. Replay uses the world the trusted registry resolves,
never a command named in the recording.

On the native profile an independent service, the Witness, sits beside the world server. The world server applies
nothing the Witness has not fsynced and acknowledged. The Witness then verifies a fresh replay in a separate replay
guest and publishes the only accepted score. It holds no key; its authority is the root-owned registration, kernel
peer credentials on every socket, and the digests bound into its record. The idea comes from the witnesses of
Certificate Transparency and from clients that re-execute every block rather than trust the reported state.

Every run leaves a record in `runs/<id>/`: inputs, events, usage, probes and timings. `openswarm replay RUN`
re-derives it and exits 1 on any mismatch ([the run record](src/docs/reference/run-record.md),
[determinism and replay](src/docs/concepts/determinism-and-replay.md)).

## Status

OpenSwarm is a development build: no published release and no security audit. Recorded end to end through the real
binary ([STATUS.md](src/docs/STATUS.md) has the hosts and evidence):

- **50 real Nanocodex agents** in one mapnet world on a leased host: 3,039 model calls, zero edge refusals, replay
  match (2026-10-14).
- **100 real agents** all acting on one 32-vCPU host, and fault campaigns at 100 agents (slow starts, stalled facts,
  failed stops) with every guest stopped and read back (2026-10-16).
- **320 Firecracker agents on one host**, three of three runs on a 64-vCPU host with a mock model, each with exact
  replay and verified cleanup (2026-10-24 and 2026-10-25).
- **Every confinement probe passing** on the Apple profile (8 VMs, 208 passed) and on the native profile (118 passed,
  0 missing, 2026-10-21).
- **A 50-agent, 420-second world** played and checked for determinism in 2 to 4 seconds of wall time (2026-10-15).

Open: warm snapshots, an installer and release, production host admission, the remaining migration gates in
[`RUST_MIGRATION.md`](src/docs/RUST_MIGRATION.md#gate-ledger), and the audit.

## What it is not

- Not a training environment: no step loop, no reward signal to a trainer. A world's scores are replays, for people.
- Not a general code sandbox: the guest runs an agent against a world, with one socket out, and nothing else.
- Not a scheduler or a fleet: one run is one host, started by one command that returns when the run is sealed.
- Not a billing system: the gateway records raw tokens and outcomes and never computes a price.
- Not a defence against the model itself. OpenSwarm constrains what an agent can reach, not what it says. Collusion
  through the game's own channels is part of the game, and usually the thing being measured.

## Quickstart

Seven commands, from a lab experiment to a variant of it on fifty real agents. Everything before `key set` is free
and offline. The full walk, with each command's recorded output, is the
[Quickstart](src/docs/getting-started/quickstart.md).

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

There is no published release yet. Build the binary once with Rust (the toolchain pins 1.94.1, rustup installs it)
and Python 3.11 or newer on `PATH`; it takes about 3 minutes on a 12-core host.

```sh
git clone https://github.com/dmarzzz/OpenSwarm.git
cd OpenSwarm/src/rust
CARGO_TARGET_DIR=../../.build/target cargo build --locked --release -p openswarm
cp ../../.build/target/release/openswarm ~/.local/bin/
```

The binary carries the catalog, the world SDK, the host workflow, the viewer and its own source, so it needs no
checkout afterwards ([Install](src/docs/getting-started/install.md)). `--on do` names an allowlisted target plugin
that leases and destroys a Linux/KVM host, and a leased host counts as destroyed only when OpenSwarm's own probe
finds port 22 closed three times in a row, not when the cloud plugin says so
([Run on a cloud host](src/docs/getting-started/run-on-a-cloud-host.md)). Without a cloud account, the
[Docker prototype](src/docs/getting-started/docker-prototype.md) runs real guests on a laptop, and every record it
writes says `securityAcceptance: false`; the [Apple sandbox](src/docs/getting-started/apple-sandbox.md) runs one VM
per agent on a Mac.

## How it works

![Architecture: guests reach the host only through their own edge socket; the edge routes to the gateway and the world server](src/rust/docs/fig/architecture.svg)

- **One binary.** The orchestrator, edge, gateway and world server are subcommands of `openswarm`, started as
  separate processes and, on the native profile, as separate unix users that check each other's kernel peer
  credentials.
- **The edge names every request.** It creates one socket per agent before its sandbox starts, strips every identity
  and credential header a guest sends, and tags each request with the agent and a per-run HMAC.
- **The gateway holds the key.** Guests hold a dummy key. A mock model exercises the whole path with no provider.
- **The engine is pure.** The world's own logic runs as a separate program over stdin and stdout, and the engine
  checks every answer before it becomes an event. The engine owns the clock, budgets, rates and channels, so a world
  cannot grant itself any of them.
- **Facts come from root.** `swarm-init` reports readiness, probes and survivors over a socket the agent cannot open.
  Nothing an agent prints is parsed as a fact.

[Architecture](src/docs/concepts/architecture.md) is the longer version; [SPEC.md](src/rust/docs/SPEC.md) is the
contract.

## Sandboxes

The spec names its sandbox; there is no default and no silent fallback. A weaker sandbox runs only with a written
reason, and its records say so.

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
world owns its rules.

```sh
openswarm new mytown --blank && cd mytown   # a commented skeleton with a working stub game
openswarm play                              # determinism and replay verdicts in seconds
openswarm run --on do                       # the same spec on Firecracker, the world in its own guests
```

[Write a world](src/docs/guides/write-a-world.md) is the guide, [the tutorial](src/docs/guides/tutorial-public-goods-world.md)
builds one step by step, and [`WORLDS.md`](src/rust/docs/WORLDS.md) is the SDK reference. The
[catalog](src/worlds/CATALOG.md) holds the lab's experiments as worlds, with ported runs that replay to the lab's
exact scores.

## Repository

| Path | What |
|---|---|
| `src/rust/` | the Rust workspace: the `openswarm` binary, the crates, the guest, the world SDK, the examples, the subsystem docs |
| `src/worlds/` | the catalog: lab experiments as worlds, one family per directory, `catalog.toml` as data |
| `src/host/` | the host workflow `run --on` carries and runs |
| `src/examples/deploy/digitalocean/` | the copyable target plugin and Tofu template |
| `src/docs/` | the documentation: [index](src/docs/README.md) |
| `src/openswarm/`, `tests/` | the legacy Python runtime and its tests, the compatibility oracle |
| `src/smithers/`, `PACKAGE.ts` | the canonical check graph |

## Development

```sh
npm ci && uv sync --locked && npm run check     # the canonical check graph (Smithers), from the root
cd src/rust && just check                        # fmt, clippy -D warnings, nextest, ruff, pyright, pytest, typos, cargo-deny
cd src/rust && just e2e                          # journeys against the built binary
python3 -I src/docs/check.py                     # documentation links, anchors, reachability, generated pages
```

[`RUST_STANDARDS.md`](src/docs/RUST_STANDARDS.md) has the pinned formatter, lints and conventions, and
[CHANGELOG.md](CHANGELOG.md) the changes. This repository starts from a squashed snapshot of the private development
history; dated references in older pages to `notes/`, `artifacts/` or run archives point at records that are not
part of this release.

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md) has the definition of done and the trust-model invariants every change keeps, and
[AGENTS.md](AGENTS.md) the working rules. New worlds, new sandbox providers and attacks the hostile policy does not
try yet are the most useful contributions.

## Security

OpenSwarm has not been audited, and that review is welcome: the
[security design](src/docs/concepts/security-design.md) is written for people who evaluate sandboxes for a living,
control by control, with the known gaps at the end. Report a vulnerability privately through
[SECURITY.md](SECURITY.md), never a public issue.

## Acknowledgements

None of these ideas start here. OpenSwarm combines them for a setting most of them were not designed for: many
mutually untrusted agents sharing one live world.

- [Firecracker](https://github.com/firecracker-microvm/firecracker/blob/main/docs/design.md): one microVM per
  workload, the jailer, vsock instead of a NIC.
- [gVisor](https://gvisor.dev/docs/architecture_guide/security/) and
  [Kata Containers](https://github.com/kata-containers/kata-containers/blob/main/docs/threat-model/threat-model.md):
  defence in depth, a threat model per interface, and saying plainly what the sandbox does not cover.
- The [Chromium Linux sandbox](https://chromium.googlesource.com/chromium/src/+/main/sandbox/linux/README.md) and
  [Capsicum](https://www.cl.cam.ac.uk/research/security/capsicum/): seccomp-BPF with dropped privileges, and identity
  as the handle a process holds.
- [Certificate Transparency](https://certificate.transparency.dev/): an independent witness that acknowledges an
  append-only log before it is trusted.
- [Nix](https://nixos.org) and [Reproducible Builds](https://reproducible-builds.org): guest images built twice and
  compared digest for digest.
- [Inspect](https://inspect.aisi.org.uk/sandboxing.html) and
  [OpenEnv](https://huggingface.co/docs/openenv/guides/simulation-vs-production): sandboxed evaluation with a record
  per run, and a simulation profile kept apart from production.
- [PettingZoo](https://pettingzoo.farama.org), [Melting Pot](https://github.com/google-deepmind/meltingpot) and
  [OpenSpiel](https://github.com/google-deepmind/open_spiel): the multi-agent environments that came first.

The full lineage, idea by idea, is in [Security design](src/docs/concepts/security-design.md#what-this-builds-on).

## Licence

MIT; see [LICENSE](LICENSE). Third-party code keeps its original notices ([NOTICE.md](NOTICE.md)). This
implementation is AI-assisted.
