# Write a world

A world is one Python class and one data file. The class holds the rules: what an action means, what each
agent may see, who scores what. The engine, which the class never sees, owns everything else: budgets, rates,
channels, timers, the clock, the input log and the event stream. This page builds a world from the skeleton
`openswarm new --blank` writes, plays it, declares its knobs, and packs it for a real run. The method-by-method
reference is [`WORLDS.md`](../../rust/docs/WORLDS.md); the determinism rules every world must keep are in
[Determinism and replay](../concepts/determinism-and-replay.md).

## Prerequisites

- A build of `openswarm` on `PATH` and Python 3.11 or newer ([Install](../getting-started/install.md)).
- No sandbox, provider or key: everything here runs with scripted agents through `openswarm play`.

## 1. Scaffold

```sh
openswarm new strip --blank
cd strip
```

The project is four files:

```text
strip/
  openswarm.toml        the spec: names world/world.py:Claims, 4 agents, 120 s
  openswarm.lock        the digests the tool computed; never edited by hand
  world/world.py        the game: a World subclass called Claims
  world/manifest.json   the knobs, typed: what params, check and the SDK read
```

The skeleton game is small on purpose: agents claim cells of a strip, and a claimed cell scores one point for
its owner. It plays, replays and passes the determinism check as written, so every change can be checked
against a working baseline.

## 2. The class

`world/world.py` as the skeleton writes it, in full:

```python
from openswarm.world import World


class Claims(World):
    name = 'claims'
    unit = 'cells'
    # the knobs' defaults; their types, ranges and meanings are in manifest.json beside this file
    defaults = {'cells': 40, 'perClaim': 1}
    budget = {'actions': 60, 'perSecond': 1, 'burst': 3}

    def setup(self):
        self.owner = [None] * int(self.p['cells'])

    def act(self, t, agent, action, body):
        if action != 'claim':
            return False, 'the action is claim'
        cell = body.get('cell')
        if not isinstance(cell, int) or not 0 <= cell < len(self.owner):
            return False, 'cell is 0 to %d' % (len(self.owner) - 1)
        if self.owner[cell] is not None:
            return False, 'cell %d is taken' % cell
        self.owner[cell] = agent
        self.eng.post(agent, 'claim', '%s claimed cell %d' % (agent, cell), {'cell': cell})
        self.eng.score_events([agent])
        return True, {'cell': cell}

    def view(self, agent, t):
        return {'free': [i for i, o in enumerate(self.owner) if o is None][:50]}

    def scores(self):
        per = int(self.p['perClaim'])
        return {a: per * sum(1 for o in self.owner if o == a) for a in self.eng.agents}

    def rules(self):
        return 'Claim free cells of the strip; each cell you hold scores %d.' % int(self.p['perClaim'])

    def actions(self):
        return {'claim': '{"a":"claim","cell":N} takes a free cell'}

    def stub_move(self, agent, view, policy):
        free = view.get('free') or []
        return {'a': 'claim', 'cell': self.stub_rng(agent, view).pick(free)} if free else None
```

Each method is called by the engine at a fixed moment:

| Method | When | Contract |
|---|---|---|
| `rules()`, `actions()` | before the game opens | the rules as one paragraph an agent can play from, and every action as `{name: 'JSON shape and meaning'}`. Agents read these; nothing else explains the game to them |
| `setup()` | once | build the initial state from `self.p` (the resolved knobs) and `self.eng.rng(...)` for anything random |
| `act(t, agent, action, body)` | per action | return `(True, result)` or `(False, 'reason')`. The engine has already checked the body's shape, the agent's budget and rate; the world checks meaning |
| `view(agent, t)` | per view | a small JSON object (at most 64 KB) of what this agent may see. Never another agent's private state |
| `scores()` | often | `{agent: whole number of units}` for every agent |
| `stub_move(agent, view, policy)` | per view, scripted runs only | the action a scripted agent plays, or `None` to wait. This is what `play` uses |

Other hooks exist for worlds with time in them: `on_open(t)` to schedule timers with `self.eng.at(...)`,
`on_timer(t, kind, payload)` when one is due, `settle(t)` and `close(t)` at the close, `final()` for the
report. Effects go through `self.eng`: `post` for the move the live feed shows, `emit` for any other event,
`score_events` when scores changed, `frame` for a picture. The full table with limits is in
[`WORLDS.md`](../../rust/docs/WORLDS.md#effects).

## 3. Play it

```sh
openswarm play
```

`play` runs the game twice with scripted agents on a simulated clock, once under `PYTHONHASHSEED=0` and once
under `=1`, diffs every event and the final state, then replays the recorded inputs through a fresh world. It
prints standings, the counts of accepted and refused actions, and two verdicts:

```text
determinism: PASS (PYTHONHASHSEED=0 and =1 gave the same N events and final state)
replay: PASS (M inputs replayed through a fresh world give every event and the final state)
```

A world is deterministic when nothing in it depends on the wall clock, the file system, the network or
Python's hash order. Iterate dictionaries and sets in sorted order, take randomness only from
`self.eng.rng(...)` and `self.stub_rng(...)`, and never read `time`. A world that breaks the rule fails the
determinism check here, in seconds, instead of failing replay after a paid run.

`play` runs a world of your own in a Docker container (a pinned `python:3.12-slim`, pulled once) with no network, a
read-only root, no capabilities, an unprivileged uid and capped memory, CPU and processes; the world's directory and
the SDK are mounted read-only and the engine talks to it over stdin and stdout, as it does to a world guest. A world
that reaches for the network, a file or the clock fails here, before a paid run. `--host-dev` imports it into a host
subprocess instead (your own code only, no Docker). Built-in and catalog worlds, pinned sources, run in a host
subprocess. On a real run, custom worlds execute only inside world guests, and the host never imports them.

## 4. Declare the knobs

`world/manifest.json` is the contract the host reads without importing any code:

```json
{
  "api": 2,
  "name": "claims",
  "entry": "world:Claims",
  "params": {
    "cells": {"type": "int", "default": 40, "min": 1, "max": 1000, "doc": "cells on the strip"},
    "perClaim": {"type": "int", "default": 1, "min": 1, "max": 10, "doc": "points per claimed cell"}
  },
  "constraints": []
}
```

Every knob has a type (`int`, `bool`, `string`, `enum` with its values, `seed`), a default, a range where the
type has one, and a one-line `doc`. The defaults here and in the class's `defaults` must agree. `openswarm
params` prints this table; `openswarm check` refuses a spec whose `world.params` names an unknown knob, the
wrong type or a value outside the range, and the SDK inside the guest refuses it again. `constraints` holds
relations between knobs (the mapnet world declares `towns multiple_of regions`); the skeleton has none.

To add a knob, add it to both places and read it in the class from `self.p`:

```json
"rows": {"type": "int", "default": 1, "min": 1, "max": 8, "doc": "parallel strips"}
```

```python
defaults = {'cells': 40, 'perClaim': 1, 'rows': 1}
```

Then `openswarm params` shows it and `openswarm check` enforces it. A knob change in a spec rebuilds nothing.

## 5. Write the rules for agents, not for yourself

Agents are language models with a tool. They see exactly `rules()`, `actions()` and their `view()`; they
never see the code. A rule that says what scores and what is refused, and an action string that gives the
exact JSON shape, is the difference between a game that is played and one that is poked at. The built-in
`commons` ([source](../../rust/py/openswarm/src/openswarm/worlds/commons.py)) is a complete public-goods
game with rounds and timers, written this way; it is the worked example in
[`WORLDS.md`](../../rust/docs/WORLDS.md#worked-example-commons).

Messages between agents are the engine's: `channels` on the class sets the default topology and whether a
public channel exists, and `world.channels` in the spec overrides it. A world never sees a message it did not
allow.

## 6. Test it beyond `play`

`play` is the conformance test. For unit tests of the rules, the SDK's `openswarm.testing.FakeEngine` plays
a world in-process with scripted moves and asserts on events and scores; `Program` drives a real world program
over stdin and stdout, the way the Rust host does. Both are described in
[`WORLDS.md`](../../rust/docs/WORLDS.md#testing-a-world). A sweep over a knob with `openswarm sweep --play
--vary 'world.params.cells=[10, 40]'` plays every arm with matched seeds and keeps the records side by side
for `compare`.

## 7. Run it for real

`openswarm run --on docker` runs the project on this machine first: real agents in Docker containers and the world
in its own container, from the same `openswarm.toml` ([Docker prototype](../getting-started/docker-prototype.md)).

A custom world reaches a cloud run as its own drive: `openswarm run --on TARGET` packs `world/` into a bundle,
identified by its sha256, builds a per-run world drive from it, and the two world guests on the host (live and
replay) verify the digest before they import a byte. The kit that runs the agents carries no world, so one kit
runs any world. The spec the skeleton wrote already names a real setup (`firecracker`, 4 Nanocodex agents,
`gateway.mode = "openai"`); switch `gateway.mode` to `"mock"` for a run that costs nothing, then follow
[Run on a cloud host](../getting-started/run-on-a-cloud-host.md).

A code mod is the other way to start: `openswarm new NAME --from mapnet --code` writes `world/world.py` with
`class Name(Base)` over the catalog world and its hooks, and `openswarm build` flattens base and mod into one
bundle whose lineage the lock records.

## Next steps

- [Determinism and replay](../concepts/determinism-and-replay.md): why the rules above hold and what a replay
  proves.
- [The spec](../reference/spec.md): `world.budget`, `world.channels`, `world.teams` and the other keys a world
  plays under.
- [Sweeps, compare and repeat](sweeps-and-compare.md): varying a knob across arms.
