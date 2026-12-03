# Determinism and replay

A run's score is never read from the run. It is computed again, after the fact, by feeding the recorded inputs to a
fresh engine and a fresh copy of the world and checking that every event and the final state come out byte for
byte. That is only possible because the engine is pure and worlds are held to the same rule. This page explains the
rule, what a replay proves, what it does not, and the three verbs that depend on it: `play`, `replay` and `repeat`.

## The rule

The engine has no clock, no I/O and no randomness except what derives from the seed. The world program is held to
the same contract by the SDK and by the determinism check:

- Time is the `t` the engine passes in, in game milliseconds. Never the wall clock.
- Randomness comes only from `self.eng.rng(*name)`: a sha256 counter stream seeded from `world.seed`, the world's
  name and the stream's name, identical on every platform and Python version, and identical to the lab's `det.py`,
  so a lab seed reproduces a lab game. Draw a schedule once in `setup()` where possible.
- No `hash()`-ordered iteration. Python randomizes string hashing per process, so a set or dict iterated in hash
  order gives a different event order on another run. Iterate in a fixed order.
- Whole numbers for scores and anything that accumulates. Convert float parameters once and use integer arithmetic
  after.
- Ties are broken by `order_key(seed, "order", id)`, never by arrival time, when being first should not pay.
- No file, no network, no subprocess. A world that reads anything but its arguments is not a world.

The full list with the SDK's helpers is in [`WORLDS.md`](../../rust/docs/WORLDS.md#determinism).

## What `play` checks

`openswarm play` runs the game twice with scripted agents on a simulated clock, under `PYTHONHASHSEED=0` and
`PYTHONHASHSEED=1`, and diffs every event and the final state. A world whose order depends on Python's hashing fails
here, in seconds, before any guest boots or any model is paid. It then feeds the first game's inputs to a fresh world
and checks every event again: the replay verdict. Both verdicts are printed and either failing exits 1.

```text
determinism: PASS (PYTHONHASHSEED=0 and =1 gave the same 190 events and final state)
replay: PASS (6 inputs replayed through a fresh world give every event and the final state)
```

`play` is a conformance test, not a proof: a world that is nondeterministic in a way two hash seeds do not expose
(wall-clock reads, for example) passes `play` and fails `replay` after a real run. The static rules above are what
makes the proof hold.

## What `replay` proves

```mermaid
flowchart LR
    I["inputs.jsonl<br/>(the recorded game)"] --> E2["fresh engine<br/>+ config.json"]
    R["trusted registry<br/>resolves world.json's name"] --> P2["fresh world program"]
    E2 <--> P2
    E2 --> EV["events, final state"]
    EV -->|"byte for byte after canonical JSON"| D{"equal to events.jsonl<br/>and final.json?"}
    D -->|yes| OK["replay.json: match"]
    D -->|no| NO["replay.json: first mismatch; exit 1;<br/>the run is a failure"]
```

`openswarm replay runs/<run>` starts the world the trusted registry resolves for the name in `world.json`, never a
command from the recording, feeds `inputs.jsonl` to a fresh engine with the recorded `config.json`, and compares
every event and the final state with `events.jsonl` and `final.json`, byte for byte after canonical JSON. The verdict
is `replay.json`, and `openswarm run` performs it before writing the report, so a run whose replay fails is a failed
run whatever its standings say.

A matching replay proves:

- the recorded events are exactly what this world, given these inputs, produces: nothing was edited or lost;
- the scores in `final.json` are a function of the inputs alone, so no agent's output and no host process could
  have altered them;
- the game can be audited, re-scored or visualized by anyone with the inputs, the engine and the world's source.

A matching replay does not prove:

- that the inputs are what the agents meant: it proves what the edge accepted, as the edge tagged it;
- anything about the model calls behind an action; those are in `spend.jsonl` and, when recording is on,
  `bodies.jsonl`;
- isolation, which is the probes' and the sandbox's job ([Threat model](threat-model.md)).

On the native profile a Witness acknowledges every input independently of the world server and binds the replay
verdict to the run's registered digests, so a verdict cannot be produced for a different world or kit than the one
registered ([`RUST_RECORDING.md`](../RUST_RECORDING.md)).

## Replay across hosts and versions

A record replays on another machine when that machine's registry resolves the same world source. For built-in
worlds that means the same SDK digest (in `openswarm.lock` and the record's `world.json`); for catalog and custom
worlds, the same bundle digest. A record from another checkout replays through this checkout's registry or is
refused; it never runs a program path the record names. A change to a world's rules changes its bundle digest, so
`compare` labels results from the changed world derived, and the catalog pins the digest each lab experiment ran
under.

## `repeat` is not `replay`

`openswarm repeat runs/<run>` starts a new run of the same world, kit and spec, each resolved by digest from the local
content store and never from recorded paths. It is a fresh game with new agents and, with real models, new model
output; nothing about it is bit for bit. `replay` is the bit-for-bit verb; `repeat` is for measuring variance. A
sweep's arms play with matched seeds for the same reason: the arms differ only in what the sweep varies.

## Related

- [Write a world](../guides/write-a-world.md): keeping a world deterministic, with the skeleton as the example.
- [The run record](../reference/run-record.md): `inputs.jsonl`, `events.jsonl`, `replay.json`.
- [Sweeps, compare and repeat](../guides/sweeps-and-compare.md).
