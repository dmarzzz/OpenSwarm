> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: the Rust sandbox providers: [Sandboxes](../concepts/sandboxes.md) and [`SANDBOXES.md`](../../rust/docs/SANDBOXES.md).

# Sandbox implementation and remaining gates

The required runtime is one jailed Firecracker microVM and one guest kernel per
agent. A host process rehearsal proves world behavior only. It does not qualify
as sandbox evidence. Firecracker is never replaced automatically with Docker or
a host process.

## Current implementation

`openswarm.sandbox.doctor()` observes the current machine: OS/architecture,
opening `/dev/kvm` and querying its API, effective UID, cgroup v2 controllers,
trusted executable paths, SMT, KSM and swap. Its `ready` property covers host
bootstrap prerequisites only. The function neither changes the host nor accepts
an attestation supplied by an agent. Missing KVM, privileges or trusted binaries
are failures. Host microcode and full vulnerability mitigation validation remain
additional release gates. Doctor JSON separately includes `production_host`:
actual kernel vulnerability strings, concrete blocked/unknown statuses and
unverified physical-host prerequisites. Bootstrap `ready` cannot turn this
production assessment into a pass. Even all-green kernel strings do not establish
firmware, microcode, physical topology or full production-host compliance.
The SSH controller accepts the exact older bootstrap-only reply shape for
installed development workers, adding an explicit unknown/unproven production
assessment locally. New nested assessments are strictly bounded and can never
assert `verified=true`; missing observations do not become successful evidence.

`Artifact` requires an absolute path and SHA-256 digest. Runtime verification
rejects symlinks, special files, non-root-owned inputs, and paths writable by
unprivileged users. `SandboxSpec` bounds memory, CPU and PIDs and rejects unsafe
IDs, root UIDs and reserved vsock CIDs. `FirecrackerProvider.plan()` is a pure
command/API plan; it is not evidence of execution.

`bootstrap()` verifies pinned Firecracker, jailer, kernel and rootfs files, starts
the real jailer, and checks observed VMM UID/GID, capabilities, root filesystem
identity, mount/PID namespaces and cgroup limits. It then boots a pinned
`/sbin/swarm-init` and requires seccomp filtering on every VMM thread. Firecracker
installs its VMM filter after preboot configuration; checking it before
`InstanceStart` would reject a valid startup. Root filesystem checks compare
device/inode identity because jailer's `pivot_root` changes procfs link text.
By default the bootstrap VM has no network device. An optional NIC requires an
owned `HostNetwork` lease matching the VM ID/UID, with live rules verified before
attachment. Every VM has a read-only rootfs and a vsock control endpoint. Logs are discarded, file sizes and file descriptors are bounded, and
host CPU/memory/PIDs have cgroup limits. Kernel and rootfs inputs use a root-owned
SHA-256 cache: entries are atomically published without overwrite, rehashed before
linking, and shared into jails as root-owned mode 0444 hardlinks. The cache parent
is mode 0700; changing the original source image cannot mutate a cached inode.

**Bootstrap does not admit agents.** The legacy `start_agent()` method rejects.
The separate `runtime_control(handle).start_episode()` path requires live
final-profile confinement, fixed executable compatibility recipes, cohort
teardown and agent-UID network probes, plus an owned TAP lease and a sealed host
egress policy. A guest `ready=true`, model output or caller-supplied attestation
cannot satisfy those operations. These checks do not by themselves establish a
complete secure-agent release candidate.

`stop()` independently uses the assigned cgroup's kill operation, signals the
exact VMM through a retained pidfd and reaps the launcher. It reads cgroup members
and `populated` state back, and checks the recorded process identity disappeared.
Missing cgroups still trigger process cleanup, preserve the original boot error
and fail the teardown proof; they never produce a successful receipt.
It never reads guest output for scoring. For an executable runtime it first asks
trusted PID1 to kill and prove the guest cohort empty, then independently kills
the VMM. The guest grace period includes acquiring its control lock; a stuck
control call cannot prevent host kill. `emergency_stop()` skips guest calls and
guest locks entirely, and reports `guest_cohort_proof: false` even if an earlier
preflight or snapshot receipt proved an empty cohort. Starting a new cohort
invalidates that old receipt. `teardown_proof(handle)` retains successful host
death evidence for the exact handle after removal from the active set; it does
not turn unknown guest status into a graceful result. A failed control response
still triggers host cleanup. Network teardown
follows proof of VMM death and reads back absent TAP/rules. The jail and cgroup
remain for explicit operator recovery.

The actual paused-VM failure proof is retained at
`.runs/review-host-lifecycle/emergency-native-02.json`: a real guest control read
held the runtime lock while host-only teardown proved VMM death and an empty
cgroup in 0.041 seconds, then the control thread drained. It used a pinned trusted
fixture with no NIC or model calls. The earlier failed receipt is retained: host
kill worked, but a request awaiting the vsock handshake retried after VM death.
Requests now stop retrying when the exact provider handle loses active ownership.

## Real bootstrap evidence, 2026-10-13

The disposable `openswarm-rc1` worker was provisioned through the isolated
the deployment tooling OpenTofu environment and targeted Ansible playbook. Actual
`KVM_CREATE_VM` succeeded. Ubuntu's running host kernel was
`6.8.0-142-generic` on x86_64, with SMT and KSM inactive and no swap.

`python -m openswarm.sandbox.smoke MANIFEST` booted three jailed Firecracker
1.17.0 VMMs, each with guest kernel 6.1.188, 128 MiB guest RAM, a 256 MiB host
memory cap and distinct UID/vsock CID. The pinned `bootstrap_init.c` fixture runs
as PID 1/root and answers fresh nonce challenges through privileged vsock port
1023. It never executes commands or starts agents. A second round of challenges
confirmed all three guests were simultaneously alive. All three subsequent
teardowns proved empty host cgroups and absent VMM processes.

The local receipt is `.runs/linux-bootstrap/attempt-04.json`. It includes the
provider hash, Firecracker/jailer/kernel/rootfs/init-source hashes, compiler and
Firecracker versions, observed host checks, challenge replies and teardown
results. Failed attempts and bounded serial diagnostics are retained alongside
it. Observed cold fixture boot-to-control latency was 1.40–1.45 seconds; this is
neither an agent throughput benchmark nor a warm restore measurement.

Pinned bootstrap inputs:

- Firecracker archive: `firecracker-v1.17.0-x86_64.tgz`, SHA-256
  `06094a1108ae9e82aa4c23a775aa92758f53f1175d422270d9d6162cb9ade558`.
- Upstream CI kernel: `20261008-40f3a4819490-0/x86_64/vmlinux-6.1.188`,
  SHA-256 `6e105082d617064296680262ddf53844f292da803165e74e1a4f051940de48ef`.
- The fixture is compiled with `gcc -static -Os -Wall -Wextra -Werror`, placed at
  `/sbin/swarm-init` in a 32 MiB ext4 image using `mkfs.ext4 -d`, and supplied to
  Firecracker read-only. No host filesystem mount is used to construct the image.

This closes the real guest-kernel bootstrap subgate only. It does not establish
agent confinement, security of a workload, host vulnerability mitigation status,
network controls, snapshot safety or a secure release candidate.

## Executable guest protocol and observed evidence

`confinement_probe_init.c` builds independently as a narrow, non-executable
probe fixture. `runtime_init.c` shares its privilege/cgroup controls but uses a
separate executable syscall profile. Neither test profile is represented as a
production policy without its own actual guest evidence.

The runtime's root PID1 owns privileged vsock port 1023 and a fresh nonce-bound
control protocol. It binds the first host-supplied VM identity for that cold boot.
Requests contain bounded hex-encoded argv/environment fields, never a root shell
command. The workload cannot open AF_VSOCK sockets. Each child enters the agent
cgroup before dropping to UID/GID 1000, clearing supplementary groups and all
capabilities, setting no-new-privileges and installing the explicit x86_64
seccomp allowlist. Root verifies `/proc` identity, capability, seccomp and cgroup
state before allowing exec. Other syscall architectures and x32 are rejected;
namespace creation, ptrace, mounts, syslog, BPF and perf are outside the profile.

The tested executable profile limits its cohort to 256 MiB memory, no swap,
half a CPU and 64 tasks. Writable work storage is a 64 MiB, 4096-inode tmpfs;
the root filesystem remains read-only. Every episode receives a fresh fixed
nonsecret environment, a root-owned monotonic deadline of at most 900 seconds,
and at most 1 MiB of captured output. Each stream receives half that byte cap,
enforced with `RLIMIT_FSIZE`; the host returns exact bytes. Output and file
contents remain untrusted data. Deadline expiry and episode finish use
`cgroup.kill`, covering detached descendants rather than only a process group.

`GuestRuntime` provides `prepare()`, `configure_network()`, fixed
`run_trusted_recipe()` preflights, `start_episode(argv, environment, deadline_s=,
output_limit_bytes=)`, `poll_episode()` and `finish_episode()`. Finish returns
root-owned outcome fields, `cohort_empty`, raw stdout/stderr bytes and an output
truncation flag. Operations are serialized, and a lost START response retains
active ownership until explicit cleanup. Arbitrary admission also requires
observed successful native/Python fixtures and the owned host policies.

After cohort death, `collect_file(relative_path)` walks descriptors beneath
`/work` with `O_NOFOLLOW` and `O_NONBLOCK`, refusing symlinks, directories,
FIFOs, special files and multiply linked files. File size is limited to 1 MiB,
chunks to 4096 bytes, and total returned collection to 4 MiB. `wipe_scratch()`
unmounts the old backing and mounts fresh tmpfs after cohort teardown. Work
notes otherwise persist between episodes in that VM.

Actual receipt `.runs/linux-runtime/attempt-04.json` (SHA-256
`c9b33459974c7f30072ee62ec0855c800cf69a2d5c4708307cd12f577a431e3c`)
records a 512 MiB guest/768 MiB host cap with:

- All 11 final-profile canaries, including a 63-child fork limit and root reaping
  of all 64 cohort processes; no-new-privileges/caps/UID and resource readback.
- Native Nanocodex 0.6.7 version and help; Python 3.12 imports, threads, SQLite,
  SSL and a child shell under the executable filter. Native help exposed that
  `--local` and `--link-homes` are absent in the pinned binary; the launch recipe
  was corrected before any model call.
- A detached double-fork workload, root deadline SIGKILL, bounded invalid-UTF8
  output, safe regular-file collection, rejected symlink/FIFO/hardlink reads,
  and absence of a prior note after scratch replacement.
- Agent-UID TCP health success to the allowed edge, failed host SSH/public/
  metadata/IPv6 attempts, and AF_VSOCK `EPERM`. IPv6 global failed with
  `ENETUNREACH`; that is routing evidence, not a claimed firewall counter.
- A host-egress seal/readback followed by a normally admitted Python episode,
  then guest/VMM death, absent TAP/rules and removal of the temporary egress seal.

The receipt pins the image, kernel, native binary, C controls, network helper,
Python fixture and host module hashes. A separate native contract receipt,
`.runs/linux-native/attempt-04.json` (SHA256
`3a72cb61651b0ddf15b22932fba66ae7910ddc57be5aa06c0894a3ca99257d8b`),
executes Nanocodex 0.6.7 inside the admitted guest through three deterministic
mock Responses rounds. Its real MCP client initializes protocol 2025-11-25,
uses deferred tool discovery, lists tools, and invokes `world_view` through its
JavaScript `exec` tool. All three 35–39 KiB native requests pass the model policy;
root PID1 reports exit zero and empty cohort, and host teardown proves VMM,
TAP, rules and temporary fence absence. No external model call occurs. Host
world/edge in this diagnostic run as root, so it does not prove service UID
separation or actual proxy accounting; those have separate integration receipts.

The native launch required a public CA certificate bundle and the `flock`
syscall. The image records the bundle digest and package version; the Python
compatibility fixture tests an exclusive lock and unlock under the final filter.
The guest contains no CA private keys.
The runtime image builder snapshots trusted Ubuntu package files and records
versions and hashes. This is not yet a reproducible, published supply-chain
build.

## Pristine warm template evidence

`create_template()` accepts only an owned, snapshot-capable executable runtime
which has passed its confinement probes and has never run an episode or configured
its guest NIC. Trusted PID1 seals the template, verifies an empty cohort and actual
VMGenID driver binding; the host verifies Firecracker is paused, saves a full
snapshot and kills the source VMM before trusting the saved files. Templates are
opaque objects owned by the live provider. Used-agent snapshots and caller-made
attestations are rejected.

`restore_template()` gives each clone a new jail, host UID/GID, TAP, control Unix
socket, VM identity and request nonces. Before admission, root PID1 observes the
kernel VM-fork reseed notification, mixes fresh host entropy with
`RNDADDENTROPY` and `RNDRESEEDCRNG`, installs a new boot ID, changes the NIC MAC
while down, and sets/readbacks realtime. Seed bytes are not written to receipts,
files, argv or environment. Firecracker 1.17 permits new TAP and vsock Unix paths
at restore but does not expose a guest CID override; clones retain the template
CID as an isolated device address, never as agent identity. Existing control
connections are not reused. Every clone repeats all confinement, network and
executable admission checks.

`.runs/linux-snapshot/attempt-04.json` (SHA-256
`5840facdc759d4618780b57272bf6fac3e74e82f74bf1029ecc2c4eb9ffdf8a3`)
records two simultaneous restored guests. Both passed all 11 confinement and
eight network canaries, six trusted executable recipes, scratch replacement and
a normally admitted Python episode. Kernel random samples, boot IDs and root
identities differed. Actual VMM-UID chmod/write-open attempts against shared
kernel/rootfs inodes were denied. Source and both clones had complete guest and
host teardown, absent TAP/rules and removal of the temporary host fence.

Measured cold bootstrap plus confinement probe was 9.39 seconds; restore plus
reseed was 8.62–8.94 seconds, or 8.79–9.23 seconds including the repeated probe.
These timings include host verification, hashing and file preparation. They are
not isolated hypervisor latency or a demonstrated speed advantage. Post-probe
VMM RSS was about 57 MiB cold and 29–30 MiB restored. Separate idle/working cgroup
measurements and a 50-agent capacity test remain open. Failed attempts are retained:
unsupported optional clock restoration, a driver-path mismatch and disk headroom
refusal all failed closed. Controller-crash recovery and cross-host template
portability have not been established.

## Host resource and phase measurements

`sample_resources(provider, handle)` reads only an owned live VMM, verifies its
process start time, UID, namespaces, jail and cgroup limits before and after the
read, and rejects a replaced cgroup inode or lost ownership. Directory descriptors
bind the procfs/cgroup reads; fields are bounded and missing counters fail. Samples
contain monotonic read bounds, cgroup CPU usage/throttling, memory current/peak,
process RSS/HWM and task count. `resource_delta()` rejects different identities,
regressing counters and overlapping samples. CPU is expressed in core equivalents.

Cgroup memory includes charged cache and descendants. RSS/HWM are asynchronous
kernel estimates which can count shared pages in multiple VMMs. Peaks are lifetime
values, not episode peaks; summing RSS is not a unique-memory capacity proof.
`handle.timings` separates host validation/hashing, input staging, jailer launch,
Firecracker API work and host verification. Optional `runtime.wait_ready()` is a
root-control handshake with no admission effect; calling it before `prepare()`
separates the cold guest boot wait from confinement probes.

The 64 GiB capacity worker's `.runs/linux-capacity/metrics-snapshot-01.json`
(SHA-256 `952b33b7dd46e2a2c803cda8daf8408b8a392a804e7c50c7df7632a044b77984`)
repeats the full two-clone proof with these measurements. Cold host preparation
was 6.87 seconds, followed by 0.93 seconds to root control and 0.047 seconds for
the confinement probe. Restore API calls took 0.018 seconds; complete restore
including hashing, staging and fresh identity took 7.08–7.13 seconds, followed by
0.098–0.103 seconds for repeated probes. One-second idle samples consumed
0.0006–0.0012 core equivalents. The normally admitted 16 MiB Python CPU workloads
consumed 0.503–0.510 cores over about 1.62 seconds under the half-core guest cap.
This is a small fixture measurement, not a 50-agent result or model throughput
benchmark. All VMM/cohort/network/fence cleanup passed.

## Device rates and production-host assessment

Every new spec has bounded Firecracker token buckets: the read-only root drive
has 64 MiB/s and 4096 operations/s; each NIC direction has 1 MiB/s and 1000
operations/s. Refill windows are one second with zero additional initial burst.
These are average device rates, not instantaneous byte or physical disk quotas;
Firecracker can allow an oversized single operation and throttle subsequent
operations. Scratch remains bounded by guest tmpfs memory and inode limits.

Host verification reads actual `/vm/config` over the owned Unix socket and
requires the one bound read-only root drive, the expected TAP, both rate buckets
and exact values. Missing, disabled, different or extra devices fail closed.
Subsequent guest-control requests recheck host process and device state, except
STOP: bounded teardown verifies local host identity and avoids a potentially
stalled Firecracker API. Independent emergency host kill never depends on guest
control or device API responsiveness.
Restore specs must exactly match their template's rate policy. Firecracker 1.17
serializes a zero initial burst as JSON null; only that proven equivalent form
is normalized, with boolean and other wrong values rejected.

Actual boot-only receipt `.runs/linux-device-limits/attempt-03.json` (SHA-256
`7ac4a8b956a7ab413fb55d613b421b47dc71728809da808176051650e5ff4c88`)
proves cold API configuration and deliberate drive/TX drift rejection, restored
configuration, and complete VMM/TAP cleanup. No agent ran in that fixture.
Executable restore and bounded workload receipt
`.runs/linux-device-limits/runtime-01.json` (SHA-256
`c24b2a0609be8e711c575c86a3e10ec368c069684cbef823bd49c18844550e1b`)
then passed on two simultaneous restored guests. Each repeated all confinement,
network and executable admission gates and retained exact live drive/NIC limit
readback. A fixed UID1000 Python workload read 32 MiB of the pinned native binary
using `O_DIRECT`/`readv` in 7.112 and 7.113 seconds with a 4 MiB/s drive bucket.
Each guest uploaded and downloaded 8 MiB through its sole allowed edge endpoint
in 6.597–6.758 seconds with 1 MiB/s RX/TX buckets; the host recorded exact byte
counts and digests. These timings include launch/control overhead and ordinary
bucket capacity, so finite transfers can average above the long-run rate. They
show observed bounded throughput consistent with the configured byte policy;
operation-rate saturation was not separately measured. Root-owned episode
status, all cohort deaths, both VMM/cgroup/TAP removals and fence removal passed.
The production-host mitigation blockers below remain independent.

The capacity worker's actual kernel reports `mmio_stale_data` as vulnerable
(no microcode; physical-host SMT unknown), and gather-data sampling as dependent
on hypervisor status. These remain production blockers even though the nested
host has working KVM, no swap and exposes inactive SMT/KSM. The recorded native
mock runs are trusted pinned fixtures, not proof of production untrusted
multi-tenant safety. Read-only inspection of an owned aarch64 controller found a physical
Thelio Astra/aarch64 host, KVM API12 and empty-VM creation, and no exposed unknown
or vulnerable kernel status. It has only about 3 GiB available RAM and nearly
full 2 GiB swap; a reviewed capacity plan and a new ARM guest/profile proof would
be needed. No physical-host settings or existing services were changed.

## Host feasibility, observed 2026-10-13

- The development Mac is an Apple M1 Max. Firecracker uses Linux KVM. Apple's
  nested virtualization requires M3 or later, so nested Firecracker is not the
  local path on this machine. The selected path is a Mac CLI controlling a
  Linux/KVM worker.
- Initial unprivileged inspection of the aarch64 controller found aarch64 Linux 6.18.7 and
  `/dev/kvm`, with permission denied to `dmarz`. A later authorized read-only
  `sudo -n` probe created and immediately closed an empty KVM VM. Firecracker and
  jailer were absent from PATH; no host change was made.
- Apple Containerization is a possible separate future native Mac provider: it
  runs each OCI container in its own VZ VM. It would need its own confinement and
  network proof, and cannot inherit Firecracker's jailer claims.

## Required release evidence

1. Real Linux/KVM bootstrap and read-back using digest-pinned Firecracker/jailer,
   kernel and rootfs: **verified for the trusted fixture above**. Full host
   vulnerability mitigation and supply-chain provenance remain open.
2. Fresh cold-boot trusted init identity, guest limits and final-profile canaries:
   **verified for the pinned executable fixture**. Complete adversarial review,
   broader syscall workloads and crash recovery remain open.
3. Default-deny edge networking, identity spoof tests, bounded model/tool calls,
   and no provider credentials in guest memory, filesystem or logs.
4. At least three simultaneous real guest agents in a shared world, replay score
   equality and an independent observer connection.
5. Guest cohort death, host VMM death, bounded extraction and fresh scratch:
   **verified for the recorded cases above**. Full controller-crash recovery and
   lost-response fault campaigns remain open.
6. Warm snapshot restore/fork with fresh identity and entropy reseeding:
   **verified for the pristine two-clone runtime above**, including separate
   phase/resource measurements and inherited device limits. Larger warm-fleet
   capacity, crash recovery and cross-host portability remain open.
7. Service users, host egress fence, bounded recorder and artifacts, pinned
   supply chain, and a Linux CI/security rehearsal which fails on missing KVM.

The current contract tests exercise validation and HTTP-over-Unix transport.
They intentionally make no statement about real isolation or performance.

Sources: [Firecracker production host setup](https://github.com/firecracker-microvm/firecracker/blob/main/docs/prod-host-setup.md),
[jailer](https://github.com/firecracker-microvm/firecracker/blob/main/docs/jailer.md),
[Firecracker 1.17.0 filter ordering](https://github.com/firecracker-microvm/firecracker/blob/v1.17.0/src/firecracker/src/api_server_adapter.rs),
[Apple nested virtualization](https://developer.apple.com/documentation/virtualization/vzgenericplatformconfiguration/isnestedvirtualizationsupported),
[Apple Containerization design](https://github.com/apple/containerization#design).

Guest control sources: [Linux cgroup v2](https://www.kernel.org/doc/html/latest/admin-guide/cgroup-v2.html),
[no-new-privileges](https://www.kernel.org/doc/html/latest/userspace-api/no_new_privs.html),
[seccomp filters](https://www.kernel.org/doc/html/latest/userspace-api/seccomp_filter.html),
[vsock privileges](https://man7.org/linux/man-pages/man7/vsock.7.html).

Warm-template sources: [Firecracker 1.17 snapshot support](https://github.com/firecracker-microvm/firecracker/blob/v1.17.0/docs/snapshotting/snapshot-support.md),
[entropy for clones](https://github.com/firecracker-microvm/firecracker/blob/v1.17.0/docs/snapshotting/random-for-clones.md).

Resource sources: [cgroup v2 counters](https://www.kernel.org/doc/html/latest/admin-guide/cgroup-v2.html),
[procfs memory accounting](https://www.kernel.org/doc/html/latest/filesystems/proc.html).

Rate-control sources: [Firecracker 1.17 API](https://github.com/firecracker-microvm/firecracker/blob/v1.17.0/src/firecracker/swagger/firecracker.yaml),
[token configuration serialization](https://github.com/firecracker-microvm/firecracker/blob/v1.17.0/src/vmm/src/vmm_config/mod.rs),
[oversized-operation behavior](https://github.com/firecracker-microvm/firecracker/blob/v1.17.0/src/vmm/src/rate_limiter/mod.rs),
[production host recommendations](https://github.com/firecracker-microvm/firecracker/blob/v1.17.0/docs/prod-host-setup.md).
