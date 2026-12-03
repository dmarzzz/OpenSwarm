# pixels: paint a target picture on a shared board or alone

## What the game is

A 32x32 board, an 8-colour palette and a target picture (a house under the sun). In the `together` arm every agent
paints one shared board and talks on a team channel; in the `alone` arm each agent has its own board and no
messages. Each view names up to 8 wrong cells. The score is the picture match, in percent: cells that match the
target and were painted last by the agent.

## Where it came from

The lab family is `pixels`. `world/task.py` is the lab's pixels bundle, the lab example task
`implementation/lab/examples/tasks/pixels` at lab commit `d57b5f6e`:

| Lab bundle | Experiments | Lab commit (harnessSha) | Source checked |
| --- | --- | --- | --- |
| `758d65397150fbfe305fbf987292bbbb357b58243adb7e7720c4aed5008eefe7` | pixels-20v20 (20 against 20); pixels-share-100 (100 agents, `z-ai/glm-4.7-flash`; stopped before a run) | `0157aad9a312a4de08fdd1ed96fa081409fe2c91` | the lab example at `d57b5f6e`, repacked to the same digest |
| `d541a06f…` | pixels-bundle-smoke, pixels-bundle-smoke-docker (3 against 3) | not recorded | an earlier version; not found in the lab's history |
| `1d513634…` | isoprobe-fc, isoprobe-docker | not recorded | the pixels task reporting what its sandbox sees; not ported (CATALOG.md) |

The OpenSwarm bundle: `catalog.toml` pins `world/` at
`01eec03e46a3ede82bac7c2f8c93f813016d915d83ff3a4f5a1d8c80a76950da`; the SDK parity test (`test_lab_worlds.py`)
pins the same directory at `7339f641e8daeafdfaefb483b22f4a972c5f94542547dcabc01957d9f4a0f0c3`.

## What was ported and what differs

| Aspect | Lab | Here |
| --- | --- | --- |
| import | `import labtask` | `from openswarm import world as labtask` |
| base class | `labtask.Task` | `labtask.World` |
| scripted move | `stub_move(self, agent, view)` | gains `policy='greedy'` |
| `rules()` and `actions()` | asked after `setup()` | asked at `hello`, before `setup()`; the appended `_after_setup` block answers from a scratch copy that has run `setup()` |
| the hint count | the constant 8 | the knob `hintCells`, default 8 |
| the world state record | none | `state()`: each board as rows keyed by row index, and every agent's paint count; `diff()`: the one row a paint changed and the painter's count (OpenSwarm #8 A12; `src/docs/reference/run-record.md`) |

No logic change at default knobs; both pixels-20v20 runs still replay exactly. The state record is read only when a
run records world state, and it changes nothing the game does.

## Knobs

`openswarm params pixels` prints every knob. The lab's arms set these (`world.params` in `specs/`):

| Knob | Lab value | Set by |
| --- | --- | --- |
| `size` | 32 | both arms |
| `shared` | `true` (together), `false` (alone) | both arms |

The engine knobs the arms set: `world.teams` `all` with `world.channels.topology` `team` (together), no teams
with topology `none` (alone); `world.budget` 60 actions at 1 per second, burst 3; `world.duration_s` 180; 20 agents,
client `nanocodex`, model `gpt-6-luna`; `world.seed` `pixels-20v20-<arm>`. For pixels-share-100 the lab declared
`count = 100`, seed `pixels-share-100-<arm>`, model `z-ai/glm-4.7-flash` and caps of USD 0.02 per agent and 1.50
per run (OpenSwarm has no spend caps).

The knob lifted from a constant here: `hintCells` (default 8, the lab's value), how many wrong cells each view
names; with 0 the agents must diff target and board themselves, and the scripted stub has nothing to play. The
lab's own `size` accepts 4 to 64.

Not knobs today, since they need new game logic: one board per team (team against team), partial views of the
target (an information split), and a team score instead of "painted last".

## Experiments and arms

From `catalog.toml` (no seed override). The lab result is the spec header's.

| Experiment | Arm | Spec | Seed | Lab result (picture match, percent; overwrites per agent) |
| --- | --- | --- | --- | --- |
| pixels-20v20 | together | `specs/20v20-together.toml` | the spec's | 100; 1.45 |
| pixels-20v20 | alone | `specs/20v20-alone.toml` | the spec's | 5.48; 0 |

## Lab results

Picture match, percent: pixels-20v20 together 100, alone 5.48 (the lab's decision rule: yes). The smoke runs
(pixels-bundle-smoke, pixels-bundle-smoke-docker, the earlier bundle): together 14.4 to 15.3, alone 5.3.

Parity: `tests/lab_runs/pixels-20v20-alone` replays through this world to the lab's exact final; the together run
replays too and is kept out of the fixtures for size.

Native rerun, 2026-10-14, DigitalOcean, real `gpt-6-luna`, no spend caps: pixw5 (`specs/native-luna-4.toml`, the
alone arm with 4 agents for 180 s) had its export accepted, every agent used all 60 of its accepted actions, 46
model calls with 0 held, a matched replay and zero edge refusals; the host was torn down with three 404 readbacks.
The run is recorded with the mapnet runs in `notes/LOG.md` ("2026-10-14 Pacific: lab worlds end to end through one
command").

## Run it

```sh
openswarm new paint --from-lab pixels-20v20
cd paint
openswarm play
openswarm run --on do
```

`--arm alone` picks the alone arm. `openswarm new NAME --from pixels` starts from `specs/20v20-together.toml` with
every knob at the lab's value.

## Files

- `world/task.py`: the lab's pixels bundle with the deviations above; `world/manifest.json`: the typed manifest
  (api 2) with the 3 knobs (`size`, `shared`, `hintCells`) and no constraints.
- `specs/`: `20v20-{together,alone}.toml`, each copied from its run's `arena-config.json`; the follow-up
  `followup-20v20-together-no-hints.toml` (`hintCells = 0` on together, made with `openswarm sweep`); the native
  variants `native-luna-4.toml` (alone with 4 agents, `gateway.mode = "openai"`, `start_parallel = 8`) and
  `native-smoke-3-mock.toml` (three mock-gateway agents on the native path). Every other spec keeps the lab's
  model with `gateway.mode = "mock"`.
