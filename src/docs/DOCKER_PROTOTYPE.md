# Docker prototyping

**PROTOTYPING USE ONLY.** Docker is the common local experiment path on macOS and
Linux. It uses the same world API, model gateway, record format, replay and Live
API as other development runs. It is a shared-kernel boundary, with no native
security acceptance. Firecracker remains a separate, explicit deployment path;
neither provider silently falls back to the other.

The product promise is **easy swarm experimentation with constrained access,
reliable cleanup, and verifiable results**. Prototype runs must still pass their
probes, reconcile their records, replay exactly and verify container removal.
An incomplete result is a failed run, even when the world produced scores.

## Host requirements

| Host | Required runtime | Kernel boundary |
| --- | --- | --- |
| macOS | Local Docker Desktop 4.95.0 or newer, VirtioFS enabled | Agents share Desktop's Linux VM kernel |
| Linux | Rootless Docker Engine, cgroup v2, systemd cgroup driver and delegated CPU/memory/PID controllers | Agents share the Linux host kernel |

Both require the default Docker seccomp profile, a local Unix daemon endpoint,
the architecture-matching guest image and the source checkout's Python SDK.
Remote/TCP Docker endpoints and rootful Linux Docker are refused. There is no
need to give an agent the Docker socket, a host checkout, provider credentials,
host networking or privileged mode.

[Docker release notes](https://docs.docker.com/desktop/release-notes/#4930)
document a VM-to-host Unix-socket forwarding security fix in 4.93. The supported
floor is the tested patched 4.95 release. Desktop version alone is not an
acceptance result: each run must deliver its root facts and complete edge requests
before Ready. Facts use a fixed root-only `docker exec` relay because a guest-created
socket was not reachable from the Mac in acceptance testing. The relay accepts no
path or command from agents and preserves the bounded, versioned facts stream.
Facts and episode logs live in a root-only Linux tmpfs, never a host bind mount:
Mac acceptance found that VirtioFS did not enforce the required guest UID boundary.
The guest must prove that agents cannot read that directory or connect to its
facts socket. Socket and directory permission failures are fatal.

Desktop's edge transport uses its [documented individual socket mount](https://docs.docker.com/desktop/release-notes/#4400)
with `--volume …:ro`. An actual 4.95 check found `--mount` rejected that same existing socket;
Linux retains `--mount`. Both paths verify the exact source, target and read-only
setting before guest execution. The private host parent directory is never shared.

On Linux, follow Docker's [rootless setup](https://docs.docker.com/engine/security/rootless/)
and [resource delegation requirements](https://docs.docker.com/engine/security/rootless/tips/#limiting-resources).
Missing delegation is a refusal, never silently unlimited execution. Rootless
Docker does not provide every host LSM feature; this profile does not claim a
universal AppArmor policy.

## First run from source

There are no published release binaries or guest images yet. From `src/rust/`,
use Rust 1.94.1, uv, just, cargo-zigbuild, Zig and Docker Buildx. Desktop includes
Buildx; a rootless Engine installation may need the Buildx plugin separately.

```sh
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
"$OPENSWARM_BIN" doctor examples/prototype.toml
"$OPENSWARM_PYTHON" -IB scripts/prototype.py --image openswarm-guest:dev
```

`BUILDER=docker` matters on a Mac with both runtimes: the image must land in
Docker's store. The launcher requires Python 3.11 or newer. It starts the run,
collector and read-only API together, prints the API URL and owned session
directory, and keeps the API available until Ctrl-C. It creates a fresh private
session every time; failure never selects an older run or deletes evidence.
`--exit-after-run` ends the API after the collector has sealed.

The default example runs three scripted agents in the echo world without model
access. To check model calls and the complete data contract with a mock provider:

```sh
"$OPENSWARM_PYTHON" -IB scripts/prototype.py examples/prototype-models.toml \
  --image openswarm-guest:dev --check-data --exit-after-run
```

That fixture uses the pinned shell launch and mock gateway. It makes no paid
calls and needs no credentials. Real clients use the normal gateway configuration
and a launch row pinned in the guest image. For `client = "command"`, set
`agents.command_row` to that row; the executable must match its manifest hash.
The ARM64 image needs the separately pinned Nanocodex binary to run Nanocodex;
the scripted and mock-data examples do not depend on it.

Docker runs the pinned built-in world registry, including the fourteen
research worlds, in a host subprocess, and a world of your own in a Docker
world container (no network, read-only root, no capabilities, uid 65534, its
directory and the SDK mounted read-only, stdin and stdout its only channel);
arbitrary Python never runs on the host just because the agents use
containers. The replay registry hashes the world file again, refuses a file
that changed since the run, and builds its own container command; the
recorded argv is never run. A world container is a development sandbox on a
shared kernel; the isolation boundary for custom worlds is the native
profile's world guests.

## Access and resource policy

Each agent gets a private network namespace with no external interface, a
read-only root, bounded `/work`, `/tmp` and `/run`, private PID/IPC/cgroup
namespaces, finite CPU/memory/PID limits and no swap above its memory budget.
Only its own edge socket is bind-mounted, read-only. Facts and episode logs
stay in a separate bounded root-only tmpfs inside the container. The edge binds
identity to the listener; guest-supplied identity does not grant another agent's
access.

Trusted init retains seven capabilities for UID changes, file ownership and
cleanup. Runner and agent execute as different non-root UIDs with empty
capability sets and no-new-privileges. Their filter is stacked on the trusted
Docker baseline and checked before execution. There is no writable delegated
host cgroup or CAP_SYS_ADMIN in the guest.

Docker enforces resources across the whole container. It does not provide the
native per-episode cgroup accounting contract. Init instead kills and verifies
the complete agent UID cohort before another episode can start. Unreadable
process state or uncertain cleanup fails the run. `prototype-episode` facts
contain observed exit/output/cleanup information and do not invent CPU, OOM,
peak-memory or cgroup-empty measurements.

Each episode starts fresh processes; `/work` belongs to the same agent for the
container's lifetime and can retain notes between episodes. UID-cohort cleanup
does not promise a fresh filesystem. Different agents have separate scratch mounts.

## Data API and local record

The CLI banner, plan and manifest say `profile: prototype`, `prototypeOnly: true`
and `securityAcceptance: false`. They also identify `resourceScope: container`
and `episodeCleanup: uid-cohort`.

The standard [Live API](specs/LIVE_API.md) supplies host discovery, run rows,
plans, snapshots, ordered events, live streams and resume, call details, model
request/reply bodies when recording is enabled, and downloadable bundles. Every
completed Docker episode gets an `agent.episode.result` event; runner totals
retain all episodes across collector restarts. Tokens and call outcomes are
recorded without inventing dollar prices.

The performance API exposes the metric catalogue at `/v1/perf/metrics`, recorded
measurements at `/v1/perf/samples`, and percentile summaries at `/v1/perf/summary`.
The data checker compares every sample for the run with the independent Python
`scripts/perf/extract.py` reference, requires `truncated: false`, and compares all
three summary groupings with `scripts/perf/summarize.py`. It checks catalogue units
and rejects fabricated CPU, memory or price fields. Unsupported measurements
remain absent.

Raw inputs, world events, probes, facts, service/access/timing records, final
state, replay verdict and manifest remain in the run directory. Client stdout
and stderr are exported before container deletion, capped at the configured
per-stream limit with an explicit truncation marker. Their byte counts and
episode coverage must agree with root's completion facts. Init diagnostics are
retained separately even when preflight fails.

Full raw client logs are **local record files**. The existing API bundle exposes
sanitized views and recorded model bodies, not an unrestricted file browser or
the complete raw run directory. This is the same API contract for every provider.
`check-docker-data.py` compares it against the local record, verifies exact model
bodies, event coverage/resume, bundle ranges/digests and read-only access rules.
It also checks invalid performance queries and read-only access to all three
performance endpoints. It fails on missing prerequisites, recording stops or
truncated model bodies or performance samples.

## Ownership and recovery

Creation and start are separate operations. An unpredictable ownership label
and immutable container ID bind every subsequent operation. Configuration is
read back before and after start. Runtime executable, local daemon endpoint and
daemon identity are pinned; a context or socket change cannot produce a false
successful removal on a different daemon.

Before allocation, a durable claim is written under
`$XDG_STATE_HOME/openswarm/docker`, or `$HOME/.local/state/openswarm/docker`.
An advisory lock protects active runs. A later start reconciles unlocked claims
on the same daemon, verifies ownership, removes only those owned containers and
checks absence. It never prunes unrelated Docker resources. An ambiguous create
that is not yet visible stays unresolved and blocks admission; its missing
container is not proof that the daemon cannot still complete the request.

Returned failures and interruption run the same teardown path. Queued launches
are cancelled; admitted launches must return their outcomes before cleanup is
sealed. Controller or machine death is recorded for subsequent recovery; it is
not advertised as an instantaneous independent supervisor. Keep the state
directory until recovery is complete.

## Acceptance

Unit tests and fake Docker subprocesses verify ownership, timeouts, recovery,
configuration refusal, log bounds and API transformations. They establish no
real-host isolation or performance claim. The release check also requires actual
Mac and rootless Linux runs, hostile probes, exact replay, full mock-model data
acceptance and independent absence checks. Native security gates remain separate.

Test receipts and failed attempts live under `.runs/docker-prototype/`; the
published work log records which real-host gates have actually passed.

The prototype campaign archive
preserves the source and image pins, real Mac/rootless Linux mock-model runs,
full data API checks, hostile probes, replay and independent cleanup evidence.
The Mac interruption journey also verifies graceful Ctrl-C cleanup. These are
bounded development checks, not a security audit, native acceptance or a speed
comparison. Custom-world isolation and packaged release binaries/images remain
separate work.
