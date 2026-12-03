# Sandbox providers

> Imported donor document (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616). Claims of
> isolation, security or release status are not authoritative for canonical OpenSwarm until the corresponding
> gate in [src/docs/RUST_MIGRATION.md](../../docs/RUST_MIGRATION.md) passes.

A provider starts one sandbox per agent in which the guest's `swarm-init` can reach exactly that agent's edge socket
and nothing else, streams its facts back, and stops it with proof. SPEC §3.3 (transports) and §5 (controls, probes)
are the contract; ADR 0002 says why there is no network in a guest. Code: `crates/openswarm-sandbox`.

## The interface

```rust
trait Provider {
    fn kind(&self) -> &'static str;                                   // "firecracker" | "apple" | "docker" | "process"
    async fn prepare(&self, image: &ImageSpec) -> Result<PreparedImage>;  // tag → digest, recorded
    async fn start(&self, a: &AgentSandbox) -> Result<Box<dyn Sandbox>>;  // agent, edge socket (tcp for process),
}                                                                     // facts path, cpus, memory, swarm-init settings
trait Sandbox {
    async fn facts(&mut self) -> Result<FactStream>;                  // JSON lines from root, until `survivors`
    async fn collect_logs(&mut self, destination: &Path) -> Result<()>; // bounded provider logs
    async fn stop(&mut self, grace: Duration) -> Result<StopProof>;   // stop, tear down, read back
    fn id(&self) -> &str;                                             // os-<run>-<agent short name>
}
```

(The traits return boxed futures so the orchestrator can hold a `Box<dyn Provider>`.) `openswarm_sandbox::provider`
picks one by kind and refuses `docker` and `process` without the spec's `sandbox.reason`, a second check after the
spec's own (P14).

- **`prepare`** resolves the image once per run: `PreparedImage` carries what is run, the pinned digest and what it is
  a digest of, and the runtime with its version, all for `manifest.json`.
- **`start`** takes the caller's `swarm-init` settings (`client`, `episodes`, `pids`, `mem_mib`, …; `docs/GUEST.md`)
  and refuses `agent`, `transport` and `facts`, which are the provider's. A value with a NUL or a line break, or over
  16 KiB, is refused.
- **`facts`** connects to the guest's facts socket as published on the host, retrying until the guest listens, and
  reconnecting if a connection ends early (the guest writes each fact once, to whichever connection is open). A line
  over 64 KiB, an unknown kind or more than 4200 facts ends the stream with an error. It ends cleanly after
  `survivors` or when the sandbox is stopped.
- **`stop`** returns a `StopProof`: each teardown step and what was read back afterwards.

`AgentSandbox.facts` must be `<dir>/facts.sock` in a directory of its own (made 0700) and under 100 bytes, as unix
socket paths must be.

## `apple` (macOS ≥ 26, `container` CLI 1.5.x)

One Virtualization.framework VM per agent, with its own kernel. Per agent:

```
SSH_AUTH_SOCK=<run>/sock/<agent>/edge.sock \
container run --detach --progress none --name os-<run>-<agent> --platform linux/arm64 --network none \
  --ssh --publish-socket <facts>:/run/openswarm/facts.sock --cpus N --memory <M>M \
  --tmpfs /tmp --tmpfs /work --label openswarm.run=<run> \
  --env OPENSWARM_AGENT=… --env OPENSWARM_TRANSPORT=unix:/var/host-services/ssh-auth.sock \
  --env OPENSWARM_FACTS=unix:/run/openswarm/facts.sock --env OPENSWARM_<SETTING>=… <image>
```

- **Edge in:** `--ssh` relays whatever the CLI's `SSH_AUTH_SOCK` names, so it is set to this agent's edge socket
  only; it appears in the guest at `/var/host-services/ssh-auth.sock`. The socket can stay 0600: the relay runs as the
  user who runs `container`.
- **Facts out:** `--publish-socket` exposes the guest's root-only `/run/openswarm/facts.sock` on the host.
- **No network:** `--network none`; the guest has `lo` only (probe 1).
- **Not `--read-only`:** `--publish-socket` cannot reach a socket on a tmpfs (checked on container 1.5.0: with
  `--read-only --tmpfs /run` or `--tmpfs /run/openswarm` the host's connections close without a byte), and the guest
  must create its facts socket. The root filesystem is the container's own copy of the image, deleted at stop; uid
  agent cannot write to any directory on `PATH` (probe `agent/path-readonly`) and its writable places are `/work` and
  `/tmp` (tmpfs).
- **Image:** `prepare` reads `container image inspect`: the linux/arm64 **manifest** digest (what is pinned and
  recorded) and the index digest. A reference with a registry or a digest is pulled with `--platform linux/arm64`
  only; a local tag that is missing is an error naming `just guest`. `container run` cannot run a local image by
  digest (it asks the registry), so it runs the tag, and `start` reads the container back and refuses it unless its
  image digest is the prepared one.
- **Read-back on start:** `container inspect` must show the prepared image, no networks, the `--ssh` relay on, exactly
  the one published socket and no published ports; otherwise the container is deleted and `start` fails.
- **Parallel starts** are bounded by `sandbox.start_parallel` (a semaphore around `container run`).
- **Stop:** `container stop --time <grace>`, `container delete --force`; proof: `container inspect` says not found and
  the host's facts socket is removed.
- **Host checks** (refused with the fix named): macOS < 26; a CLI other than 1.5.x (the flags, the JSON shapes and the
  `--ssh` relay were verified on 1.5.0); `container system status` not running (run `container system start`). The
  runtime line (`container CLI 1.5.0 on macOS 27.0`) is recorded with the image.

## `docker` (prototyping use only, macOS and Linux)

The canonical [Docker prototype guide](../../docs/DOCKER_PROTOTYPE.md) owns
setup, limits, the data API and acceptance evidence. Docker Desktop 4.95+ with
VirtioFS on macOS, or rootless Engine with cgroup v2/systemd on Linux, is required.
Remote daemons and rootful Linux are refused. Agents share a kernel; every run
records `profile: prototype` and `securityAcceptance: false`.

Each agent gets a read-only root, bounded scratch, no network, private namespaces,
finite CPU/memory/PID limits, no-new-privileges and Docker's seccomp baseline.
Trusted init retains seven capabilities for identity changes and cleanup; runner
and agent have none. Agent filters stack on Docker's filter. Resources cover the
whole container; separate `prototype-episode` facts describe UID cohort cleanup
without claiming native per-episode cgroup measurements.

The single read-only edge socket mount supplies application access. Facts and
episode logs stay in a bounded root-only Linux tmpfs. A fixed root-only
`docker exec` helper relays the guest's versioned facts, with byte/event bounds
and a required terminal proof. Client stdout cannot enter that channel. Bounded,
byte-exact client logs are exported and reconciled before container removal.

Allocation is create, inspect, start, inspect, with an immutable image/container
ID and unpredictable ownership label. The executable, local daemon endpoint and
daemon identity are pinned. Locked durable claims support recovery after a
controller dies. Stop removes only the owned container and independently checks
absence on that daemon; ambiguous outcomes retain their claims and fail the run.
No global Docker prune is used. `sandbox.reason` is mandatory.

## `process` (rehearsal only)

No isolation at all: `swarm run` (the host's build of `swarm`) is a child of the host in its own process group, with a
cleared environment, `HOME` a per-agent directory under the work root, and `OPENSWARM_EDGE` the agent's loopback TCP
edge port. There is no `swarm-init`, so a host-side shim writes the facts: `boot`, a `log` saying there is no
isolation, every probe as `{"ok": true, "detail": "skipped: process provider: no confinement"}`, `ready`, then `done` from the
runner's exit status (never its output) and `survivors` after SIGKILL to the group (1 if the group is not empty within
5 s). The runner's own output goes to `<home>/runner.log` (≤ 1 MiB). `swarm-init` limits (`pids`, `mem_mib`, …) are
not enforced and a `log` fact lists them. A process that leaves the group (`setsid`) is not found: one more reason
this provider is for rehearsals. Stop: SIGTERM to the group, SIGKILL after the grace; proof: the runner reaped and
`kill(-pgid, 0)` says ESRCH. The runner works in its `HOME` and reaches the edge at `OPENSWARM_EDGE`, so the
`scripted` and `command` clients both run here (nanocodex's path is the guest's). For tests only,
`OPENSWARM_TEST_FAIL_PROBE=<probe>` (honoured only with `OPENSWARM_TEST_HARNESS=1`) makes the shim report that probe
failed, with `done` and no runner, as `swarm-init` does.

## `firecracker` (Linux with KVM)

One KVM microVM per agent, with its own kernel, under Firecracker's jailer, and **no network device**: the guest has
`lo` and a vsock, nothing else. Verified with Firecracker and jailer v1.17.0 and the firecracker-ci 6.1 guest kernel.

**Host setup.**
- `/dev/kvm`, cgroup v2 (`/sys/fs/cgroup/cgroup.controllers`), `ip` (iproute2), `firecracker` and `jailer` v1.17.x on
  `PATH` (`start` refuses another release: the flags, the jail layout and the vsock handshake were verified on 1.17.0).
- A guest kernel (uncompressed `vmlinux`, x86_64, with `CONFIG_VIRTIO_VSOCKETS`, `CONFIG_VIRTIO_BLK`, `CONFIG_EXT4_FS`,
  `CONFIG_DEVTMPFS`) at `OPENSWARM_FC_KERNEL` (default `/opt/openswarm/kernels/vmlinux`).
- **Root.** The provider runs as root, because the jailer must (it makes the chroot, the device nodes and the cgroup,
  then drops to the jail's uid before Firecracker runs), and so do the teardown steps (killing a process of another
  uid, removing the jail, its cgroup and its netns). `openswarm run` refuses root until it runs the edge, the gateway
  and the world server each as its own user (SPEC §3.1, P9), so in v0.1 the provider is used only by its own tests,
  run as root. Nothing of the agent's runs as root on the host: the guest runs in Firecracker, which runs as the
  jail's uid.
- **The drive.** `sudo scripts/build-rootfs.sh <image> [dir]` converts the guest image (`just guest x86_64`) into a
  read-only ext4 base drive, `<dir>/<image id hex>.ext4` (default dir `~/.cache/openswarm/drives`; the provider reads
  `OPENSWARM_FC_DRIVES`, default `$HOME/.cache/openswarm/drives` of the user it runs as), mode 0444, with its sha256
  beside it in `.ext4.sha256`: `docker create` + `docker export` → `tar` (as root, so owners are kept) →
  `mkfs.ext4 -d`, no journal, a UUID and hash seed derived from the image id, a fixed creation time. It is not
  byte-for-byte reproducible on e2fsprogs 1.47.0 (inode change times are the extraction's); what a run pins is the
  image id and the drive's sha256. An existing drive is kept; delete it to rebuild.

**Per agent** (jail id `os-<run>-<agent short name>` with every byte but `[A-Za-z0-9-]` made `-`, ≤ 64 bytes):

```
ip netns add <id>                                          # an empty network namespace
<chroot base>/firecracker/<id>/root/                       # OPENSWARM_FC_CHROOT, default /srv/openswarm/jail
  vmlinux, rootfs.ext4                                     # hard links to the kernel and the drive (a copy across filesystems)
  vm.json                                                  # 0444, below
  v.sock_4000                                              # the provider's listener, owned by the jail's uid, 0600
  v.sock                                                   # Firecracker's vsock socket (made by Firecracker)
  dev/kvm, firecracker                                     # made by the jailer
jailer --id <id> --exec-file <firecracker> --uid U --gid U --chroot-base-dir <base> --netns /run/netns/<id> \
  --cgroup-version 2 --parent-cgroup firecracker \
  --cgroup "cpu.max=<cpus×100000> 100000" --cgroup memory.max=<memory + 128 MiB> --cgroup pids.max=64 \
  -- --no-api --config-file vm.json --level Warning
```

`vm.json`: `boot-source` (`vmlinux`, the boot args), one drive (`rootfs.ext4`, root device, **read-only**),
`machine-config` (`vcpu_count` = `cpus`, `mem_size_mib` = `memory_mib`, no SMT), `vsock {guest_cid: 3, uds_path:
"v.sock"}`, and no `network-interfaces`. Boot args: `console=ttyS0 8250.nr_uarts=1 quiet reboot=k panic=1 pci=off
random.trust_cpu=on i8042.noaux i8042.nomux i8042.dumbkbd cgroup_no_v1=all root=/dev/vda ro rootfstype=ext4
init=/usr/local/bin/swarm-init`, then `openswarm.agent=<id> openswarm.transport=vsock` and the caller's settings as
`openswarm.<key>=<value>`, each value percent-encoded (everything but `[A-Za-z0-9._~/:,@+-]`), so a value is one word
and cannot add a kernel parameter; a command line over 2047 bytes is refused.

- **Uids.** Each jail gets its own uid and gid, from 2,000,000 up (far above login users and subordinate-id ranges),
  claimed as `<base>/uids/<uid>` (holding the jail id) under an exclusive `flock` of `<base>/uids/.lock`, in the same
  step that makes the jail's directory; a claim whose jail directory is gone is taken over. Release (after the jail is
  removed) takes the lock too and removes the claim only if it still names this jail. Without the lock, two starts
  could both judge one claim stale and end up sharing its uid.
- **Memory** is backed on touch: a 512 MiB guest running the scripted client costs about 52 MiB on the host.
- **Scratch:** none. `swarm-init` mounts `/tmp`, `/run` and `/work` as tmpfs (`/work` capped by `work_mib`), so the
  only writable places are in guest memory, bounded by the VM's size, with nothing on the host to clean up; the root
  drive is read-only, shared by every VM of the image.
- **Edge in (vsock port 4000):** the guest's forwarder dials CID 2 port 4000; Firecracker connects to `v.sock_4000` in
  the jail; the provider accepts (at most 64 connections at once) and copies bytes to the agent's `edge.sock`. Nothing
  is parsed; identity is still the socket (SPEC §3.2): this listener leads to this agent's edge socket only.
- **Facts out (vsock port 4001):** the provider connects to `v.sock`, writes `CONNECT 4001\n`, expects `OK <n>\n`, and
  reads JSON lines. Until the guest listens Firecracker closes the connection without an answer, which is retried.
  `swarm-init` closes, unread, any connection that is not from the host's CID.
- **Console:** the serial console (and Firecracker's own warnings) go to `<facts dir>/console.log`, at most 1 MiB; the
  rest is drained unread, never to the host's console. `quiet` keeps the kernel's boot lines out.
- **Read-back on start:** within 10 s the jailer must have become `firecracker` with all its uids and gids the jail's;
  its root must be the jail (the same `vm.json` inode at `/proc/<pid>/root`); its network namespace must be exactly the
  one made for it (`/proc/<pid>/ns/net` and `/run/netns/<id>` the same device and inode); its mount namespace must
  not be the host's; `/proc/<pid>/cgroup` must be `0::/firecracker/<id>` with `cpu.max`, `memory.max` and `pids.max` as
  asked. Otherwise everything is torn down and `start` fails.
- **Stop:** `SIGTERM` to Firecracker, `SIGKILL` after the grace; then the proof, each read back: the process reaped and
  `kill(pid, 0)` says no such process, no process left with the jail's uid, the cgroup removed (`rmdir`), the jail
  directory removed, the netns removed, the uid claim released. Anything left fails `stop` with what it found. A guest
  that ends by itself (after the host has read `survivors`) restarts, and with `reboot=k` Firecracker exits.
- **Prepare:** the image reference (a tag in docker's store, or the image id `sha256:…`) → the image id → the drive;
  its sha256 must match the one recorded beside it. `PreparedImage`: `reference` the drive's path, `digest` the image
  id (`digest_of` `image-id`), `runtime` the Firecracker and jailer versions, the kernel's path and sha256 and the
  drive's sha256.

## `openswarm doctor`

`openswarm doctor [spec.toml] [--provider <kind>] [--image <ref>] [--runs <dir>] [--json]` prints one line per check
(`ok` or `FAIL` with the fix; `--json`: one object per check) and exits 1 if any fails. With a spec it checks that
spec's provider and image (and its world host and key file, docs/RUNNING.md); without one, the native provider
(`apple` on macOS, `firecracker` on Linux).

| Provider | Checks |
|---|---|
| `apple` | macOS ≥ 26; `kern.hv_support = 1`; `container` CLI 1.5.x; its system service running; the image and its linux/arm64 manifest digest |
| `docker` | admitted Desktop or rootless Linux host; cgroup v2 and seccomp; immutable image id |
| `firecracker` | Linux; root; `/dev/kvm` read-write; `firecracker` and `jailer` v1.17.x; the kernel (`OPENSWARM_FC_KERNEL`); cgroup v2; with `--image`, its drive |
| `process` | none to check (no isolation) |
| all | ≥ 15 GiB free where runs are written |

## How to verify

| Journey | Command | Runs |
|---|---|---|
| `process`: 4 agents, facts, moves, stop proof | `cargo nextest run -p openswarm-sandbox --test process` | always (CI) |
| `apple`: builds the arm64 guest image, 4 VMs against fake edges, all 14 probes ok, start → ready timed, stop proof; then, if the image has nanocodex (`NANOCODEX_ARM64` set for the build), one VM runs the nanocodex client against a fake edge whose `/v1/responses` is the gateway's mock model and must play a move; deletes the image | `cargo nextest run -p openswarm-sandbox --test apple --run-ignored only --no-capture` | macOS 26 with `container` |
| `docker`: 4 containers against fake edges, prototype probes and stop proof | `OPENSWARM_GUEST_IMAGE=openswarm-guest:dev cargo test -p openswarm-sandbox --test docker -- --ignored` (admitted Desktop or rootless Linux host) | Linux CI e2e job |
| `firecracker`: 8 microVMs against fake edges, all 14 probes ok (`no-iface` says `interfaces [lo]`), three moves each over vsock, every jail, cgroup and netns removed, kernel boot → ready and host memory per VM; then one VM whose edge answers `/world/rules` with 503: both `edge-rules` probes fail, `done` says `probe failed: …`, no `ready`, the world is never waited on | build the test binary (`cargo test -p openswarm-sandbox --test firecracker --no-run`), then as root: `OPENSWARM_FC_KERNEL=… OPENSWARM_FC_DRIVES=… OPENSWARM_GUEST_IMAGE=openswarm-guest:dev <binary> --ignored --test-threads 1` | a KVM host (the DigitalOcean box) |

Each fake edge is a small tokio HTTP server in the test serving `/world/rules`, `/world/view` (with a `stubMove`),
`/world/act` and `/world/wait` on the agent's own socket; the world opens when the runner first waits on it and closes
after three moves. Evidence (every fact, the moves, the timings, the proofs) lands in
`output/e2e/sandbox-<kind>/<stamp>/evidence.json`.
