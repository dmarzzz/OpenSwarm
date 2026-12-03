# The swarm spec (`openswarm.toml`)

A swarm spec is one TOML file that names a world, the agents that play it, the sandbox each agent runs in
and the model gateway they share. A project's `openswarm.toml` is a swarm spec; so is every file under
`src/rust/examples/` and `src/worlds/*/specs/`. `openswarm check SPEC` validates one without running it,
`openswarm plan SPEC --json` prints every resolved setting, and `openswarm run` refuses a spec that breaks any
rule on this page before it starts a service or a guest.

This page is the reference for every key. The parser is `SwarmSpec` in
[`src/rust/crates/openswarm-proto/src/spec.rs`](../../rust/crates/openswarm-proto/src/spec.rs) and the rules are
in [`spec_validation.rs`](../../rust/crates/openswarm-proto/src/spec_validation.rs) beside it; when this page and
the code disagree, the code is right and this page gets fixed. Unknown keys are refused everywhere
(`deny_unknown_fields`), so a typo never silently becomes a default. The whole file must be under 1 MiB.

## A complete example

The project `openswarm new road-trust --from-lab mapnet-topo-stack-m1` writes, with its lab values:

```toml
# road-trust: lab experiment mapnet-topo-stack-m1, arm stack (mapnet family; catalog spec mapnet/specs/topo-stack.toml).
name = "road-trust"

[world]
name = "/home/me/OpenSwarm/src/worlds/mapnet/world/task.py:MapNet"
seed = "map-1"
duration_s = 420
standings_every_s = 15
teams = "5x10"
params = {towns = 200, regions = 5, roads = 320, crossRoads = 12, packets = 50, overlap = 2, splitPct = 15, questions = 20, answerer = "agent-2", showMap = true, submitters = "leaders"}
budget = {actions = 60, perSecond = 1, burst = 4}
channels = {maxChars = 400, messageBudget = 100, topology = "liaison"}

[agents]
count = 50
client = "nanocodex"
model = "gpt-6-luna"

[sandbox]
kind = "firecracker"
cpus = 1
memory_mib = 1024

[gateway]
mode = "openai"  # the lab's model, real calls; "mock" plays without a provider
models = ["gpt-6-luna"]
```

The smallest valid spec is a name, a world name, an agent count with a client, and a sandbox kind (plus a
reason when the kind is `docker` or `process`):

```toml
name = "hello"

[world]
name = "market"

[agents]
count = 3
client = "scripted"

[sandbox]
kind = "docker"
reason = "local prototyping on a shared kernel"
```

## Top level

##### `name`

- Type: string, `[A-Za-z0-9._-]`, 1 to 48 bytes, not starting with `.`
- Required

A short name for the run. The run id is `<name>-<UTC stamp>`, for example `market-8-20261013t120000z`, and
the run directory is `runs/<run id>/`. For a project, `openswarm new NAME` sets it to the project name
(`[a-z0-9][a-z0-9-]{0,47}`).

## `[world]`

##### `world.name`

- Type: string, at most 4096 bytes
- Required

The world to play. Either one of the sixteen built-in worlds shipped in the SDK (`assembly`, `audit`,
`blackout`, `commons`, `dispatch`, `dossier`, `echo`, `escrow`, `jobs`, `lab-echo`, `market`, `quorum`,
`recall`, `relay`, `sites`, `wildfire`) or a path to a world program: `path/to/world.py:ClassName`, a
directory holding flat `.py` sources and a typed `manifest.json`. A catalog world is named by its entry file in
the checkout, which is why a generated project carries an absolute path. Custom worlds run only in world
guests on the native profile; the development profiles (`apple`, `docker`, `process`) accept the pinned
built-ins and refuse to import anything else into a host process.

##### `world.seed`

- Type: integer, or a non-empty string of at most 4096 bytes
- Default: none (the resolver picks the world's default)

The game seed. Everything random in a world derives from it through the SDK's `det`, so the same spec and
seed replay to the same events. The catalog uses strings such as `"map-1"`; a sweep that varies the seed
cannot also pass `--seeds`.

##### `world.duration_s`

- Type: number, 0.001 to 86400
- Default: `300`

How long the game runs, in world seconds. On a live run the world closes at this time limit; `openswarm
play` simulates the same clock in seconds of wall time.

##### `world.standings_every_s`

- Type: number, 0.001 to 86400
- Default: `10`

How often the world publishes standings to the agents, in world seconds.

##### `world.params`

- Type: table of knob = value
- Default: empty (every knob at the world's declared default)

The world's typed knobs. A world declares each knob's type, range and default as data in its manifest (api 2),
and `openswarm params` lists them with the lab's value and the current value. The host validates every value
against that manifest before anything runs, and the SDK inside the guest refuses an unknown or out-of-range
value again. A misspelt knob is refused with the nearest name:

```text
world.params.inventedPenalt: unknown knob; did you mean inventedPenalty?
```

##### `world.budget`

- Type: table with the keys `actions` (integer, 0 to 1e9), `perSecond` and `burst` (numbers, 0 to 1e6)
- Default: the engine's defaults

Per-agent action budgets the engine enforces: how many actions an agent may take in the whole game, at what
sustained rate, and in what burst. Any other key is refused.

##### `world.channels`

- Type: table with the keys below
- Default: the engine's defaults

How agents talk to each other. The engine owns channels; the world never sees a message it did not allow.

| Key | Type | Meaning |
|---|---|---|
| `topology` | `none`, `team`, `ring`, `hub`, `liaison` or `all` | who can message whom |
| `public` | boolean | whether a public channel exists |
| `messageBudget` | integer, 0 to 1e6 | messages per agent for the game |
| `maxChars` | integer, 0 to 65536 | the longest message |
| `inbox` | integer, 0 to 1e6 | how many messages an agent's inbox holds |

##### `world.teams`

- Type: `"KxN"` (K teams of N agents), `"all"` (one team), or a table `{team = ["agent-1", ...]}`
- Default: none (no teams)

Teams are checked against `agents.count`: `"5x10"` needs exactly 50 agents, and a sweep arm whose count no
longer fits its teams is refused before anything is written.

##### `world.state`

- Type: boolean
- Default: none (on exactly when `archive.enabled` is true)

Whether the world server keeps the world's state record, `world/state.jsonl` ([the run record](run-record.md#the-world-state-record)):
snapshots and diffs from a world that defines `state()` (and optionally `diff()`), served by the provider as
`GET /v1/runs/{rid}/state?at={n}` and compared by the replay. A world without `state()` records nothing either
way. Unset, a project without archiving runs exactly as before.

##### `world.state_every`

- Type: integer, 1 to 1000000
- Default: `1024`

Accepted actions between two state snapshots. Between them the record keeps the world's diff of each action,
when the world has `diff()`; a reader rebuilds any move from the snapshot before it and the diffs after it.

##### `world.state_max_bytes`

- Type: integer, 1024 to 262144
- Default: `262144` (256 KiB, the most the world protocol carries)

The largest snapshot kept, in bytes of compact JSON. A larger snapshot is recorded as skipped (with its size), never
written, and the run goes on.

## `[agents]`

##### `agents.count`

- Type: integer, 1 to 1000
- Required

How many agents play. Agents are named `agent-1` through `agent-<count>`.

##### `agents.client`

- Type: `scripted`, `nanocodex` or `command`
- Required

What runs inside each agent's guest. `scripted` plays a world-specific policy with no model and no provider;
`nanocodex` runs the pinned Nanocodex coding agent against `agents.model`; `command` runs `agents.command`.
Codex, Claude Code and pi are `command` recipes, not separate client names. Any client other than `scripted`
needs a `gateway.mode`.

##### `agents.model`

- Type: string, 1 to 128 printable ASCII bytes without spaces
- Default: none
- Required for `nanocodex`

The model the client asks the gateway for. When `gateway.models` is set, every agent's model must be in it.

##### `agents.policy`

- Type: string, 1 to 32 of `[A-Za-z0-9_-]`
- Default: the world's default policy

For `scripted` agents: the policy to play. Policies are world-specific; the common ones are `greedy`,
`random`, `cooperate` and `hostile`.

##### `agents.command`

- Type: array of 1 to 128 strings, each at most 8192 bytes, no NUL; the JSON encoding at most 16 KiB
- Required for `client = "command"`

The argv run as the `agent` user inside the guest. No shell is involved; the first element is the executable.

##### `agents.command_row`

- Type: string, 1 to 32 of `[A-Za-z0-9_-]`
- Required for a `command` client in a guest (any sandbox but `process`); refused with `process`

The row of the guest image's pinned launch manifest that `argv[0]` must match. The guest verifies the
executable's hash against that row before running it, so an agent cannot swap the binary it was given.

##### `agents.episodes`

- Type: integer, 1 to 1000
- Default: `12`

How many episodes each agent's client is started for during the game.

##### `agents.episode_timeout_s`

- Type: integer, 1 to 86400
- Default: `86400`

The longest one episode may run. The default is deliberately generous while the platform is built out: an
episode ends at the game's close, not at this bound.

##### `agents.overrides`

- Type: array of tables `{from = 1, to = 2, client = ..., policy = ..., model = ...}`
- Default: none

Agents that get a different client, policy or model, by inclusive index range within `1..=agents.count`.
`src/rust/examples/hostile-mix.toml` uses it to make a few agents hostile. Every override's client and model
pass the same rules as the top-level ones.

## `[sandbox]`

##### `sandbox.kind`

- Type: `firecracker`, `apple`, `docker` or `process`
- Required; there is no default and no fallback

The sandbox every agent runs in. `firecracker` is the native profile (a jailed KVM microVM per agent, Linux
x86-64); `apple` is the macOS development sandbox (one Virtualization.framework VM per agent); `docker` is a
container on the shared kernel, for prototyping; `process` is a plain host process, for rehearsal with
trusted scripted agents only. A missing or weaker kind is never substituted: the run refuses instead
([Sandboxes](../concepts/sandboxes.md)).

##### `sandbox.reason`

- Type: string, at most 4096 bytes
- Required for `docker` and `process`

Why a sandbox weaker than a microVM is acceptable for this run. The record carries the reason. A `docker`
run's plan and manifest also record `profile: prototype`, `prototypeOnly: true` and `securityAcceptance:
false`, so no reader of the record can mistake it for an isolated run.

##### `sandbox.image`

- Type: string, at most 4096 bytes
- Default: `openswarm-guest:dev`

The guest image, by digest or tag. A tag is resolved to a digest at preflight and the digest is recorded in
`manifest.json`. `openswarm run --image` and `OPENSWARM_GUEST_IMAGE` override it.

##### `sandbox.cpus`

- Type: integer; 1 to 32 with `firecracker`, 1 to 64 with `apple` and `docker`, 1 to 256 with `process`
- Default: `1`

vCPUs per guest.

##### `sandbox.memory_mib`

- Type: integer; 128 to 8192 with `firecracker`, 1 to 1048576 otherwise
- Default: `1024`

Memory per guest, in MiB. The host's admission check multiplies this by the agent count plus the two world
guests before a native run is allowed.

##### `sandbox.start_parallel`

- Type: integer, 1 to 64
- Default: `8`

How many guests start at once. On the native profile at most the kit helper's `concurrent_starts` (8); each
start holds the host-wide PIT creation lock only around its jailer spawn and PIT placement, so eight
concurrent starts are the measured path (24 real agents in 5.8 s and 100 in under 2 minutes, 2026-10-16,
[STATUS](../STATUS.md)).

## `[gateway]`

The gateway is the only process that holds a provider key. It records every call's raw token usage and
outcome and enforces request and token rate limits. It never calculates a price, and any monetary cap or
pricing key is refused as unknown.

##### `gateway.mode`

- Type: `mock`, `openai`, `anthropic` or `upstream`
- Default: none
- Required when any agent has a model client

`mock` answers every call locally with no provider and no credential, so a whole run can be exercised for
free. `openai` and `anthropic` forward to those providers with the key from `key_file` or `openswarm key
set`. `upstream` forwards to `gateway.upstream`. Mock mode refuses `key_file` and `upstream`.

##### `gateway.key_file`

- Type: path, at most 4096 bytes
- Default: `OPENSWARM_KEY_FILE`, else the key `openswarm key set PROVIDER` stored

The file holding the provider key, read by the gateway process only. The key never enters a guest, a
command line, a run record or the repository.

##### `gateway.upstream`

- Type: URL, at most 4096 bytes
- Required for `mode = "upstream"`

The OpenAI-compatible endpoint to forward to.

##### `gateway.rpm`

- Type: integer, at least 1
- Default: none (no limit)

Requests per sliding minute the gateway allows per agent. A call over the limit is refused with HTTP 429
(`rpm_exceeded`) and recorded as refused; the run goes on, and the guest runner waits out the `retry-after`.

##### `gateway.tpm`

- Type: integer, at least 1
- Default: none (no limit)

Tokens per sliding minute the gateway allows per agent, counted from the raw usage it records. Over the limit
is HTTP 429 (`tpm_exceeded`), recorded, and the run goes on.

##### `gateway.max_output_tokens`

- Type: integer, at least 1
- Default: `4096`

The output-token ceiling the gateway sets on every request.

##### `gateway.models`

- Type: array of distinct strings
- Default: empty (any model)

The models agents may ask for. With a non-empty list, a spec whose agent names another model is refused at
check time.

##### `gateway.record_bodies`

- Type: boolean
- Default: on for a development run, off otherwise

Whether every settled call's request and reply bodies are written to `bodies.jsonl` in the run directory.
Bodies can hold anything the agents said; keep them off unless the run's retention is understood. On a native host
with `archive.enabled` also on, the gateway publishes a byte copy as `public/bodies.jsonl` for the collector
([`LIVE_API.md` §9.2](../specs/LIVE_API.md#92-call-bodies)), so the run's `live/calls/` and bundle carry them.
Registration decides this from the spec: `openswarm run --no-archive` skips the bundle but not the copy, which the
run still publishes.

## `[limits]`

Request limits the edge enforces per agent and process limits inside the guest. Every key is optional.

| Key | Type | Meaning |
|---|---|---|
| `edge_rps` | number, > 0 to 1e6 | requests per second an agent may send through its edge socket |
| `edge_burst` | integer, 1 to 1e6 | the burst above that rate |
| `max_body_bytes` | integer, 1 to 4 MiB | the largest request body the edge accepts |
| `tool_output_bytes` | integer, 1 to 4 MiB | the most output one `swarm` tool call returns to the agent |
| `pids` | integer, 1 to 65536 | the process limit inside the guest |

## `[observe]`

##### `observe.live`

- Type: boolean
- Default: `true`

Whether a live collector may serve this run's event stream while it runs
([Observe a live run](../guides/observe-a-live-run.md)). The key is left out of a written spec when it is the
default, so a spec written back reads byte for byte as before.

## `[archive]`

The opt-in archive contract ([`ARCHIVE_CONTRACT.md`](../specs/ARCHIVE_CONTRACT.md)). With the table absent, or
`enabled = false`, OpenSwarm serves live data only: no bundle is written and no request leaves the machine. The
whole table is left out of a written spec when every key is at its default.

##### `archive.enabled`

- Type: boolean
- Default: `false`

Whether sealed runs are bundled at the seal ([the archive bundle](run-record.md#the-archive-bundle)) and pushed to the
archive service, and whether `openswarm down` is gated on them. A run opts out with `openswarm run --no-archive`.

##### `archive.url`

- Type: string, `https://` or `http://`, no credential, no trailing slash
- Default: none; required when `enabled` is true

The service's base URL including its version segment, for example `https://<archive>/v1`
([`ARCHIVE_CONTRACT.md` §4](../specs/ARCHIVE_CONTRACT.md#4-conventions)).

##### `archive.token_env`

- Type: string, an environment variable name
- Default: `OPENSWARM_ARCHIVE_TOKEN`

The variable holding the controller's bearer token. The token is read from the environment only; a spec never
carries it, and `openswarm run` refuses before planning when the variable is unset with `enabled` true.

##### `archive.gate`

- Type: boolean
- Default: `true`

Whether `openswarm down` waits until every run of the host that should be archived is stored
([`ARCHIVE_CONTRACT.md` §5.4](../specs/ARCHIVE_CONTRACT.md#54-the-teardown-gate)); `--discard-unarchived` overrides.

##### `archive.bodies`

- Type: boolean
- Default: `true`

Whether the bundle carries the recorded call bodies (`calls/`, [`LIVE_API.md` §9.2](../specs/LIVE_API.md#92-call-bodies)).
On a native host they come from the gateway's `public/bodies.jsonl`, published when `gateway.record_bodies` and
`archive.enabled` are both on.

## `[[sweep]]`

A spec may declare the arms of an experiment in one or more `[[sweep]]` tables. Each table is a grid: every
leaf is a list of values for a dotted key, and the arms are the union of the grids' products. `openswarm
sweep` expands them, validates every arm before anything is written, leased or run, and then runs the arms
one after another with matched seeds; `run`, `check` and `plan` read such a spec as its base arm, and `run`
refuses it so a sweep is never silently run as one arm.

```toml
[[sweep]]
world.params.inventedPenalty = [1, 4]
agents.count = [25, 50]

[[sweep]]
agents.count = [100]
```

That is five arms. `--vary KEY=JSON_LIST` on the command line replaces the tables, `--set KEY=JSON` applies to
every arm, and `--seeds JSON_LIST` repeats every arm once per seed with the same seeds for every arm. A sweep
expands to at most 1000 arms.

## Cross-key rules

These hold in every spec, in the order `openswarm check` reports them:

- `sandbox.kind` is `docker` or `process` only with a non-empty `sandbox.reason`.
- A `command` client needs `agents.command`, and in a guest also `agents.command_row`; `command` and
  `command_row` are refused when no agent uses that client.
- Any client other than `scripted` needs `gateway.mode`; `nanocodex` also needs `agents.model`.
- Every agent's model is in `gateway.models` when that list is non-empty.
- `world.teams` fits `agents.count`.
- The resolved per-agent settings stay under a 4 MiB plan budget (about 1 KiB per agent plus the command).
- Every `world.params` knob exists in the world's manifest, has the declared type and is inside its range,
  and the world's own constraints hold (for mapnet: `towns` is a multiple of `regions`, `minTime` is at most
  `maxTime`, and so on, as `openswarm params` prints under `constraints`).

## Related

- [`openswarm.lock`](project-layout.md#openswarmlock): the digests and lineage the tool writes beside the spec.
- [CLI reference](cli.md): `check`, `plan`, `params`, `sweep`.
- [Write a world](../guides/write-a-world.md): how a world declares its knobs.
