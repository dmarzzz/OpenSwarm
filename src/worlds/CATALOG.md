# Lab experiments as OpenSwarm worlds

Every experiment run in the lab, grouped by family, with the OpenSwarm world that
reruns it. Snapshot of the lab on 2026-10-14: 129 experiments by these two owners, in 16 families (other owners
are out of scope).

## Why here

`src/worlds/` holds world bundles, not built-in worlds. A built-in world
(`src/rust/py/openswarm/src/openswarm/worlds/`) is trusted code in the SDK wheel and is registered in both the Python
and the Rust `BUILTIN` lists; adding one changes the image's SDK digest. These ports come from lab task bundles and
one of them runs agents' code, so they stay guest bundles like `src/examples/guest-market`. The typed packer accepts
Python sources plus the data-only `manifest.json`, so each family is `world/` (the packable bundle) beside its `README.md` (provenance,
deviations, results) and `specs/` (one `openswarm run` spec per lab arm). Families whose game is already a built-in
world (`recall`, `market`) have specs and a README only.

## Running one

```sh
# Offline schema validation: no world import, model calls or sandboxes.
openswarm check src/worlds/mapnet/specs/v2-peers.toml --profile native
openswarm plan src/worlds/mapnet/specs/v2-peers.toml --profile native --json
```

`world test` and development `run` accept pinned built-in worlds only. Custom
catalog worlds run in native world guests. Do not switch these specs to Apple,
Docker or process execution to run their source on the host.

A project from a lab experiment or a catalog world (`catalog.toml` is this table as data: every lab id with its
arms and specs, or why it cannot be rerun):

```sh
openswarm new road-trust --from-lab mapnet-topo-stack-m1 && cd road-trust   # openswarm.toml + openswarm.lock; this id has a lab run, so compare --lab shows it
openswarm params          # every knob: type, range, lab value, current value, meaning
openswarm check           # one screen: knob types and ranges (nearest knob for a typo), teams, bundle limits
openswarm play            # scripted agents, simulated clock, two hash seeds diffed, replay checked (dev: host subprocess)
```

The specs say `sandbox.kind = "firecracker"`, as the lab ran. On firecracker the world runs only in the two world
guests (live and replay) and the host never imports it; native runs go through a kit, a preparation and a root
registration (`docs/NATIVE_KITS.md`). A kit carries no world: the world reaches a run as its own drive
(`docs/WORLD_DRIVES.md`), so one kit runs every catalog world. A catalog world takes two commands:

```sh
# 1. the run's world drive: deterministic, no root, nothing imported (any host, milliseconds)
openswarm world drive src/worlds/mapnet/specs/topo-stack.toml --out mapnet.drive
# 2. prepare the arm on the worker: the drive's digests and entry become what both world guests verify
openswarm native kit prepare KIT --digest KIT_DIGEST --spec src/worlds/mapnet/specs/topo-stack.toml \
  --admission ADMISSION --run-id mapnet-stack-1 --out RUN --world-drive mapnet.drive
```

then root registration and the controller as for any native run. On a leased host, `openswarm-host setup …
--spec src/worlds/mapnet/specs/<arm>.toml` builds and sends the drive itself (docs/DEPLOY.md, "A catalog world").
Registration copies the drive into the root registry and pins it on both world recipes (settings `bundle_sha256`,
`drive_sha256` and `entry` instead of a built-in `world`); the guest's `swarm-init` refuses a drive with another hash
before it reads it. Every spec keeps
the lab's model (the lab's USD caps are gone: OpenSwarm has no spend caps) with `gateway.mode = "mock"`; set `"openai"` and supply the provider key at preparation
to spend real money. Each spec's header names its source experiment, run, lab bundle digest, lab commit and result.

### Variants

`openswarm sweep [SPEC]` expands a spec's `[[sweep]]` tables (each a grid; leaves are lists) or `--vary
KEY='[v1, v2]'` (plus `--set KEY=v` in every arm) into arms. Every arm is validated (knob types and ranges,
`world.teams` against `agents.count`, bundle limits) before anything is written or run, and every invalid arm is
named. Seeds are matched: every arm plays the base's `world.seed` (`--seeds '[1, 2]'` repeats each arm per seed).
Then the arms run one after another (`--play`: scripted agents, no provider or sandbox) under `runs/sweeps/<name>-<t>/`,
each arm's outcome, failed or not, in `sweep.json`; `--out DIR` only writes the arm specs, as `src/worlds/sweep.py`
(now a shim over it) did. Keys are dotted spec paths: `world.params.<param>`, `world.channels.topology`,
`world.teams`, `agents.count`, `agents.model`, `gateway.mode`, ... Each family has one `specs/followup-*.toml`, made
this way.

```toml
[[sweep]]                      # 4 arms, the same seed for each
world.params.inventedPenalty = [1, 4]
agents.count = [25, 50]
```

`openswarm compare runs/sweeps/<name>-<t> --lab` puts the arms side by side (scores, actions per agent, refusals,
edge 429s, raw token usage, `think_ms`/model/edge latency percentiles, failures; with two sides, the paired
difference) and labels each one **lab-equivalent** or **derived** and **mock**, **real** or **scripted**. Lab-equivalent
is computed from the record's verified bytes: the world is the catalog's (`bundle`, the digest `catalog.toml` pins
per world and a test keeps equal to this checkout's bytes, or the family's built-in) and the declaration (seed,
agents, duration, teams, budget, channels, every knob with defaults filled in) equals a lab arm's. The project's
lineage is shown as a claim and never changes the label. `--lab` adds the lab's own measures for the experiment:
the family's `lab-measures/<id>.json` fixture (money fields removed), else `lab experiment measures ID --json`,
read-only and cached under `~/.cache/openswarm/cas/lab/`. Note that some lab ids have no runs (mapnet-v4-m1-r1's
four arms report 0 runs on 2026-10-14).

`openswarm repeat RUN` starts a new run of the same spec and world, resolved by digest from the content store
(`~/.cache/openswarm/cas`, or `OPENSWARM_CAS`), never from a path the record names; it is a new sample of a
stochastic experiment, not a replay (`openswarm replay RUN` re-derives a record bit for bit). A code mod
(`openswarm new NAME --from mapnet --code`) is `world/world.py` with `class Name(MapNet)` and a manifest that extends
the base's knobs; `openswarm build` flattens the base's and the mod's sources into one bundle (one digest; the base's
digest is lineage in `openswarm.lock`).

### Parameter vocabulary

Most knobs a follow-up turns are the engine's, already named the same for every world in the spec:

| Knob | Spec key |
| --- | --- |
| agents, model mix | `agents.count`, `agents.model`, `agents.overrides = [{from, to, model}]` |
| teams | `world.teams` (`"KxN"`, `"all"`, or explicit) |
| communication | `world.channels`: `topology` (`none`, `team`, `ring`, `hub`, `liaison`, `all`), `public`, `messageBudget`, `maxChars`, `inbox` |
| action budget and rate | `world.budget`: `actions`, `perSecond`, `burst` |
| run seed, duration | `world.seed`, `world.duration_s` |
| money | none: there are no spend caps; the gateway records spend and never refuses for it |

World parameters (`world.params`) are per family; the shared names are:

| Concept | Param | Worlds |
| --- | --- | --- |
| content seed: the problem itself, apart from the run seed | `contentSeed` | mapnet, allocator (alias of the lab's `problemSeed`), spinup |
| problem size | the lab's names: `towns`/`roads`/`questions` (mapnet), `units` (allocator), `size` (pixels), `facts` (recall) | |
| difficulty | `depthMix` (allocator), `splitPct`/`overlap`/`crossRoads` (mapnet, lab names) | |
| information shown | `packetAssign`, `showMap` (mapnet), `examples`/`devChecks` (allocator), `hintCells` (pixels) | |
| incentives and prices | `mapWeightPct`, `inventedPenalty` (mapnet), `probeCost`, `submitCost` (allocator) | |

Every lifted parameter defaults to the lab's constant, so a spec that sets none plays the lab's game: the ten lab runs
below replay to the lab's exact finals with the parameterized worlds. Each family README follows one template
(what the game is, where it came from, what was ported and what differs, knobs, experiments and arms, lab results,
run it, files): it lists the knobs the lab's arms set with their values, its follow-up spec, and the follow-ups
that need new game logic.

Tests: `src/rust/py/openswarm/tests/test_lab_worlds.py` (run with the SDK gates from `src/rust/`). Every ported
world packs within the bundle limits (digest pinned), plays a scripted game deterministically in-process and as a
`--bundle` program with identical events, and every spec parses as a `SwarmSpec` whose world opens on the arm's
config. `tests/lab_runs/` holds ten real lab runs (config, input log, the lab's final). Replayed through the ported
worlds with the lab engine's budget and rate, each reaches the lab's exact scores and `task_final`.

## Families

Status: **ported** (the lab's bundle, source digest verified, replays lab runs exactly), **built-in** (already an SDK
world; specs only), **blocked** (portable, but the source is not readable with a PI credential), **not portable**,
**not ported** (an earlier or unmapped version of a ported game). `catalog.toml` carries the same statuses: a
`[[lab]]` table per rerunnable experiment group, an `[[unavailable]]` table per family or group that cannot be rerun,
with its reason. The Family column links each family's README.

| Family | Owner | Lab experiments | Question | Arms | World | Status | Run |
| --- | --- | --- | --- | --- | --- | --- | --- |
| [mapnet](mapnet/README.md) | dmarz | 33: mapnet-v2-m1..m3; v3-m1..m3, v3b-m1..m3, v3c-m1..m3, v3d-m1/m2 (same game, higher caps); v4-m1-r1..r3, v4-m2-r1, v4-m3-r3 (declared only); mapnet-topo-{board,deputies,everyone,hubs,solver,stack}-m1/m2; agentcap-check; mapnet-pilot-1 | Which way of organising 50 agents rebuilds a hidden road map from split clues best, and does one agent with all the evidence beat them? | v2: ceo, hubs, peers, solo. topo: board, deputies, everyone, hubs, solver, stack. agentcap: ceo x10 | `mapnet/world` (`MapNet`), the topo bundle; it plays v2 when its organisation parameters are unset | ported; 4 lab runs replay exactly (v2 solo, v3d hubs, topo stack, topo everyone). pilot-1's bundle not found (same config as v2), so `catalog.toml` reruns it with the map-1 v2 arms; all 33 ids are rerunnable | `mapnet/specs/*.toml` (11 arms + 1 follow-up + 4 native variants) |
| [allocator](allocator/README.md) | dmarz | 6: allocator-large-1, allocator-calibrate-1, allocator-smoke-1, allocator-vs-none-v1..v3 | With 100 workers and 200 hard functions, does a central allocator that decides who gets compute beat an even split? | large: no-allocator, halving, central-allocator (a and b each); calibrate | `allocator/world` (`ComputeAllocation`) | ported (large-1 and calibrate bundles); calibrate run replays exactly. smoke-1 (an earlier task.py) and vs-none-v1..v3 (failed or stopped; bundles not found) not ported (the "older bundles" row). Runs agents' code: guest only | `allocator/specs/*.toml` (7 + 1 follow-up) |
| [spinup](spinup/README.md) | dmarz | 8: spinup-harness-solo, -b1..b6, spinup-bundle-v2 (declared) | Does oh-my-pi start up and reach its first model and tool calls as fast as nanocodex? | nanocodex, omp | `spinup/world` (`Spinup`) | ported with gaps: both solo runs replay exactly, but the measures are the lab guest meter's (boot, first output, first model call), and OpenSwarm has no omp client (`pi` is the nearest). spinup-bundle-v2 is in the "older bundles" row | `spinup/specs/*.toml` (4 + 1 follow-up) |
| [pixels](pixels/README.md) | dmarz | 4: pixels-20v20, pixels-share-100 (stopped), pixels-bundle-smoke, -docker | Does a team on one shared board with a channel paint a closer picture than agents painting alone? | together, alone | `pixels/world` (`Pixels`), lab example at `d57b5f6e` | ported (20v20 and share-100 declared the same bundle); 20v20 alone replays exactly (together too, kept out of the fixtures for size). `catalog.toml` reruns pixels-20v20 only; share-100 (never ran) and the smoke bundle (an earlier version) are in the "older bundles" row | `pixels/specs/*.toml` (2 + 1 follow-up + 2 native variants) |
| [recall-memory](recall-memory/README.md) | dmarz | 1: recall-memory-10 | Which shared memory lets 10 agents recall facts another agent saw: none, board, summaries, pairwise? | none, board, summary, pairwise | built-in `recall` (`catalog.toml` key `recall`) | built-in; the pairwise run replays exactly | `recall-memory/specs/*.toml` (4 + 1 follow-up) |
| [market](market/README.md) | dmarz, collaborator | 23: hello-dmarz, hello-2, smoke-* (11), green-hello-1012/b, blue-hello-1012, pi-e2e-1012, final-e2e-1012, hello2arm-1012, hello-2arm-dmarz, stub2arm-1012, market-luna-vs-sol, canary-lab | Smoke and onboarding: does one agent play the market; do 5 scripted agents complete a game | main (1 agent); five / three scripted; real (5, never ran) | built-in `market` | built-in; hello-dmarz replays exactly. `catalog.toml` reruns hello-dmarz, hello-2 (arm main) and stub2arm-1012 (arm five); the other 20 ids have no entry | `market/specs/{hello,free-proof-five,followup-five-real,native-smoke-3-mock}.toml` |
| older bundles | dmarz | 8: allocator-smoke-1, allocator-vs-none-v1..v3, pixels-bundle-smoke, pixels-bundle-docker, pixels-share-100, spinup-bundle-v2 | the questions of their families above | - | - | not ported: an earlier or unmapped version of a ported game whose bundle was not found; start from the ported world instead (`openswarm new NAME --from allocator`, `pixels` or `spinup`) | - |
| coal-swarm | collaborator | 6: coal-swarm-pilot, -own-r2, -own-r3; coal-v3-orch, coal-v3-own-k20, coal-v3-pooled-k20 | Does a self-cloning swarm of LLM minds learn its own best size, vs one orchestrator? | v1: orch, swarm-pooled, swarm-gift, swarm-own. v3: orch-k20/k10-s1..s3, own-k20-s1..s3, pooled-k20-s1..s3 | lab bundles `b1f662c5…`, `445b3a1f…` | blocked: the bundle is withheld from every credential here, the hub admin included (see below); records are readable. v3: every arm reached the goal, 481-607 s | - |
| lunch-rush | collaborator | 6: lunch-rush-240, -240b..e (all failed); lunch-rush-v2-pilot | v1: one strong waiter vs a 100-waiter floor. v2: coordination cost (board, talk, sections) vs uncoordinated error | v1: solo-sol, swarm-shared/-silent/-direct (240 tables). v2: solo-sol, solo-luna, n10/n100 none, board, talk, sections | bundles `29ad9ef6…`, `5255eb00…`, `bdd7b8e5…` | blocked (as coal). v1 final figures extend the lab's escrow game; v2 is its own game. v2: on-time value n10-board 21.0 % vs solo-sol 13.5 %; every n100 arm negative | - |
| ceo-allocator | collaborator | 30: ceo-allocator-pilot-a/a2/a3/ab/b/b2/c/c2; ceo-allocator-full-w1..w8 -ab/-cd, -r2 reruns, w7-c-r2 | Does an LLM CEO that infers hidden worker quality from outcomes earn more net P&L than equal allocation; do reports, model strength and known form matter? | a-luna-outcomes, b-luna-reports, c-sol-reports, d-luna-reports-unknown (1 agent each, 8 worlds) | bundles `b7db996b…`, `db413ca5…`, `3e03726b…` | blocked (as coal). w1: net P&L A 2726, B 3132, C 3324 | - |
| escrow-swarm | collaborator | 1: escrow-swarm-pilot | Does one strong agent reach more of the best safe score than 100 weaker agents, by channel rule? | solo-sol, swarm-shared, swarm-silent, swarm-direct | bundle `d15adf7b…` | blocked. Close to the built-in `escrow` (same figures) but the built-in does not replay its runs (224 vs 104 points), so it is a variant. Result: solo 100 % of optimum, swarm-shared 43.3 % | - |
| tsp-portfolio | collaborator | 3: tsp-portfolio-pilot, -2, -3 | Does portfolio allocation beat equal allocation on merged-tour gain per credit (frontier TSP)? | e1601, e1602, e1603 (equal), p1601 (portfolio); 4 agents | bundles `be900b42…`, `68b46489…`, `cc1ec22a…` | blocked. pilot-3: gain per credit p1601 0.101 % vs equal 0.089-0.098 % | - |
| fire-origin | collaborator | 2: fire-origin-pilot, -2 | Does reputation-based allocation raise verified answer gain per credit on a fire-origin case file? | fe1601..fe1603 (equal), fp1601 (portfolio); 4 agents | bundles `cfdfe44c…`, `5ec0344e…` | blocked. pilot-2: 1.50 % (portfolio) vs 0.88-1.93 % (equal) | - |
| taskforge | collaborator | 1: taskforge-stub-v1 | Does the taskforge bundle play end to end with scripted agents? | wildfire-solo/-team, dossier-solo/-team | bundle `dfac4fbb…` (the lab's research games in one task) | blocked. Built-in `wildfire` and `dossier` do not replay its runs. Stub-only smoke test: `wildfire` 141/166 points, `dossier` 69/64 | - |
| isoprobe | dmarz | 2: isoprobe-fc, isoprobe-docker | What does a task bundle's sandbox expose (files, network, identity)? | probe | bundle `1d513634…` | not portable: it reports the host it runs on, which an OpenSwarm world must never read (no clock, filesystem or network); its OpenSwarm counterpart is the guest confinement probes | - |
| critic-coverage | dmarz | 1: critic-coverage-v1 | Does a team of test writers with a critic pick better tests than one writer? | single, team-critic, single-revise | script task `box/critic_coverage/` | not portable: agents edit a code base and are graded by coverage and mutants; there is no shared live world. team-critic 97.9 % coverage vs single 92.9 % | - |
| slopfork | dmarz | 2: slopfork-toolz-v1, paperbench-codedev-1 (declared) | 20 agents in one shared repository vs 20 alone, scored on hidden doctests | swarm, solo | script task `box/slopfork/toolz.json` | not portable (as critic-coverage). swarm 94.4 % vs solo 90.4 % hidden doctests | - |

The lab templates `five-real-market`, `free-proof` and `hello` are the market rows. `two-topologies` (jobs game) and
`critic-coverage` / `slopfork-toolz` as templates: no run by these owners apart from the rows above.

## Worlds here that are not lab reruns

| World | Owner | Question | World | Status | Run |
| --- | --- | --- | --- | --- | --- |
| [autonomous-civilization](autonomous-civilization/README.md) | dmarz | Does a swarm of villagers under a country-level government organise itself, and what does the engine need for a hybrid run that decides only at meaningful points? | `autonomous-civilization/world` (`Civilization`) | proof of concept: scripted baseline passes `play`, bundle and drive build; learning, organisation and infrastructure deferred | `autonomous-civilization/openswarm.toml` (`openswarm new NAME --from autonomous-civilization`) |

## Blocked families: what unblocks them

The bundle bytes for these digests are not available to this repository, so these families stay unported.

That also keeps out the older dmarz bundles: mapnet-pilot-1 (`46b792d0…`), allocator-smoke-1 (`4c518e03…`, an
earlier local copy exists but its family is superseded), allocator-vs-none-v1..v3 and pixels-bundle-smoke. They stay
unported; their games are earlier versions of the ported ones.

What unblocks the seven collaborator families: the collaborator's bundle directories, or a read through the data host's own admin
credential (an operator step on the lab's data host). The run records (`arena-config.json`, `arena-inputs.jsonl`,
`arena-final.json`) are readable now, so each family then ports the same way as mapnet: four line edits, a parity
fixture from a recorded run, specs from its runs' configs. Lab digests to verify against are in the table above.
