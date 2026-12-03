# Refusals

Every code the host workflow can refuse with, what each means, and the fix. The host workflow is the code behind
`openswarm run --on`, `sweep --on`, `ps`, `logs`, `stop`, `down` and `view`, and behind every verb of
`openswarm-host` (`build-kit`, `setup`, `run`, `export`, `recover`, `close`, `salvage`, `status`, `view`). When it cannot go
on, it refuses rather than guess, and the refusal carries a code that stays stable across releases. The page is
keyed by that code; the [troubleshooting guide](../guides/troubleshooting.md) is keyed by the words on the screen.
The last section lists the exit statuses of the `openswarm` binary's own commands (`run`, `check`, `play`,
`replay`), which refuse with a screen and no code.

## What a refusal is

A refusal is one screen on stderr, `openswarm: <code>: <message>`, and exit status 2. The code is a short
hyphenated word asserted by the test suite; the message is for people and may change between releases. Under
`openswarm-host` the same refusal is one JSON line on stdout, `{"ok": false, "refusal": "<code>", "message":
"<code>: <message>"}`, and the same exit status 2. An error that is not a refusal (a bug, an I/O error) exits 1
with a traceback.

Nothing is created or changed after a refusal. A refusal before a step is reached leaves no run directory, no
lease and no lock change. A refusal inside a step of the host workflow is written to that step's receipt,
`receipts/<nn>-<step>.json`, as `ok: false` with `error: {"code": ..., "message": ...}`; the next invocation
keeps the failed receipt as `<nn>-<step>.failed-<k>.json` and retries the step. `config.json` is written once
and never changed by a refusal. An error that is not a refusal is kept in the receipt the same way with the code
`step-failed`. The receipts are described in [`DEPLOY.md`](../DEPLOY.md#the-steps-and-their-receipts).

`run --on` and `sweep --on` run `setup`, `run`, `export` and `close` in turn, so every code of those verbs can
appear under them too; the entries below name the verb whose step raises the code. A refusal under `run --on`
is also recorded in the project's state as `runs/<run>.json` (state `failed`, with `refusal` and `message`),
which `openswarm ps` shows as `failed` and `openswarm logs RUN` prints as its last line, and in the `--result`
file that `sweep --on` reads for the arm (`refusal`, `exit: 2`); the arm's row in `sweep.json` keeps the exit
status. When the refusal comes after the run's `execute` step ended (any code but `evidence-rejected`),
`run --on` still runs `export` and `close`, so the failure's evidence and the host cleanup readback are kept
under the run directory's `export/`. When it comes after `setup` but before `execute` wrote any receipt (a failed
`prepare`, `register` or `egress`), `run --on` runs `recover` and `close` instead, and records the recovery's
`unresolved` list in the project's run record. The host stays leased; `openswarm down` releases it. When the `run`
process itself died there, `openswarm stop RUN` runs the same `recover` and `close`.

A target plugin's refusal during `down` is recorded as the plugin's claim (`plugin_error` in the target's
`target.json`) and never raised; `down` exits 1 when a host is not confirmed down.

## The codes

### Input and configuration

| Code | When | The usual fix |
|---|---|---|
| [`bad-input`](#bad-input) | an argument, a lock value, a spec value, a file or an environment variable has the wrong shape | correct the value the message names |
| [`bad-config`](#bad-config) | the target allowlist `targets.toml` does not parse or an entry is unsafe | correct the line the message names |
| [`missing-prerequisite`](#missing-prerequisite) | a file, key, tool, project or argument the operation needs is absent | create, install or pass it |
| [`config-changed`](#config-changed) | a run's frozen inputs (settings, spec, policy, resolver, plan) differ from what the run was created with | a new run id, or restore the input |
| [`invalid-spec`](#invalid-spec) | the Rust resolver refused the spec or the world drive | fix the spec as the resolver's screen says |
| [`invalid-resolved-plan`](#invalid-resolved-plan) | the resolver answered with something other than a native `openswarm.resolved-plan/1` | use the `openswarm` built from the same source as the host workflow |
| [`resolver-failed`](#resolver-failed) | the local Rust resolver could not run, timed out, or wrote no drive | a working `openswarm` as the resolver |
| [`missing-resolved-plan`](#missing-resolved-plan) | the run predates resolved preflight | a new run |
| [`no-run`](#no-run) | the run id has no directory | `setup` first, or the right id |
| [`out-of-order`](#out-of-order) | a phase was asked before the one it needs succeeded | run the phases in order |
| [`not-supported`](#not-supported) | a sweep spec under `run --on`, or a plugin host on a port other than 22 | `openswarm sweep --on`; a plugin that uses port 22 |

### Host and target

| Code | When | The usual fix |
|---|---|---|
| [`target-not-allowed`](#target-not-allowed) | `--on NAME` names no allowlisted plugin, or the plugin's file is not safe to run | list it in `targets.toml`; fix ownership and modes |
| [`target-failed`](#target-failed) | the plugin gave no answer, a bad answer, or an invalid `up` reply | read `plugin.log` |
| [`lease-short`](#lease-short) | the lease, or the `--ttl` asked for, has less time than the run needs | `openswarm down`, or a longer `--ttl` |
| [`unpinned-host-key`](#unpinned-host-key) | the host's SSH key is not in the known_hosts file | pin it from a trusted channel |
| [`host-unreachable`](#host-unreachable) | SSH with the pinned key never succeeded | check the host, the firewall and the pinned key |
| [`host-not-admitted`](#host-not-admitted) | the run host failed `host_check.py` (KVM, cgroup v2, tools, capacity) | a host that meets [the requirements](host-requirements.md) |
| [`build-host-not-admitted`](#build-host-not-admitted) | the build host failed `build_kit.sh check` | a host that meets [the requirements](host-requirements.md) |
| [`remote-failed`](#remote-failed) | a command on the host exited non-zero, or printed no JSON line | read the stderr tail in the message |
| [`egress-failed`](#egress-failed) | the provider endpoint did not answer 401 or 403 to an unauthenticated request | check `gateway.upstream` and the host's egress |

### Kit and world

| Code | When | The usual fix |
|---|---|---|
| [`kit-mismatch`](#kit-mismatch) | a kit, its copy on the host, or the lock's pin does not match its digest, its profile or this `openswarm` | `run --on TARGET --rekit`, or rebuild the kit |
| [`kit-capacity`](#kit-capacity) | the cohort needs more VMs or more concurrent starts than the kit permits | fewer agents, lower `sandbox.start_parallel`, or a reviewed larger kit |
| [`world-mismatch`](#world-mismatch) | the world drive on disk or on the host is not the one the run was created with | a new run |
| [`build-failed`](#build-failed) | `build_kit.sh build` exited non-zero on the host | read `build.log`; rerun to resume |

### Admission and the run

| Code | When | The usual fix |
|---|---|---|
| [`cohort-not-admitted`](#cohort-not-admitted) | the planner failed, or produced no plan for this cohort | a larger host, or fewer agents |
| [`stale-admission`](#stale-admission) | `plans.json` was not computed from this run's probe | recompute the plans from the fresh probe |
| [`admission-pending`](#admission-pending) | `admit` ended with no `plans.json` | not reached by the current workflow |
| [`prepare-refused`](#prepare-refused) | `native kit prepare` returned no unregistered preparation | read the prepare output |
| [`registration-failed`](#registration-failed) | `bootstrap.sh` exited non-zero | read `bootstrap.log`; one registration per host |
| [`controller-not-isolated`](#controller-not-isolated) | the nonroot controller's SSH checks failed | read `nonroot-ssh.log` |
| [`run-failed`](#run-failed) | the controller gave no exit code in time, died, or ended other than `completed` | read `controller.log` |

### Evidence

| Code | When | The usual fix |
|---|---|---|
| [`evidence-missing`](#evidence-missing) | the controller exited without writing `controller.json` | read `controller.log` |
| [`evidence-rejected`](#evidence-rejected) | the export is unsafe, incomplete, unverified, or follows a failed run | none; the export is diagnostics, not a record |
| [`not-owned`](#not-owned) | `recover` found a descriptor or controller key on the host that is not this run's | recover from the run that owns the host, or a fresh lease |
| [`controller-alive`](#controller-alive) | `recover` found the run's controller still running | `openswarm stop RUN`, or wait for its exit code |
| [`recovery-incomplete`](#recovery-incomplete) | `recover` ended with entries in its `unresolved` list | read `recovery/recovery.json`; rerun `recover`, or `openswarm down` |

### Secrets

| Code | When | The usual fix |
|---|---|---|
| [`secret-exposure`](#secret-exposure) | a key or identity file is readable by others, or a key is in the spec | `chmod 600`; pass the key by file |

## bad-input

Raised by `setup`, `build-kit`, `view`, `run --on`, `sweep --on`, `logs`, `stop`, `down --on`, and by every verb
that reads one of the workflow's JSON files.

- A run id (`setup RUN`, `run --on --id`) that is not 2 to 24 characters of `[a-z0-9-]`, starting with a
  letter and ending with a letter or digit (`run id must be 2..24`, `--id: 2..24`).
- `--host` that is not `user@address`, or whose user is not `root` (`--host must name root`).
- `--on` with `ssh://` that names a user other than root, a host that is not a name or an address, or a target
  that is none of `local`, `ssh://root@HOST` and a plugin name (`a target is ...`).
- `--ttl` that is not of the form `90m`, `3h` or `5400`, or outside 15m to 6h.
- `--home` (a sweep arm's project) that is the arm itself or holds no `openswarm.lock`.
- `openswarm.lock` whose `kit` is not an object, or whose `kit.digest` is not 64 hex digits, `kit.commit` not 40
  hex digits, `kit.source` not 64 hex digits, or `kit.world` not a catalog world name.
- `logs RUN`, `stop RUN` or `view RUN` naming a run this project has no record of (`no run ... in this project`,
  with the five most recent); `view` in a project with no run at all.
- `setup --resolver host` without `--kit-on-host`.
- `setup --resolver host` for a mod, whose drive flattens its base: build it with `openswarm world drive` where
  the checkout is and pass `--world-drive`.
- A JSON file the workflow reads (`config.json`, a receipt, `kit.json`, `openswarm.lock`, `target.json`,
  `plans.json`) larger than its limit (4 MiB; 1 MiB for `kit.json`; 16 MiB for `plans.json`), or carrying a
  duplicate field.
- `OPENSWARM_AGENT_CPU_US` outside 1 to 100000.
- The resolved spec: `sandbox.kind` other than `firecracker` (`there is no fallback`), or `agents.count`,
  `agents.episodes` or `world.duration_s` not positive.
- A mock-gateway run given a provider key (`mock runs must not carry a provider key`); a real-provider spec
  without `gateway.models` (`real-provider specs need an explicit model allowlist`).
- A provider key file that is empty or over 4096 bytes.
- A world drive (`--world-drive`, or the one just built) that is not an `openswarm.world-drive.v1` of at most
  589824 bytes, or has no bundle document.
- `build-kit --commit` naming no commit in the repository, or a bare commit id that `git bundle` cannot bundle
  (`pass a branch, tag or HEAD`).
- `view` on a run whose host is `local`: the viewer mirrors over SSH.

The message names the argument, key, file or variable and the shape it must have. Fix: correct it; where the
run id is refused, a new id.

## bad-config

Raised by `run --on NAME`, `sweep --on NAME` and `down` when they read the target allowlist,
`~/.config/openswarm/targets.toml` (or `$OPENSWARM_CONFIG_DIR/targets.toml`).

- The file: a `[targets.NAME]` table that appears twice; a table other than `[targets.NAME]`; a line that is
  not `key = value` inside a table; a `path` that is not one double-quoted string; a `pass_env` that is not a
  list of quoted names; a key other than `path` and `pass_env`.
- The entry: no `path`; a `path` that is not absolute; a `path` whose file name is not exactly
  `openswarm-target-NAME`; a `pass_env` name that is not a valid variable name, or that is a provider key or an
  OpenSwarm setting (`OPENSWARM_*`, `OPENAI_*`, `ANTHROPIC_*`, `*_API_KEY`, `SSH_AUTH_SOCK`, `SSH_AGENT_PID`).

The message names the file, the line number for a parse error, and the entry. A project's own
`openswarm.targets.toml` is never read for a refusal; its entry is only shown as a suggestion. Fix: correct the
line, as [Target plugins](target-plugins.md#the-allowlist) describes the file.

## missing-prerequisite

Raised by `run --on`, `sweep --on`, `ps`, `logs`, `stop`, `down`, `view`, `setup`, `run`, `export`, `close`,
`salvage` and `build-kit`.

- No `openswarm.toml` in the current directory (`Run this in a project directory`); no `openswarm.lock` beside
  it (`openswarm init writes it`).
- `run --on` with a real provider and no stored key for `gateway.mode` (`no key is stored`; the fix line names
  `openswarm key set PROVIDER`). Under `--plan` the plan prints `key MISSING` instead of refusing.
- `run --on` when this `openswarm` carries no source to build a kit from and no checkout is here (`built
  without git`); the kit source id cannot be computed for the same reason (`cannot read commit`).
- `run --on local` off Linux, not as root, or without `/dev/kvm`.
- `run --on ssh://root@HOST` with no root identity at `~/.ssh/id_ed25519` (`OPENSWARM_SSH_IDENTITY`).
- `view` when `OPENSWARM_VIZ` names no file (`is not a file`; unset it to use the carried viewer); when this
  `openswarm` carries no viewer (`no carried viewer`); when a carried viewer file differs from its `vendor.json`,
  or the staged copy's directory is not this user's alone (`only this user can write`).
- A new `setup` without `--host`, `--identity`, `--known-hosts`, `--spec`, `--kit` or `--kit-digest`
  (`--host local` needs no identity or known_hosts); a spec file that does not exist; no local Rust resolver
  (`--resolver`, `OPENSWARM_RESOLVER`, or `openswarm` on `PATH`); a kit directory with no `kit.json` (`pack a
  kit first`); a real-provider spec without `--provider-key-file`; a provider key file that is not a regular
  file; an `--identity` file that does not exist; `ssh`, `ssh-keygen` or `rsync` not installed; `--host local`
  when not root on Linux.
- `run`, `export`, `close` or `salvage` before `setup` wrote the run's `ssh_config` (`run setup first`).
- A run opened without a remote transport (`no remote transport configured`): reachable only when the library
  is used without its command line.

The message names what is missing and, where there is one, the command that provides it. Fix: provide it.

## config-changed

Raised by `setup` and `run`.

- `setup RUN` for a run id that exists with different settings; the message lists the changed keys. Use a new
  run id, or the same settings.
- After the run was created: the spec file changed; the admission policy changed; the run's pinned Rust
  resolver binary changed (`create a new run`).
- The saved plan differs from what the resolver computes now for the same spec (`saved plan differs from the
  Rust resolver`).
- During resolution: the spec changed while the resolver was reading it, or the resolver binary changed during
  validation.

Fix: a new run id for new settings; for the lifetime of a run, keep its spec, policy and resolver unchanged. See
also [the troubleshooting entry](../guides/troubleshooting.md#config-changed-on-a-rerun).

## invalid-spec

Raised by `setup`, `run` and `run --on`. The Rust resolver (`openswarm plan SPEC --json --profile native`)
refused the spec (`Rust resolver refused the experiment: ...`), or `openswarm world drive` refused to build the
world drive (`the world drive was refused: ...`). The message carries the resolver's own screen, which the
[troubleshooting guide](../guides/troubleshooting.md#specs-and-projects) keys by its text. Fix: change the spec
or the world as that screen says.

## invalid-resolved-plan

Raised by `setup`, `run` and `run --on` when the resolver's answer is not a plan the workflow can use.

- The output exceeds 4 MiB, or is not JSON.
- The JSON is not an object with `schema` `openswarm.resolved-plan/1`, `profile` `native`, an integer
  `required_vms` and an object `spec`.
- The effective spec omits a field the host needs (`name`, `world.name`, `world.duration_s`, `agents.count`,
  `agents.episodes`, `agents.episode_timeout_s`, `agents.client`, `sandbox.kind`, `sandbox.cpus`,
  `sandbox.memory_mib`, `sandbox.start_parallel`, `gateway.mode`, `gateway.models`), or omits the effective
  `gateway.upstream` for a mode other than `mock`.
- `required_vms` is not `agents.count` plus the two world guests.

Fix: the resolver and the host workflow disagree; use the `openswarm` built from the same source as the workflow
(`--resolver`, or `OPENSWARM_RESOLVER`).

## resolver-failed

Raised by `setup` and `run --on`. The local Rust resolver could not complete: it could not be started, or it did
not finish within 30 seconds (`local Rust resolver could not complete: ...`, `world drive could not complete:
...`); or it reported a world drive and wrote none. The message names the exception type. Fix: a working
`openswarm` as the resolver.

## missing-resolved-plan

Raised by `setup` and `run`. The run's `config.json` holds no native `openswarm.resolved-plan/1`: the run was
created before resolved preflight existed. Fix: a new run (`create a new run with --resolver`).

## no-run

Raised by `run`, `export`, `close`, `salvage`, `status` and `view` under `openswarm-host`. The run id names a
directory with no `config.json` (`start with setup`). Fix: `setup` first, or the id `status` knows.

## out-of-order

Raised by `run`, `export`, `recover` and `view`.

- A phase before the one it needs succeeded: `run` needs every step of `setup` ok, `export` needs every step of
  `setup` and `run` ok, except that `export` accepts a failed `execute` receipt as terminal evidence (`needs a
  terminal execute receipt first` when there is none).
- `recover` needs every step of `setup` ok (`nothing of this run was registered`) and refuses after a successful
  `execute` (`export collects and verifies its evidence`).
- `view` before the run has a host: under `openswarm-host`, before `setup` wrote `ssh_config` (`needs the host
  pinned first`); under `openswarm view RUN`, before `run --on` reached `setup` (`has no host yet`).

Fix: run the phases in order; `status` shows which steps are ok.

## not-supported

Raised by `run --on`.

- The spec declares `[[sweep]]` arms (`declares N sweep arms`): `openswarm sweep --on TARGET` runs them one
  after another on one lease; `run --on` takes one arm.
- The plugin's host answers SSH on a port other than 22; the host workflow reaches hosts on port 22 only. The
  lease is held; `openswarm down` releases it.

## target-not-allowed

Raised by `run --on NAME`, `sweep --on NAME` and `down`.

- No plugin named `NAME` is listed in `targets.toml` (`Plugins are never found on PATH`). The fix lines show the
  entry to add; when the project ships an `openswarm.targets.toml` naming one, its path is shown as a suggestion
  to read and copy, never run.
- The listed path is not an executable file.
- The executable, or any directory above it, is owned by neither the invoking user nor root, or is writable by
  group or others (a sticky directory above the executable's own directory is allowed).

The message names the plugin and the file or directory at fault. Fix: as [Target
plugins](target-plugins.md#the-allowlist) describes; also
[the troubleshooting entry](../guides/troubleshooting.md#--on-name-no-plugin-named-name-is-allowlisted-plugins-are-never-found-on-path).

## target-failed

Raised by `run --on NAME` and `sweep --on NAME` on a `plan`, `up` or `status` call. A failed `down` call is
recorded, not raised.

- The plugin gave no answer within the operation's timeout: 120 s for `plan`, `status` and `list`, 3600 s for
  `up`, 1800 s for `down`.
- The plugin exited non-zero, printed no JSON object, or printed one without `"ok": true`; the message carries
  the reply's `error` or `message`, else the exit status.
- The `up` reply is invalid: `host` is not an address or name; `port` is not an integer port; `host_key` is not
  an SSH public host key (type and base64); `expires_at` is not within the TTL asked for; or `ssh-keygen` cannot
  parse the key.

The message names the plugin, the operation and the log, `plugin.log` in the target's state directory. Fix: read
the log; the protocol is in [Target plugins](target-plugins.md).

## lease-short

Raised by `run --on NAME` and `sweep --on NAME`, and by the host workflow's `execute` on a leased host. A run
needs this much lease, each part counted once; the plan's `lease` line prints the parts:

| Part | Seconds |
|---|---|
| setup (preflight, connect, probe, admit, transfer, register, egress) | 180 |
| kit build, only when the host builds the kit (no kit on the live host, no baked image) | 1,800 |
| guest starts | 2 per serial start: ceil((`agents.count` + 1) / `sandbox.start_parallel`) starts |
| the game | `world.duration_s` |
| the controller's endgame (close, replay, seal) | 300 |
| export reserve (stop, collect, export, push, close) | 900 |
| safety margin (the plugin's boot, slow SSH, setup, starts or model calls) | 300 |

The phase figures are estimates from run `r1022-025934` (100 agents, 2700 s, DigitalOcean g-32vcpu-128gb, sfo2,
main `10d5832`, 2026-10-22: setup 60 to 90 s, all 100 guests ready 79 s into execute, endgame 1 to 2 min, export
about 1 min, kit build 367 s); `LEASE_*` in `src/host/oswhost/deploy.py` and `EXPORT_RESERVE_S` in
`src/host/oswhost/workflow.py` hold them. For that spec with a baked kit the need is 4,582 s (77 min), so
`--ttl 1h` is 17 minutes short; with a kit build it is 107 min. A 3-agent, 60 s run needs 30 min, or 60 min with
a kit build.

A plugin destroys its host at the TTL whatever runs on it, with no archive gate (the
[TTL](target-plugins.md#what-openswarm-does-with-the-answers) is the plugin's to enforce), so these estimates are
not trusted alone. The controller's wait on a leased host ends `EXPORT_RESERVE_S` (15 minutes) before the TTL, or
at its own deadline (`run_budget_s`: 30 s per start and 30 minutes of endgame) when that is sooner; each poll reads
the wall clock, so a controller machine that slept does not cut late. A run cut there fails `run-failed`. The cut
path is best effort inside the reserve, evidence first: the controller's process group is killed, the run's
services are stopped, the evidence is exported (about 1 minute for `r1022-025934` with the archive off), and only
then, with the time left before 60 s ahead of the TTL, the collector runs (5 minutes or more left) and the bundle
is pushed (2 minutes or more left); a skipped step is recorded with its reason. Every remote call on the path is
bounded by the time left. On a leased host `execute` never runs the collector, whether the run completes, fails or
is cut: it runs after the evidence export (accepted or rejected) with 5 minutes or more left, after a completed run
always and after a failed or cut one only with archiving on, as without a lease; a skip is recorded with its
reason.

- The target's live lease has less than that left (`this run needs N min of lease and the NAME lease L has M min
  left (K min short)`): `openswarm down --on NAME`, then rerun on a fresh lease.
- `--ttl` gives less than that (`this run needs N min of lease and --ttl gives M min (K min short)`): the fix line
  names a `--ttl` 15 minutes over the need, or says no `--ttl` up to 6h covers the run.
- The plugin's `up` reply grants less than that, counted from the request (`the plugin's lease ends in N min`):
  the host is leased; `openswarm down --on NAME` releases it.
- After the kit step, before setup, the lease has less left than the run without a build needs (`after the kit
  step the NAME lease L has M min left`): a kit built where a baked one was expected, or a fresh lease taken
  after the need was judged. Nothing of the run started.
- At `execute`, the lease's cut comes before the starts, the game and the endgame (`the lease's cut is in N min
  ... the controller was not launched`): no game ran and no model call was made; the services `register` started
  are stopped by the export. A rerun of `execute` while the controller runs polls it instead.

## unpinned-host-key

Raised by `setup`, `build-kit` and `run --on ssh://root@HOST`. The known_hosts file has no entry for the host:
`--known-hosts` under `openswarm-host`, `~/.ssh/known_hosts` for an `ssh://` target. The message names the file
and the host; for an `ssh://` target the fix line shows `ssh-keyscan`, to compare with the console's fingerprint
before appending. Fix: pin the key from a channel that is trusted (cloud-init, the console, the provider API).
A plugin target needs none of this: the key from its `up` reply is pinned before the first connection.

## host-unreachable

Raised by `setup` (its `connect` step) and `build-kit`, and by `run --on` when it looks for the kit on the host.
SSH with the pinned host key never succeeded: `connect` tries 40 times, 10 seconds apart; the kit lookup and
`build-kit` try 120 times, 3 seconds apart. A host key that does not match the pinned one lands here too (`a host
key mismatch also lands here`). Fix: the host is up, reachable on port 22 from this address, and answers with
the pinned key; a plugin re-pins its firewall to the controller's address on each `status` call.

## host-not-admitted

Raised by `setup` (its `probe` step). `host_check.py` on the run host failed one or more checks (`host checks
failed: ...; there is no weaker fallback`); the message lists the failed check names, and `host-check.json` in
the run directory holds the full result. The checks cover KVM (a real `KVM_CREATE_VM`), cgroup v2 with delegated
controllers, the tools, and the capacity floor the cohort needs. Fix: a host that meets
[Host requirements](host-requirements.md); `run --on TARGET --plan` prints the size, and
[the troubleshooting entry](../guides/troubleshooting.md#setup-refuses-the-host-kvm-cgroup-v2-or-capacity) names
the usual causes.

## build-host-not-admitted

Raised by `build-kit`, and by `run --on` when it builds the kit on the host. `build_kit.sh check` on the build
host failed (`build host checks failed: [...]`); the message lists the failed checks and `build-check.json` in
the kit's output directory holds the result. Fix: an x86_64 Ubuntu 24.04 host of the size `run --on TARGET
--plan` prints for a build.

## remote-failed

Raised by every step that runs a command on the host (`setup`, `run`, `export`, `close`, `build-kit`, `run --on`).
A command exited non-zero (`<what> exited N: <stderr tail>`, where `what` is the command's purpose: `kit rsync`,
`kit readback`, `provider key staging`, `controller key`, `evidence archive`, and so on), or a command that must
print a JSON line printed none (`expected a JSON line in the remote output`). An SSH session that timed out
reports exit 124. Fix: the stderr tail says what the host said; rerun resumes at the failed step.

## egress-failed

Raised by `run` (its `egress` step) for a spec with a real provider. An unauthenticated request to
`<gateway.upstream>/v1/models` from the gateway's account did not answer HTTP 401 or 403 (`answered HTTP N
without a key; expected 401/403`). Fix: check `gateway.upstream` and that the host reaches it over TLS; a mock
gateway skips this step.

## kit-mismatch

Raised by `setup`, `run`, `build-kit` and `run --on`.

- The kit here: `kit.json` does not hash to `--kit-digest`; `kit.json` lacks a required artifact (`openswarm`,
  `kernel`, `firecracker`, `jailer`, `guest-image`, `world-image`, `ip`, `witness`, `lifecycle-helper`); an
  artifact is missing, not a regular file, or differs in size or hash from `kit.json`.
- The kit against the spec: `sandbox.cpus` or `sandbox.memory_mib` above the kit profile's per-guest ceiling;
  `limits.pids` differing from the kit's pinned agent limit; a world-bound kit without its typed manifest; a kit
  without a complete native resource profile (`rebuild the kit`).
- A legacy world-bound kit given `--world-drive` (`takes no --world-drive`).
- The kit on the host: the host's kit binary (`--kit-on-host`) or the uploaded planner differs from the kit's
  `openswarm` pin; after `transfer`, the host copy differs from the pinned kit (the message lists the paths), or
  `openswarm native kit verify` refused the host copy.
- Under `run --on`: `openswarm.lock` pins a kit built from other kit sources than this `openswarm` (`whose Rust,
  worker and registration sources differ`); an older lock pins a kit by commit only, the kit is not on the host
  and this `openswarm` is at another commit; the host's cached kit manifest does not hash to the pinned digest;
  the host built a kit whose digest is not the pinned one (`the build did not reproduce it`).

Fix: for a lock pin, `openswarm run --on TARGET --rekit`, which builds or adopts this commit's kit and pins it;
for a kit that fails its own pins, pack or build it again ([Native kits](../NATIVE_KITS.md)); for a profile
ceiling, shrink the spec or build a reviewed kit.

## kit-capacity

Raised by `setup` and `run`. The cohort (agents plus the live and replay worlds) needs more VMs than the kit's
`limits.max_vms` permits (`reduce agents or build a reviewed larger kit`), or `sandbox.start_parallel` exceeds the
kit's `helper.concurrent_starts` (`set an explicit supported value`). The message carries both numbers.

## world-mismatch

Raised by `setup` and `run`.

- `<run>/world.drive` is not the drive the run was created with (its hash differs from `config.json`).
- The world the host prepared (`prepared.json`) or registered (`the registry`) is not this run's drive: the
  message shows the bundle hash, drive hash and entry seen and wanted.

Fix: a new run; the drive is built per run ([World drives](../WORLD_DRIVES.md)).

## build-failed

Raised by `build-kit`, and by `run --on` when it builds the kit on the host. `build_kit.sh build` exited non-zero
(`build_kit.sh build exited N: <tail>`); the whole log is `build.log` in the kit's output directory. Fix: read the
log; a rerun resumes the build at its first unstamped stage.

## cohort-not-admitted

Raised by `setup` (its `admit` step).

- The kit's planner (`openswarm native kit plan` on the run host) failed (`the kit's planner failed: <tail>`), or
  the `--admission-command` override failed (`admission command failed: <stderr tail>`).
- The plans hold no single plan for this agent count with one live and one replay world guest (`no admitted
  plan for N agents with live and replay worlds`); the message carries the planner's reasons for the unavailable
  plans, or `cohort not enumerated`.

Fix: a larger host (`run --on TARGET --plan` prints the size) or fewer agents; the policy and the plans are under
the run directory's `admission/` ([`DEPLOY.md`](../DEPLOY.md#admission)).

## stale-admission

Raised by `setup` (its `admit` step). `admission/plans.json` carries an `observed_utc` other than this run's
`host-probe.json` (`was not computed from this run's fresh probe`). Fix: delete `plans.json` and rerun `setup`,
so the plans are computed from the probe again.

## admission-pending

Raised by `setup` (its `admit` step) when the step ends with no `admission/plans.json` (`no typed admission
yet`); the message names the files to compute the plans from. The kit's planner is the default and
`--admission-command` the override, and each writes the file or refuses first, so the current workflow does not
reach this code.

## prepare-refused

Raised by `run` (its `prepare` step). `openswarm native kit prepare` on the host answered without `prepared:
true`, or with `registered: true` (`did not produce an unregistered preparation`). Fix: read the step's receipt;
the host's `prepared/` directory holds the output.

## registration-failed

Raised by `run` (its `register` step). `bootstrap.sh` exited non-zero (`bootstrap.sh exited N: <tail>`); the
whole output is `bootstrap.log` in the run directory. A native host takes one registration at a time, so a
second run on a host whose last run was not deregistered lands here
([the troubleshooting entry](../guides/troubleshooting.md#a-second-run-on-the-same-host-fails-at-registration-gid-collision));
`sweep --on` reacts to this code by releasing the host and running the arm on a fresh one. Fix: `openswarm
down`, then a fresh lease.

## controller-not-isolated

Raised by `run` (its `execute` step). The nonroot controller's SSH checks (`test_nonroot_ssh.sh`) exited
non-zero (`nonroot SSH checks exited N: <tail>`); the output is `nonroot-ssh.log` in the run directory. Fix: read
the log; the controller identity is described in [`DEPLOY.md`](../DEPLOY.md#secrets-and-identities).

## run-failed

Raised by `run` (its `execute` step).

- The detached controller gave no exit code within `world.duration_s` plus 1800 seconds, or died without one
  (`controller: ...`).
- `controller.json` names an outcome other than `completed`; the message carries the controller's refusal or
  the drive's failure. A guest that became ready without its required probe set passed fails the drive in
  `preflight` with `<guest>: required probes not passed: ...`, naming each probe missing, skipped, failed,
  conflicting or unknown; the world never opened. The replay world guest owes the same world set: its refusal
  fails the drive in `replay` with `replay world: required probes not passed: ...`.

The controller's log is `controller.log` in the run directory. Fix: read it; `salvage` copies the host's evidence
for root cause, unverified.

## evidence-missing

Raised by `run` (its `execute` step). The controller exited, but no `controller.json` exists under its evidence
directory (`controller exited N without controller.json`). Fix: read `controller.log`.

## evidence-rejected

Raised by `export`, and by `run --on` when it copies the export into the project.

- `export`: the fetched archive's hash differs from the host's; the archive holds a member that is not a regular
  file or directory under the tree (`unsafe archive member`); or one or more of: `execute did not succeed`,
  `stop run services exited N`, `missing on host: ...`, `verify_native.py did not accept the export`, `host
  cleanup readback failed or found survivors`. The message lists every problem and the directory the export is
  kept in.
- The copy into `runs/<run>/export/`: the export manifest names an unsafe path; a listed file is a symlink or
  not a regular file; a copied file does not match the manifest's hash.

There is no fix that turns the export into an accepted record. The export, the original error,
`service-stop.json` and `host-cleanup.json` stay under `export/` for root cause
([the troubleshooting entry](../guides/troubleshooting.md#evidence-rejected-exit-2-after-a-failed-execute)).

## not-owned

Raised by `recover`, and by `run --on` through it, before anything on the host is stopped. The host's descriptor
for this run id names another run (`names run '<id>'`); after a successful `register`, it is gone (`is gone from
the host`) or its sha256 differs from the one the `register` receipt recorded (`is not the one this run
registered`); or the controller's authorized keys
hold entries and none is this run's locally owned key (`hold no key this run owns`). Another registration owns the
host's state for this id. `recovery/recovery.json` keeps what the ownership readback saw. Fix: recover or close
the run that owns it, or `openswarm down` and a fresh lease.

## controller-alive

Raised by `recover`. The run has no successful `execute`, and its detached controller is still running on the host:
its launch still holds the start lock (`controller-run.rc.lock`, released once the exit code is written), or
`controller-run.rc.started` names a live pid. `recover`
never kills a controller and stops nothing in this case. Fix: `openswarm stop RUN`
ends it with its own cleanup, or wait for its exit code; then rerun `recover`.

## recovery-incomplete

Raised by `recover`, and by `run --on` through it. The recovery wrote `recovery/recovery.json` with a non-empty
`unresolved` list (`N unresolved: <what> (<why>); ...`): a service, VMM, cgroup, jail, netns or mount the cleanup
readback still found, or a step (`step:ownership`, `step:service-stop`, `step:host-cleanup`,
`step:fault-sentinels`, `step:diagnostics`, `step:recover`) that timed out, passed the recovery deadline, could not
be read or raised. When ownership or the controller's state could not be read, nothing was stopped. The readback
is host-wide, so another run's VMM, cgroup or netns on the same host is listed too; it is never stopped. `status` shows the list under `recovery`. Fix: rerun
`recover` once the host answers; `openswarm down` destroys the host and everything on it.

## secret-exposure

Raised by `setup`, `build-kit` and `run --on`.

- The spec carries `gateway.key_file`; a native spec cannot (`pass --provider-key-file so the key is sealed on
  the host only`).
- The provider key file is readable by group or others (`is mode N; chmod 600 it`).
- The `--identity` private key exists and is readable by group or others (`must be an existing private key file
  with mode 0600`, `must exist with mode 0600`).

Fix: `chmod 600` the file; keep keys out of the spec. The key is passed by file and sealed on the host
([`DEPLOY.md`](../DEPLOY.md#secrets-and-identities)).

## The openswarm binary's own exit statuses

The commands the binary runs itself refuse with a screen that ends in the fix, and no code. Their exit statuses,
from the binary's `--help` and its source:

| Command | 0 | 1 | Other |
|---|---|---|---|
| `run` (development profiles) | the run completed, replay matched and nothing survived | anything else: a refusal at check, `preflight failed`, a replay mismatch, survivors, a service that died | |
| `run --on TARGET` | completed | an error that is not a refusal | 2 a refusal from this page; 3 inert (no agent acted) or stopped by `openswarm stop`; 130 interrupted by Ctrl-C after the teardown |
| `check` | the resolver's JSON line | the refusal screen, including a kit manifest whose pinned limits do not fit the spec | |
| `plan` | the plan | an error: the resolver's refusal, or a kit manifest that does not fit | |
| `play` | the world ran, is deterministic and replays | a refusal, `determinism: FAIL`, or a replay failure | |
| `replay` | matched | a mismatch, or a refused record | |
| `sweep` | every arm valid with `--plan` or `--out`; every arm ran ok | one or more invalid arms (nothing written, leased or run), or an arm that failed; each arm's exit is in `sweep.json` | |
| `doctor` | every check passed | the spec or provider cannot run | |
| `collector` | sealed | ended before the seal | |
| `stop RUN` | stopped and the host re-probe is clean, or nothing to stop | the re-probe found survivors | |
| `down` | every target confirmed down or released | a target not confirmed down | |
| `ps`, `logs` | always | | |

Any other error inside the binary exits 1 with the error on stderr; an argument the parser rejects exits 2, as
clap does. The symptom-keyed entries for `preflight failed`, `determinism: FAIL` and `replay: mismatch` are in
the [troubleshooting guide](../guides/troubleshooting.md#records); what each phase of a development run does
when it fails is in [Lifecycle and cleanup](../concepts/lifecycle-and-cleanup.md).

## Where raised

| Code | Files under `src/host/oswhost/` |
|---|---|
| `bad-input` | `core.py`, `cli.py`, `workflow.py`, `deploy.py`, `remote.py`, `targets.py`, `buildkit.py` |
| `bad-config` | `targets.py` |
| `missing-prerequisite` | `core.py`, `cli.py`, `workflow.py`, `deploy.py`, `remote.py` |
| `config-changed` | `core.py`, `workflow.py` |
| `invalid-spec` | `workflow.py` |
| `invalid-resolved-plan` | `workflow.py` |
| `resolver-failed` | `workflow.py` |
| `missing-resolved-plan` | `workflow.py` |
| `no-run` | `core.py` |
| `out-of-order` | `workflow.py`, `deploy.py` |
| `not-supported` | `deploy.py` |
| `target-not-allowed` | `targets.py` |
| `target-failed` | `targets.py` |
| `lease-short` | `deploy.py` |
| `unpinned-host-key` | `workflow.py`, `deploy.py`, `buildkit.py` |
| `host-unreachable` | `workflow.py`, `buildkit.py` |
| `host-not-admitted` | `workflow.py` |
| `build-host-not-admitted` | `buildkit.py` |
| `remote-failed` | `workflow.py` (the default code of `remote_ok` and `last_json`) |
| `egress-failed` | `workflow.py` |
| `kit-mismatch` | `cli.py`, `workflow.py`, `deploy.py` |
| `kit-capacity` | `workflow.py` |
| `world-mismatch` | `workflow.py` |
| `build-failed` | `buildkit.py` (through `remote_ok`) |
| `cohort-not-admitted` | `workflow.py` |
| `stale-admission` | `workflow.py` |
| `admission-pending` | `workflow.py` |
| `prepare-refused` | `workflow.py` |
| `registration-failed` | `workflow.py` (through `remote_ok`) |
| `controller-not-isolated` | `workflow.py` (through `remote_ok`) |
| `run-failed` | `workflow.py` |
| `evidence-missing` | `workflow.py` |
| `evidence-rejected` | `workflow.py`, `deploy.py` |
| `not-owned` | `workflow.py` |
| `controller-alive` | `workflow.py` |
| `recovery-incomplete` | `workflow.py` |
| `secret-exposure` | `workflow.py`, `buildkit.py` |

`python3 -I src/docs/check.py` fails when a code raised under `src/host/` has no entry here, or an entry here
has no raise site.

## Related

- [Troubleshooting](../guides/troubleshooting.md): the same refusals keyed by the words on the screen, with
  the symptoms that have no code.
- [`DEPLOY.md`](../DEPLOY.md): the host workflow step by step, with what each receipt proves.
- [Target plugins](target-plugins.md): the allowlist and the protocol behind `target-not-allowed` and
  `target-failed`.
- [The run record](run-record.md#the-export-of-a-host-run): what an accepted export contains.
