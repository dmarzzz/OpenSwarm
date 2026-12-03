# Docker prototype

At the end of this page three agents have played a built-in world inside Docker containers on a laptop, with a
mock model answering their calls, the run replayed and its record served by the read-only live API. No cloud
account and no provider key are involved. Docker is the local prototyping path on macOS and Linux: agents share
the host kernel, so every record it produces says `securityAcceptance: false`, and nothing it shows is a security
result ([Sandboxes](../concepts/sandboxes.md)). The policy and acceptance scope are in
[`DOCKER_PROTOTYPE.md`](../DOCKER_PROTOTYPE.md); this page is the shortest path through it.

## From a project: `openswarm run --on docker`

The shortest path from a world you are writing to real agents playing it on this machine, with the same
`openswarm.toml` that `run --on do` later takes to Firecracker:

```sh
openswarm new mytown --blank && cd mytown
openswarm play                         # seconds: scripted agents; your world in its container
openswarm key set openai < ~/openai.key
openswarm run --on docker              # real agents in Docker containers, your world in its own
openswarm run --on do                  # the same spec on Firecracker microVMs
```

`run --on docker` starts the live API with the run (`openswarm provider` and `openswarm collector`, both ending
with it) and prints its address: `/v1/watch` lists the run and `/v1/runs/RUN/stream` follows it
([Observe a live run](../guides/observe-a-live-run.md)). `openswarm compare` then puts the local run beside a cloud
run of the same spec, with a `sandbox` row saying which was which. It writes `.openswarm.docker.toml` beside the project's spec, changing only the sandbox
(`sandbox.kind = "docker"` with its recorded reason, starts side by side) and naming the key `key set` stored
(`--mock`: the mock model instead), then runs it. A world of your own runs in a Docker world container (a pinned
`python:3.12-slim`, no network, read-only, unprivileged, its directory and the SDK mounted read-only), never on this
host; the replay hashes the world file again, refuses a changed one and replays it in a fresh container. It needs the
agents' guest image once; the first `run --on docker` builds it, or:

```sh
openswarm guest build                  # Docker only: no Rust, Zig or checkout on this machine
```

`guest build` compiles `swarm-init` and `swarm` in a pinned `rust:1.94.1-alpine` container (static musl for this
machine's architecture) from the source the binary carries, then builds `openswarm-guest:dev` around them. On Apple
silicon it fetches the pinned aarch64 nanocodex from the repository's `guest-deps-nanocodex-30b36413` release with
`gh` and checks its sha256 (`--nanocodex PATH` gives one); upstream publishes no Linux aarch64 build, and under
amd64 emulation the runner's seccomp filter fails closed, so the x86_64 image does not run real agents on a Mac.
Measured on an M-series Mac (2026-10-15): about 2 minutes cold, seconds when cached.

Measured on an M-series Mac with Docker 29.8.2 (2026-10-15): the blank world, four nanocodex agents on gpt-6-luna,
120 s, 2 min 15 s end to end, replay match.

## Prerequisites

- macOS: Docker Desktop 4.95.0 or newer with VirtioFS. Linux: rootless Docker Engine on cgroup v2 with the systemd
  cgroup driver and delegated CPU, memory and PID controllers. A remote or TCP Docker endpoint and rootful Linux
  Docker are refused ([Host requirements](../reference/host-requirements.md#docker-prototype)).
- A clone of the repository with Rust through rustup ([Install](install.md)), plus `uv`, `just`, `cargo-zigbuild`
  and Zig (the guest binaries are static musl builds) and Docker Buildx (included in Desktop; a rootless Engine may
  need the plugin).
- Python 3.11 or newer for the launcher.

## 1. Build the binary, the SDK environment and the guest image

From `src/rust/`, with every build output outside `src/`:

```sh
cd src/rust
export CARGO_TARGET_DIR="$PWD/../../.build/docker-prototype"
export UV_PROJECT_ENVIRONMENT="$PWD/../../.venv-rust-sdk"
export UV_CACHE_DIR="$PWD/../../.build/uv"
export OPENSWARM_DEV_ROOT="$PWD"
export OPENSWARM_PYTHON="$UV_PROJECT_ENVIRONMENT/bin/python"
export PYTHONDONTWRITEBYTECODE=1
uv sync --locked --python 3.12.13 --all-packages
docker buildx version
cargo build --locked --release -p openswarm -p swarm
BUILDER=docker just guest
export OPENSWARM_BIN="$CARGO_TARGET_DIR/release/openswarm"
```

`uv sync` creates the SDK environment the world runs in. `just guest` builds `swarm-init` and `swarm` for this
machine's architecture and the guest image `openswarm-guest:dev` around them; `BUILDER=docker` matters on a Mac that
also has Apple's `container`, because the image must land in Docker's store. On arm64 the image ships without
Nanocodex, which the scripted and mock examples do not need.

## 2. Check the machine

```sh
"$OPENSWARM_BIN" doctor examples/prototype.toml
```

One line per check, `ok` or `FAIL` with the fix: the OS, an admitted Docker host (Desktop or rootless), cgroup v2
and seccomp, the image's immutable id, the world host's Python, free disk where runs go (at least 15 GiB). Exit 1
means something to fix before a run.

## 3. Run three scripted agents

```sh
"$OPENSWARM_PYTHON" -IB scripts/prototype.py examples/prototype.toml --image openswarm-guest:dev
```

`examples/prototype.toml` is three scripted agents in the `echo` world for 12 seconds, `sandbox.kind = "docker"`
with its reason, `start_parallel = 3`. The launcher starts the run, the collector and the read-only live API
together, prints the API's URL and the session directory, and keeps the API up until Ctrl-C. It makes a fresh private
session every time; a failure never selects an older run or deletes evidence. `--exit-after-run` stops the API once
the collector has sealed the run.

## 4. Run mock model calls and check the whole data contract

```sh
"$OPENSWARM_PYTHON" -IB scripts/prototype.py examples/prototype-models.toml \
  --image openswarm-guest:dev --check-data --exit-after-run
```

`prototype-models.toml` runs three `command` agents whose pinned shell launch makes one HTTP request to the mock
model and one world action per episode, with `gateway.mode = "mock"` and `record_bodies = true`. `--check-data`
compares every event, call body, performance sample and bundle digest the API serves against the record on disk, and
fails on any missing prerequisite, truncated body or recording stop. It is the acceptance fixture for the data
contract, not an AI client; a real client uses `client = "nanocodex"` or a `command` recipe with a launch row pinned
in the image ([Agent clients](../reference/clients.md)).

## What the prototype accepts

- The pinned built-in worlds, the sixteen in the SDK, in a host subprocess, and a world of your own in a Docker
  world container: arbitrary Python never runs on the host because agents happen to be in containers. The native
  profile's world guests are the isolation boundary ([Run on a cloud host](run-on-a-cloud-host.md)).
- Scripted agents, the mock model, and real model calls through the gateway with `gateway.mode = "openai"` and a
  key from `openswarm key set openai`.
- The same record, replay and live API as every other profile, labelled `profile: prototype`.

## Next steps

- Watch it: the API URL the launcher prints serves `/v1/watch`, the stream and the bundle
  ([Observe a live run](../guides/observe-a-live-run.md)).
- Read what it wrote: [The run record](../reference/run-record.md).
- Move to isolation: [Run on a cloud host](run-on-a-cloud-host.md).
