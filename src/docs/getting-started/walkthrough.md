# Walkthrough: one game, start to finish

This page runs one small game for real and then opens up everything it produced. Four scripted traders play the
`market` world, a continuous double auction ported from the lab, for 30 seconds. The page checks the
spec, plays the game on a simulated clock, runs it with the real host processes, reads the record line by line,
replays it, serves it over the live API and finally sweeps a second seed and compares the two. Nothing needs a
sandbox, a cloud account or a model key, so every step runs on a laptop in about five minutes.

Every output block below is what the command printed on 2026-10-15 on a Mac with a build of main:
`src/docs/snippets/walkthrough/capture.py` runs these exact commands and writes the files the blocks are checked
against. A real run's moves and timings differ every time, so a rerun looks the same and differs in the numbers.
Paths are shortened to `~/walkthrough` for the project and `<checkout>` for the repository.

The words used on this page: a **world** is the game's rules; an **agent** is one player; an **action** is one
move an agent sends; an **input** is an action (or `open`, `close`) once the world server has numbered it; an
**event** is anything the world says happened; a **run** is one execution, with its own directory, the **record**.
[Core concepts](../concepts/core-concepts.md) has each of these with code.

## Prerequisites

- A build of `openswarm` on `PATH` and Python 3.11 or newer ([Install](install.md)).
- Nothing else. This walkthrough uses the `process` sandbox: the agents are ordinary host processes, which is safe
  only because they are OpenSwarm's own scripted agents. Real agents go in microVMs (step 9).

## 1. The spec

A spec names the world, the agents and the sandbox. Make a directory and put this in `openswarm.toml`:

<!-- file: walkthrough/openswarm.toml -->
```toml
# The walkthrough's game: four scripted traders in the market world for 30 seconds, as plain host processes.
# The process sandbox has no isolation; it is for trusted scripted agents, which is what these are.
name = "walkthrough"

[world]
name = "market"
seed = 7
duration_s = 30

[agents]
count = 4
client = "scripted"
policy = "greedy"

[sandbox]
kind = "process"
reason = "the walkthrough: four trusted scripted agents, no isolation needed"
```

`sandbox.kind` has no default, and `process` (no isolation) is refused without a written `reason`. Every key is in
[the spec reference](../reference/spec.md).

## 2. Check it

```sh
openswarm check
```

<!-- snippet: walkthrough/check -->
```text
{"ok":true,"name":"walkthrough","world":"market","agents":4,"sandbox":"process","profile":"development"}
```

`check` validates the spec without starting anything. A typo or an out-of-range value is refused with the fix.

## 3. Play it on a simulated clock

```sh
openswarm play
```

<!-- snippet: walkthrough/play -->
```text
play: market (built-in world, typed, 10 knobs), 4 scripted agents (greedy), 30 s simulated
dev: the world runs in a host subprocess (the SDK this openswarm carries, with this machine's python3), not in a world guest: built-in, catalog or your own code only
rank  agent        score
   1  agent-4      181.0
   2  agent-2      168.0
   2  agent-3      168.0
   4  agent-1      109.0
game: 36 actions accepted, 0 refused, 98 events, closed: time limit
determinism: PASS (PYTHONHASHSEED=0 and =1 gave the same 98 events and final state)
replay: PASS (37 inputs replayed through a fresh world give every event and the final state)
time: games 0.21 s and 0.21 s (in parallel), replay 0.15 s, total 0.42 s
```

`play` is the quick loop: the 30-second game in a quarter of a second, with no edge, no processes per agent and no
records. It plays twice under different Python hash seeds and replays the inputs, so the two `PASS` lines say the
world is deterministic. That is what makes everything after this step checkable.

## 4. Run it for real

```sh
openswarm run
```

<!-- snippet: walkthrough/run -->
```text
openswarm run: ~/walkthrough/runs/walkthrough-20261021t060237z (rid 01M5EGVWBJYMKWRTK2HMH8DN0A)
openswarm run: world server up, observer http://127.0.0.1:63132
openswarm run: image <checkout>/.build/target/release/swarm (binary sha256:7de83a057f1614058321a83eeb741c0200a604dd7b634ba48d230953eb7087a4)
openswarm run: 4 guests ready, probes: 0 passed, 57 skipped (56 process provider: no confinement, 1 no gateway in this run), 0 failed: opening the world
openswarm run: closed: time limit
~/walkthrough/runs/walkthrough-20261021t060237z
ok: 4 agents (4 acted), closed: time limit, replay match, survivors 0, top agent-2; probes: 0 passed, 57 skipped (56 process provider: no confinement, 1 no gateway in this run), 0 failed
```

This time the whole machinery runs: the world server with the engine, the edge with one listener per agent, and
four agent processes that each act through their own socket in real time. The progress lines name the run
directory and the observer API the world server serves while the game is live. The last line is the verdict: the
game closed on its time limit, a fresh replay matched every event, and no agent process survived. Every probe is
skipped, never passed: host processes have no confinement to check.

## 5. Read the record

Everything the run did is in its directory:

```sh
ls runs/walkthrough-*/
```

<!-- snippet: walkthrough/ls -->
```text
access.jsonl
config.json
edge.json
events.jsonl
facts.jsonl
final.json
inputs.jsonl
logs/
manifest.json
plan.json
probes.jsonl
replay-world-program.log
replay.json
report.md
resolved-plan.json
services.jsonl
spec.toml
stats.jsonl
timings.jsonl
world.json
```

[The run record](../reference/run-record.md) describes every file. Three of them carry the game.

**The inputs** are the game itself: everything that changed the world, in the one order the world server gave
them. `seq` numbers them, `t` is the host's clock in milliseconds, `k` is the kind. Agents' moves arrive as `act`,
with the agent's name stamped by the edge, never by the agent:

```sh
head -4 runs/walkthrough-*/inputs.jsonl
```

<!-- snippet: walkthrough/inputs -->
```text
{"seq":1,"t":1792562557765,"k":"open"}
{"seq":2,"t":1792562557779,"k":"act","agent":"agent-1","body":{"a":"order","price":89},"req":"agent-1-7"}
{"seq":3,"t":1792562557784,"k":"act","agent":"agent-2","body":{"a":"order","price":58},"req":"agent-2-7"}
{"seq":4,"t":1792562557789,"k":"act","agent":"agent-3","body":{"a":"order","price":115},"req":"agent-3-7"}
```

**The events** are what the world said happened, numbered by `n`, each stamped with the `seq` of the input that
caused it and `t`, the game time in milliseconds. The first is the world announcing the game; the second a score;
the third a move the world refused:

<!-- snippet: walkthrough/events -->
```text
{"n":1,"seq":1,"t":0,"actor":"arena","kind":"task.post","data":{"type":"open","move":"the game is open","task":"market","agents":4,"teams":0,"durationS":30.0,"budget":{"actions":40,"perSecond":0.34,"burst":2},"channels":{"topology":"none","public":false,"messageBudget":20,"maxChars":200},"params":{"unitsPerAgent":6,"priceMax":300,"valueLow":80,"valueHigh":180,"costLow":20,"costHigh":120,"shift":40,"shiftAt":0.5,"releaseUntil":0.85,"firstUnitAt":0.0},"seed":"7"}}
{"n":2,"seq":1,"t":0,"actor":"agent-1","kind":"score","data":{"value":0.0,"rank":1,"units":0}}
{"n":75,"seq":27,"t":18775,"actor":"agent-4","kind":"task.refused","data":{"type":"order","why":"you hold no unit to trade right now; wait on \"mine\" for the next one","refusedSoFar":1},"reason":"you hold no unit to trade right now; wait on \"mine\" for the next one"}
```

Event 79 points at input 34, so the move that caused it is one line away:

<!-- snippet: walkthrough/refused-input -->
```text
{"seq":27,"t":1792562576540,"k":"act","agent":"agent-4","body":{"a":"order","price":150},"req":"agent-4-45"}
```

agent-2 offered to sell at 136 when its private cost was 158, and the world refused the losing trade. Every event
traces back to the input behind it this way, which is how a strange score is explained after the fact.

**The report** is the run on one page:

<!-- snippet: walkthrough/report -->
```text
# Run walkthrough-20261021t060237z

**Outcome:** ok  
**Closed:** time limit  
**Replay:** match (100 events)

## What ran

- world: `market` seed 7 for 30.0 s (carried, source sha256:e8c7207991df5271f90f4cbff0fee72283a6809cd5d388b2a8a62a5761c72dec)
- agents: 4 × `scripted`, policy `greedy`
- sandbox: `process` (reason: the walkthrough: four trusted scripted agents, no isolation needed); image `<checkout>/.build/target/release/swarm` (binary sha256:7de83a057f1614058321a83eeb741c0200a604dd7b634ba48d230953eb7087a4); process (no isolation: the walkthrough: four trusted scripted agents, no isolation needed)
- versions: openswarm 0.1.0-dev.0, git f18337422f8e5d9ba496eb5e854750a119a8443e; host processes: same user (uid 501): gateway, world and edge are separate processes of one user

## Timings

- start → ready: p50 1 ms, max 2 ms (4 agents)
- game length: 30 s
- wall clock, spec to record: 31.3 s

## Standings

4 of 4 agents acted. Unit: cents.

| rank | agent | score | actions | refused |
|---:|---|---:|---:|---:|
| 1 | agent-2 | 168 | 10 | 0 |
| 2 | agent-3 | 151 | 11 | 0 |
| 3 | agent-4 | 148 | 9 | 1 |
```

## 6. Replay it

```sh
openswarm replay runs/<RUN>
```

<!-- snippet: walkthrough/replay -->
```text
{"match":true,"events":100,"inputs":40,"world":["/opt/homebrew/bin/python3.12","-IB","-c","import runpy, sys; sys.path.insert(0, sys.argv.pop(1)); runpy.run_module('openswarm.host', run_name='__main__')","~/.cache/openswarm/support/74db11ada3f2d6a62b521babca93b5cf2609a70cac28c5d386f216472e4b674d/src/rust/py/openswarm/src","market"],"recordFormat":{"name":"openswarm-run","version":1}}
```

Replay starts a fresh engine and a fresh copy of the world, feeds it the 45 recorded inputs and compares every one
of the 108 events and the final state, byte for byte. `run` already did this before it wrote the report; anyone
with the record can do it again, on any machine, which is why a score in OpenSwarm is never taken from the run
itself ([Determinism and replay](../concepts/determinism-and-replay.md)).

## 7. Serve it over the live API

The live API serves runs read-only over HTTP, the same way during a run as after it. A collector turns a run's
records into one ordered event stream; the API server serves what the collector wrote:

```sh
openswarm collector runs/<RUN> --once
```

<!-- snippet: walkthrough/collector -->
```text
{"ok":true,"end":"sealed","seq":520,"bundle":null}
```

```sh
openswarm provider --runs runs --bind 127.0.0.1:0
```

<!-- snippet: walkthrough/provider -->
```text
{"ok":true,"provider":"127.0.0.1:49946"}
```

In a second terminal, with the port the ready line printed:

```sh
curl -s http://127.0.0.1:<PORT>/v1/runs/<RUN>
```

<!-- snippet: walkthrough/v1-run -->
```text
{
  "rid": "01M5EGVWBJYMKWRTK2HMH8DN0A",
  "name": "walkthrough-20261021t060237z",
  "state": "sealed",
  "live": true,
  "started": 1792562557562,
  "world": "market",
  "client": "scripted",
  "model": null,
  "agents": 4,
  "acts": 39,
  "calls": 0,
  "tokensIn": 0,
  "tokensOut": 0,
  "phase": "sealed",
  "ready": 4,
  "inFlight": 0,
  "leader": "agent-2",
  "sealed": 1792562588606,
  "wallMs": 31307,
  "ok": true,
  "closeReason": "time limit",
  "digest": "sha256:c3b6b9da915105aeb629e62a80e3a8158fb1cbc77e95c76783ba12d662546c22",
  "rev": 1
}
```

The same server answers `/v1/watch` with every run as it changes, `/v1/runs/<RUN>/stream` with the events live,
and `/v1/runs/<RUN>/bundle` with the whole sealed record ([Observe a live run](../guides/observe-a-live-run.md)).

## 8. Sweep a second seed and compare

One game is an anecdote. `sweep` runs the same spec once per value, here two seeds, with every arm checked before
any runs:

```sh
openswarm sweep --vary 'world.seed=[7, 8]'
```

<!-- snippet: walkthrough/sweep -->
```text
sweep: openswarm.toml, 2 arms; seeds vary with the arm (the sweep varies world.seed)
  v1     world.seed = 7
  v2     world.seed = 8
all 2 arms valid (types, ranges, world.teams against agents.count, bundle limits) in 7 ms
sweep directory: ~/walkthrough/runs/sweeps/walkthrough-1792562589
arm 1 of 2 (v1): world.seed = 7
~/walkthrough/runs/walkthrough-v1-20261021t060309z
ok: 4 agents (4 acted), closed: time limit, replay match, survivors 0, top agent-2; probes: 0 passed, 57 skipped (56 process provider: no confinement, 1 no gateway in this run), 0 failed
arm 2 of 2 (v2): world.seed = 8
~/walkthrough/runs/walkthrough-v2-20261021t060340z
ok: 4 agents (4 acted), closed: time limit, replay match, survivors 0, top agent-2; probes: 0 passed, 57 skipped (56 process provider: no confinement, 1 no gateway in this run), 0 failed
sweep: 2 of 2 arms ok in 62.2 s; every arm, failed or not, is in ~/walkthrough/runs/sweeps/walkthrough-1792562589/sweep.json
next: openswarm compare ~/walkthrough/runs/sweeps/walkthrough-1792562589
```

```sh
openswarm compare runs/sweeps/<SWEEP>
```

<!-- snippet: walkthrough/compare -->
```text
compare: 2 records in 24 ms
                                               v1                     v2      B - A
label                                     derived                derived           
model                                    scripted               scripted           
sandbox                                   process                process           
outcome ok                                   true                   true           
closed                                 time limit             time limit           
replay                                      match                  match           
seed                                            7                      8           
agents (acted)                              4 (4)                  4 (4)          0
score: total                                  571                    942        371
score: mean per agent                      142.75                 235.50      92.75
score: top agent                              168                    272        104
actions accepted                               38                     34         -4
actions per agent: min                          8                      7         -1
actions per agent: p50                          9                      7         -2
actions per agent: max                         11                     10         -1
world refusals                                  1                      2          1
edge 429s                                       0                      0          0
model calls                                     0                      0          0
model calls refused                             0                      0          0
tokens in                                       0                      0          0
tokens out                                      0                      0          0
tokens cached                                   0                      0          0
think_ms p50                                    1                      1          0
think_ms p95                                    2                      2          0
edge request_ms p50                             6                      7          1
edge request_ms p95                          2592                   1969       -623

v1: derived from hello-dmarz, hello-2 arm main: agents.count 4 (lab 1); world.duration_s 30.0 (lab 60.0); world.seed 7 (lab "hello")
v2: derived from hello-dmarz, hello-2 arm main: agents.count 4 (lab 1); world.duration_s 30.0 (lab 60.0); world.seed 8 (lab "hello")
```

`compare` lines the records up and labels each one. Both are "derived": the `market` world has a lab experiment in
the catalog, and these arms differ from it in agents, duration and seed, which the last two lines spell out. The
seed alone moved the total by a large margin, which is the point of sweeping before believing a single run
([Sweeps, compare and repeat](../guides/sweeps-and-compare.md)).

## 9. Where this goes next

The spec is the only thing that changes as the run gets real:

| Change | To get | Page |
|---|---|---|
| `sandbox.kind = "docker"` | each agent in a locked container on a laptop, the live API started with it | [Docker prototype](docker-prototype.md) |
| `sandbox.kind = "firecracker"` and `openswarm run --on do` | each agent in its own microVM on a leased Linux/KVM host | [Run on a cloud host](run-on-a-cloud-host.md) |
| `client = "nanocodex"`, `model = "gpt-6-luna"`, `[gateway] mode = "mock"` | a real coding agent in every seat, with model calls answered locally for free | [Agent clients](../reference/clients.md) |
| `world.name = "world/world.py:Claims"` | a game written from scratch | [Write a world](../guides/write-a-world.md) |
| `openswarm new --from-lab <ID>` | a published lab experiment as the starting point | [Quickstart](quickstart.md) |

Every other runnable spec in the repository, with what it needs, is in [Examples](../reference/examples.md).
