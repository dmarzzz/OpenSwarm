# mapnet: rebuild a hidden road map from split clues

## What the game is

Agents rebuild a hidden road network (200 towns in 5 regions, 320 roads) from 50 overlapping clue packets, then
answer 20 route questions. A submitter proposes and retracts roads; the answerer answers the route questions; the
arms differ in who may submit, who answers, whether the submitted map is shown, the teams and the channel topology.
The score is the mean of map accuracy and route accuracy, in percent, credited to agent-1.

## Where it came from

The lab family is `mapnet`. The port is the lab's `mapnet-topo` task bundle, digest
`4ad6bb6233e34d9f4fb8672cfe136d1c7dc0bf2503410d6ad3132ce665f35f06` (the mapnet-topo-*-m1 experiments; the m2
experiments ran `1b5adf82…`). With its organisation knobs unset (`submitters`, `answerer`, `showMap`) it plays the
v2 game unchanged, so this one world covers every mapnet experiment:

| Lab bundle | Experiments | Lab commit (harnessSha) | Source checked |
| --- | --- | --- | --- |
| `4ad6bb62…` (m1), `1b5adf82…` (m2) | mapnet-topo-{board,deputies,everyone,hubs,solver,stack}-m1/m2 | `25d77c8b70a1cdb3ee793690f8d0af4b91def8bd` | `~/mapnet-topo/bundle*`, repacked to the same digests; this `task.py` |
| `7a8b48948c38dec5109880c8a02116474ea6ff087f1c7064da1b00fc0663800c` (m1), `5a34780d…` (m2), `36b9af71…` (m3) | mapnet-v2-m1..m3, v3-m*, v3b-m*, v3c-m*, v3d-m1/m2, v4-m*-r* (declared only) | `a7d30ccfbbd1a4c712910523e0c53311a6ba6b9f` | `~/mapnet-v2/bundle-m*`, same digests; the v2 `task.py`, which this world reproduces with defaults |
| `e2221c72e229e62e7ee796ea0ce92b16f21247a1b9e3cb15aba125e2f6ec10a2` | agentcap-check | `cd061985a35f7dff18c5d3a4d421ab2bde440685` | `<lab bundles>/agentcap-check/bundle`, same digest; the v2 `task.py` |
| `46b792d0…` | mapnet-pilot-1 (stopped) | not recorded | not found locally; its configs equal the v2 arms, so `catalog.toml` lists it with the map-1 v2 arms |

The OpenSwarm bundle: `catalog.toml` pins `world/` at
`4b9dd576a5f4ab6a40ff907883e17ce4172dcdcf9aea7f8b5d914122e103ba6d` (the digest `openswarm new` writes into
`openswarm.lock` and `compare` calls lab-equivalent); the SDK parity test (`test_lab_worlds.py`) pins the same
directory packed by `openswarm-legacy world-pack src/worlds/mapnet/world --name mapnet --entry task:MapNet` at
`e435e7e9c6774fcbde1b3ecb9289a168d1703a23d5d534c5f890f47685e5d724`.

## What was ported and what differs

`diff ~/mapnet-topo/bundle/task.py world/task.py` shows exactly these, and no change to the game at default knobs:

| Aspect | Lab | Here |
| --- | --- | --- |
| import | `import labtask` | `from openswarm import world as labtask` (the SDK has the same frame helpers) |
| base class | `class MapNet(labtask.Task)` | `labtask.World` |
| scripted move | `stub_move(self, agent, view)` | gains `policy='greedy'` (the SDK host passes the scripted policy) |
| `rules()` and `actions()` | asked after `setup()` | asked at `hello`, before `setup()`; an appended `_after_setup` block answers from a scratch copy that has run `setup()` on the same config, so the text is the lab's |
| game constants | fixed in the source | lifted into knobs whose defaults are the lab's values (Knobs below) |
| formatting | the lab's | kept; the file is outside the SDK's ruff/pyright scope and `ruff --select F` passes |

The four recorded lab runs (v2 solo, v3d hubs, topo stack, topo everyone) replay to the lab's exact finals at
default knobs.

## Knobs

`openswarm params mapnet` prints every knob with its type, range, lab value and meaning. The lab's arms set these
(`world.params` in `specs/`):

| Knob | Lab value | Set by |
| --- | --- | --- |
| `towns`, `regions`, `roads`, `crossRoads` | 200, 5, 320, 12 | every arm |
| `packets`, `overlap`, `splitPct`, `questions` | 50, 2, 15, 20 | every arm; agentcap-check sets `packets = 10` |
| `showMap` | `true` | deputies, everyone, solver, stack |
| `submitters` | `"leaders"` (deputies, stack), `"all"` (everyone) | the topo arms; default `"first"` (agent-1) elsewhere |
| `answerer` | `"agent-2"` | solver, stack |

The lab's `minTime` (3) and `maxTime` (45) stay at their defaults in every arm. The engine knobs the arms set:
`world.teams` `1x50` (ceo, peers, board, everyone), `5x10` (hubs, deputies, solver, stack), `1x10` (agentcap-check),
none (solo); `world.channels.topology` `hub` (ceo, agentcap-check), `all` (peers), `liaison` (hubs, deputies, solver,
stack), `none` (solo, board, everyone), with `maxChars` 400, `messageBudget` 100, `inbox` 150 (v2) or 60
(agentcap-check) and `public = true` (board, everyone); `world.budget` 60 actions (solo: 300) at 1 per second,
burst 4; `world.duration_s` 420; 50 agents (solo 1, agentcap-check 10), client `nanocodex`, model `gpt-6-luna`.

Knobs lifted from constants here (the lab's value is the default):

| Knob | Default | What it varies |
| --- | --- | --- |
| `contentSeed` | the game seed | the map, packets and questions, apart from the run seed |
| `packetAssign` | `mod` | `block`: each agent's packets are contiguous, so its clues come from one region (local information) |
| `crossQuestionPct` | 70 | share of route questions that cross a region border |
| `maxRoadsPerSubmit` | 40 | roads per submit or retract (the submitter's bandwidth) |
| `inventedPenalty` | 1 | correct roads lost per invented road |
| `mapWeightPct` | 50 | the score's weight on the map; the rest is routes |

`towns` stops at 200 because the name pool has 200 names. Not knobs today, since they need new game logic: false or
conflicting clues, per-agent credit (only agent-1 scores) and towns beyond 200.

## Experiments and arms

From `catalog.toml`; `seed` replaces the spec's `world.seed` (the same game on another map). The lab result is the
spec header's, recorded for the map-1 run the spec was copied from.

| Experiments | Arm | Spec | Seed | Lab result (combined score, percent) |
| --- | --- | --- | --- | --- |
| mapnet-v2-m1, mapnet-v3-m1, mapnet-v3b-m1, mapnet-v3c-m1, mapnet-v3d-m1, mapnet-v4-m1-r1, mapnet-v4-m1-r2, mapnet-v4-m1-r3, mapnet-pilot-1 | ceo | `specs/v2-ceo.toml` | `map-1` | mapnet-v2-m1: 16.72 (map 33.44, routes 0) |
| the same | hubs | `specs/v2-hubs.toml` | `map-1` | mapnet-v2-m1: 12.62 (map 25.24, routes 0) |
| the same | peers | `specs/v2-peers.toml` | `map-1` | mapnet-v2-m1: 18.61 (map 37.22, routes 0) |
| the same | solo | `specs/v2-solo.toml` | `map-1` | mapnet-v2-m1: 82.5 (map 100, routes 65) |
| mapnet-v2-m2, mapnet-v3-m2, mapnet-v3b-m2, mapnet-v3c-m2, mapnet-v3d-m2, mapnet-v4-m2-r1 | ceo, hubs, peers, solo | the four `specs/v2-*.toml` | `map-2` | Lab results below |
| mapnet-v2-m3, mapnet-v3-m3, mapnet-v3b-m3, mapnet-v3c-m3, mapnet-v4-m3-r3 | ceo, hubs, peers, solo | the four `specs/v2-*.toml` | `map-3` | Lab results below |
| mapnet-topo-board-m1 | board | `specs/topo-board.toml` | the spec's (`map-1`) | 75.55 (map 91.17, routes 59.93) |
| mapnet-topo-deputies-m1 | deputies | `specs/topo-deputies.toml` | the spec's | 80.55 (map 87.7, routes 73.4) |
| mapnet-topo-everyone-m1 | everyone | `specs/topo-everyone.toml` | the spec's | 100 (map 100, routes 100) |
| mapnet-topo-hubs-m1 | hubs | `specs/topo-hubs.toml` | the spec's | 61.71 (map 82.97, routes 40.46) |
| mapnet-topo-solver-m1 | solver | `specs/topo-solver.toml` | the spec's | 89.15 (map 94.95, routes 83.34) |
| mapnet-topo-stack-m1 | stack | `specs/topo-stack.toml` | the spec's | 89.63 (map 94.95, routes 84.3) |
| mapnet-topo-{board,deputies,everyone,hubs,solver,stack}-m2 | the same arm | the same spec | `map-2` | Lab results below |
| agentcap-check | ceo | `specs/agentcap-ceo.toml` | the spec's | 40.92 (map 58.68, routes 23.17) |

## Lab results

Combined score, percent, as the lab recorded them:

- mapnet-v2-m1..m3 (caps USD 0.02 per agent): solo 82.5 / 100 / 100 on maps 1 to 3; ceo, hubs and peers 6 to 21
  (the models ran out of money). The map-1 arms are in the table above.
- mapnet-v3c-m* and mapnet-v3d-m* (the same game, USD 0.30 per agent): solo 100; hubs 44.9 to 69.8, ceo 33.1 to 55.9,
  peers 30.4 to 42.1.
- mapnet-topo-*-m1 / -m2: everyone 100 / 100, stack 89.6 / 66.4, solver 89.2 / 93.6, deputies 80.6 / 88.0,
  board 75.6 / 71.9, hubs (the baseline) 61.7 / 68.9.
- agentcap-check (10 agents, USD 0.02 each): 40.9.

Parity: `tests/lab_runs/` holds mapnet-v2-m1-solo, mapnet-v3d-m1-hubs, mapnet-topo-stack-m1 and
mapnet-topo-everyone-m1, and each replays through this world to the lab's exact final.
`lab-measures/mapnet-topo-stack-m1.json` is the lab's own measures for that experiment, which `compare --lab` reads.

<a id="native-runs"></a>
Native reruns, 2026-10-14, DigitalOcean (a g-40vcpu-160gb host), real `gpt-6-luna`, no spend caps: mapw15
(`specs/native-luna-5.toml`, the v2-peers game with 5 agents for 300 s) had its export accepted, 259 model calls,
7/8/11/16/32 actions per agent and combined 44.06 %; map50k (`specs/native-luna-50.toml`, the lab's 50-agent
v2-peers arm, 420 s) had its export accepted, all 50 agents acting (1 to 50 actions, median 2; agent-1 made 41
accepted submits and answers), 95 messages, 3,039 model calls with 0 held and USD 0.909 recorded, and combined
86.6 % (map 96.5, routes 76.7). Both runs had a matched replay, zero edge limit refusals and zero budget refusals.
The 50-agent run peaked at 12.1 GB used and 20 % CPU; its execute step took 15.1 min, about 9 min of cold start
(51 guests started one at a time) plus the 420 s game. The lab's v2-peers arm scored 18.6 % under USD 0.02 per
agent; here the same game had no caps. What those runs took (tmpfs and mount points for the world bundle, the
gateway's key directory, edge refusals, the ledger seal, the close, a Firecracker descriptor race, guest lifetimes)
is in `notes/LOG.md` ("2026-10-14 Pacific: lab worlds end to end through one command") and `src/docs/DEPLOY.md`.

## Run it

```sh
openswarm new road-trust --from-lab mapnet-topo-stack-m1
cd road-trust
openswarm play
openswarm run --on do
```

`--arm NAME` picks another arm of a multi-arm experiment. `openswarm new NAME --from mapnet` starts from
`specs/v2-peers.toml` with every knob at the lab's value.

## Files

- `world/task.py`: the lab's `mapnet-topo` bundle with the deviations above; `world/manifest.json`: the typed
  manifest (api 2) with the 19 knobs, their types, ranges and meanings, and the constraints the planner checks
  (`towns` a multiple of `regions`, `minTime` at most `maxTime`, `regions` and `overlap` at most `packets`,
  `answerer` an agent, and the graph constraint `mapnet_graph`).
- `specs/`: one spec per lab arm, copied from a run's `arena-config.json` (`v2-{ceo,hubs,peers,solo}.toml`,
  `topo-{board,deputies,everyone,hubs,solver,stack}.toml`, `agentcap-ceo.toml`); the follow-up
  `followup-everyone-local-clues.toml` (`packetAssign = "block"` on the everyone arm, made with `openswarm sweep`);
  and the native variants of v2-peers `native-luna-5.toml`, `native-luna-20.toml`, `native-luna-50.toml` and
  `native-smoke-3-mock.toml` (agent counts, durations and `gateway.mode`; `start_parallel = 8`). Every spec keeps
  the lab's model with `gateway.mode = "mock"` unless its header says otherwise.
- `lab-measures/mapnet-topo-stack-m1.json`: the lab's measures fixture for `compare --lab`.
