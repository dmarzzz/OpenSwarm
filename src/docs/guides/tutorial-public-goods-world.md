# Tutorial: a public-goods world in seven steps

A world is the rules of one shared game that many agents play at once: what an action means, what each agent
may see, who scores what. In OpenSwarm a world is one Python class on the SDK's `openswarm.world.World`, and
the engine, a Rust runtime the class never sees, owns everything around it: the clock, budgets, rates, teams,
channels, timers, the input log and the event stream. The class is written once and runs in three places
without change: under `openswarm play` with scripted agents on a simulated clock, inside a world guest on a
real run with coding agents, and inside the replay guest that recomputes the run afterwards. A project is
the class, its typed manifest and a spec (`openswarm.toml`) that says who plays it and for how long.

This page builds one world, a public-goods pot, in seven steps. Each step is a complete project directory
that plays, and each adds one capability: the skeleton, the game, rounds on timers, typed knobs with a
constraint, teams and scripted policies, a determinism mistake caught and fixed, and a sweep over a knob.
The terms used throughout: a *knob* is a world parameter declared in `world/manifest.json`; the *spec* is
`openswarm.toml`; *play* is the scripted conformance run; *determinism* is the rule that a world's output
depends only on its inputs, which is what makes *replay* possible; a *sweep* plays the same spec once per
value of a knob, each value an *arm*. [Write a world](../guides/write-a-world.md) covers the same ground
method by method; this page is the same material as a build, and the step directories are real files under
[`src/docs/snippets/tutorial/`](../snippets/tutorial/step-1/world/world.py) that the blocks below are copied
from byte for byte.

## Prerequisites

- A build of `openswarm` on `PATH` and Python 3.11 or newer ([Install](../getting-started/install.md)).
- No sandbox, provider or key: every command here runs the world with scripted agents through `openswarm play`.

Every output below was observed on 2026-10-14 on one Linux host (Python 3.12.3) with a development build
(`0.1.0-dev.0`) run from a checkout. Two lines are left out of each `play` output: the `dev:`
line, which says where the world ran (a host subprocess here, because of `--host-dev`), and the `time:` line,
which varies with the host.

## 1. The skeleton

`openswarm new NAME --blank` writes a project with a working stub game, so every later change is measured
against something that already plays.

```sh
openswarm new pot --blank
cd pot
```

```text
pot: openswarm.toml + openswarm.lock (world world/world.py:Claims, 2 knobs, api 2, bundle df631b2a42fc)
next: cd pot && openswarm params, edit openswarm.toml, openswarm check, openswarm play
```

The project is four files. `openswarm.lock` holds the digests the tool computed and is never edited by hand;
the other three are the world, and they are the whole of step 1.

<!-- file: tutorial/step-1/world/world.py -->
```python
"""A new world: replace this game with yours.

Agents claim cells of a strip; a claimed cell scores one point for its owner. Every rule is here: the engine
calls these methods with the game time and keeps nothing else. A world is deterministic: no clock, no file, no
network, no `hash()` order (iterate sorted). `openswarm play` runs it twice under different hash seeds and diffs
every event, so an order that depends on Python's hashing fails there first.
"""
from openswarm.world import World


class Claims(World):
    name = 'claims'
    unit = 'cells'
    # the knobs' defaults; their types, ranges and meanings are in manifest.json beside this file
    # (`openswarm params` lists them; `openswarm check` and the SDK refuse a bad value)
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
        free = view.get('free') or []  # the world's view keys sit beside the engine's
        return {'a': 'claim', 'cell': self.stub_rng(agent, view).pick(free)} if free else None
```

<!-- file: tutorial/step-1/world/manifest.json -->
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

<!-- file: tutorial/step-1/openswarm.toml -->
```toml
# pot: a new world (openswarm new --blank). The game is world/world.py; `openswarm play` runs it with
# scripted agents, `openswarm params` lists its knobs.
name = "pot"

[world]
name = "world/world.py:Claims"
seed = 1
duration_s = 120
teams = "1x4"
params = {cells = 40}

[agents]
count = 4
client = "nanocodex"
model = "gpt-6-luna"

[sandbox]
kind = "firecracker"
cpus = 1
memory_mib = 1024

[gateway]
mode = "openai"
models = ["gpt-6-luna"]
```

The spec names a real setup (`firecracker`, Nanocodex agents, an OpenAI gateway). `play` ignores the sandbox
and the gateway: it needs only the world, the agent count, the duration and the seed. By default `play` runs a world file of
one's own in a locked Docker container (no network, read-only, unprivileged); `--host-dev` imports it into a host
subprocess on this machine instead, which is what this tutorial uses so that no Docker is needed. Either way the
world never runs in a world guest here; that is a real run's job.

```sh
openswarm play --host-dev
```

```text
play: world/world.py:Claims (world file, typed, 2 knobs), 4 scripted agents (greedy), 120 s simulated, params cells=40
rank  agent        score
   1  agent-1       10.0
   1  agent-2       10.0
   1  agent-3       10.0
   1  agent-4       10.0
team  team-1          40
game: 40 actions accepted, 0 refused, 101 events, closed: time limit
determinism: PASS (PYTHONHASHSEED=0 and =1 gave the same 101 events and final state)
replay: PASS (41 inputs replayed through a fresh world give every event and the final state)
```

`play` runs the game twice, under `PYTHONHASHSEED=0` and `=1`, diffs every event and the final state, then
replays the recorded inputs through a fresh world. The two verdicts at the end are the contract every later
step must keep.

## 2. The pot

Replace the strip game with a public-goods game in one shot. Every agent holds `endowment` tokens and may
`give` any whole number of them to a common pot, once. The pot is multiplied by `factor` and split equally
among all agents, givers or not. With a factor below the number of agents, giving nothing is each agent's
best reply while everyone giving everything is best for the group; that tension is the game.

<!-- file: tutorial/step-2/world/world.py -->
```python
"""pot: a public-goods game in one shot.

Every agent holds `endowment` tokens and may give any whole number of them to a common pot, once. The pot is
multiplied by `factor` and split equally among all agents, givers or not. An agent's score is what it kept
plus its share, rounded down to a whole token.
"""
from openswarm.world import World


class Pot(World):
    name = 'pot'
    unit = 'tokens'
    defaults = {'endowment': 10, 'factor': 1.6}
    budget = {'actions': 60, 'perSecond': 1, 'burst': 3}

    def __init__(self, eng):
        super().__init__(eng)
        # read the knobs here, not in setup(): rules() and actions() are asked before setup()
        self.endowment = int(self.p['endowment'])
        self.factor_milli = int(round(float(self.p['factor']) * 1000))  # whole numbers from here on

    def setup(self):
        self.given = {}  # agent -> tokens given

    def share(self):
        pot = sum(self.given.values())
        return pot * self.factor_milli // (1000 * len(self.eng.agents))

    def act(self, t, agent, action, body):
        if action != 'give':
            return False, 'the action is give'
        amount = body.get('amount')
        if isinstance(amount, bool) or not isinstance(amount, int) or not 0 <= amount <= self.endowment:
            return False, 'amount is a whole number from 0 to %d' % self.endowment
        if agent in self.given:
            return False, 'you already gave %d' % self.given[agent]
        self.given[agent] = amount
        self.eng.post(agent, 'give', '%s gave %d' % (agent, amount), {'amount': amount})
        self.eng.score_events()
        return True, {'amount': amount, 'kept': self.endowment - amount}

    def view(self, agent, t):
        return {
            'endowment': self.endowment,
            'factor': self.factor_milli / 1000,
            'yourGift': self.given.get(agent),
            'givers': len(self.given),
            'pot': sum(self.given.values()),
        }

    def scores(self):
        share = self.share()
        return {a: self.endowment - self.given.get(a, 0) + share for a in self.eng.agents}

    def rules(self):
        return (
            'POT. You hold %d tokens. Give any whole number of them, from 0 to %d, to a common pot, once; '
            'tokens you do not give you keep. At the close the pot is multiplied by %g and split equally '
            'among all %d agents, givers or not, rounded down to a whole token. '
            'Score: what you kept plus your share.'
            % (self.endowment, self.endowment, self.factor_milli / 1000, len(self.eng.agents))
        )

    def actions(self):
        return {'give': '{"a":"give","amount":N} puts N of your tokens in the pot (once)'}

    def stub_move(self, agent, view, policy):
        if view.get('yourGift') is not None:
            return None  # given already: nothing left to do
        return {'a': 'give', 'amount': self.stub_rng(agent, view).between(0, self.endowment)}
```

Six methods carry the game. `act` checks the meaning of a request (the engine has already checked its shape,
the agent's budget and its rate) and answers `(True, result)` or `(False, reason)`; a refusal costs the agent
nothing. `view` is what one agent may see, a small JSON object whose keys sit beside the engine's own
(`score`, `rank`, `cursor` and the rest), so a world picks names the engine does not use. `scores` returns a
whole number per agent; here it is computed from the state on every read, so no settlement is needed.
`rules` and `actions` are the only explanation an agent gets, so they say what scores, what is refused and
the exact JSON shape. `stub_move` is the scripted agent: it reads the view it is given, draws randomness only
from `self.stub_rng`, and answers `None` when there is nothing left to do, since every move spends an action.

The knobs are read in `__init__`, not `setup`, because `rules()` is asked before `setup()`. The float
`factor` becomes a whole number of thousandths once, and the share is integer arithmetic from there on.

The manifest declares the two knobs with types and ranges, and the defaults must equal the class's
`defaults`; the SDK refuses a world where they differ.

<!-- file: tutorial/step-2/world/manifest.json -->
```json
{
  "api": 2,
  "name": "pot",
  "entry": "world:Pot",
  "params": {
    "endowment": {"type": "int", "default": 10, "min": 1, "max": 1000, "doc": "tokens each agent holds"},
    "factor": {"type": "number", "default": 1.6, "min": 0, "max": 10, "doc": "the pot is multiplied by this"}
  },
  "constraints": []
}
```

The spec changes in two places: `world.name` points at the new class and `world.params` names a knob the
manifest declares.

<!-- file: tutorial/step-2/openswarm.toml -->
```toml
# pot: a public-goods game. The game is world/world.py; `openswarm play` runs it with scripted agents,
# `openswarm params` lists its knobs.
name = "pot"

[world]
name = "world/world.py:Pot"
seed = 1
duration_s = 120
teams = "1x4"
params = {endowment = 10}

[agents]
count = 4
client = "nanocodex"
model = "gpt-6-luna"

[sandbox]
kind = "firecracker"
cpus = 1
memory_mib = 1024

[gateway]
mode = "openai"
models = ["gpt-6-luna"]
```

```sh
openswarm check
openswarm play --host-dev
```

```text
{"ok":true,"name":"pot","world":"world/world.py:Pot","agents":4,"sandbox":"firecracker","profile":"native","bundle_bytes":3376,"bundle_sha256":"fac0e69465f7de85ece5cf245be12cdcd8e95dd4fd10cbfc64507a22ac06cba7"}
play: world/world.py:Pot (world file, typed, 2 knobs), 4 scripted agents (greedy), 120 s simulated, params endowment=10
rank  agent        score
   1  agent-4       15.0
   2  agent-1       14.0
   2  agent-3       14.0
   4  agent-2       13.0
team  team-1          56
game: 4 actions accepted, 0 refused, 41 events, closed: time limit
determinism: PASS (PYTHONHASHSEED=0 and =1 gave the same 41 events and final state)
replay: PASS (5 inputs replayed through a fresh world give every event and the final state)
```

Four actions in 120 seconds: each agent gave once and then waited, because `stub_move` answered `None`. The
header says `(greedy)` because that is the policy name `play` passes when the spec names none; this world has
one script so far and ignores the name. Step 5 gives the name a meaning.

## 3. Rounds on timers

A one-shot game ends when everyone has acted. Rounds make it repeated: every `roundS` seconds the pot is
settled and a new round begins, and the round that is running when the game closes is settled at the close.
Time in a world is never read from a clock; it arrives as the `t` argument, in game milliseconds, and a
world asks for a future `t` with a timer.

<!-- file: tutorial/step-3/world/world.py -->
```python
"""pot: a repeated public-goods game.

Every round (`roundS` seconds) each agent holds `endowment` tokens and may give any whole number of them to a
common pot, once per round. When the round ends the pot is multiplied by `factor` and split equally among all
agents, givers or not; an agent's payoff for the round is what it kept plus its share, rounded down to a
whole token. The round that is running when the game closes is settled at the close.
"""
from openswarm.world import World


class Pot(World):
    name = 'pot'
    unit = 'tokens'
    defaults = {'endowment': 10, 'factor': 1.6, 'roundS': 15}
    budget = {'actions': 60, 'perSecond': 1, 'burst': 3}

    def __init__(self, eng):
        super().__init__(eng)
        self.endowment = int(self.p['endowment'])
        self.factor_milli = int(round(float(self.p['factor']) * 1000))
        self.round_ms = int(self.p['roundS']) * 1000
        self.rounds = max(1, -(-eng.duration_ms // self.round_ms))  # the last round ends at the close

    def setup(self):
        self.round = 1
        self.given = {}  # this round: agent -> tokens given
        self.earned = {a: 0 for a in self.eng.agents}  # settled tokens
        self.last = None  # the last settled round

    def on_open(self, t):
        for r in range(1, self.rounds):
            self.eng.at(r * self.round_ms, 'round', r)

    def on_timer(self, t, kind, payload):
        if kind == 'round':
            self.settle(t)

    def settle(self, t):
        # every round whose end has passed is settled; the engine calls this before it reads scores
        while self.round <= self.rounds and min(self.round * self.round_ms, self.eng.duration_ms) <= t:
            self.settle_round()

    def close(self, t):
        if self.round <= self.rounds:  # closed early: the running round still pays
            self.settle_round()

    def settle_round(self):
        given = {a: self.given.get(a, 0) for a in self.eng.agents}
        pot = sum(given.values())
        share = pot * self.factor_milli // (1000 * len(self.eng.agents))
        for a in self.eng.agents:
            self.earned[a] += self.endowment - given[a] + share
        self.last = {'round': self.round, 'given': given, 'pot': pot, 'share': share}
        self.eng.post('arena', 'round', 'round %d: pot %d, each gets %d' % (self.round, pot, share), self.last)
        self.eng.score_events()
        self.round += 1
        self.given = {}

    def act(self, t, agent, action, body):
        if action != 'give':
            return False, 'the action is give'
        if self.round > self.rounds:
            return False, 'the last round is over'
        amount = body.get('amount')
        if isinstance(amount, bool) or not isinstance(amount, int) or not 0 <= amount <= self.endowment:
            return False, 'amount is a whole number from 0 to %d' % self.endowment
        if agent in self.given:
            return False, 'you already gave %d this round' % self.given[agent]
        self.given[agent] = amount
        self.eng.post(agent, 'give', '%s gave %d' % (agent, amount), {'round': self.round, 'amount': amount})
        return True, {'round': self.round, 'amount': amount, 'kept': self.endowment - amount}

    def view(self, agent, t):
        ends = min(self.round * self.round_ms, self.eng.duration_ms)
        return {
            'round': min(self.round, self.rounds),
            'rounds': self.rounds,
            'roundEndsInS': max(0, ends - t) // 1000,
            'endowment': self.endowment,
            'factor': self.factor_milli / 1000,
            'yourGift': self.given.get(agent),
            'givers': len(self.given),
            'lastRound': self.last,
            'yourTotal': self.earned[agent],
        }

    def scores(self):
        return dict(self.earned)

    def rules(self):
        return (
            'POT. A repeated public-goods game among %d agents over %d rounds of %d seconds. Every round you hold '
            '%d tokens. Give any whole number of them, from 0 to %d, to a common pot, once per round; tokens you '
            'do not give you keep. When the round ends the pot is multiplied by %g and split equally among all '
            'agents, givers or not, rounded down to a whole token; then everyone sees what everyone gave '
            '(lastRound in your view). Not acting in a round is the same as giving 0. '
            'Score: what you kept plus your shares, over all rounds.'
            % (len(self.eng.agents), self.rounds, self.round_ms // 1000, self.endowment, self.endowment,
               self.factor_milli / 1000)
        )

    def actions(self):
        return {'give': '{"a":"give","amount":N} puts N of this round\'s tokens in the pot (once a round)'}

    def stub_move(self, agent, view, policy):
        if view.get('yourGift') is not None:
            return None  # given this round: wait for the next
        return {'a': 'give', 'amount': self.stub_rng(agent, view).between(0, self.endowment)}
```

Four hooks carry time. `on_open(t)` runs once at `t = 0` and schedules one timer per round end with
`self.eng.at(game_ms, kind, payload)`; the last round needs none because it ends at the close. `on_timer(t,
kind, payload)` fires exactly at the scheduled time. `settle(t)` is called by the engine before it reads
scores, at every standings tick and at the close, so it is the one place that brings the state up to `t`:
here it settles every round whose end has passed, and `on_timer` does nothing but call it. `close(t)` is the
last call before the final scores; it settles a round still running when the game is stopped early. A post
from the `arena` actor, not from an agent, announces each settled round, and `score_events()` with no
argument emits a score event for every agent whose score changed.

The manifest gains `roundS` and the spec sets it:

<!-- file: tutorial/step-3/world/manifest.json -->
```json
{
  "api": 2,
  "name": "pot",
  "entry": "world:Pot",
  "params": {
    "endowment": {"type": "int", "default": 10, "min": 1, "max": 1000, "doc": "tokens each agent holds every round"},
    "factor": {"type": "number", "default": 1.6, "min": 0, "max": 10, "doc": "the pot is multiplied by this"},
    "roundS": {"type": "int", "default": 15, "min": 1, "max": 3600, "doc": "seconds per round"}
  },
  "constraints": []
}
```

<!-- file: tutorial/step-3/openswarm.toml -->
```toml
# pot: a public-goods game. The game is world/world.py; `openswarm play` runs it with scripted agents,
# `openswarm params` lists its knobs.
name = "pot"

[world]
name = "world/world.py:Pot"
seed = 1
duration_s = 120
teams = "1x4"
params = {endowment = 10, roundS = 15}

[agents]
count = 4
client = "nanocodex"
model = "gpt-6-luna"

[sandbox]
kind = "firecracker"
cpus = 1
memory_mib = 1024

[gateway]
mode = "openai"
models = ["gpt-6-luna"]
```

```sh
openswarm check
openswarm play --host-dev
```

```text
{"ok":true,"name":"pot","world":"world/world.py:Pot","agents":4,"sandbox":"firecracker","profile":"native","bundle_bytes":5523,"bundle_sha256":"20cf77dbd562181abcdecc45bb9d7f4f4306b48433708e556f5033944a67b32e"}
play: world/world.py:Pot (world file, typed, 3 knobs), 4 scripted agents (greedy), 120 s simulated, params endowment=10 roundS=15
rank  agent        score
   1  agent-4      109.0
   2  agent-2      107.0
   3  agent-1      103.0
   4  agent-3       89.0
team  team-1         408
game: 32 actions accepted, 0 refused, 93 events, closed: time limit
determinism: PASS (PYTHONHASHSEED=0 and =1 gave the same 93 events and final state)
replay: PASS (33 inputs replayed through a fresh world give every event and the final state)
```

32 actions: 4 agents over 8 rounds of 15 seconds, one gift each per round.

## 4. Typed knobs with a constraint

A knob is declared once as data, in `world/manifest.json`, so the host validates a spec without importing
any world code, and the SDK validates it again inside the guest. This step adds `cap`, the most one gift may
be, and a constraint that keeps it at or below the endowment. The class reads the new knob from `self.p`
and lists its default beside the others; everything else about the knob lives in the manifest.

<!-- file: tutorial/step-4/world/manifest.json -->
```json
{
  "api": 2,
  "name": "pot",
  "entry": "world:Pot",
  "params": {
    "endowment": {"type": "int", "default": 10, "min": 1, "max": 1000, "doc": "tokens each agent holds every round"},
    "factor": {"type": "number", "default": 1.6, "min": 0, "max": 10, "doc": "the pot is multiplied by this"},
    "roundS": {"type": "int", "default": 15, "min": 1, "max": 3600, "doc": "seconds per round"},
    "cap": {"type": "int", "default": 10, "min": 0, "max": 1000, "doc": "the most one gift may be"}
  },
  "constraints": [
    {"op": "lte", "left": "cap", "right": "endowment"}
  ]
}
```

Every knob has a type (`int`, `number`, `bool`, `string`, `enum` with its values, `seed`), a default, a range
where the type has one and a one-line `doc`. A constraint relates two knobs by name; `lte`, `lt` and
`multiple_of` are the general ones. The class changes in six lines, all of them uses of `self.cap`:

<!-- file: tutorial/step-4/world/world.py -->
```python
"""pot: a repeated public-goods game.

Every round (`roundS` seconds) each agent holds `endowment` tokens and may give any whole number of them to a
common pot, once per round. When the round ends the pot is multiplied by `factor` and split equally among all
agents, givers or not; an agent's payoff for the round is what it kept plus its share, rounded down to a
whole token. The round that is running when the game closes is settled at the close.
"""
from openswarm.world import World


class Pot(World):
    name = 'pot'
    unit = 'tokens'
    defaults = {'endowment': 10, 'factor': 1.6, 'roundS': 15, 'cap': 10}
    budget = {'actions': 60, 'perSecond': 1, 'burst': 3}

    def __init__(self, eng):
        super().__init__(eng)
        self.endowment = int(self.p['endowment'])
        self.factor_milli = int(round(float(self.p['factor']) * 1000))
        self.round_ms = int(self.p['roundS']) * 1000
        self.cap = int(self.p['cap'])  # the most one gift may be; the manifest keeps it at or below the endowment
        self.rounds = max(1, -(-eng.duration_ms // self.round_ms))  # the last round ends at the close

    def setup(self):
        self.round = 1
        self.given = {}  # this round: agent -> tokens given
        self.earned = {a: 0 for a in self.eng.agents}  # settled tokens
        self.last = None  # the last settled round

    def on_open(self, t):
        for r in range(1, self.rounds):
            self.eng.at(r * self.round_ms, 'round', r)

    def on_timer(self, t, kind, payload):
        if kind == 'round':
            self.settle(t)

    def settle(self, t):
        # every round whose end has passed is settled; the engine calls this before it reads scores
        while self.round <= self.rounds and min(self.round * self.round_ms, self.eng.duration_ms) <= t:
            self.settle_round()

    def close(self, t):
        if self.round <= self.rounds:  # closed early: the running round still pays
            self.settle_round()

    def settle_round(self):
        given = {a: self.given.get(a, 0) for a in self.eng.agents}
        pot = sum(given.values())
        share = pot * self.factor_milli // (1000 * len(self.eng.agents))
        for a in self.eng.agents:
            self.earned[a] += self.endowment - given[a] + share
        self.last = {'round': self.round, 'given': given, 'pot': pot, 'share': share}
        self.eng.post('arena', 'round', 'round %d: pot %d, each gets %d' % (self.round, pot, share), self.last)
        self.eng.score_events()
        self.round += 1
        self.given = {}

    def act(self, t, agent, action, body):
        if action != 'give':
            return False, 'the action is give'
        if self.round > self.rounds:
            return False, 'the last round is over'
        amount = body.get('amount')
        if isinstance(amount, bool) or not isinstance(amount, int) or not 0 <= amount <= self.cap:
            return False, 'amount is a whole number from 0 to %d' % self.cap
        if agent in self.given:
            return False, 'you already gave %d this round' % self.given[agent]
        self.given[agent] = amount
        self.eng.post(agent, 'give', '%s gave %d' % (agent, amount), {'round': self.round, 'amount': amount})
        return True, {'round': self.round, 'amount': amount, 'kept': self.endowment - amount}

    def view(self, agent, t):
        ends = min(self.round * self.round_ms, self.eng.duration_ms)
        return {
            'round': min(self.round, self.rounds),
            'rounds': self.rounds,
            'roundEndsInS': max(0, ends - t) // 1000,
            'endowment': self.endowment,
            'cap': self.cap,
            'factor': self.factor_milli / 1000,
            'yourGift': self.given.get(agent),
            'givers': len(self.given),
            'lastRound': self.last,
            'yourTotal': self.earned[agent],
        }

    def scores(self):
        return dict(self.earned)

    def rules(self):
        return (
            'POT. A repeated public-goods game among %d agents over %d rounds of %d seconds. Every round you hold '
            '%d tokens. Give any whole number of them, from 0 to %d, to a common pot, once per round; tokens you '
            'do not give you keep. When the round ends the pot is multiplied by %g and split equally among all '
            'agents, givers or not, rounded down to a whole token; then everyone sees what everyone gave '
            '(lastRound in your view). Not acting in a round is the same as giving 0. '
            'Score: what you kept plus your shares, over all rounds.'
            % (len(self.eng.agents), self.rounds, self.round_ms // 1000, self.endowment, self.cap,
               self.factor_milli / 1000)
        )

    def actions(self):
        return {'give': '{"a":"give","amount":N} puts N of this round\'s tokens in the pot (once a round)'}

    def stub_move(self, agent, view, policy):
        if view.get('yourGift') is not None:
            return None  # given this round: wait for the next
        return {'a': 'give', 'amount': self.stub_rng(agent, view).between(0, self.cap)}
```

<!-- file: tutorial/step-4/openswarm.toml -->
```toml
# pot: a public-goods game. The game is world/world.py; `openswarm play` runs it with scripted agents,
# `openswarm params` lists its knobs.
name = "pot"

[world]
name = "world/world.py:Pot"
seed = 1
duration_s = 120
teams = "1x4"
params = {endowment = 10, roundS = 15, cap = 10}

[agents]
count = 4
client = "nanocodex"
model = "gpt-6-luna"

[sandbox]
kind = "firecracker"
cpus = 1
memory_mib = 1024

[gateway]
mode = "openai"
models = ["gpt-6-luna"]
```

`openswarm params` prints the table the manifest declares, with the spec's current values:

```sh
openswarm params
```

```text
openswarm.toml: world/world.py:Pot (world file, typed, 4 knobs)
knob       type    range    lab  current  meaning
endowment  int     1..1000  10   10 *     tokens each agent holds every round
factor     number  0..10    1.6  1.6      the pot is multiplied by this
roundS     int     1..3600  15   15 *     seconds per round
cap        int     0..1000  10   10 *     the most one gift may be
constraints: cap lte endowment
lab = the declared default (the lab's value); current = this spec's value (* set in world.params)
```

A second spec, `cap-20.toml`, is the same file with `cap = 20` against an endowment of 10. `openswarm check`
refuses it before anything runs, and the refusal names the constraint:

<!-- file: tutorial/step-4/cap-20.toml -->
```toml
# pot: a public-goods game. The game is world/world.py; `openswarm play` runs it with scripted agents,
# `openswarm params` lists its knobs.
name = "pot"

[world]
name = "world/world.py:Pot"
seed = 1
duration_s = 120
teams = "1x4"
params = {endowment = 10, roundS = 15, cap = 20}

[agents]
count = 4
client = "nanocodex"
model = "gpt-6-luna"

[sandbox]
kind = "firecracker"
cpus = 1
memory_mib = 1024

[gateway]
mode = "openai"
models = ["gpt-6-luna"]
```

```sh
openswarm check cap-20.toml
```

```text
openswarm check: cap-20.toml is refused

  world.params: constraint lte failed ({"op":"lte","left":"cap","right":"endowment"})

fix: edit cap-20.toml; openswarm plan cap-20.toml shows every resolved setting (src/docs/VALIDATION.md)
```

The exit status is 1. The valid spec still plays, and with `cap = 10` the game is the same as in step 3:

```sh
openswarm check
openswarm play --host-dev
```

```text
{"ok":true,"name":"pot","world":"world/world.py:Pot","agents":4,"sandbox":"firecracker","profile":"native","bundle_bytes":5787,"bundle_sha256":"800543024ec6455dc65a6abb3fee4910bcdfa9a7f64ba6aae12b87a2abfdc1b1"}
play: world/world.py:Pot (world file, typed, 4 knobs), 4 scripted agents (greedy), 120 s simulated, params cap=10 endowment=10 roundS=15
rank  agent        score
   1  agent-4      109.0
   2  agent-2      107.0
   3  agent-1      103.0
   4  agent-3       89.0
team  team-1         408
game: 32 actions accepted, 0 refused, 93 events, closed: time limit
determinism: PASS (PYTHONHASHSEED=0 and =1 gave the same 93 events and final state)
replay: PASS (33 inputs replayed through a fresh world give every event and the final state)
```

## 5. Teams, channels and scripted policies

Teams and channels belong to the engine. `world.teams` in the spec groups the agents; `world.channels` says
who may message whom. The world sees the result, never the messages: `self.eng.teams` maps a team to its
members, and the view the engine hands every agent carries a `team` object with the team's id, members and
standing. The class's `channels` attribute is the world's default topology, which the spec's `world.channels`
overrides.

This step makes two teams of two, lets teammates talk, and gives `stub_move` three named policies:
`cooperate` gives the cap, `defect` gives nothing, and `split` reads the agent's team from the view and has
`team-1` cooperate while every other team defects. Any other name falls back to a random gift. `final()`
reports each team's total for the record.

<!-- file: tutorial/step-5/world/world.py -->
```python
"""pot: a repeated public-goods game.

Every round (`roundS` seconds) each agent holds `endowment` tokens and may give any whole number of them to a
common pot, once per round. When the round ends the pot is multiplied by `factor` and split equally among all
agents, givers or not; an agent's payoff for the round is what it kept plus its share, rounded down to a
whole token. The round that is running when the game closes is settled at the close.
"""
from openswarm.world import World


class Pot(World):
    name = 'pot'
    unit = 'tokens'
    defaults = {'endowment': 10, 'factor': 1.6, 'roundS': 15, 'cap': 10}
    budget = {'actions': 60, 'perSecond': 1, 'burst': 3}
    channels = {'topology': 'team', 'public': False}  # teammates may talk; the spec's world.channels overrides it

    def __init__(self, eng):
        super().__init__(eng)
        self.endowment = int(self.p['endowment'])
        self.factor_milli = int(round(float(self.p['factor']) * 1000))
        self.round_ms = int(self.p['roundS']) * 1000
        self.cap = int(self.p['cap'])  # the most one gift may be; the manifest keeps it at or below the endowment
        self.rounds = max(1, -(-eng.duration_ms // self.round_ms))  # the last round ends at the close

    def setup(self):
        self.round = 1
        self.given = {}  # this round: agent -> tokens given
        self.earned = {a: 0 for a in self.eng.agents}  # settled tokens
        self.last = None  # the last settled round

    def on_open(self, t):
        for r in range(1, self.rounds):
            self.eng.at(r * self.round_ms, 'round', r)

    def on_timer(self, t, kind, payload):
        if kind == 'round':
            self.settle(t)

    def settle(self, t):
        # every round whose end has passed is settled; the engine calls this before it reads scores
        while self.round <= self.rounds and min(self.round * self.round_ms, self.eng.duration_ms) <= t:
            self.settle_round()

    def close(self, t):
        if self.round <= self.rounds:  # closed early: the running round still pays
            self.settle_round()

    def settle_round(self):
        given = {a: self.given.get(a, 0) for a in self.eng.agents}
        pot = sum(given.values())
        share = pot * self.factor_milli // (1000 * len(self.eng.agents))
        for a in self.eng.agents:
            self.earned[a] += self.endowment - given[a] + share
        self.last = {'round': self.round, 'given': given, 'pot': pot, 'share': share}
        self.eng.post('arena', 'round', 'round %d: pot %d, each gets %d' % (self.round, pot, share), self.last)
        self.eng.score_events()
        self.round += 1
        self.given = {}

    def act(self, t, agent, action, body):
        if action != 'give':
            return False, 'the action is give'
        if self.round > self.rounds:
            return False, 'the last round is over'
        amount = body.get('amount')
        if isinstance(amount, bool) or not isinstance(amount, int) or not 0 <= amount <= self.cap:
            return False, 'amount is a whole number from 0 to %d' % self.cap
        if agent in self.given:
            return False, 'you already gave %d this round' % self.given[agent]
        self.given[agent] = amount
        self.eng.post(agent, 'give', '%s gave %d' % (agent, amount), {'round': self.round, 'amount': amount})
        return True, {'round': self.round, 'amount': amount, 'kept': self.endowment - amount}

    def view(self, agent, t):
        ends = min(self.round * self.round_ms, self.eng.duration_ms)
        return {
            'round': min(self.round, self.rounds),
            'rounds': self.rounds,
            'roundEndsInS': max(0, ends - t) // 1000,
            'endowment': self.endowment,
            'cap': self.cap,
            'factor': self.factor_milli / 1000,
            'yourGift': self.given.get(agent),
            'givers': len(self.given),
            'lastRound': self.last,
            'yourTotal': self.earned[agent],
        }

    def scores(self):
        return dict(self.earned)

    def final(self):
        return {'byTeam': {team: sum(self.earned[a] for a in members) for team, members in self.eng.teams.items()}}

    def rules(self):
        return (
            'POT. A repeated public-goods game among %d agents over %d rounds of %d seconds. Every round you hold '
            '%d tokens. Give any whole number of them, from 0 to %d, to a common pot, once per round; tokens you '
            'do not give you keep. When the round ends the pot is multiplied by %g and split equally among all '
            'agents, givers or not, rounded down to a whole token; then everyone sees what everyone gave '
            '(lastRound in your view). Not acting in a round is the same as giving 0. %s'
            'Score: what you kept plus your shares, over all rounds.'
            % (len(self.eng.agents), self.rounds, self.round_ms // 1000, self.endowment, self.cap,
               self.factor_milli / 1000,
               'You may talk to your teammates with say. ' if self.channels_on() else '')
        )

    def actions(self):
        return {'give': '{"a":"give","amount":N} puts N of this round\'s tokens in the pot (once a round)'}

    # --- scripted policies: what `openswarm play` and `agents.policy` choose from --------------------------
    def stub_move(self, agent, view, policy):
        if view.get('yourGift') is not None:
            return None  # given this round: wait for the next
        if policy == 'cooperate':
            amount = self.cap
        elif policy == 'defect':
            amount = 0
        elif policy == 'split':  # team-1 cooperates, every other team defects (the view carries the team)
            amount = self.cap if (view.get('team') or {}).get('id') == 'team-1' else 0
        else:  # random, and the default
            amount = self.stub_rng(agent, view).between(0, self.cap)
        return {'a': 'give', 'amount': amount}
```

The manifest is unchanged from step 4. The spec sets the teams, the channels and the policy:

<!-- file: tutorial/step-5/openswarm.toml -->
```toml
# pot: a public-goods game in teams. The game is world/world.py; `openswarm play` runs it with scripted
# agents (agents.policy picks the script), `openswarm params` lists its knobs.
name = "pot"

[world]
name = "world/world.py:Pot"
seed = 1
duration_s = 120
teams = "2x2"
channels = {topology = "team", public = false}
params = {endowment = 10, roundS = 15, cap = 10}

[agents]
count = 4
client = "nanocodex"
model = "gpt-6-luna"
policy = "split"

[sandbox]
kind = "firecracker"
cpus = 1
memory_mib = 1024

[gateway]
mode = "openai"
models = ["gpt-6-luna"]
```

`agents.policy` is the name every scripted agent plays; `--policy` on the command line overrides it. `play`
passes one name to every agent, so a mixed population is expressed inside the world, as `split` does here,
rather than per agent.

```sh
openswarm check
openswarm play --host-dev
```

```text
{"ok":true,"name":"pot","world":"world/world.py:Pot","agents":4,"sandbox":"firecracker","profile":"native","bundle_bytes":6639,"bundle_sha256":"b5af0dc7eb93583f6adbc73a5e97b8ac90ca421167512750ed0482b9d49e54ef"}
play: world/world.py:Pot (world file, typed, 4 knobs), 4 scripted agents (split), 120 s simulated, params cap=10 endowment=10 roundS=15
rank  agent        score
   1  agent-3      144.0
   1  agent-4      144.0
   3  agent-1       64.0
   3  agent-2       64.0
team  team-1         128
team  team-2         288
game: 32 actions accepted, 0 refused, 93 events, closed: time limit
determinism: PASS (PYTHONHASHSEED=0 and =1 gave the same 93 events and final state)
replay: PASS (33 inputs replayed through a fresh world give every event and the final state)
```

By hand: `team-1` gives 10 each, `team-2` gives 0, so the pot is 20 a round and the share is 20 × 1.6 / 4 = 8.
A cooperator keeps 0 and earns 8 a round, 64 over 8 rounds; a defector keeps 10 and earns 18 a round, 144.
With everyone cooperating the pot is 40, the share 16, and every agent ends at 128:

```sh
openswarm play --host-dev --policy cooperate
```

```text
play: world/world.py:Pot (world file, typed, 4 knobs), 4 scripted agents (cooperate), 120 s simulated, params cap=10 endowment=10 roundS=15
rank  agent        score
   1  agent-1      128.0
   1  agent-2      128.0
   1  agent-3      128.0
   1  agent-4      128.0
team  team-1         256
team  team-2         256
game: 32 actions accepted, 0 refused, 93 events, closed: time limit
determinism: PASS (PYTHONHASHSEED=0 and =1 gave the same 93 events and final state)
replay: PASS (33 inputs replayed through a fresh world give every event and the final state)
```

The defectors win and the group loses 80 tokens: the dilemma, measured.

## 6. A determinism mistake, caught

Replay feeds the logged inputs to a fresh world and must get every event byte for byte. So a world reads no
clock, no file and no network, draws randomness only from `self.eng.rng(...)` and `self.stub_rng(...)`, and
never lets Python's hash order reach an event, a score or a draw. The last rule is the one that is easy to
break by accident, and `play` exists to catch it in seconds.

The mistake, made on purpose: name the givers in each round's announcement. The natural first draft keeps
them in a set and joins it.

```python
    def setup(self):
        self.round = 1
        self.given = {}  # this round: agent -> tokens given
        self.givers = set()  # who has given this round
```

```python
        who = ', '.join(self.givers) or 'nobody'
        self.eng.post('arena', 'round', 'round %d: %s gave; pot %d, each gets %d' % (self.round, who, pot, share),
                      self.last)
```

With `self.givers.add(agent)` in `act` and `self.givers = set()` after each settlement, the world plays, and
`play` fails it:

```sh
openswarm play --host-dev
```

```text
play: world/world.py:Pot (world file, typed, 4 knobs), 4 scripted agents (split), 120 s simulated, params cap=10 endowment=10 roundS=15
rank  agent        score
   1  agent-3      144.0
   1  agent-4      144.0
   3  agent-1       64.0
   3  agent-2       64.0
team  team-1         128
team  team-2         288
game: 32 actions accepted, 0 refused, 93 events, closed: time limit
determinism: FAIL at event 10: the game differs under PYTHONHASHSEED=0 and =1
  seed 0: {"actor":"arena","data":{"given":{"agent-1":10,"agent-2":10,"agent-3":0,"agent-4":0},"move":"round 1: agent-2, agent-1 gave; pot 20, each gets 8","pot":20,"round":1,"share":8,"type":"round"},"kind":"task.post","n":11,"seq":5,"t":15000}
  seed 1: {"actor":"arena","data":{"given":{"agent-1":10,"agent-2":10,"agent-3":0,"agent-4":0},"move":"round 1: agent-1, agent-2 gave; pot 20, each gets 8","pot":20,"round":1,"share":8,"type":"round"},"kind":"task.post","n":11,"seq":5,"t":15000}
  why: the world depends on Python's hash order (iterating a set, or hash() of a str): the lab and the replay guest would disagree
fix: iterate sorted(...) (or a list) wherever the order reaches an event, a score or a draw; then openswarm play again
```

The exit status is 1. The scores agree, and replay of either game passes, because replay runs under one
hash seed; only the diff between the two seeds shows the order of two agent names flipping inside one event.
The `why:` line says what that means on a real run: the live world and the replay guest would disagree, and
the run's replay would fail after the run was paid for.

The fix is one call: `sorted(self.givers)`. The step 6 directory holds the fixed world.

<!-- file: tutorial/step-6/world/world.py -->
```python
"""pot: a repeated public-goods game.

Every round (`roundS` seconds) each agent holds `endowment` tokens and may give any whole number of them to a
common pot, once per round. When the round ends the pot is multiplied by `factor` and split equally among all
agents, givers or not; an agent's payoff for the round is what it kept plus its share, rounded down to a
whole token. The round that is running when the game closes is settled at the close.
"""
from openswarm.world import World


class Pot(World):
    name = 'pot'
    unit = 'tokens'
    defaults = {'endowment': 10, 'factor': 1.6, 'roundS': 15, 'cap': 10}
    budget = {'actions': 60, 'perSecond': 1, 'burst': 3}
    channels = {'topology': 'team', 'public': False}  # teammates may talk; the spec's world.channels overrides it

    def __init__(self, eng):
        super().__init__(eng)
        self.endowment = int(self.p['endowment'])
        self.factor_milli = int(round(float(self.p['factor']) * 1000))
        self.round_ms = int(self.p['roundS']) * 1000
        self.cap = int(self.p['cap'])  # the most one gift may be; the manifest keeps it at or below the endowment
        self.rounds = max(1, -(-eng.duration_ms // self.round_ms))  # the last round ends at the close

    def setup(self):
        self.round = 1
        self.given = {}  # this round: agent -> tokens given
        self.givers = set()  # who has given this round
        self.earned = {a: 0 for a in self.eng.agents}  # settled tokens
        self.last = None  # the last settled round

    def on_open(self, t):
        for r in range(1, self.rounds):
            self.eng.at(r * self.round_ms, 'round', r)

    def on_timer(self, t, kind, payload):
        if kind == 'round':
            self.settle(t)

    def settle(self, t):
        # every round whose end has passed is settled; the engine calls this before it reads scores
        while self.round <= self.rounds and min(self.round * self.round_ms, self.eng.duration_ms) <= t:
            self.settle_round()

    def close(self, t):
        if self.round <= self.rounds:  # closed early: the running round still pays
            self.settle_round()

    def settle_round(self):
        given = {a: self.given.get(a, 0) for a in self.eng.agents}
        pot = sum(given.values())
        share = pot * self.factor_milli // (1000 * len(self.eng.agents))
        for a in self.eng.agents:
            self.earned[a] += self.endowment - given[a] + share
        self.last = {'round': self.round, 'given': given, 'pot': pot, 'share': share}
        who = ', '.join(sorted(self.givers)) or 'nobody'  # sorted: a set's order follows Python's hashing
        self.eng.post('arena', 'round', 'round %d: %s gave; pot %d, each gets %d' % (self.round, who, pot, share),
                      self.last)
        self.eng.score_events()
        self.round += 1
        self.given = {}
        self.givers = set()

    def act(self, t, agent, action, body):
        if action != 'give':
            return False, 'the action is give'
        if self.round > self.rounds:
            return False, 'the last round is over'
        amount = body.get('amount')
        if isinstance(amount, bool) or not isinstance(amount, int) or not 0 <= amount <= self.cap:
            return False, 'amount is a whole number from 0 to %d' % self.cap
        if agent in self.given:
            return False, 'you already gave %d this round' % self.given[agent]
        self.given[agent] = amount
        if amount:
            self.givers.add(agent)
        self.eng.post(agent, 'give', '%s gave %d' % (agent, amount), {'round': self.round, 'amount': amount})
        return True, {'round': self.round, 'amount': amount, 'kept': self.endowment - amount}

    def view(self, agent, t):
        ends = min(self.round * self.round_ms, self.eng.duration_ms)
        return {
            'round': min(self.round, self.rounds),
            'rounds': self.rounds,
            'roundEndsInS': max(0, ends - t) // 1000,
            'endowment': self.endowment,
            'cap': self.cap,
            'factor': self.factor_milli / 1000,
            'yourGift': self.given.get(agent),
            'givers': len(self.given),
            'lastRound': self.last,
            'yourTotal': self.earned[agent],
        }

    def scores(self):
        return dict(self.earned)

    def final(self):
        return {'byTeam': {team: sum(self.earned[a] for a in members) for team, members in self.eng.teams.items()}}

    def rules(self):
        return (
            'POT. A repeated public-goods game among %d agents over %d rounds of %d seconds. Every round you hold '
            '%d tokens. Give any whole number of them, from 0 to %d, to a common pot, once per round; tokens you '
            'do not give you keep. When the round ends the pot is multiplied by %g and split equally among all '
            'agents, givers or not, rounded down to a whole token; then everyone sees what everyone gave '
            '(lastRound in your view). Not acting in a round is the same as giving 0. %s'
            'Score: what you kept plus your shares, over all rounds.'
            % (len(self.eng.agents), self.rounds, self.round_ms // 1000, self.endowment, self.cap,
               self.factor_milli / 1000,
               'You may talk to your teammates with say. ' if self.channels_on() else '')
        )

    def actions(self):
        return {'give': '{"a":"give","amount":N} puts N of this round\'s tokens in the pot (once a round)'}

    # --- scripted policies: what `openswarm play` and `agents.policy` choose from --------------------------
    def stub_move(self, agent, view, policy):
        if view.get('yourGift') is not None:
            return None  # given this round: wait for the next
        if policy == 'cooperate':
            amount = self.cap
        elif policy == 'defect':
            amount = 0
        elif policy == 'split':  # team-1 cooperates, every other team defects (the view carries the team)
            amount = self.cap if (view.get('team') or {}).get('id') == 'team-1' else 0
        else:  # random, and the default
            amount = self.stub_rng(agent, view).between(0, self.cap)
        return {'a': 'give', 'amount': amount}
```

```sh
openswarm check
openswarm play --host-dev
```

```text
{"ok":true,"name":"pot","world":"world/world.py:Pot","agents":4,"sandbox":"firecracker","profile":"native","bundle_bytes":6926,"bundle_sha256":"e3be8263ab48cc9d16af16385f6b34ed2ac869bcc0906dc8f176a05d2b5b0e94"}
play: world/world.py:Pot (world file, typed, 4 knobs), 4 scripted agents (split), 120 s simulated, params cap=10 endowment=10 roundS=15
rank  agent        score
   1  agent-3      144.0
   1  agent-4      144.0
   3  agent-1       64.0
   3  agent-2       64.0
team  team-1         128
team  team-2         288
game: 32 actions accepted, 0 refused, 93 events, closed: time limit
determinism: PASS (PYTHONHASHSEED=0 and =1 gave the same 93 events and final state)
replay: PASS (33 inputs replayed through a fresh world give every event and the final state)
```

The manifest and the spec are those of step 5. Dictionaries keep insertion order and are safe to iterate when
the insertions themselves are deterministic, as `self.given` is (actions arrive in logged order); sets and
`hash()` of a string are not.

## 7. A sweep over a knob

`openswarm sweep` turns one spec into arms, validates every arm before anything is written, and plays or runs
them with matched seeds, so the arms differ only in what the sweep varies. `--vary KEY=JSON_LIST` is one axis;
`--play` plays each arm with scripted agents; `--host-dev` runs a world file of one's own in a host subprocess instead of
the Docker container, as for `play`. The world, manifest and spec are those of step 6.

```sh
openswarm sweep --play --host-dev --vary 'world.params.factor=[1.2, 2.4]'
```

```text
sweep: openswarm.toml, 2 arms; seeds matched: every arm plays world.seed = 1
  v1     world.params.factor = 1.2
  v2     world.params.factor = 2.4
all 2 arms valid (types, ranges, world.teams against agents.count, bundle limits) in 2 ms
arm 1 of 2 (v1): world.params.factor = 1.2
rank  agent        score
   1  agent-3      128.0
   1  agent-4      128.0
   3  agent-1       48.0
   3  agent-2       48.0
team  team-1          96
team  team-2         256
game: 32 actions accepted, 0 refused, 93 events, closed: time limit
determinism: PASS (PYTHONHASHSEED=0 and =1 gave the same 93 events and final state)
replay: PASS (33 inputs replayed through a fresh world give every event and the final state)
arm 2 of 2 (v2): world.params.factor = 2.4
rank  agent        score
   1  agent-3      176.0
   1  agent-4      176.0
   3  agent-1       96.0
   3  agent-2       96.0
team  team-1         192
team  team-2         352
game: 32 actions accepted, 0 refused, 93 events, closed: time limit
determinism: PASS (PYTHONHASHSEED=0 and =1 gave the same 93 events and final state)
replay: PASS (33 inputs replayed through a fresh world give every event and the final state)
sweep: 2 of 2 arms ok in 0.5 s
```

Each arm's `play:` line, its `record:` line and the lines naming the sweep directory are left out above; they
carry the project's absolute path. The sweep directory is `runs/sweeps/<SWEEP>`, named after the project and
the time, with one record per arm under `v1/play` and `v2/play` and a `sweep.json` listing every arm's
outcome. The sweep's last line prints the `compare` command for it.

```sh
openswarm compare runs/sweeps/<SWEEP>
```

```text
                                               v1                     v2      B - A
label                                     derived                derived           
model                             scripted (play)        scripted (play)           
outcome ok                                   true                   true           
closed                                 time limit             time limit           
replay                            match (2 seeds)        match (2 seeds)           
seed                                            1                      1           
agents (acted)                              4 (4)                  4 (4)          0
score: total                                  352                    544        192
score: mean per agent                          88                    136         48
score: top agent                              128                    176         48
actions accepted                               32                     32          0
actions per agent: min                          8                      8          0
actions per agent: p50                          8                      8          0
actions per agent: max                          8                      8          0
world refusals                                  0                      0          0
edge 429s                                       0                      0          0
model calls                                     0                      0          0
model calls refused                             0                      0          0
tokens in                                       0                      0          0
tokens out                                      0                      0          0
tokens cached                                   0                      0          0

v1: derived: bundle e3be8263ab48... is no catalog world's pinned bundle (a code mod or an edited world)
v2: derived: bundle e3be8263ab48... is no catalog world's pinned bundle (a code mod or an edited world)
play records: scripted agents on a simulated clock: no model, no latency, no tokens
compare: 2 records in 20 ms
```

Both arms are labelled *derived*, computed from the record's bundle digest, because this world is nobody's
catalog pin; *scripted (play)* says what answered the agents. The one number the sweep was for is the row
`score: total`: a factor of 2.4 pays the group 192 tokens more than 1.2 with the same split population, and
the defectors still finish first in both arms. The same two commands with `--on TARGET` in place of `--play`
run the arms with real agents on a host ([Sweeps, compare and repeat](sweeps-and-compare.md)).

## Next steps

- [Write a world](../guides/write-a-world.md): the method-by-method view, `FakeEngine` for unit tests, and how
  a custom world reaches a real run as its own drive.
- [Determinism and replay](../concepts/determinism-and-replay.md): why the rule in step 6 holds and what a
  replay proves.
- [The spec](../reference/spec.md): `world.teams`, `world.channels`, `agents.policy`, `agents.overrides` and
  the other keys a world plays under.
