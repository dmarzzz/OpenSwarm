# allocator: does a central allocator of compute beat an even split

## What the game is

Workers write Python for hidden list functions from three examples; each probe or submit costs one credit. The
credit pool is released in four tranches and an allocator splits each one: `equal`, `cut` (successive halving),
`proportional`, or `agent` (an extra agent decides from every worker's dev score). The swarm's output is, per
function, the best-on-dev submission, scored on held-out tests; the swarm score is that score in percent, and the
lab also counts the functions solved.

## Where it came from

The lab family is `allocator` (the lab's `compute-allocation`). `world/task.py` is the lab's
`compute-allocation-large` and `compute-allocation-calibrate` bundles (the same `task.py`; the manifests differ):

| Lab bundle | Experiments | Lab commit (harnessSha) | Source checked |
| --- | --- | --- | --- |
| `2a8d58d4e407fc92cb492aa3be26783acd6d3592039cff6dc2db9527f1a2f7a0` | allocator-large-1 (6 arms, 100 to 101 agents, 200 functions) | `47aa7c63631c2c4f76a3c3c0d012f689be7f32ec` | `<lab bundles>/compute-allocation-v2/bundle`, same digest |
| `9eed7e19f8758362690159c237f2aba36575675381e3623c95418738d481e7b9` | allocator-calibrate-1 (10 agents) | `5b4d673d494cd09c72a004dacc3356a29f08cfbb` | `…/compute-allocation-v2/calibrate-bundle`, same digest |
| `4c518e03…` | allocator-smoke-1 | not recorded | `…/compute-allocation-v1/smoke-bundle`: an earlier `task.py` (five tranches); not ported |
| `15ed7823…`, `fe2eaadc…`, `b1ac680d…` | allocator-vs-none-v1..v3 (failed or stopped) | not recorded | not found locally (`compute-allocation-v1/bundle` packs to `f05fa6a2…`); superseded by large-1 |

The OpenSwarm bundle: `catalog.toml` pins `world/` at
`29c80001ec8d7de02fe617ba9f52d0a9d4a430f6327f38aeaa2f753057894f39`; the SDK parity test (`test_lab_worlds.py`)
pins the same directory packed as `compute-allocation` at
`5c5a92f993b71dde9fa4106a13ed3a1ff886511fa01e88a2242e0f72ec78e96b`.

## What was ported and what differs

| Aspect | Lab | Here |
| --- | --- | --- |
| import | `import labtask` | `from openswarm import world as labtask` |
| base class | `labtask.Task` | `labtask.World` |
| scripted move | `stub_move(self, agent, view)` | gains `policy='greedy'` |
| `rules()` and `actions()` | asked after `setup()` | asked at `hello`, before `setup()`; the appended `_after_setup` block answers from a scratch copy that has run `setup()` |
| `task.checkpoint` event actor | `scorer` | `arena`: the Rust world transport fails a world whose event names any actor but `arena` or an agent (`openswarm world test` showed it); the checkpoint data is identical |
| game constants | fixed in the source | lifted into knobs whose defaults are the lab's values (Knobs below) |

Scores, figures and every other event are unchanged; the calibrate run still replays exactly.

## Knobs

`openswarm params allocator` prints every knob. The lab's arms set these (`world.params` in `specs/`):

| Knob | Lab value | Set by |
| --- | --- | --- |
| `problemSeed` | 11 | every arm |
| `units` | 200 | every arm |
| `creditsPerWorker` | 30 (large-1), 20 (calibrate-1) | every arm |
| `decideS` | 60 | every arm |
| `allocator` | `"equal"` (no-allocator, calibrate), `"cut"` (halving), `"agent"` (central-allocator) | every arm |
| `cutAt` | `[0.2, 0.333, 0.5]` | halving-a, halving-b |

The lab's `keep` (0.5), `rank` (`dev`), `floor` (0.25) and `maxCodeChars` (1500) stay at their defaults. The
engine knobs the arms set: `world.duration_s` 600 (calibrate: 240); `world.budget` 5,000 actions at 1 per second,
burst 3; `world.channels.topology` `none`; 100 agents (central-allocator: 101, the extra one decides; calibrate:
10), client `nanocodex`, model `gpt-6-luna`; `world.seed` `allocator-large-1-<arm>` or
`allocator-calibrate-1-calibrate`.

Knobs lifted from constants here (the lab's value is the default):

| Knob | Default | What it varies |
| --- | --- | --- |
| `contentSeed` | `problemSeed` | the functions (the shared name for the content seed) |
| `depthMix` | 3x2, 6x3, 6x4, 5x5 | steps per function, cycled over the functions: the difficulty |
| `examples`, `devChecks`, `testChecks` | 3, 10, 20 | what workers see, the allocator's signal, and the held-out grade |
| `tranches` | `[0, 0.2, 1/3, 0.5]` | when credits arrive (fractions of the game) |
| `checkpoints` | 0.1 .. 0.9 | when the curves are observed |
| `probeCost`, `submitCost` | 1, 1 | the price of exploring against committing |
| `wakeSpreadS` | 15 | how long after a tranche the funded workers are woken |

Not knobs today, since they need new game logic: the allocator seeing anything other than dev scores (visible-only
or test peeks), team-level allocation, and workers sharing code.

## Experiments and arms

From `catalog.toml` (no seed override: each spec keeps its run's seed). The lab result is the spec header's.

| Experiment | Arm | Spec | Seed | Lab result (swarm score, percent; functions solved) |
| --- | --- | --- | --- | --- |
| allocator-large-1 | no-allocator-a | `specs/large-no-allocator-a.toml` | the spec's | 29.9; 12 |
| allocator-large-1 | no-allocator-b | `specs/large-no-allocator-b.toml` | the spec's | 29.1; 11 |
| allocator-large-1 | halving-a | `specs/large-halving-a.toml` | the spec's | 23.8; 9 |
| allocator-large-1 | halving-b | `specs/large-halving-b.toml` | the spec's | 23.675; 9 |
| allocator-large-1 | central-allocator-a | `specs/large-central-allocator-a.toml` | the spec's | 17.125; 7.5 |
| allocator-large-1 | central-allocator-b | `specs/large-central-allocator-b.toml` | the spec's | 20.7; 9.5 |
| allocator-calibrate-1 | calibrate | `specs/calibrate.toml` | the spec's | 5.225; 3 |

## Lab results

Swarm score, percent of 200 functions on held-out tests:

- allocator-large-1: no allocator 29.9 / 29.1, halving 23.8 / 23.7, central allocator agent 17.1 / 20.7 (a and b
  are two runs of the same arm with their own seeds).
- allocator-calibrate-1 (10 workers, 20 credits): 5.2. Calibration solved 5 % of 200 functions, so large-1 mostly
  measured noise; `specs/followup-calibrate-shallow.toml` reruns calibration on 2- and 3-step functions.
- allocator-smoke-1 (the v1 bundle, not ported): 97.5 in both arms.

Parity: `tests/lab_runs/allocator-calibrate-1` replays through this world to the lab's exact final, on CPython 3.12.

## Run it

> [!WARNING]
> This world runs agents' code: `act` compiles and runs submitted Python in a forked child with restricted
> builtins, a `sys.settrace` step meter and `resource` limits, which is acceptable only inside a world guest (no
> network, confined uid, cgroup). Never run it with model agents as a host-process world (`sandbox.kind =
> "process"` or `"apple"`, which run the world program on the host); `openswarm world test` and `openswarm play`
> with scripted agents (which submit `sorted(xs)`) are fine.

The step meter counts Python line events, so a submission near the limit can grade differently on another CPython
minor version.

```sh
openswarm new allocate --from-lab allocator-calibrate-1
cd allocate
openswarm play
openswarm run --on do
```

`openswarm new NAME --from-lab allocator-large-1 --arm halving-a` picks one of the six large arms.
`openswarm new NAME --from allocator` starts from `specs/calibrate.toml` with every knob at the lab's value.

## Files

- `world/task.py`: the lab's `compute-allocation` bundle with the deviations above; `world/manifest.json`: the
  typed manifest (api 2) with the 20 knobs and the constraints the planner checks (`tranches`, `checkpoints` and
  `cutAt` increasing, `tranches` starting at 0, and `allocator = "agent"` needing at least 2 agents).
- `specs/`: `large-{no-allocator,halving,central-allocator}-{a,b}.toml` and `calibrate.toml`, each copied from its
  run's `arena-config.json`; the follow-up `followup-calibrate-shallow.toml` (`depthMix = [2, 3]` on calibrate, made
  with `openswarm sweep`). Every spec keeps the lab's model with `gateway.mode = "mock"`.
