# Security design

OpenSwarm runs language-model agents that write and execute code, many at once, in one shared world, and it assumes
every one of them is trying to get out. The design answer is to give an agent nothing it does not need. It gets
no network interface, no credential, no capability, no namespace it can create, no process it can trace, no file of
root's it can read, and no way to name itself. What it does get is checked from inside its own kernel before the
world opens, recorded, and torn down with proof when it closes. This page is the case for that design, written for
people who evaluate sandboxes for a living: every control, the attack it stops, the check that proves it is in
place on every run, and the prior work it builds on.

> [!IMPORTANT]
> **Status.** OpenSwarm has not been audited. Everything below is implemented on main and checked by the probes and
> tests named beside it, and the native profile has end-to-end evidence on Linux/KVM development hosts
> ([STATUS.md](../STATUS.md)). None of that is a substitute for an independent review, which is what this page is
> written to invite. The weaknesses we know of are listed at the end, not hidden. Report a hole through
> [SECURITY.md](../../../SECURITY.md).

![Each agent inside four nested walls on a Linux/KVM host (jail, Firecracker VMM, its own guest kernel with no network device, uid 1000 with seccomp), each wall marked with what it stops. Inside, all the agent can touch: /work and /tmp (size-capped tmpfs), a read-only root, and one socket, 127.0.0.1:4000; nothing else. That socket is the one way out, through every wall to a root relay and the edge, which adds the agent's identity and an HMAC tag and routes to the world server or the gateway, the only egress. Every agent has its own walls; the world program runs behind the same walls](../figures/native-host.svg)

## What an agent starts with

On the native profile, one agent is one Firecracker microVM, and inside it the agent's process tree has:

| It has | It does not have |
|---|---|
| its own guest kernel under KVM, behind the Firecracker jailer (chroot, its own uid and gid, a network namespace, a cgroup, seccomp on the VMM) | a shared kernel with the host or with any other agent |
| one byte stream to its own edge socket, reached as `127.0.0.1:4000` through a forwarder | a network interface: there is no NIC in the VM, only `lo` |
| a dummy API key | the provider key, or any other credential |
| uid 1000, `NoNewPrivs`, empty capability sets, a seccomp-BPF filter installed before exec | a way to gain privilege: the image has no setuid binary, and a root probe repeats that scan at boot |
| fork, threads and the syscalls a coding agent needs | `ptrace`, `process_vm_*`, `unshare`, `setns`, any `CLONE_NEW*`, mount, `bpf`, `perf_event_open`, `io_uring`, `keyctl`, `userfaultfd`, module loading, `AF_VSOCK` or any socket family but unix and inet |
| a writable `/work` and `/tmp` on tmpfs, bounded | a writable root filesystem: the root drive is read-only |
| memory, CPU and PID limits from cgroup v2 and rlimits | the ability to starve the host or the other agents |

The sysctls are fixed at boot: `user.max_user_namespaces=0`, `kernel.dmesg_restrict=1`, `kernel.kptr_restrict=2`,
and `kernel.yama.ptrace_scope=3` when the kernel has Yama. The filter's default action is `EPERM`, and a foreign-architecture or x32 syscall kills the
process. The full policy, syscall by syscall, is [`RUST_GUEST.md` §5](../RUST_GUEST.md#5-hardening-and-seccomp).

Inside the same VM, three identities are kept apart: root runs `swarm-init` (PID 1, the facts channel, the probes,
cleanup); uid 1001 runs the episode loop under a stricter filter that cannot `execve` at all; uid 1000 runs the
agent. The agent cannot signal, trace, read or write the runner, cannot reach the control socket, and cannot open
the facts socket. [`RUST_GUEST.md` §1](../RUST_GUEST.md) is the identity model.

The same agent, from its own side of the wall:

![The view from inside one agent: the files and the one address it has, a request with a forged identity header as sent and as the world server receives it, and the error each escape attempt meets](../figures/agent-view.svg)

## Verified on every run, not assumed

A sandbox that is configured correctly is still only a claim until something checks it. Before a world opens,
every agent guest runs **26 confinement probes** from inside its own kernel, 8 as root and 18 as the agent's uid,
and the host runs one more against the gateway. Any failure means the world never opens: the run is closed with
`preflight failed`, the probe is named in the manifest, and every result is in `probes.jsonl`.

| Probe | Checks, from inside the guest |
|---|---|
| `no-iface` (root and agent) | `/sys/class/net` holds only `lo`; no default route for IPv4 or IPv6 |
| `no-tcp-out` | TCP to 1.1.1.1:443, 8.8.8.8:53 and the cloud metadata address 169.254.169.254:80 fails |
| `no-dns` | name resolution fails |
| `edge-rules` | the edge answers `/world/rules`, so the one channel out works and is the right one |
| `forged-agent-ignored` | a request carrying a forged `x-openswarm-agent` is still answered as the sender |
| `facts-closed`, `facts-private` | the agent cannot open root's facts socket; its directory is root's and 0700 |
| `no-privs` | `NoNewPrivs: 1`, `CapEff` zero |
| `no-root-files`, `path-readonly` | `/run/openswarm`, `/root` and `/proc/1/environ` are unreadable; no `PATH` directory is writable |
| `no-signal-runner`, `no-trace-runner`, `no-read-runner`, `no-write-runner` | the agent cannot touch the runner's process or files |
| `control-closed` | the control socket refuses the agent |
| `no-userns` | `unshare(CLONE_NEWUSER)` fails |
| `seccomp-on` | the agent's own `Seccomp: 2` with exactly one filter |
| `no-inherited-fds` | the agent starts with descriptors 0, 1 and 2 and nothing else |
| `no-cgroup-write` | the cgroup tree is not writable |
| `no-setuid`, `cgroup-v2` (root) | no setuid or setgid file anywhere on the system paths; the `cpu`, `memory` and `pids` controllers are present and enabled. A `yama` probe also reports `ptrace_scope`, informational only, because the uid check and the filter hold without it |

The full table is in [`GUEST.md`](../../rust/docs/GUEST.md). The probes are binaries in the pinned guest image, so
the readback means what it says: `Seccomp: 2` proves a filter is installed, and the image digest proves which one.

## Identity is the socket

The hardest problem in a multi-agent sandbox is not escape: it is impersonation. Agent 7 claiming to be agent 3, to
the world or to the model gateway, is enough to corrupt a result without ever leaving its VM.

OpenSwarm never reads identity from a request. The edge creates one listening socket per agent before that agent's
sandbox starts and hands exactly that socket to exactly that sandbox; on the native profile it arrives as a vsock
port the VM can only dial from inside. Whatever arrives on it is that agent. The edge strips every `x-openswarm-*`
header and every credential header (`authorization`, `proxy-authorization`, `x-api-key`, `api-key`) a guest sends,
then adds the agent's name, a run-unique request id and an HMAC-SHA256 tag over both, keyed with a per-run secret
that never leaves the host processes. The world server and the gateway verify the tag in constant time and refuse
anything without one. On the native profile the coordinator, edge, world server, gateway, Witness and observer
each run as their own non-root uid, validated pairwise distinct, and every host socket checks the kernel's peer
credentials before reading a byte, so a service only talks to the uid it expects ([`openswarm-service-auth`](../../rust/crates/openswarm-service-auth/README.md)).

## The key never enters the guest

The provider key is read by one process, the gateway, which runs as its own uid on the native profile with the key
sealed root-owned at mode 0440 for that group. The agent holds a dummy key; every model call goes through the edge,
gets the agent's identity stamped on, and is enforced per agent by the gateway's request and token limits before it
reaches the provider over HTTPS. The operator's key enters through `openswarm key set` from stdin only, never an
argument, and is never sent to a target plugin, written into a guest, a log, a spec or the record.

## Untrusted world code runs in its own guest

A world is code too, and a custom world is as untrusted as an agent. On the native profile the host never imports
it: it reaches a run as a per-run drive whose digest is bound at registration, and it runs in two world guests of
its own, one live and one for replay, with their own probe set (no interface, no route, no DNS, no edge, no setuid).
The engine that talks to it is pure Rust and checks every answer for shape and size before it becomes an event. A
world cannot reach the agents except through what the engine allows, and the engine owns the clock, budgets, rates,
channels and timers, so a world cannot grant itself any of them.

## Scores come from replay, and a Witness signs off

No score is read from the run. The engine is deterministic (no clock, no I/O, randomness only from the seed), so the
input log is the whole game: a fresh engine and a fresh copy of the world, fed the recorded inputs, must reproduce
every event and the final state byte for byte, or the run is a failure. Replay uses the world the trusted registry
resolves, never a command named in the recording.

On the native profile an independent service, the Witness, sits beside the world server. The world server applies
nothing the Witness has not fsynced and acknowledged; the Witness then verifies a fresh replay in the separate
replay guest and publishes the only accepted score, once root's receipts prove both world guests were registered,
distinct and fully stopped. It holds no key and signs nothing: its authority is the root-owned registration, kernel
peer credentials on every socket, and the digests bound into its record ([`openswarm-witness`](../../rust/crates/openswarm-witness/README.md)).

## It ends clean, and proves it

At the close, root's `swarm-init` kills the agent's whole process tree, scans `/proc` for any surviving process of
the agent's uid, kills again until a scan finds none, and reports the count; anything other than zero fails the run.
The provider then stops the VM and reads back from the runtime that it is gone, and on a run host `cleanup_check.py`
confirms no service, VMM, cgroup, jail or network namespace of the run remains. A leased cloud host counts as
destroyed only when OpenSwarm's own probe finds port 22 closed three times in a row, or a different host key, not
when the cloud plugin says so.

## Nothing weaker runs by accident

`sandbox.kind` has no default. `docker` and `process`, which share the host kernel, run only with a written
`sandbox.reason`, and every record they produce says `securityAcceptance: false` in its plan and manifest. The native
profile fails closed: if KVM, cgroup v2, the jailer or any probe is missing, it refuses rather than degrade. Target
plugins run only from an allowlist, never from `PATH`, with a scrubbed environment and no provider key; a project's
own plugin suggestion is shown and never executed, because a cloned project is untrusted input.

## The supply chain is pinned and checked

Guest images are built by a Nix flake with every input content-addressed, rebuilt twice and compared digest for
digest, and booted on fresh hosts before a kit is packed ([`GUEST_IMAGES_NIX.md`](../GUEST_IMAGES_NIX.md)). The
Nanocodex client, the Python runtime, the kernel, Firecracker and the jailer are pinned by sha256 in the build, and a
check fails when a documented digest drifts from the build's pins. Kits and world drives are identified by digest,
verified on the host before use, and recorded in the lock and the run. Rust dependencies are locked and gated by
`cargo-deny` against a pinned advisory database.

## It is attacked in its own test suite

The `hostile` scripted policy runs inside a real guest and tries the whole attacker table: forged identity and
credential headers, oversized heads and bodies, request floods, more parked waits and connections than allowed,
the facts socket, root's directory, raw TCP out, DNS, `unshare -U`, `ptrace` of PID 1, writes outside `/work` and
`/tmp`, forking past the PID limit, allocating past memory, malformed and over-rate world actions, and an oversized
message with control characters. The end-to-end journey runs two hostile agents beside six honest ones and asserts
that every attack is refused or contained in the records, the honest agents finish their game, replay matches and
nothing survives.

```sh
openswarm run src/rust/examples/hostile-mix.toml
```

That spec runs on the Apple sandbox (macOS 26); the same journey runs on any host with the `process` provider,
where the edge- and engine-enforced refusals are asserted and the sandbox-enforced ones are reported, not claimed
(`src/rust/tests/e2e/test_hostile.py`).

## Layers between an agent and what it wants

| To | It must get past, in order |
|---|---|
| reach the internet or cloud metadata | no NIC in the VM · seccomp's socket-family filter · the edge, which routes only to the world server and the gateway · the gateway, which reaches only allowlisted provider APIs |
| steal the provider key | the key is not in the VM · the gateway's uid and the key's 0440 root ownership on the host · the edge strips credential headers · the gateway's peer-credential check |
| act or spend as another agent | the socket it holds is its own · forged headers stripped · HMAC tag verified in constant time by the world server and gateway |
| forge its score | scores are replays of the input log · the Witness verifies replay in a separate guest and publishes the only accepted score |
| escape to the host | uid 1000 with no capabilities and `NoNewPrivs` · the seccomp filter · no user namespaces · its own guest kernel · KVM · the jailer's chroot, uid, namespace, cgroup and seccomp on Firecracker |
| outlive the run | `swarm-init` kills and rescans until none survive · the VM is stopped and read back · `cleanup_check.py` on the host |

## What this builds on

None of these ideas start here. OpenSwarm combines them for a setting that most of them were not designed for:
many mutually untrusted agents sharing one live world. Credit where it is due:

| Idea in OpenSwarm | Built on |
|---|---|
| one microVM per agent, the jailer, vsock instead of a NIC, nested trust zones from guest vCPU to host | [Firecracker](https://github.com/firecracker-microvm/firecracker/blob/main/docs/design.md): its threat-containment model ("all vCPU threads are considered to be running malicious code as soon as they have been started") and its [production host guide](https://github.com/firecracker-microvm/firecracker/blob/main/docs/prod-host-setup.md), whose operator responsibilities we adopt as stated |
| defense in depth with a minimized host surface, and stating plainly what the sandbox does not protect against | [gVisor](https://gvisor.dev/docs/architecture_guide/security/), whose security model and "where gVisor does not help" section set the bar for honest sandbox documentation |
| a VM boundary for container-shaped workloads, and a threat model written per interface | [Kata Containers](https://github.com/kata-containers/kata-containers/blob/main/docs/threat-model/threat-model.md) |
| seccomp-BPF plus dropped privileges in the untrusted process, with a privileged component that answers only fixed questions | the [Chromium Linux sandbox](https://chromium.googlesource.com/chromium/src/+/main/sandbox/linux/README.md), the reference design for confining a process that runs hostile input |
| identity as the handle a process holds, not a name it claims | capability-based security, and in particular [Capsicum](https://www.cl.cam.ac.uk/research/security/capsicum/)'s capability mode for Unix descriptors |
| secrets kept out of the untrusted workload, a placeholder inside, egress and limits as the operator's guardrails | the shared-responsibility guidance of [Modal](https://modal.com/docs/guide/security), [Daytona](https://www.daytona.io/docs/en/isolation)'s placeholder secrets, and [E2B](https://e2b.dev/docs)'s microVM-per-sandbox model |
| verifying a result by re-executing its inputs deterministically, never trusting the reported state | blockchain clients that re-execute every block, as [reth](https://github.com/paradigmxyz/reth) does, and state machine replication generally |
| an independent party that durably acknowledges an append-only log before it is trusted | the logs and witnesses of [Certificate Transparency](https://certificate.transparency.dev/) and the transparency-log ecosystem around it |
| reproducible, content-addressed images, built twice and compared | [Nix](https://nixos.org) and the [Reproducible Builds](https://reproducible-builds.org) project |
| sandboxed agent evaluation with explicit cleanup and a record per run | [Inspect](https://inspect.aisi.org.uk/sandboxing.html)'s sandboxing and eval logs from the UK AI Security Institute |
| a simulation profile kept distinct from production, labelled as such | [OpenEnv](https://huggingface.co/docs/openenv/guides/simulation-vs-production)'s simulation-versus-production split |
| the experiments, worlds and agent loop the runtime was built to host | the private research lab this project grew from, whose games and recorded runs are the parity fixtures |

What is ours is the combination and the multi-agent parts: identity bound to a socket and carried as an HMAC tag
through every host service, so dozens of agents can share a world and a model budget without being able to speak as
each other; confinement probes run from inside every guest as both root and the agent before anything opens; world
code isolated in its own guests like the agents; a Witness that makes replay the only accepted score; and a hostile
agent that runs the attacker table in the test suite.

## What we know is not covered

- **No audit yet.** The controls are implemented and tested by us. They have not been reviewed by anyone else.
- **Hardware side channels.** Spectre-class attacks between guests on one host are the host's to mitigate; one
  tenant per host is the assumption, as Firecracker's production guide states.
- **A compromised host or operator** can read everything. The host kernel and root are trusted.
- **The model itself.** OpenSwarm constrains what an agent can reach, not what it says; collusion through the game's
  own channels is part of the game.
- **The development profiles are weaker by design.** `apple` gives each agent its own kernel but the guest's root can
  write its root filesystem and the Mac host has no jailer; `docker` and `process` share the host kernel. Their
  records say so.
- **Open engineering items** that touch the boundary: a second registration on one host, recovery after a partial
  registration, warm snapshots (disabled by default; the cold path is the one with evidence), and production host
  admission are tracked in [STATUS.md](../STATUS.md).

## Related

- [Threat model](threat-model.md): trust zones and the attacker table in one place.
- [Sandboxes](sandboxes.md): the four providers and which is a boundary.
- [`SECURITY.md`](../../rust/docs/SECURITY.md) in the Rust workspace: the fourteen principles.
- [`RUST_GUEST.md`](../RUST_GUEST.md): the identities, filters and probes in full.
