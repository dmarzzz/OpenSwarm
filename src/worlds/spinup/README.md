# spinup: how fast an agent harness starts and makes its first calls

## What the game is

Each agent answers its own token (one look at its view) and the sha256 prefix of its own phrase (one shell
command). The arms differ only in the agent harness the guest runs, nanocodex or oh-my-pi (omp), timed by the lab's
guest meter. The score is the share of tasks solved, in percent; the lab's measure of interest is the solve time
and the time to the first model request.

## Where it came from

The lab family is `spinup` (the lab's `harness-spinup`). `world/task.py` is the lab's bundle:

| Lab bundle | Experiments | Lab commit (harnessSha) | Source checked |
| --- | --- | --- | --- |
| `c58d3f758de48b253b50bed57f95ca795ce4445a14ac1845977e4e222d520124` | spinup-harness-solo (4 agents); spinup-harness-b1..b6 (50 agents; b2 and b4 failed); spinup-bundle-v2 (declared only) | solo `47df8cb27ed167b90903df4ffe5e025dce0cc954`; b1 `1e4e3c5c33eeab74f242c215880acfc900375284` | `<lab bundles>/harness-spinup/bundle`, same digest |

The OpenSwarm bundle: `catalog.toml` pins `world/` at
`921138c3cfff835a523224837af717577ec1708710a58af7cf95f0f746840301`; the SDK parity test (`test_lab_worlds.py`)
pins the same directory at `3e5570debabcae84c45c6c564ae28b66f32a8302f1f5ba362c27c319f82dd2a8`.

## What was ported and what differs

| Aspect | Lab | Here |
| --- | --- | --- |
| import | `import labtask` | `from openswarm import world as labtask` |
| base class | `labtask.Task` | `labtask.World` |
| scripted move | `stub_move(self, agent, view)` | gains `policy='greedy'` |
| `rules()` | needs no setup | the same: no `_after_setup` block |
| game constants | fixed in the source | lifted into knobs whose defaults are the lab's values (Knobs below) |
| the measures | the lab guest meter's `vm.ready` and `client.timing` events (boot, first output, first model request) | not world events; OpenSwarm does not record them |
| the omp harness | client omp | client `pi`, the nearest OpenSwarm client; omp itself needs client `command` with its argv in the guest image |

Both solo runs still replay exactly. The world is the trivial part of this experiment: its question is about
harness start-up, so the two gaps above are the port's limits, not the world's.

## Knobs

`openswarm params spinup` prints every knob. The lab's arms set no world knob; they differ in the engine's
`agents.client` (`nanocodex` or `pi`) and `agents.count` (4 in solo, 50 in b1..b6), with `world.duration_s` 150,
`world.budget` 10 actions at 1 per second, burst 3, `world.channels.topology` `none`, `sandbox.memory_mib` 2048,
model `gpt-6-luna`, and `world.seed` `spinup-harness-<experiment>-<arm>`.

Knobs lifted from constants here (the lab's value is the default):

| Knob | Default | What it varies |
| --- | --- | --- |
| `contentSeed` | the game seed | tokens and phrases |
| `tasks` | `["token", "sha"]` | `["token"]` times start-up and the first look, without a shell call |
| `phraseWords` | 4 | the phrase to hash |

## Experiments and arms

From `catalog.toml` (no seed override). The lab result is the spec header's, from the run the spec was copied
from.

| Experiments | Arm | Spec | Seed | Lab result (tasks solved, percent; solve time p50, s) |
| --- | --- | --- | --- | --- |
| spinup-harness-solo | nanocodex | `specs/solo-nanocodex.toml` | the spec's | 100; 6.025 |
| spinup-harness-solo | omp | `specs/solo-omp.toml` | the spec's | 100; 11.134 |
| spinup-harness-b1, spinup-harness-b2, spinup-harness-b3, spinup-harness-b4, spinup-harness-b5, spinup-harness-b6 | nanocodex | `specs/box-nanocodex.toml` | the spec's | spinup-harness-b1: 100; 10.368 |
| the same | omp | `specs/box-omp.toml` | the spec's | spinup-harness-b1: 100; 46.076 |

## Lab results

Both tasks were solved by 100 % of agents in every arm. Solve time p50: nanocodex 10.3 to 10.8 s against omp 44.2
to 49.1 s at 50 agents (spinup-harness-b1..b6); 6.0 s against 11.1 s at 4 agents (spinup-harness-solo). First model
request p50 (spinup-harness-b1): nanocodex 0.45 s, omp 36.9 s.

Parity: `tests/lab_runs/spinup-solo-nanocodex` and `tests/lab_runs/spinup-solo-omp` replay through this world to
the lab's exact finals.

## Run it

```sh
openswarm new spin --from-lab spinup-harness-solo
cd spin
openswarm play
openswarm run --on do
```

`--arm omp` picks the omp arm (client `pi`). `openswarm new NAME --from spinup` starts from
`specs/solo-nanocodex.toml` with every knob at the lab's value.

## Files

- `world/task.py`: the lab's `harness-spinup` bundle with the deviations above; `world/manifest.json`: the typed
  manifest (api 2) with the 3 knobs and no constraints.
- `specs/`: `solo-{nanocodex,omp}.toml` and `box-{nanocodex,omp}.toml`, each copied from its run's
  `arena-config.json`; the follow-up `followup-box-token-only.toml` (`tasks = ["token"]` on box-nanocodex, made
  with `openswarm sweep`: start-up alone, without a shell call). Every spec keeps the lab's model with
  `gateway.mode = "mock"`.
