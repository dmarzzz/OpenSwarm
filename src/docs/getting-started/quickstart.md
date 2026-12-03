# Quickstart: a lab experiment, one knob changed, on real agents

At the end of this page there is a project directory holding a swarm spec copied from a lab experiment, a
determinism verdict for the world with one knob changed, and (with a provider key and a cloud account) a
50-agent run on a leased Linux/KVM host compared against the lab's own result. The whole path is seven
commands of one binary. Every output below is the binary's: `src/docs/snippets/capture.py` runs these exact
commands against a build of main and writes what they print, `just docs-check` fails when a block and its capture
differ, and the capture shown was taken on 2026-10-15 on an aarch64 Ubuntu host. Two things are normalized in the
captures: the home directory is written as `~`, and the carried source tree's digest, which changes with every
commit, is written as `<digest>`.

## Prerequisites

- A build of `openswarm` on `PATH` ([Install](install.md)). There is no published release yet.
- Python 3.11 or newer on `PATH`. `play` runs the world SDK with it. Nothing else is installed.
- For the run step only: an OpenAI key, and a DigitalOcean token with a target plugin allowlisted as `do`
  ([Run on a cloud host](run-on-a-cloud-host.md)). Everything before that step is free and offline.

## 1. Start a project from a lab experiment

```sh
openswarm new road-trust --from-lab mapnet-topo-stack-m1
cd road-trust
```

<!-- snippet: quickstart/new -->
```text
road-trust: openswarm.toml + openswarm.lock (world world/task.py:MapNet, 19 knobs, api 2, bundle 4b9dd576a5f4)
next: cd road-trust && openswarm params, edit openswarm.toml, openswarm check, openswarm play
```

`mapnet-topo-stack-m1` is an experiment that ran in the lab: fifty agents in five teams piece a
road map together from clue packets. `new --from-lab` writes the world, every knob, the agent count, the
model and the teams exactly as the lab declared them into `openswarm.toml`, and pins the world's bundle
digest and the lineage into `openswarm.lock`. The project directory holds those two files and nothing else
([A project's files](../reference/project-layout.md)). The world path points into the source tree the binary
carries, unpacked once under `~/.cache/openswarm/` and checked by digest on every use; with `OPENSWARM_DEV_ROOT`
set to a checkout's `src/rust`, it points there instead. `openswarm new --from mapnet` starts from the catalog
world's defaults, and `--blank` from a commented skeleton world ([Write a world](../guides/write-a-world.md)).

## 2. See every knob

```sh
openswarm params
```

<!-- snippet: quickstart/params -->
```text
openswarm.toml: world/task.py:MapNet (world file, typed, 19 knobs)
knob               type    range                    lab    current    meaning
answerer           string  <=64 identifier          ""     agent-2 *  who answers the route questions: '' (agent-1) or one agent id
contentSeed        seed    int or <=128 ascii|null  null   null       seed of the map, packets and questions (null: the game's seed)
crossQuestionPct   int     0..100                   70     70         percent of route questions that cross a region border
crossRoads         int     1..19900                 12     12 *       roads joining two regions (at least regions - 1, at most roads)
inventedPenalty    int     0..100                   1      1          map-accuracy roads lost per invented road
mapWeightPct       int     0..100                   50     50         the score's weight on map accuracy; the rest is route accuracy
maxRoadsPerSubmit  int     1..200                   40     40         roads one submit or retract may carry
maxTime            int     1..100000                45     45         longest road, in minutes
minTime            int     1..100000                3      3          shortest road, in minutes
overlap            int     1..1000                  2      2 *        packets that state each road
packetAssign       enum    mod|block                mod    mod        who holds packet p: p mod agents (every region) or contiguous blocks (one region)
packets            int     1..1000                  50     50 *       clue packets the evidence is cut into
questions          int     1..200                   20     20 *       route questions to answer
regions            int     2..10                    5      5 *        regions the towns are split into
roads              int     1..19900                 320    320 *      roads on the map, in all
showMap            bool                             false  true *     everyone who may submit or answer sees the whole submitted map
splitPct           int     0..100                   15     15 *       percent of roads stated in two halves (towns in one packet, minutes in another)
submitters         enum    first|leaders|all        first  leaders *  who may submit and retract roads: agent-1, each team's first member, or everyone
towns              int     20..200                  200    200 *      towns on the map; a multiple of regions
constraints: towns multiple_of regions, minTime lte maxTime, regions lte packets, overlap lte packets, agent, mapnet_graph
lab = the declared default (the lab's value); current = this spec's value (* set in world.params)
```

A knob is a typed parameter the world declares as data in its manifest. The `lab` column is the world's
declared default, the `current` column is this spec's value, and a `*` marks a knob the spec sets explicitly.
The `constraints` line names the relations between knobs that `check` enforces.

## 3. Change one knob

Open `openswarm.toml` and add `inventedPenalty = 4` at the end of `world.params`:

```toml
[world]
params = {towns = 200, regions = 5, roads = 320, crossRoads = 12, packets = 50, overlap = 2, splitPct = 15, questions = 20, answerer = "agent-2", showMap = true, submitters = "leaders", inventedPenalty = 4}
```

`openswarm params` now shows the knob set:

<!-- snippet: quickstart/params-after -->
```text
inventedPenalty    int     0..100                   1      4 *        map-accuracy roads lost per invented road
```

Nothing is built. A knob change is a different experiment; the lock still names the same world bundle, so a
later `compare` labels the result derived from the lab's, not lab-equivalent.

## 4. Check the spec

```sh
openswarm check
```

<!-- snippet: quickstart/check -->
```text
{"ok":true,"name":"road-trust","world":"world/task.py:MapNet","agents":50,"sandbox":"firecracker","profile":"native","bundle_bytes":27628,"bundle_sha256":"4b9dd576a5f4ab6a40ff907883e17ce4172dcdcf9aea7f8b5d914122e103ba6d"}
```

`check` resolves every knob against the manifest's types and ranges, the teams against the agent count and
the world's own constraints, without importing the world or starting anything. A refusal is one screen that
ends in the fix: a misspelt knob names the nearest one, a value outside its range names the range.

## 5. Play the world

```sh
openswarm play
```

<!-- snippet: quickstart/play -->
```text
play: world/task.py:MapNet (world file, typed, 19 knobs) (catalog world mapnet, an unedited copy), 50 scripted agents (greedy), 420 s simulated, params answerer="agent-2" crossRoads=12 inventedPenalty=4 overlap=2 packets=50 questions=20 regions=5 roads=320 showMap=true splitPct=15 submitters="leaders" towns=200
dev: the world runs in a host subprocess (the SDK this openswarm carries, with this machine's python3), not in a world guest: built-in, catalog or your own code only
rank  agent        score
   1  agent-1       7.73
   2  agent-10       0.0
   2  agent-11       0.0
   2  agent-12       0.0
   2  agent-13       0.0
   2  agent-14       0.0
   2  agent-15       0.0
   2  agent-16       0.0
   2  agent-17       0.0
   2  agent-18       0.0
      ... 40 more
team  team-1        7.73
team  team-2           0
team  team-3           0
team  team-4           0
team  team-5           0
game: 5 actions accepted, 0 refused, 190 events, closed: time limit
determinism: PASS (PYTHONHASHSEED=0 and =1 gave the same 190 events and final state)
replay: PASS (6 inputs replayed through a fresh world give every event and the final state)
time: games 1.00 s and 1.00 s (in parallel), replay 0.16 s, total 1.20 s
```

`play` runs the game with scripted agents on a simulated clock, twice under different Python hash seeds, and
diffs every event; then it replays the recorded inputs through a fresh world. About two seconds on this host,
no sandbox, no model, no provider. The scores are the scripted policy's, not a result; the verdicts are the
point. A world whose event order depends on Python's hashing fails here, before it costs anything.

The project's two files after the edit:

<!-- snippet: quickstart/openswarm.toml -->
```toml
# road-trust: lab experiment mapnet-topo-stack-m1, arm stack (mapnet family; catalog spec mapnet/specs/topo-stack.toml).
# World, knobs, agents and model as the lab declared them. Edit this file (openswarm params lists
# every knob); openswarm.lock is the tool's.
name = "road-trust"

[world]
name = "world/task.py:MapNet"
seed = "map-1"
duration_s = 420
standings_every_s = 15
teams = "5x10"
params = {towns = 200, regions = 5, roads = 320, crossRoads = 12, packets = 50, overlap = 2, splitPct = 15, questions = 20, answerer = "agent-2", showMap = true, submitters = "leaders", inventedPenalty = 4}
budget = {actions = 60, perSecond = 1, burst = 4}
channels = {maxChars = 400, messageBudget = 100, topology = "liaison"}

[agents]
count = 50
client = "nanocodex"
model = "gpt-6-luna"

[sandbox]
kind = "firecracker"
start_parallel = 8  # cold starts at once (the kit helper allows 8)
cpus = 1
memory_mib = 1024

[gateway]
mode = "openai"  # the lab's model, real calls; "mock" plays without a provider
models = ["gpt-6-luna"]
```

<!-- snippet: quickstart/openswarm.lock -->
```json
{
  "schema": "openswarm.lock/1",
  "note": "written by openswarm (new, init); edit openswarm.toml, never this file",
  "world": {
    "name": "world/task.py:MapNet",
    "kind": "catalog",
    "knobs": 19,
    "entry": "task:MapNet",
    "api": 2,
    "bundle_sha256": "4b9dd576a5f4ab6a40ff907883e17ce4172dcdcf9aea7f8b5d914122e103ba6d",
    "bundle_bytes": 27628
  },
  "base": {
    "catalog": "mapnet",
    "bundle_sha256": "4b9dd576a5f4ab6a40ff907883e17ce4172dcdcf9aea7f8b5d914122e103ba6d"
  },
  "sdk": {
    "source_sha256": "sha256:26e9d0d902478c614d77f4972409a732c8f08742293e1a7518611ae538143451",
    "files": 17
  },
  "lineage": {
    "from": "lab",
    "experiment": "mapnet-topo-stack-m1",
    "arm": "stack",
    "family": "mapnet",
    "catalog_spec": "mapnet/specs/topo-stack.toml",
    "seed": null,
    "lab_bundle": "4ad6bb6233e34d9f4fb8672cfe136d1c7dc0bf2503410d6ad3132ce665f35f06"
  },
  "openswarm": "0.1.0-dev.0 (f1448a88fad9e30713a3d1d6160fbb88f6901ff3)"
}
```

## 6. Run it on real agents

```sh
openswarm key set openai < ~/openai.key
openswarm run --on do --plan
openswarm run --on do
```

`key set` reads the key from stdin and stores it at mode 0600 under `~/.config/openswarm/keys/`; it never
goes on a command line, to a plugin or into a guest. `--plan` prints what a run would need (host size, kit,
world, models) and stops with no side effects. `run --on do` then leases a host through the `do` target
plugin, builds or fetches the native kit, starts fifty Firecracker guests, follows the run with one live line
(agents ready and acting, actions, model calls, raw tokens) and copies the sealed export into
`runs/<run>/export`. The host stays up for the next run until `openswarm down --on do` or the lease's TTL
(default 3 hours).

A real run is not free: it bills the DigitalOcean host for the lease and the provider for every model call.
The gateway records raw token usage and never computes a price; the lab's declared model for this experiment
is `gpt-6-luna`. To exercise the same path with no provider, set `gateway.mode = "mock"` in `openswarm.toml`
first.

## 7. Compare against the lab

```sh
openswarm compare runs/ --lab
```

`compare` prints the run beside the lab's own measures for `mapnet-topo-stack-m1`: outcome, scores, actions,
refusals, latency and raw token usage, each side labelled lab-equivalent or derived (this one is derived,
because `inventedPenalty` moved) and mock, real or scripted. The labels come from the record's verified bytes,
never from the lock's claim.

## Next steps

- Vary the knob instead of editing it: `openswarm sweep --play --vary 'world.params.inventedPenalty=[1, 4]'`
  plays both arms with matched seeds; `sweep --on do` runs them on one lease
  ([Sweeps, compare and repeat](../guides/sweeps-and-compare.md)).
- Prototype locally with Docker instead of a cloud host ([Docker prototype](docker-prototype.md)).
- Read what a run leaves behind ([The run record](../reference/run-record.md)) and what the host must have
  ([Host requirements](../reference/host-requirements.md)).
- Write a world of your own from the blank skeleton ([Write a world](../guides/write-a-world.md)), or build one
  up step by step ([the tutorial](../guides/tutorial-public-goods-world.md)).
