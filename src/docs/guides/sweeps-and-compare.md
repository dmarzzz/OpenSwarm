# Sweeps, compare and repeat

An experiment is rarely one run. `openswarm sweep` turns one spec into its arms, validates every arm before anything is
written or paid for, and runs them with matched seeds; `openswarm compare` puts the records side by side with honest
labels; `openswarm repeat` runs the same thing again to see the variance. This page shows the three together on a
project from the catalog. The verbs' flags are in the [CLI reference](../reference/cli.md); the `[[sweep]]` table
format is in [the spec reference](../reference/spec.md#sweep).

## Prerequisites

- A project ([Quickstart](../getting-started/quickstart.md) steps 1 to 5).
- For `--on`: a target and a key ([Run on a cloud host](../getting-started/run-on-a-cloud-host.md)).

## 1. Declare the arms

Either in the spec:

```toml
[[sweep]]
world.params.inventedPenalty = [1, 4]
agents.count = [25, 50]
```

or on the command line with `--vary KEY=JSON_LIST`, which replaces the spec's tables. Each table is a grid; the arms
are the union of the grids' products, so the table above is four arms. `--set KEY=JSON` applies a value to every arm.
Seeds are matched by default: every arm plays the base spec's `world.seed`, so the arms differ only in what the sweep
varies. `--seeds '["map-1", "map-2"]'` repeats every arm once per seed, the same seeds for every arm; a sweep that
varies `world.seed` itself cannot also pass `--seeds`.

A spec with `[[sweep]]` tables is still a valid spec for `check` and `plan`, which read it as its base arm. `run`
refuses it, so a sweep is never silently run as one arm.

## 2. See the arms

```sh
openswarm sweep --plan
```

Every arm goes through the same resolver as `check`: knob types and ranges, `world.teams` against `agents.count`, the
world's constraints and the bundle's limits. One invalid arm refuses the whole sweep and names every invalid arm
before any file is written or any host is leased; the fix line points at `openswarm params` for the ranges. The
mapnet arms above with `teams = "5x10"` are an example: 25 agents do not fit five teams of ten, and the plan says so.

## 3. Play the arms

```sh
openswarm sweep --play --vary 'world.params.inventedPenalty=[1, 4]'
```

`--play` plays every arm with scripted agents, no sandbox and no provider, and writes one record per arm under
`runs/sweeps/<sweep>/` with `sweep.json` listing every arm's outcome, failures included. A world of your own that is
not in the catalog plays in a Docker container here, as in `play` (`--host-dev`: a host subprocess). `--out DIR` writes only the arm specs, for running them
somewhere else.

## 4. Run the arms

```sh
openswarm sweep --on do --vary 'world.params.inventedPenalty=[1, 4]'
```

Every arm goes through `run --on TARGET` one after another on one lease: the host is leased once, the kit is built or
fetched once, and each arm's record is exported to `runs/sweeps/<sweep>/<arm>/export`. `--ttl` sets the lease's time
to live for the whole sweep. Ctrl-C ends the current arm's run with the usual cleanup and stops the sweep; the arms
already run keep their records.

## 5. Compare

```sh
openswarm compare runs/sweeps/<sweep> --lab
openswarm compare runs/a runs/b --json
```

`compare` takes run directories, play records, sweep directories or a directory of runs, and prints them side by
side: outcome, scores, actions, refusals, latency and raw token usage. Two labels per record say what it is:

- **lab-equivalent** or **derived**: lab-equivalent only when the world bundle's digest equals the catalog's pin and
  every knob equals the lab's declaration; anything else is derived. Computed from the record's verified bytes,
  never from the lock.
- **mock**, **real** or **scripted**: what answered the agents' model calls.

`--lab` adds the lab's own measures for each record's experiment, read from the catalog fixture, so a derived arm sits
beside the number the lab published. Every file of an export is checked against its manifest before `compare` reads
it.

## 6. Repeat

```sh
openswarm repeat runs/<run> --plan
openswarm repeat runs/<run>
```

`repeat` starts a new run of the same world, kit and spec, each resolved by digest from the local content store
(`~/.cache/openswarm/cas/`), never from a path the record names. It is a new game, with new agents and new model
output; it is not bit for bit, and its output says so. `replay` is the bit-for-bit verb
([Determinism and replay](../concepts/determinism-and-replay.md)). Repeating a play record of a world file of your
own runs it in a Docker container, as `play` does; `--key-file` names the provider key for a repeat of a real run.

## What a sweep does not do

- Run arms in parallel. Arms run one after another, on one lease, because a native host takes one registration at a
  time today.
- Pick seeds for you. Matched seeds are the default so that the arms are comparable; variance across seeds is
  `--seeds`, stated explicitly.
- Compute a price. Raw tokens per arm are in each record; the bill is the provider's.

## Next steps

- [The run record](../reference/run-record.md#play-records-and-sweeps): what a sweep writes.
- [Rerun a lab experiment](rerun-a-lab-experiment.md): where the lab's measures come from.
