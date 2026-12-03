# Sandboxes

A sandbox is what one agent runs inside. The spec names it with `sandbox.kind`, there is no default, and a weaker
sandbox never substitutes for the one named: `openswarm run` refuses instead. Four providers exist. One of them is
the security boundary OpenSwarm is designed around; one is a development sandbox with its own kernel per agent but
weaker controls; two are not boundaries at all and run only with a recorded `sandbox.reason`. This page says which is
which, what each isolates, and which to pick. The provider code and the exact start and teardown sequences are in
[`SANDBOXES.md`](../../rust/docs/SANDBOXES.md); the host each needs is in
[Host requirements](../reference/host-requirements.md).

## The four providers

| `sandbox.kind` | Where | Isolation | Guest to edge | Host to guest facts | Role |
|---|---|---|---|---|---|
| `firecracker` | x86_64 Linux with KVM | one KVM microVM per agent under the jailer: chroot, own uid, network namespace, cgroup v2, seccomp; read-only root drive; no NIC | vsock: the guest dials CID 2 port 4000 | the host dials the VM's vsock port 4001; root's `swarm-init` answers | **the security boundary**; the native profile |
| `apple` | macOS 26 or newer on Apple Silicon | one Virtualization.framework VM per agent through Apple's `container`, own kernel, `--network none`; the guest's root can write its root filesystem; no jailer or seccomp equivalent on the host | the edge socket relayed into the VM (`container run --ssh`) | `--publish-socket` to `/run/openswarm/facts.sock`, root-only in the guest | development sandbox on a Mac; never a substitute for the native profile |
| `docker` | macOS (Docker Desktop) or Linux (rootless Engine) | a container on the shared host kernel: `--network none`, read-only root, bounded scratch, all capabilities dropped for the agent, cgroup limits | a per-agent socket mount | a root-only exec relay | **prototyping only**, with a reason; the record says `securityAcceptance: false` |
| `process` | any | none: a plain process on the host as the invoking user | TCP on 127.0.0.1 | the child's exit, observed; its stdout is discarded | rehearsal of trusted scripted agents, with a reason |

Every provider but `process` runs the same confinement probes inside the guest before the world opens, as root and as
uid `agent`: no interface but `lo`, no route out, no DNS, the edge answers, a forged identity header is ignored, the
facts socket is closed to the agent, `NoNewPrivs` is set and no capabilities remain, root's files are unreadable. Any
failure means the run does not start, and every result is in `probes.jsonl` ([Threat model](threat-model.md)).

## Which to use

- **A laptop, no cloud account, trying the product.** `openswarm play` needs no sandbox at all. For a run with real
  guests on a Mac, use `docker` with Docker Desktop (the [Docker prototype](../getting-started/docker-prototype.md)
  path, built-in worlds, mock or real model calls) or `apple` for a VM per agent with the built-in worlds.
  `docker` is the path with the most recorded acceptance; `apple` is the stronger isolation. Neither result is a
  security result.
- **A real experiment on many agents, or any custom world.** `firecracker`, on a Linux/KVM host you own or lease
  ([Run on a cloud host](../getting-started/run-on-a-cloud-host.md)). Custom worlds run only here, in their own
  world guests; the development profiles refuse a world file. `play` runs one in a Docker container (no
  network, read-only, unprivileged), or in a host subprocess with `--host-dev` for a file of your own.
- **A CI machine or a test with no isolation needs.** `process`, with a reason. It proves transport and the engine,
  nothing about containment.

## Profiles

The spec's provider selects a profile that other checks and defaults follow: `native` for `firecracker`, `development`
for everything else. On the development profile the orchestrator runs every service as the invoking user and refuses
root; `check`, `plan` and `doctor` take `--profile` to ask about the other one. The native profile adds the Witness,
a root registration, separate unix users per service, admission (does the host have the CPUs, memory and disk for the
cohort) and the kit and world drive that carry the software and the world to the host
([`RUST_MIGRATION.md`](../RUST_MIGRATION.md#sandbox-profiles)).

## What a sandbox does not change

- The protocol. Every provider gives the guest the same two channels, the edge socket and the facts channel, and the
  same `http://127.0.0.1:4000` the client talks to. A world or an agent cannot tell providers apart.
- The record. Every provider writes the same run directory; `docker` adds `profile: prototype`, `prototypeOnly:
  true` and `securityAcceptance: false` so nobody mistakes the result.
- The limits. Edge, engine and gateway limits are the host's and apply everywhere; the per-guest rlimits and cgroup
  limits apply on every VM and container provider.

## Related

- [`SANDBOXES.md`](../../rust/docs/SANDBOXES.md): per-provider start, stop and read-back, `openswarm doctor`'s
  checks, how to verify each provider.
- [`DOCKER_PROTOTYPE.md`](../DOCKER_PROTOTYPE.md): the Docker policy in full.
- [`RUST_GUEST.md`](../RUST_GUEST.md): the three identities inside a guest and their cgroups.
- [`GUEST_IMAGES_NIX.md`](../GUEST_IMAGES_NIX.md): how the Firecracker guest and world images are built.
