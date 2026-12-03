# Rerun a lab experiment

The catalog under `src/worlds/` holds the experiments that ran in the lab, ported as OpenSwarm worlds
with one spec per arm and the lab's own measures beside them. Rerunning one is the fastest way to a result that
means something: the world, every knob, the agents and the model are exactly what the lab declared, so a difference
in the outcome is a difference in the run, not in the setup. This page goes from an experiment id to a run compared
against the lab's result, and explains what "lab-equivalent" means and when a rerun stops being one. The catalog
itself, family by family, is [`CATALOG.md`](../../worlds/CATALOG.md).

## Prerequisites

- A build of `openswarm` on `PATH` and Python 3.11 or newer ([Install](../getting-started/install.md)).
- For the run step: a provider key and a target ([Run on a cloud host](../getting-started/run-on-a-cloud-host.md)).

## 1. Find the experiment

`src/worlds/catalog.toml` lists every lab experiment the catalog can rerun, grouped by family, with its arms and the
spec for each. Families with ported worlds are `mapnet`, `allocator`, `spinup` and `pixels`; `recall` and `market`
are built-in worlds with catalog specs. Each family's `README.md` records where the port came from, what it
deviates in, and the lab's results.

```sh
grep -n 'experiments = ' src/worlds/catalog.toml
```

An id with a recorded lab run is the one to start from, because `compare --lab` then has the lab's numbers to show.
`mapnet-topo-stack-m1` is one: fifty agents in five teams, 420 seconds, combined score 89.63 in the lab. The header
comment of each spec under `src/worlds/<family>/specs/` names its experiment, arm, lab bundle digest and lab result.

## 2. Make the project

```sh
openswarm new stack --from-lab mapnet-topo-stack-m1
cd stack
```

For an experiment with several arms, `--arm NAME` picks one; the default is the first the lab declared.
`openswarm.toml` now holds the lab's world, knobs, agents, teams and model, with `gateway.mode = "openai"`;
`openswarm.lock` pins the world's bundle digest and records the lineage: experiment, arm, family, catalog spec and
the lab's own bundle digest.

## 3. Decide what stays the lab's

Three things can move, and each moves the result's label:

| Change | Rebuilds | `compare` labels the result |
|---|---|---|
| nothing | nothing | lab-equivalent, when the bundle digest equals the catalog pin and every knob equals the lab's declaration |
| a knob in `world.params`, the agent count, the model, the seed | nothing | derived |
| the world's rules (`new --from mapnet --code`, then `build`) | a bundle of a few kilobytes | derived, with the base world's lineage |

`openswarm params` shows the lab column beside the current one, with a `*` on every knob the spec sets. The label
is computed from the record's verified bytes at `compare` time, never from the lock's claim, so editing the lock
changes nothing.

Two settings that are not the lab's but are how the catalog runs today: `sandbox.start_parallel = 8` (eight
concurrent cold starts, the kit helper's bound) and `sandbox.kind = "firecracker"` with 1 vCPU and 1 GiB per agent. A
lab model id such as `gpt-6-luna` is what the pinned Nanocodex accepts ([Agent clients](../reference/clients.md)).

## 4. Check and play

```sh
openswarm check
openswarm play
```

`check` resolves every knob, the teams against the agent count and the world's constraints. `play` runs the game
with scripted agents, twice under different hash seeds, and replays it: a few seconds, no cost. The scripted scores
are not comparable to the lab's; the determinism and replay verdicts are the point.

## 5. Run on real agents

```sh
openswarm key set openai < ~/openai.key
openswarm run --on do --plan
openswarm run --on do
```

A lab rerun with the lab's agent count is a real run: fifty Nanocodex guests making real model calls for the
world's duration. The gateway records every call's raw tokens and never computes a price; the plan shows the host
the cohort needs before anything is created. `gateway.mode = "mock"` runs the same path with no provider, which is
the right first run for a new family.

## 6. Compare

```sh
openswarm compare runs/ --lab
```

The run beside the lab's measures: outcome, scores, actions, refusals, latency and raw token usage; the run labelled
lab-equivalent or derived and mock, real or scripted; the lab side read from the catalog's fixture for that
experiment (cached under `~/.cache/openswarm/cas/lab/`). A lab-equivalent run that differs from the lab's number is
the interesting case, and the record holds everything needed to say why.

## When the lab's bundle is not the catalog's

Some lab experiments ran a task bundle that the catalog ports with a deviation (the family README says which). The
catalog pins its own bundle digest; the lock records both it and the lab's. `compare` labels a run lab-equivalent
against the catalog's pin, so a rerun of such an experiment is lab-equivalent to the port, and the README's
deviation list is the difference from the original. Experiments the catalog cannot rerun, and why, are listed in
`catalog.toml` and `CATALOG.md` (bundles the port could not read, or tasks that are not portable).

## Next steps

- Vary the knob you care about across arms with matched seeds ([Sweeps, compare and repeat](sweeps-and-compare.md)).
- Change the rules instead of a knob ([Write a world](write-a-world.md), the code-mod path).
- The family pages: [`mapnet`](../../worlds/mapnet/README.md), [`allocator`](../../worlds/allocator/README.md).
