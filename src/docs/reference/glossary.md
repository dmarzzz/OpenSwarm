# Glossary

The words OpenSwarm's documentation, CLI output and records use, each defined once. The SPEC's own short
vocabulary is [§2 of SPEC.md](../../rust/docs/SPEC.md#2-vocabulary); this page covers the whole product,
including the project and host verbs.

## The game

**world**
: The live environment the agents share. Its rules are a world program (a Python class built on the SDK's
`World`); the engine owns everything else. Built-in worlds ship in the SDK wheel; catalog worlds and custom
worlds are bundles that run in their own guest.

**world program**
: The process that runs a world's rules, speaking JSON lines on stdin and stdout. The engine checks everything
it says and trusts none of it.

**engine**
: The trusted, pure core: budgets, rates, channels, timers, the input log and the event stream. No clock, no
I/O, randomness only from the seed. The engine is why a run replays byte for byte.

**swarm**
: The agents of one run.

**agent**
: One participant, `agent-1` to `agent-N`. An agent is whatever client runs inside its guest: scripted,
Nanocodex, or a command recipe. OpenSwarm treats every agent as an attacker.

**input**
: Anything that changes the world: `open`, `act`, `close`. Numbered by `seq` in `inputs.jsonl`.

**event**
: Anything the world says happened, numbered by `n` and stamped with the `seq` that caused it, in
`events.jsonl`.

**action**
: One `act` input: an agent's move, as JSON, validated by the world. The world either accepts it (and emits
events) or refuses it with a reason.

**move**
: An action the world accepted. The world state record counts moves as `n`; a refused action, a `say` and a
timer are not moves.

**world state**
: The state of the game as the world itself defines it (a board, a job list), from the world's `state()`. When a
run records it, `world/state.jsonl` holds snapshots and diffs keyed by move, and the provider serves the state at
any move ([the run record](run-record.md#the-world-state-record)).

**knob**
: One typed parameter of a world, declared as data in the world's manifest with a type, a range and a
default. `openswarm params` lists them; `world.params` in the spec sets them.

**seed**
: `world.seed`. Everything random in a world derives from it, so the same spec and seed give the same game.

**standings**
: The current scores, published to agents every `world.standings_every_s` and printed at the end of `play`.

**episode**
: One start of an agent's client inside its guest. A game runs `agents.episodes` episodes per agent; a
Nanocodex agent, for example, is restarted for each.

**policy**
: What a `scripted` agent plays: `greedy`, `random`, `cooperate`, `hostile`, or another world-specific name.

**teams**
: A grouping of agents (`"5x10"`, `"all"` or an explicit table) that the world and the channel topology use.

## The spec and the project

**spec** (swarm spec)
: One TOML file naming the world, agents, sandbox and gateway of a run. The format is in
[the spec reference](spec.md).

**project**
: A directory with `openswarm.toml` (the spec) and `openswarm.lock`. `openswarm new` makes one; the
project-level verbs (`params`, `check`, `play`, `run`, `compare`) default to the project in the current
directory.

**`openswarm.toml`**
: The project's spec. People edit it.

**`openswarm.lock`**
: JSON the tool writes beside the spec: the world's bundle digest, the base world's digest, the SDK digest,
the lineage (which catalog spec or lab experiment and arm the project started from) and, after a host run, the
kit digest and the target's host key. Never edited by hand.

**catalog**
: `src/worlds/`: the lab experiments ported as OpenSwarm worlds, listed in `catalog.toml` as data. `openswarm
new --from WORLD` and `--from-lab ID` read it.

**lab experiment**
: An experiment that ran in the lab, identified by its id (`mapnet-topo-stack-m1`), with one or
more arms. `new --from-lab` reproduces its world, knobs, agents and model; `compare --lab` shows its measures.

**arm**
: One variant within an experiment: in the lab's declaration, or one point of a sweep's grid.

**sweep**
: `openswarm sweep`: the arms of one spec, from `[[sweep]]` tables or `--vary`, every arm validated before
anything runs, then run one after another with matched seeds.

**code mod**
: A project made with `new --from WORLD --code`: `world/world.py` subclasses the base world and overrides
its hooks; `openswarm build` flattens base and mod into one bundle.

**bundle**
: A world's packed form: flat Python sources plus the data-only `manifest.json`, identified by its sha256.
The lock pins it; `compare` calls a record lab-equivalent only when the bundle digest equals the catalog pin.

**manifest** (world manifest, `manifest.json`)
: The data file beside a world's sources: name, entry (`task:MapNet`), api level and typed knobs. The host
reads it without importing any code.

**lineage**
: Where a project or record came from (`lineage.json`): catalog spec, lab experiment and arm. It is copied
from the lock as a claim; `compare` computes lab-equivalence from the record's bytes, never from lineage.

## Playing, running, comparing

**play**
: `openswarm play`: the world with scripted agents on a simulated clock, twice under different Python hash
seeds, every event diffed, inputs replayed. Seconds, no sandbox, no provider. The determinism check.

**run**
: `openswarm run`: one execution of a spec, with real guests, the edge, the gateway and the world server. It
owns a run directory and ends with a replay and a manifest.

**run directory** (record)
: `runs/<run id>/`: every file a run produced, listed in [the run record reference](run-record.md).

**run id**
: The run directory's name: `<name>-<UTC stamp>` for a development run (`market-8-20261013t120000z`), `r<mmdd>-<hhmmss>`
for a host run. A people-facing name and a path, recorded as the run's `sourceName`; not the rid.

**rid**
: The run's one id: a ULID minted when the run is planned, carried by every event, the row, the plan, the manifest and
the archive bundle, and the key of `GET /v1/runs/{rid}`. A run recorded before rids were minted gets `imp-<digest>`.
[The run record](run-record.md#run-identifiers) lists where each id appears.

**source name**
: The run directory's name, kept beside the rid (`sourceName` in `plan.json`, `name` on the row) so a reader sees the
name a person gave the run while every key is the rid.

**archive bundle**
: `archive/bundle.tar.zst`: a sealed run as one deterministic zstd tar, written by the collector at the seal when
archiving is on, holding the live data, the call bodies, the performance projections, the verifiers' results and the
screened record, with `bundle.json` last ([the run record](run-record.md#the-archive-bundle)). The unit an archive
service stores ([`ARCHIVE_CONTRACT.md`](../specs/ARCHIVE_CONTRACT.md)).

**replay**
: `openswarm replay`: the run's inputs fed through a fresh engine and the trusted world; every event and the
final state must match byte for byte. The verdict is `replay.json`. Every score is a replay.

**repeat**
: `openswarm repeat`: a new run of the same world, kit and spec, resolved by digest. A repeat is a new game,
not bit for bit; replay is that verb.

**compare**
: `openswarm compare`: records side by side, each labelled lab-equivalent or derived (from verified bytes)
and mock, real or scripted.

**lab-equivalent / derived**
: `compare`'s labels. Lab-equivalent means the bundle digest equals the catalog pin and the knobs equal the
lab's declaration; anything else is derived.

**determinism verdict**
: `play`'s PASS or FAIL: whether two games under `PYTHONHASHSEED=0` and `=1` gave the same events and final
state.

## Hosts and sandboxes

**host**
: The machine that runs the host processes (edge, gateway, world server, orchestrator) and the guests. A
laptop for `play` and development runs; an x86-64 Linux machine with KVM for the native profile.

**provider** (sandbox provider)
: The sandbox backend named by `sandbox.kind`: `firecracker`, `apple`, `docker` or `process`.

**profile**
: `native` (Firecracker, the security boundary) or `development` (everything else). Many checks and defaults
differ by profile; `check --profile` and `plan --profile` select one explicitly.

**guest**
: What runs inside one agent's sandbox: `swarm-init` as PID 1, the forwarder, the agent's client and the
`swarm` tool. On the native profile a guest is a Firecracker microVM with its own kernel and no NIC.

**world guest**
: On the native profile, the two extra guests a run starts: one for the live world program and one for the
replay. The host never imports world code.

**guest image**
: The root filesystem guests boot: `openswarm-guest:dev` built by `just guest`, or the reproducible Nix
images of a kit.

**edge**
: The host process every agent talks through. It creates one unix socket per agent before the sandbox starts,
drops any identity header a guest sends, and tags each forwarded request with the agent's name and an HMAC.
An agent is the socket it connects through.

**request id**
: The edge's name for one request an agent made, `agent-N-K`: the agent's short name and a per-agent counter
from 1. One spelling in every record (`access.jsonl`, the gateway's lines, an `act` input's `req`, a live event's
`src.req`), so one request is followed across the edge, the gateway, the world and the Witness
([SPEC §3.2](../../rust/docs/SPEC.md#32-identity)).

**gateway**
: The host process that holds the provider key, forwards model calls, enforces rate limits and records raw
usage. Guests hold a dummy key. `mode = "mock"` answers locally with no provider.

**collector**
: The live API's one reader of a run's records (`openswarm collector`): it builds `live/` (the event stream, the
run row, the snapshot, the performance samples, the coverage document) and the provider serves that. On a
development run it reads the record files; on a native host it runs as its own user and reads only the
approved projections under `public/` ([`run-record.md`](run-record.md#a-native-runs-public-directory)).

**approved projection**
: A file a native service publishes under the run's `public/` directory for the collector, derived from its
own private record and holding nothing a watcher may not see: no guest text, socket, endpoint, cap or
secret. The one exception is the call bodies a run records on purpose (`public/bodies.jsonl`, the gateway's byte
copy of its `bodies.jsonl`), which hold what agents and models said and never a header or the key. The producers (the controller, the lifecycle helper, the world server, the Witness, the gateway and
the edge) write them through bounded writers that never wait; the collector opens nothing else on a native
host ([LIVE_API N1 to N5](../specs/LIVE_API.md#6-producer-changes)).

**world server**
: The host process that runs the engine and sequencer, waits and wakes agents, and serves the agent API, MCP
and the observer API.

**sequencer**
: The part of the world server that gives every input its `seq`. One authoritative order per run.

**facts**
: What root inside a guest reports to the host over a socket the agent cannot open: ready, probe results,
survivors. Nothing an agent prints is a fact.

**probes**
: The checks that run inside every guest, as root and as the agent's user, before the world opens: no
interface but `lo`, no route out, no DNS, forged identity header ignored, facts socket closed, no new
privileges. Any failure means the run does not start; results are in `probes.jsonl`.

**Witness**
: The native profile's independent acknowledger of inputs and replay verdicts, bound to the run's digests at
registration.

## Deploying

**kit** (native kit)
: The packed, digest-identified set of native binaries and guest images a Linux/KVM host needs to run any
world. A kit carries no world; `openswarm run --on` builds one per commit on the host (or fetches a prebuilt
one) and pins its digest in the lock.

**world drive**
: A per-run drive holding one custom world's bundle, built deterministically from the project with no root
and nothing imported. One kit plus one drive runs any catalog world.

**target**
: Where `run --on` runs: `local` (this machine as root), `ssh://root@HOST` (a host you bring), or a target
plugin's name.

**target plugin**
: An executable `openswarm-target-NAME`, allowlisted in `~/.config/openswarm/targets.toml`, that creates and
destroys hosts for `run --on NAME` over the `openswarm.target/1` JSON protocol. It never receives the
provider key. The DigitalOcean example is in `src/examples/deploy/digitalocean/`.

**lease**
: A host a plugin created for a project, with a TTL (`--ttl`, 15 minutes to 6 hours, default 3 hours).
`openswarm ps` shows the time left; `down` ends it.

**readback**
: OpenSwarm's own check that a host is gone after a plugin's `down`: port 22 answers at none of three probes
10 seconds apart, or a different host key answers. The plugin's reply is recorded as a claim; the readback is
the evidence.

**export**
: The sealed copy of a host run's record that `run --on` brings back to `runs/<run>/export`, every file checked
against the export's `manifest.json`.

**registration**
: On the native profile, root's one-time binding of a run's descriptor, pinned config and sealed secret under
`/etc/openswarm/deployments/<run>`, which the non-root controller then attaches to.

**admission**
: The host-side check, before a native run, that the host has the CPUs, memory and disk the cohort needs.

**reason** (`sandbox.reason`)
: The sentence a spec must give to run on `docker` or `process`. It is recorded; a `docker` run's plan and
manifest also say `securityAcceptance: false`.

**no silent fallback**
: The rule that `sandbox.kind` is required and a weaker sandbox never substitutes for the one named.

## Observing and measuring

**the record**
: The raw files the services write during a run, under the run directory; on native, approved copies under
`public/`. Only the collector reads it ([LIVE_API §2](../specs/LIVE_API.md#2-rules)).

**live data**
: What the collector writes under `<run>/live/`: the ordered event stream, row, snapshot, call bodies and the
performance files. The provider serves live data and nothing else.

**archive bundle**
: One file per run, `<run>/archive/bundle.tar.zst`, written by the collector at seal when `[archive]` is on: the live
data (final), the record (screened), verifier results, provenance and a digest table (ADR-0006, #8 A2).

**provenance**
: What a run ran on: versions and content hashes of the binary, kit, world, SDK, image, VMM, clients and models, and
the machine. The archive bundle carries it as `provenance.json` (`openswarm.provenance/1`, #8 A5,
[run record](run-record.md#provenancejson)).

**rid**
: A run's one id, a ULID minted when the run is planned (#8 A1), used on the host, in the bundle and in every URL.
A run recorded before the collector saw it gets `imp-<digest>`.

**diagnostic record**
: `diag/<service>.jsonl`, the one format a service's probes write: a header, then numbered `sample`, `span`,
`entity`, `obs`, `clock`, `drop` and `close` lines through a bounded buffer that never waits
([PERF_DATA §3.2](../specs/PERF_DATA.md#32-diagnostic-records-openswarmdiag1)).

**sample**
: One numeric measurement or one window of them: an entity, a metric, a value, a local timestamp, an interval and
a count. Samples v2 are keyed `(rid, ev, row)` and never deduplicated
([PERF_DATA §4](../specs/PERF_DATA.md#4-samples-v2-openswarmperf-samples2)).

**extractor version** (`ev`)
: The collector's revision of how performance rows are derived (`EXTRACTOR` in `perf.rs`). A rebuild under a new
`ev` is a new set of rows, kept beside the old.

**scored observation**
: One end-to-end duration per completed request or attempt, on the clock of whoever measured it, with its outcome;
unsampled and uncapped, in `perf/observations.jsonl`. The performance work scores from these, never from spans.

**entity**
: One component of a run with its resources: a VM, a service, a process, keyed `(rid, entity, incarnation)` in
`perf/entities.json`; an incarnation is one lifetime of the same role.

**span** and **trace**
: A span times one operation on one clock; a trace links the spans of one request across services through
OpenTelemetry-sized ids (`perf/spans.jsonl`). Spans are bounded and sampled; they are never folded into the event
stream.

**clock domain**
: The clock a measurement was taken on: `host`, or `guest:<entity>` for one VM. Durations subtract within a domain
only; alignment between domains is an estimate with its uncertainty in `perf/coverage.json`.

**coverage**
: `perf/coverage.json`: what a run was expected to record, what it retained, what was dropped and where, the
sampling rule and the clock alignment, so missing, sampled-out and dropped data stay distinct.

**benchmark decision**
: The gateway's record of one scored model call's bounded, validated response and its hash
(`benchmark/decisions.jsonl`), complete for every scored call or the trial is ineligible.

**trial manifest**
: `benchmark.json`, written by the trial supervisor before a run and passed through into the bundle unchanged;
its digest is in provenance. A run without one is not a trial.

**observation budget**
: The one allowance, at most 2% run slowdown, that probes, the collector, the provider and watchers share; measured
by the performance work's paired harness, never stacked.

**incarnation**
: One lifetime of a producer, VM slot or process; the next number after a restart of the same role. Every
reference to a producer carries it, so restart histories never merge and `src` pointers never collide.

**segment**
: The part of a diagnostic record one incarnation wrote: a header, numbered lines, and a `close` line when it
exited cleanly. A segment without `close` is truncated, and a later segment never clears that.

**scope** (of an observation)
: Who measured an end-to-end duration and over which interval: `guest-caller` (the agent's client, request
encoded to response parsed), `host-edge` (the edge, head read to last byte written) or `gateway-attempt` (one
upstream HTTP attempt). The three are never merged.

**marker**
: A startup or lifecycle instant of an entity (`requested`, `started`, `ready_durable`, `exec`, `hello`,
`api_usable`, `warm_bind`, `first_work`, `completed`, `stopped`) kept on the entity itself, so span sampling
cannot lose it.
