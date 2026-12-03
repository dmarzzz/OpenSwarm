# Host requirements

What a machine needs for each thing OpenSwarm does on it, with the command that checks it. `openswarm doctor
SPEC` runs the checks for a spec and prints one line per check; the tables below say what it is looking for
and why. Versions here were current on 2026-10-15; the pins live in the files named in each row.

## Summary

| Task | Machine | Isolation | Checked by |
|---|---|---|---|
| `new`, `params`, `check`, `plan`, `compare` | any macOS or Linux with the binary | none needed; nothing runs | the command itself |
| `play` | plus Python 3.11 or newer; Docker for a world of your own | built-in and catalog worlds: a host subprocess; your own world: a Docker container (no network, read-only, unprivileged) | `play` refuses an older Python and says when Docker is down |
| Docker prototype (`sandbox.kind = "docker"`) | macOS with Docker Desktop 4.95.0 or newer, or Linux with rootless Docker Engine on cgroup v2 | containers on a shared kernel: prototyping only | `openswarm doctor SPEC` |
| Apple development sandbox (`"apple"`) | macOS 26 or newer on Apple Silicon with the `container` CLI 1.5.x | one Virtualization.framework VM per agent | `openswarm doctor SPEC` |
| The native profile (`"firecracker"`) | x86_64 Linux with `/dev/kvm`, cgroup v2 and root over SSH; Ubuntu 24.04 is the tested release | one jailed KVM microVM per agent: the security boundary | the host workflow's `probe` step |
| `run --on do` from a laptop | the laptop above, plus a target plugin and its cloud credential | the run host is the native profile | `run --on do --plan` |

## The binary and `play`

- `openswarm` is a static-ish Rust binary; building it needs Rust 1.94.1 (`src/rust/rust-toolchain.toml`
  selects it through rustup) and about 3 minutes on a 12-core build ([Install](../getting-started/install.md)).
- `play` and the project verbs that read a world's manifest run the Python SDK the binary carries, with the
  first of `python3.13`, `python3.12`, `python3.11` or `python3` on `PATH` that is 3.11 or newer. A stock
  macOS `python3` is 3.9 and is skipped. `OPENSWARM_HOST_PYTHON` names one explicitly.
- The carried source tree unpacks once under `~/.cache/openswarm/` (about 20 MB) and is digest-checked on
  every use.

## Docker prototype

Prototyping only: agents share the host kernel, and every record says so (`securityAcceptance: false`). The
full policy is in [Docker prototyping](../DOCKER_PROTOTYPE.md).

| Host | Required | Why |
|---|---|---|
| macOS | Docker Desktop 4.95.0 or newer with VirtioFS; a local unix daemon socket | 4.93 fixed VM-to-host unix socket forwarding, which the per-agent edge socket relies on |
| Linux | rootless Docker Engine, cgroup v2, the systemd cgroup driver, delegated CPU, memory and PID controllers | the per-agent limits are cgroup limits; a rootful daemon would give the orchestrator root |
| both | the default seccomp profile; the guest image for this architecture in Docker's store (`BUILDER=docker just guest`); a source checkout's Python SDK | the image carries `swarm-init` and `swarm` for the host's architecture |

Refused: a remote or TCP Docker endpoint, rootful Linux Docker, an image not in Docker's store (`openswarm
doctor` says `not in docker's store (build it: just guest)`).

## Apple development sandbox

| Required | Check |
|---|---|
| macOS 26 or newer on Apple Silicon | `sw_vers` |
| hardware virtualization | `sysctl kern.hv_support` prints `1` |
| the `container` CLI 1.5.x with its system service running | `container system status` |
| the guest image's linux/arm64 manifest in `container`'s store | `container image inspect openswarm-guest:dev` |

Each agent gets its own Virtualization.framework kernel with `--network none`, but the guest root can write its
root filesystem (container 1.5 cannot combine `--read-only` with `--publish-socket`) and the Mac host has no
jailer or seccomp equivalent. Apple is a supported development sandbox, never a substitute for the native
profile ([Sandboxes](../concepts/sandboxes.md)).

## The native profile: a Linux/KVM host

The run host for `firecracker`, whether leased by a plugin, named with `--on ssh://root@HOST` or this machine
with `--on local`.

| Required | Check | Why |
|---|---|---|
| x86_64 Linux; Ubuntu 24.04 is the release the kits are built for and tested on | `uname -m`, `lsb_release -rs` | the kit's host binaries and guest images are x86_64; the Nix images are built on Ubuntu 24.04 |
| KVM: `/dev/kvm` present and usable by root; on a cloud VM, nested virtualization enabled | `ls -l /dev/kvm`; the probe performs a real `KVM_CREATE_VM` ioctl | Firecracker is a KVM VMM; a host without working KVM fails `setup` closed |
| cgroup v2 with delegated controllers | `stat -fc %T /sys/fs/cgroup` prints `cgroup2fs` | every guest and service runs in its own cgroup under `/sys/fs/cgroup/firecracker` |
| root over SSH with a pinned host key; the root identity `OPENSWARM_SSH_IDENTITY` or `~/.ssh/id_ed25519` | `ssh root@HOST true` with the key in `~/.ssh/known_hosts` | the host workflow registers services and starts the jailer as root |
| CPUs and memory for the cohort: `agents.count + 2` guests of `sandbox.cpus` and `sandbox.memory_mib`, the five host services, a kernel reserve, and a build floor of 8 vCPU / 16 GiB when the kit is built there | `openswarm run --on TARGET --plan` prints the size | admission refuses an undersized host before anything starts |
| outbound HTTPS from the gateway's uid to the provider | the `egress` step expects a 401 or 403 without a key (also 200 for an `upstream` proxy that lists models publicly) | the gateway is the only process that reaches the internet |

Measured on 2026-10-14: fifty Nanocodex agents of 1 vCPU / 1 GiB ran on a 40 vCPU / 160 GiB DigitalOcean
droplet (`g-40vcpu-160gb`) with about 9 minutes of serial cold start; a cold `run --on` including the kit build
took about 18 minutes end to end. Both numbers are from single runs recorded in `notes/LOG.md`, not a
benchmark.

A host that still answers on port 22 after `openswarm down` is reported as not down, whatever the plugin
claimed. The droplet, firewall and SSH key a plugin creates are the operator's to pay for until the plugin's
`down` succeeds and OpenSwarm's own read-back agrees.

## The build host for a kit

A kit's host binaries and guest images are built on an x86_64 Ubuntu 24.04 host over SSH (`openswarm run --on`
does it on the run host unless the lock pins a kit, or a prebuilt kit is fetched). It needs Rust 1.94.1, Nix
with flakes for the images ([Guest images without Docker](../GUEST_IMAGES_NIX.md)), and no KVM. About 395
seconds on 2026-10-15 for a cold build on a fresh droplet, measured once.

## Not supported

- Windows, for anything but reading records.
- A Linux host without KVM (a nested VM with virtualization disabled, most CI runners) for the native profile.
  Use the Docker prototype there.
- Running `openswarm run` as root on a laptop: the development profiles refuse root; the native profile is
  reached through the registered host workflow.
