# Troubleshooting

Every refusal OpenSwarm makes is meant to be one screen that ends in the fix. This page collects the ones a first
week produces, keyed by the words on the screen, with the cause and the fix. Where a message is the binary's, it is
quoted as the binary prints it; where the symptom has no single message (a run that dies mid-game), the heading is
the symptom. Missing one that cost you time is a documentation bug: add it here.

## Specs and projects

### `sandbox.kind = "docker" is weaker than a microVM and needs sandbox.reason (no silent fallback)`

A spec names `docker` or `process` without a `sandbox.reason`. Add one sentence saying why a sandbox weaker than a
microVM is acceptable for this run; it is recorded. There is no default kind and no fallback
([Sandboxes](../concepts/sandboxes.md)).

### `unknown sandbox.kind "..." : firecracker, apple, docker or process`

The four providers are the only values. `apple` is macOS, `firecracker` is Linux with KVM, `docker` and `process`
run anywhere with a reason.

### `world.params.<knob>: unknown knob; did you mean <other>?`

A misspelt knob. `openswarm params` lists every knob with its type, range, lab value and meaning. The resolver
suggests the nearest name; an unknown knob is never passed through as a default.

### `world.teams must be KxN covering all N agents, or all`

`teams = "5x10"` needs exactly 50 agents. After changing `agents.count`, change the teams to match (`"1xN"` for one
team) or remove the key. A sweep arm whose count no longer fits is refused before anything is written.

### `gateway.mode is required for agents with a model client`

Any client other than `scripted` talks to a model, so the spec must say where: `mock` (no provider, no key) or
`openai`, `anthropic`, `upstream`.

### `agents.model is required for nanocodex (agent-N)`

Nanocodex needs a model id. The id every recorded run used is `gpt-6-luna`; the pinned client's accepted ids are in
[Agent clients](../reference/clients.md).

### `real-provider specs need an explicit model allowlist`

A host run with a real provider requires `gateway.models = [...]`. The catalog's specs have it; a hand-written spec
needs the line.

### `agents.command_row is required for a guest command client`

A `command` client inside a guest must name the launch-manifest row its executable matches, so the guest can verify
the binary's hash. `process` rehearsal has no rows and refuses the key instead.

### `run` refuses a spec with `[[sweep]]` tables

A spec that declares arms is a sweep. `openswarm sweep` runs the arms; `run` refuses so a sweep is never silently run
as its base arm.

### `... already holds openswarm.toml: edit it, or openswarm init to re-lock it`

`new` refuses a directory that is already a project. Edit the spec there, or run `openswarm init` in it to write a
fresh lock.

## `play` and the SDK

### `determinism: FAIL` in `play`

The two games under `PYTHONHASHSEED=0` and `=1` produced different events. The world iterates a set or dict in hash
order, reads the clock, or draws randomness outside `self.eng.rng(...)`. The rules and the fix are in
[Determinism and replay](../concepts/determinism-and-replay.md); the diff names the first differing event.

### `play` says `Docker is not running`

A world file of your own plays in a Docker container ([Write a world](write-a-world.md)): start Docker Desktop (or
the daemon). `--host-dev` imports it into a host subprocess instead, for your own code only.

### `the world program exited during hello`

The world died before it answered: a syntax error, a failed import, or `setup` raising. The world's stderr follows
the message. `Network is unreachable` or `Read-only file system` there means the world tried something the
container (and a world guest) refuses.

### `OPENSWARM_HOST_PYTHON=... is not Python 3.11 or newer`, or `play` cannot find a Python

The SDK needs Python 3.11 or newer. The binary tries `python3.13`, `python3.12`, `python3.11` and `python3` on
`PATH`; a stock macOS `python3` is 3.9. Install one (`brew install python@3.12`, `uv python install 3.12`) or set
`OPENSWARM_HOST_PYTHON`.

## `doctor` and local runs

### `not in docker's store (build it: just guest)`

The guest image for this architecture is not in Docker's image store. `BUILDER=docker just guest` from `src/rust/`
builds it; on a Mac that also has Apple's `container`, `BUILDER=docker` is what puts it in Docker's store rather than
`container`'s ([Docker prototype](../getting-started/docker-prototype.md)).

### `docker/daemon: the docker CLI is not installed`

The Docker prototype needs the `docker` CLI on `PATH` and a running daemon: Docker Desktop 4.95.0 or newer on macOS,
rootless Docker Engine on Linux ([Host requirements](../reference/host-requirements.md#docker-prototype)). Install
one, start it, and rerun `openswarm doctor`.

### `world/host: world programs run through uv in a checkout: install uv`

In a checkout, built-in worlds run through `uv` and the Python SDK. Install uv (https://docs.astral.sh/uv/), then
create the SDK environment with the `uv sync` step and its environment variables in
[the Docker prototype's setup](../getting-started/docker-prototype.md). `uv could not run the SDK` under the same
check means uv is present but that environment is not; the same step repairs it.

### `doctor` fails the Docker host check

The prototype admits Docker Desktop (macOS, 4.95.0 or newer, VirtioFS) and rootless Docker Engine (Linux, cgroup v2,
delegated controllers). A remote or TCP endpoint and a rootful Linux daemon are refused by design
([Host requirements](../reference/host-requirements.md#docker-prototype)).

### `doctor` says `apple` needs macOS 26, `kern.hv_support`, or `container` 1.5.x

The Apple sandbox is Virtualization.framework through Apple's `container` CLI; all three are required, and the
image's linux/arm64 manifest must be in `container`'s store. Pull or build with `--platform linux/arm64`, or every
platform is unpacked (about 1 GB each).

### Less than 15 GiB free where runs go

`doctor` requires 15 GiB free in the runs directory. `--runs DIR` points runs elsewhere.

### The run directory is on `tmpfs` or a network filesystem: refused

The gateway's durable journal requires a local filesystem (`ext4`, `xfs`, `btrfs`, `apfs`, `overlay`). Keep run
directories under the project or `.runs/`, not `/tmp`.

### `preflight failed` and exit 1, with a probe named

A guest failed a confinement probe, did not start, ended before ready, or was not ready within `--ready-timeout-s`
(180 s). The world was never opened. `required probes not passed: N missing (...)` (also `skipped`, `failed`,
`conflicting`, `unknown`) means an `apple` or Firecracker guest became ready without every probe its guest kind
owes passed: the guest image and the host binary were built from different sources, or the guest skipped a
check. Rebuild the guest image from the same checkout as the binary. `probes.jsonl` and `facts.jsonl` in the run
directory say which guest and which probe; the manifest and the report name it. On the Apple sandbox a cold start
of 7 to 10 seconds per guest is normal, not a hang.

### Running as root is refused

The development profiles run every service as the invoking user and refuse root, because root would make every host
process root. The native profile reaches root through the registered host workflow (`run --on`), not through
`openswarm run` as root.

## Model calls

### HTTP 429 `rpm_exceeded` or `tpm_exceeded` in `spend.jsonl`

The gateway's per-agent sliding-minute limits (`gateway.rpm`, `gateway.tpm`) refused a call. Raise them in the spec
or remove them (no limit). A refused call is recorded; the run goes on. The guest runner waits out the `retry-after`
before retrying.

### `400 unbounded_input` on a request with an image or file

A request carrying media needs `media_ceiling_tokens` in the gateway's config so its tokens can be bounded; without
it the gateway refuses the call rather than guess.

### `503 ledger_full`

The gateway's journal reached `ledger.max_calls` or `ledger.max_bytes`. The run can reopen with a raised limit; the
bounds are not part of the policy hash ([`GATEWAY.md`](../../rust/docs/GATEWAY.md)).

## Host runs (`run --on`)

### `--on NAME: no plugin named 'NAME' is allowlisted. Plugins are never found on PATH.`

`run --on NAME` runs only an executable listed in `~/.config/openswarm/targets.toml` (or
`$OPENSWARM_CONFIG_DIR/targets.toml`) as `[targets.NAME]` with its `path`. Copy the DigitalOcean example out of the
repository, rename it `openswarm-target-NAME`, make it and its directory non-writable by group and others, and list it
([Run on a cloud host](../getting-started/run-on-a-cloud-host.md)). A project's own `openswarm.targets.toml` is only
shown as a suggestion and never run.

### `--on ...: a target is local, ssh://root@HOST or an allowlisted plugin name`

The three target shapes. `ssh://root@HOST` needs the host's key already in `~/.ssh/known_hosts`.

### The plugin fails with `tofu: command not found`

The example DigitalOcean plugin shells out to OpenTofu. Install `tofu` and make sure it is on the `PATH` the plugin
sees (`~/.local/bin` is a common miss).

### `setup` refuses the host: KVM, cgroup v2, or capacity

The host workflow's `probe` performs a real `KVM_CREATE_VM` ioctl and checks cgroup v2 controllers before admitting
a cohort. A cloud VM without nested virtualization, a host without `/dev/kvm`, or a host smaller than the plan's size
fails closed. `run --on TARGET --plan` prints the size the cohort needs; the plugin picks a size at least that large.

### `config-changed` on a rerun

A host run's `config.json` is written once; running the same run id again with different settings refuses. Use a
new run id, or the same settings.

### `evidence-rejected` (exit 2) after a failed `execute`

`export` after a failed run collected diagnostics and performed cleanup, and refuses to call the result accepted. The
archive, the original error, `service-stop.json` and `host-cleanup.json` are under `export/`
([`DEPLOY.md`](../DEPLOY.md#the-steps-and-their-receipts)).

### A second run on the same host fails at registration (GID collision)

A native host takes one registration at a time: the per-run groups use fixed GIDs, and a closed run's groups must be
cleared before the next registers. Product roadmap S1b. Until then, `openswarm down` and a fresh lease, or one run
per host.

### The world dies mid-game with `world deadline` in the facts

Guest lifetimes default to 24 hours since 2026-10-14; an older kit's 900-second deadline, anchored at guest boot,
expired during a long cold start. Rebuild the kit from current source (`run --on --rekit`).

### `down` reports the host as not down although the plugin said it destroyed it

OpenSwarm probes the host's address itself after the plugin's `down` and believes the probe, not the reply: the host
is gone only when port 22 answers at none of three probes 10 seconds apart, or a different key answers. Check the
cloud console; a powered-off droplet still exists and is billed until destroyed.

### A laptop that changed networks lost the run

It did not: the run continues under its registration on the host. `openswarm ps` shows it; `openswarm logs RUN -f`
reattaches. The DigitalOcean plugin re-pins the host firewall to the controller's current address on every `status`
call, every two minutes.

## Records

### `replay: mismatch` or `openswarm replay` exits 1

A fresh engine fed the recorded inputs did not reproduce the recorded events. For a world of your own, the cause is
almost always a determinism rule broken in a way two hash seeds did not expose ([Determinism and
replay](../concepts/determinism-and-replay.md)); `replay.json` names the first mismatch. For a record from another
checkout, replay runs through this checkout's registry and is refused when the world's digest differs.

### `compare` labels a rerun "derived" that should be lab-equivalent

Lab-equivalent requires the bundle digest to equal the catalog's pin and every knob to equal the lab's declaration.
`openswarm params` marks set knobs with `*`; the lock's `world.bundle_sha256` must equal the catalog's `bundle` for
the family. The label is computed from the record, so a hand-edited lock changes nothing.

## Related

- [FAQ](../reference/faq.md): the questions that are not errors.
- [Lifecycle and cleanup](../concepts/lifecycle-and-cleanup.md): what each phase does when it fails.
