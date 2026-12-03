# Apple sandbox on a Mac

At the end of this page eight scripted agents have played the `market` world on a Mac, each in its own
Virtualization.framework virtual machine with its own kernel and no network, through Apple's `container` runtime,
with the run replayed and its record on disk. This is the development sandbox for a Mac: stronger isolation than the
Docker prototype, weaker than the native profile, and never a security result ([Sandboxes](../concepts/sandboxes.md)).
The provider's start and teardown sequence and its known limits are in
[`SANDBOXES.md`](../../rust/docs/SANDBOXES.md); the step-by-step account of a run is
[`RUNNING.md`](../../rust/docs/RUNNING.md). The outputs on this page are described, not recorded: this path was
last exercised in the donor's journeys and the Apple 3-agent E2E of 2026-10-14, not for this page.

## Prerequisites

- macOS 26 or newer on Apple Silicon, with hardware virtualization (`sysctl kern.hv_support` prints `1`).
- Apple's `container` CLI 1.5.x with its system service running (`container system start`).
- A clone of the repository with Rust through rustup, `uv`, `just`, `cargo-zigbuild` and Zig for the guest image
  ([Install](install.md)). The `openswarm` binary alone is not enough: the guest image is built here.
- About 15 GiB free where runs are written, and the image's linux/arm64 layers (about 1 GB).

## 1. Build the binary and the guest image

```sh
cd src/rust
export CARGO_TARGET_DIR="$PWD/../../.build/target"
cargo build --locked --release -p openswarm -p swarm
just guest
```

`just guest` builds `swarm-init` and `swarm` as static aarch64 musl binaries and the image `openswarm-guest:dev`
around them. With both Docker Desktop and `container` installed, the default builder prefers Apple's running
service; the image must be in `container`'s store for this provider. Pulls and inspects use `--platform
linux/arm64` throughout: without it, `container image pull` unpacks every platform, about 1 GB each.

## 2. Check the machine

```sh
"$CARGO_TARGET_DIR/release/openswarm" doctor examples/market-8.toml
```

One line per check: macOS 26 or newer, `kern.hv_support = 1`, `container` 1.5.x with its service running, the
image and its linux/arm64 manifest digest, the world host's Python, free disk. Exit 1 names what to fix.

## 3. Run eight agents

```sh
"$CARGO_TARGET_DIR/release/openswarm" run examples/market-8.toml
```

`examples/market-8.toml` is eight scripted agents in the `market` world, a continuous double auction ported from the
lab, in two teams of four for 120 seconds, `sandbox.kind = "apple"`, `start_parallel = 8`. The run checks the spec,
starts the gateway (none here: scripted agents), the world server and the edge, prepares the image once and records
its digest, starts eight VMs (`container run --network none`, the edge socket relayed in with `--ssh`, the facts
socket published root-only into the guest), waits for every guest's probes to pass, opens the world, watches it to its
time limit, stops every VM with a read-back, replays the record and writes the report. Stdout ends with the run
directory and one summary line, for example `ok: 8 agents (8 acted), closed: time limit, replay match, survivors 0,
top agent-8; probes: 112 passed, 1 skipped (1 no gateway in this run), 0 failed`.

A cold start is slow, not hung: with `container` 1.5.0 and eight guests starting at once, each took 7 to 10 seconds
from its start call to ready on an M1 Max (7.5 s median, measured by the donor on 2026-10-13), almost all of it inside
`container run`; `timings.jsonl` has each guest's parts.

## 4. Replay and read the record

```sh
"$CARGO_TARGET_DIR/release/openswarm" replay runs/<run id>
"$CARGO_TARGET_DIR/release/openswarm" report runs/<run id>
```

`replay.json` is the verdict; `report.md` is the one page; the rest is [the run record](../reference/run-record.md).

## Real agents on this sandbox

`examples/nanocodex-4.toml` runs four Nanocodex agents in `commons` through the gateway. The arm64 guest image carries
Nanocodex only when `NANOCODEX_ARM64` named a build at image time (there is no upstream linux-aarch64 release asset).
`gateway.mode = "mock"` exercises the whole path with no key; `"openai"` with `openswarm key set openai` makes real
calls, with no spending cap in OpenSwarm.

## What this sandbox is and is not

Each agent has its own kernel and no network interface, the same probes run as on every provider, and the record is
the same. The guest's root can write its root filesystem (container 1.5 cannot combine `--read-only` with
`--publish-socket`), the Mac host has no jailer or seccomp equivalent, and the isolation is Apple's, not OpenSwarm's.
Custom worlds are refused on this provider as on every development profile; they need the native profile's world
guests ([Run on a cloud host](run-on-a-cloud-host.md)).

## Next steps

- [Docker prototype](docker-prototype.md): the same run in containers, with the live API started for you.
- [Host requirements](../reference/host-requirements.md#apple-development-sandbox).
- [`SANDBOXES.md`](../../rust/docs/SANDBOXES.md#apple-macos--26-container-cli-15x): the provider's commands, limits and verification.
