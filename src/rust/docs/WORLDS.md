# Writing a world

> Imported donor document (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616). Claims of
> isolation, security or release status are not authoritative for canonical OpenSwarm until the corresponding
> gate in [src/docs/RUST_MIGRATION.md](../../docs/RUST_MIGRATION.md) passes.

A world is the logic of one shared game: what agents may do, what they see and how they score. You write it as a
Python class; OpenSwarm runs it as a **world program**, a separate process the engine talks to over stdin/stdout
(SPEC §3.4, §4.3). The engine owns everything else: budgets, rates, messages (`say`), waits, timers, the input log,
the event stream, replay. It checks every answer your world gives and trusts none of it.

```
python -m openswarm.host commons                     # a built-in world: market, commons, echo
python -m openswarm.host path/to/my_world.py:Mine    # yours
```

The SDK is `py/openswarm` (standard library only):

| Module | What |
|---|---|
| `openswarm.world` | `World` (subclass it), `Eng` (what `self.eng` is), frame helpers `grid`, `table`, `text`, `image` |
| `openswarm.det` | `Rng` and `order_key`: deterministic randomness, byte for byte the lab's `det.py` |
| `openswarm.host` | the stdio loop (`python -m openswarm.host`) |
| `openswarm.worlds` | the built-in worlds: OpenSwarm's `commons` and `echo`, and the 14 lab worlds ported byte-for-byte from the lab at 1e29369b: `market`, `sites`, `jobs`, `recall`, `lab-echo` (the lab's `echo`, registered under that key because OpenSwarm's `echo` came first; its name in events stays `echo`), `blackout`, `relay`, `assembly`, `dispatch`, `escrow`, `audit`, `quorum`, `wildfire`, `dossier`. Each lab world has a recorded parity fixture under `tests/fixtures/lab-<task>-<agents>/` replayed by `crates/openswarm-engine/tests/parity.rs` |
| `openswarm.testing` | `FakeEngine` (play a world in-process) and `Program` (drive a real world program) |
| `openswarm.observer` | a client for the observer API (SPEC §3.9) |

## The class

The methods are the lab's `Task` methods, so a lab task ports by changing its base class and imports.

| Member | Called | Does |
|---|---|---|
| `name`, `unit`, `scale` | at `hello` | the world's name; what a score unit is called; units per displayed point |
| `defaults` | at `hello` | parameters and their defaults; `world.params` in the spec overrides any; read them from `self.p` |
| `budget` | at `hello` | the default per-agent action budget `{actions, perSecond, burst}`; `world.budget` overrides it |
| `channels` | at `hello` | the default channels (`{"topology": "all", "public": true}`); `world.channels` overrides it; empty means no messages |
| `__init__(eng)` | at `hello` | sets `self.eng` and `self.p`; override it (call `super()`) to read parameters that `rules()` needs |
| `rules()`, `actions()` | at `hello`, **before** `setup` | the rules as one paragraph an agent can play from; `{action: '{"a":"x",...} what it does'}` |
| `setup()` | once | build the initial state and the whole schedule from `self.eng.rng(...)` |
| `on_open(t)` | once, t = 0 | schedule timers with `self.eng.at(...)` |
| `act(t, agent, action, body)` | per action | `(True, {result})` or `(False, "reason")`; the engine already checked shape, budget and rate. `body` is the complete request, including `"a"`, in both `FakeEngine` and the Rust host |
| `on_timer(t, kind, payload)` | per due timer | exactly at the time it was scheduled for |
| `view(agent, t)` | per view | a small JSON object (≤ 64 KB): what this agent may see. Never another agent's private state |
| `scores()` | often | `{agent: whole number of units}` |
| `settle(t)`, `close(t)` | at the close | settle time-dependent scores; last settlement |
| `final()` | at the end | world figures for the report (≤ 64 KB) |
| `stub_move(agent, view, policy)` | per view, scripted runs | the action body a scripted agent plays, or `None` to wait |
| `state()` | after the open, every `state_every` moves, at the close, when the run records world state | the whole state for the record and the viewer (a JSON object), or `None` (the default: no state record) |
| `diff()` | after every accepted action, when the run records world state | the change that action made, a JSON merge patch; `None` or `{}` for none |

The engine merges your `view` with its own part (`you, state, cursor, secondsLeft, actionsLeft, score, rank, of,
team, messages...`). You cannot overwrite an engine key; pick your own names.

## Effects

`self.eng` does not change the game; it **records effects**, which the host returns with the answer and the engine
applies in order:

| Call | Effect | Notes |
|---|---|---|
| `eng.post(actor, type, summary, data=None, wake=())` | a `task.post` event, data `{type, move: summary, **data}` | what the live feed shows |
| `eng.emit(actor, kind, data, wake=())` | any event; `kind` starts with `task.` | data ≤ 8 KB |
| `eng.at(game_ms, kind, payload=None)` | a timer; `on_timer` gets it | kind must not start with `_` (the engine's); payload ≤ 4 KB; the SDK and Rust host accept `0 ≤ game_ms ≤ duration + 60 s` and refuse the effect otherwise, so a world whose timers can land past the close drops them at the call site (they would never fire anyway; the lab worlds do this) |
| `eng.score_events(who=None)` | `score` events for `who`, or every agent whose score changed | |
| `eng.frame(frame, actor="arena")` | a picture for the page | build it with `grid`, `table`, `text`, `image`; ≤ 32 KB, checked by the engine |

`wake` is a list of `(who, topic)` pairs (`who`: an agent, `"*"` or a team; topic one of `open, closed, messages, mine,
board, market, sites, occupancy, team`). An agent blocked in `swarm wait <topics>` returns when one of its topics is
woken, so wake what changed for whom: a trade wakes `("*", "market")` and both parties' `mine`.

`view`, `scores`, `final` and `stub_move` are reads: an effect from one of them fails the call. The SDK checks sizes,
kinds and wake targets when you record the effect, so a mistake fails at the line that made it.

## Determinism

Replay feeds the logged inputs to a fresh world and must get every event byte for byte. So:

- **No clock, no I/O, no `random`, no `hash()`-ordered iteration.** Time is the `t` you are given (game ms).
- **Randomness only from `self.eng.rng(*name)`**: `det.Rng(seed, world name, *name)`, a sha256 counter stream that is
  the same on every platform and Python version (and the same as the lab's, so a seed reproduces a lab game). Draw the
  whole schedule in `setup()` where you can; name streams by purpose (`rng("setup")`, `rng("round", r)`).
- **Whole numbers for scores and anything that accumulates.** Convert float parameters once (`commons` keeps the
  factor in thousandths) and use integer arithmetic after.
- **Break ties without arrival time** when being first should not pay: `order_key(seed, "order", id)`.
- Iterate in a fixed order (`self.eng.agents` is in config order; dicts keep insertion order).

## Scripted policies: `stub_move`

With `stubMoves: true` in the config, the engine asks `stub_move(agent, view, policy)` for every view of an open game
and puts the answer in the view as `stubMove`; the `scripted` client plays it. That is how a whole swarm runs with no
model. `policy` comes from the spec (`agents.policy`, per-agent `overrides`). Rules:

- It reads only. Draw randomness from `self.stub_rng(agent, view)` (`Rng(seed, "stub", agent, cursor)`), never from the
  world's own streams, so playing scripted agents does not change what the world draws.
- It sees exactly the agent's view, nothing private to anyone else: a policy is a strategy an agent could play.
- Return `None` to wait (nothing worth doing now). Every move spends an action, so do not re-send a move that would
  change nothing.
- Unknown policies fall back to the world's default one.

## State record: `state` and `diff`

A world may keep a state record so a person sees the game at any move (the board, the job list) without replaying it.
When the run records world state ([`world.state`](../../docs/reference/spec.md#worldstate)), the world server asks
`state()` after the open, every `state_every` accepted actions and at the close, and `diff()` after every other
accepted action, and writes `world/state.jsonl` ([the run record](../../docs/reference/run-record.md#the-world-state-record)).
The provider serves the state at any move as `GET /v1/runs/{rid}/state?at={n}`, rebuilt from the snapshot before it
and the diffs after it.

- `state()` returns a JSON object of at most `world.state_max_bytes` (256 KiB at most); a larger one is recorded as
  skipped. It reads only and changes nothing: the replay asks again at the same moves and compares digests
  (`openswarm.world.state_digest`), so a `state()` that differs between the live run and its replay fails the replay.
- `diff()` returns a JSON merge patch (RFC 7396; `openswarm.world.merge_patch` applies one): an object whose keys set
  values and whose `None` values remove keys. Arrays are replaced whole, so key the state by stable names (rows by index
  as text, cells by `"x,y"`) and a move's diff stays small. At most 64 KiB; a larger one, an exception or anything but
  an object is recorded as skipped, and the action stands.
- Timers that change the state either fold their change into the next diff or the world leaves `diff()` out, and then
  only snapshots are kept.

Pixels (`src/worlds/pixels/world/task.py`) keeps each board as rows keyed by index; a paint's diff is the one row and
the painter's count. The tic-tac-toe test world (`src/rust/tests/fixtures/world-state/tictactoe.py`) is the smallest
example.

## Worked example: `commons`

`py/openswarm/src/openswarm/worlds/commons.py` is a public-goods game in about 200 lines.

**Parameters and defaults.** Messages are on (topology `all` plus a public channel), so agents can negotiate:

```python
class Commons(World):
    name = "commons"
    unit = "tokens"
    scale = 100                      # scores are hundredths of a token
    defaults = {"endowment": 10, "factor": 1.6, "roundS": 15}
    budget = {"actions": 60, "perSecond": 0.5, "burst": 3}
    channels = {"topology": "all", "public": True}
```

**Read parameters in `__init__`**, because `rules()` is asked at `hello`, before `setup`. The float factor becomes a
whole number of thousandths once, so every payoff after is integer arithmetic:

```python
    def __init__(self, eng):
        super().__init__(eng)
        self.endowment = int(self.p["endowment"])
        self.factor_milli = int(round(float(self.p["factor"]) * 1000))
        self.round_ms = int(float(self.p["roundS"]) * 1000)
        self.rounds = max(1, -(-eng.duration_ms // self.round_ms))   # the last round ends at the close
```

**Schedule in `on_open`**: one timer per round end; the close settles the last round.

```python
    def on_open(self, t):
        for r in range(1, self.rounds):
            self.eng.at(r * self.round_ms, "round", r)
```

**Act** checks its own fields and answers `(ok, result)` or `(False, reason)`; a refusal costs the agent nothing.
Contributions stay hidden until the round ends, so the post says only that someone contributed:

```python
    def act(self, t, agent, action, body):
        amount = body.get("amount")
        if isinstance(amount, bool) or not isinstance(amount, int) or not 0 <= amount <= self.endowment:
            return False, f'"amount" must be a whole number from 0 to {self.endowment}'
        if agent in self.given:
            return False, f"you already contributed {self.given[agent]} this round; ..."
        self.given[agent] = amount
        self.eng.post(agent, "contribute", "contributes this round", {"round": self.round}, wake=[("*", "board")])
        return True, {"round": self.round, "amount": amount, "kept": self.endowment - amount}
```

**Settle a round** on its timer: the pot times the factor, split equally, rounded down to the hundredth; then a post
with everything everyone gave (wakes `board` and `mine` for all) and score events:

```python
    def share_units(self, pot):
        return pot * self.scale * self.factor_milli // (1000 * len(self.eng.agents))
```

By hand, 4 agents, endowment 10, factor 1.6: contributions 10, 10, 0, 5 make a pot of 25; ×1.6 = 40; 10 each.
Payoffs are kept + share: 10, 10, 20, 15 tokens (1000, 1000, 2000, 1500 units). The free rider earns most this round;
if everyone gave everything, everyone would get 16. That tension is the game.

**The view** is everything an agent needs to play from the rules alone: round, rounds, seconds left in the round,
endowment, factor, its own contribution this round, how many have contributed, last round in full, its total.

**Policies**: `cooperate` (give everything), `defect` (give nothing), `tit_for_tat` (give everything first, then what
the others gave on average last round), `random` (a uniform amount from `stub_rng`).

## Testing a world

Unit-test worlds without the Rust binary. `FakeEngine` plays a world in-process through the same `Host` the world
program runs (so effects are recorded and checked as in production), with budgets, rates and messages left out:

```python
from openswarm.testing import FakeEngine
from openswarm.worlds import Commons

eng = FakeEngine(Commons, {"agents": 4, "seed": 1, "durationS": 45})
eng.open()
eng.act(1000, "agent-1", {"a": "contribute", "amount": 10})
eng.advance(15000)                     # fires the round-1 timer
assert eng.scores() == {"agent-1": 400, "agent-2": 1400, "agent-3": 1400, "agent-4": 1400}  # share 10 * 1.6 / 4 = 4
eng.events                             # every event, engine-shaped ({n, seq, t, actor, kind, data})
eng.view("agent-1")                    # engine part + world part (+ stubMove)
eng.world                              # the world object, to read its state

FakeEngine(Commons, {"agents": 8, "seed": 3, "durationS": 120}).play({"agent-1": "defect"})   # a scripted game
```

To test the real stdio path, wrap a world program in `Program` and hand it to `FakeEngine`; `Program.transcript` keeps
every request and answer line, so two runs can be compared byte for byte:

```python
from openswarm.testing import FakeEngine, Program

with Program("path/to/my_world.py:Mine") as prog:
    FakeEngine(prog, {"agents": 8, "seed": 7}).play("greedy")
```

Against the real engine (budgets, rates, the stub moves), with the Rust binary:

```sh
openswarm play market --agents 8 --seconds 60 --policy greedy
openswarm play path/to/my_world.py:Mine --agents 4 --host-dev   # your own file: imported into a host subprocess
```

plays the world program in-process with native scripted agents on a simulated clock (no edge, no sandboxes) and
prints the standings, the actions accepted and refused, and the close reason (docs/RUNNING.md).

`py/openswarm/tests/` has the patterns: rules/actions/view shapes, payoffs by hand, a scripted 8-agent market over
stdio run twice, host robustness, and a parity test of the `market` port against the lab's engine.

## The built-in worlds

| World | Game | Policies |
|---|---|---|
| `market` | the lab's continuous double auction with private values, ported faithfully (same rules, params, events, scoring) | `greedy` (the lab's `taker`), `random` (the lab's `zi`), `hostile` (invalid and oversized actions the engine must refuse) |
| `commons` | a repeated public-goods game (above) | `cooperate`, `defect`, `tit_for_tat`, `random` |
| `echo` | `{"a":"ping","x":N}` echoes N and scores 1; one `task.ping` event per ping, woken on `(agent, mine)`; mirrors the engine's native `EchoWorld` for benchmarks | any (always pings `x` = the view's cursor) |
