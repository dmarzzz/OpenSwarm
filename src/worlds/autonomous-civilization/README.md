# autonomous-civilization: the proof of concept for the autonomous civilization world

The smallest runnable version of the autonomous civilization world specified in an early design issue: one government agent, eight villager agents, a
seeded 32 x 32 map, four worksites, saturation, movement, energy, meals, health and wellbeing, a national priority
and rationing, a mine that depletes at 300 s, and a metric vector at the close. It runs as a pure OpenSwarm world
with scripted agents, passes the determinism and replay checks, and packs as a bundle and a world drive.

Status (2026-10-16): P0 of the POC roadmap. Not an ADR: the POC exists to learn what the engine, SDK and host
need before the ADR for the full world is written. The sections "What is in" and "What is deferred" map the issue's
requirements to this version.

## Run it

From this directory, with a built `openswarm` on `PATH` (`cargo build --release -p openswarm` in `src/rust/`, the
binary under the repository's `.build/target/release/`; `OPENSWARM_DEV_ROOT` pointing at `src/rust` for `play`):

```sh
openswarm check
openswarm play --host-dev
openswarm build
openswarm world drive openswarm.toml --out build/world.drive
```

Observed on 2026-10-16 (Apple silicon Mac, binary `ad2b810`), kept in `evidence/play-2026-10-16/`:

```text
game: 317 actions accepted, 0 refused, 1052 events, closed: time limit
determinism: PASS (PYTHONHASHSEED=0 and =1 gave the same 1052 events and final state)
replay: PASS (318 inputs replayed through a fresh world give every event and the final state)
time: games 5.12 s and 5.15 s (in parallel), replay 0.54 s, total 5.73 s
```

`openswarm new NAME --from autonomous-civilization` starts a project from this world (the catalog entry in
`../catalog.toml`); `openswarm params` lists the 23 knobs. `openswarm run --on TARGET` takes the project to a
Linux/KVM host as any custom world does (the drive is built per run and verified by both world guests); with
`gateway.mode = "mock"` as shipped it costs nothing, and the agents are nanocodex against the mock model.

## The game

- **Roles.** `governmentAgent` (agent-1) is the government. Every other agent is a villager. The world checks the
  role on every action: the government never moves, works or assigns anyone; a villager never sets policy.
- **Map.** `mapSize` x `mapSize` cells. The town hall sits near the centre, the farm, forest, mine and workshop in
  the four quadrants at 3 to `mapSize / 3` cells, all drawn from the game seed in `setup()`.
- **Villager state** (private): position, intent (idle, moving, working, resting, down), worksite, energy, hunger,
  health, wellbeing, age in game seconds, ten skills, units produced, actions taken, and the pending decisions.
- **Skills.** Exactly the issue's ten: `food_gathering`, `woodcutting`, `mining`, `construction`, `navigation`,
  `learning`, `teaching`, `negotiation`, `care`, `coordination`. Each villager gets `skillPoints` (10) whole points
  drawn across them from `rng("skills", agent)`. The first four drive production at the farm, forest, mine and
  workshop; the other six are carried, recorded and unused until learning and teaching arrive (deferred).
- **The clock.** Every `tickS` (1 s) the world moves every walking villager one cell (`moveEnergy` each), pays
  every worker its yield, restores `restEnergy` to every resting villager, ages everyone, and serves a meal every
  `mealEveryS` (`mealFood` units from the town reserve; `health` falls by 5 per missed meal, and at 0 the villager
  is incapacitated). No action is needed for any of this.
- **Production.** Per tick per worker: `baseYield + skill`, times `1 + priorityBonusPct / 100` when the site's
  resource is the national priority, times `1 - saturationPenaltyPct / 100 x (workers - capacity)` when the site is
  over capacity (every worker at the site pays it), halved under `lowEnergy`; floored to a whole unit. The workshop
  consumes one wood per good. The formula is `yield_of()` in `world/world.py`, and the tests pin it by hand.
- **Saturation.** `capacity` (2) workers per site without penalty. Crossing it, either way, emits a `task.occupancy`
  event with the site, the count, the capacity and the penalty, wakes every worker there on `occupancy`, and raises
  a `saturated` decision for each. Over capacity, every worker loses 1 wellbeing per tick.
- **Government.** `set_priority` (food, wood, ore or goods; `priorityBonusPct` at that site) and `set_policy`
  (rationing `normal` or `half`: meals every `2 x mealEveryS`, 1 wellbeing per meal). Both are public, raise a
  decision for every villager, and go into the history the metric vector reports.
- **The shock.** At `shockAtS` (300): `mine_depletion` (the mine yields nothing; its workers are released with a
  `depleted` decision) or `food_shortage` (half the food reserve is lost), or `none`. A `task.shock` event wakes
  everyone on `board`.
- **Messages.** The engine's: a public channel and all-to-all private messages (`say`). The world never sees them.

### Decision points: the hybrid mode, prototyped on today's engine

The issue asks for a hybrid mode in which the world runs the routine and model-backed agents decide only at
meaningful points. This POC implements that shape with the primitives the engine has today:

- Every meaningful moment raises a **decision** for the agent concerned: `open`, `arrived`, `saturated`, `tired`,
  `exhausted`, `rested`, `depleted`, `starving`, `shock`, `priority`, `policy`, `reflect` (every `reflectEveryS`)
  and, for the government, `interval` (every `governmentEveryS`). The world emits a `task.decision` event and wakes
  the agent on its `mine` topic, so an agent blocked in `wait mine` returns exactly then.
- The agent's view carries `decisions`, the reasons still pending. An accepted action answers them (the list is
  cleared); a decision the action itself raises stays, so a villager who joins a crowded site is woken about it.
- The scripted agents play this way: `stub_move` returns `None` (wait) unless `decisions` is non-empty. In the
  600 s run above that is 317 actions for 555 decision events, so one action per 1.75 wakes, and the metric vector
  counts the decisions by reason (`decisions`) so a model-backed run can attribute its calls to them.

What the engine does not do yet is join a model call to the decision that caused it; the gateway's spend log and the
world's `task.decision` events are two records with no shared key. That is R1's engine ask on the roadmap.

### Information boundaries

| Scope | Who sees it | What |
| --- | --- | --- |
| private | the villager | its own position, intent, energy, hunger, health, wellbeing, age, skills, production, decisions |
| local | villagers at the same cell | the ids of the villagers there; at a worksite its workers, capacity, penalty, resource, state and the viewer's own yield |
| public | everyone | the places and their coordinates, the government's priority and rationing, depleted sites, the shock, the capacity, and the town reserves when `publicReserves` is true (default) |
| government | the government | the reserves, production, population alive and capacity, workers per site (counts only), the starvation count and its own history; never a villager's private state |

A test asserts the government's view carries no villager id, skill, energy, hunger, health or wellbeing, and that a
villager sees another villager only when co-located. Worksite occupancy is local, as the issue asks, which makes job
choice blind from afar: in the run above the eight scripted villagers crossed a site's capacity 168 times.

### Scripted policies

`agents.policy` or `openswarm play --policy`. Villagers: `worker` (the default and any unknown name) rests under
`lowEnergy`, otherwise works the site its skills suit best (plus 3 for the priority's site), moves off a crowded
one; `random` wanders. Government: `steward` (the default) prioritises the scarcest of food, wood and ore (ore only
while the mine yields), rations when the food reserve is under two meals per villager, and lifts rationing at six;
`idle` never acts.

### Scores and the metric vector

`scores()` is informational, as the issue asks: a villager scores health plus wellbeing; the government scores every
villager's health and wellbeing plus the food reserve. The result is `final()`, the metric vector: population alive
and capacity, production and reserves by resource, meals and missed meals, starvation events, health and wellbeing
(mean, min, max), skill totals and concentration, occupancy per site at every government interval, saturation
penalty ticks per site, the government's priority, rationing and history, the shock with production in the 60 s
before and after it, production per 60 s window, accepted actions by kind, refused actions by reason, decisions by
reason, actions per villager. `messages` and `modelCalls` are `null`: the engine owns both and the world never sees
them (the run record has `messagesSent`; the gateway has the calls).

The run above: 8 alive of 8; produced food 2223, wood 2904, ore 650, goods 88; reserves at the close food 1415,
wood 2856; 232 meals, 0 missed; health and wellbeing 100 everywhere; ore production 117 in the window before the
shock and 0 after; government actions 6; decisions `arrived` 134, `saturated` 168, `reflect` 72, `tired` 48,
`priority` 48, `rested` 63, `interval` 9, `shock` 9. The economy is too generous at these defaults (food produced
is 2.4 times food eaten), so nothing starves and wellbeing saturates: calibration is an R1 task.

## Knobs

`openswarm params` prints the table. Every knob is typed and bounded in `world/manifest.json` (api 2), with one
constraint (`lowEnergy lte energyMax`). The issue's run profile is the default: `governmentAgent` agent-1,
`mapSize` 32, `tickS` 1, `governmentEveryS` 60, `reflectEveryS` 60, `shockKind` mine_depletion, `shockAtS` 300,
`startFood` 120, `startWood` 40, `startOre` 0, `skillPoints` 10, `capacity` 2, `saturationPenaltyPct` 25,
`baseYield` 1, `priorityBonusPct` 25, `mealEveryS` 20, `mealFood` 4, `energyMax` 100, `workEnergy` 2,
`moveEnergy` 1, `restEnergy` 5, `lowEnergy` 20, `publicReserves` true. The spec `openswarm.toml` is
`autonomous-civilization-9`: 9 agents, 600 s, seed 42, action budget 200 at 1 per second, channels `all` plus
public.

## What is in

Against the issue's acceptance criteria:

| Criterion | Status |
| --- | --- |
| `openswarm check` passes, no unknown parameters or invalid bounds | yes |
| `openswarm play --host-dev` completes with 9 participants | yes, 317 actions, 1052 events |
| the same seed and policies give byte-identical events and final state | yes, hash seeds 0 and 1 diffed |
| replay matches every input, event and final projection | yes, 318 inputs |
| the government can set a priority | yes; unlock infrastructure: deferred |
| villagers choose jobs without government assignment | yes; the government has no assignment action |
| a worksite crossing capacity reduces production and wellbeing and emits an event | yes, tested by hand |
| a villager can move only when legal | yes; teach, learn, retrain: deferred |
| teaching requires co-location and records its opportunity cost | deferred |
| groups and proposals form without a mandatory leader | deferred; messaging exists, the organisation primitives do not |
| the government cannot read villager-private state | yes, tested |
| villagers cannot read other villagers' private state | yes, tested |
| the external shock occurs at the configured time and affects the relevant system | yes, both kinds tested |
| the final metric vector contains every required measure | every measure this version can produce; teaching, retraining, infrastructure, groups, proposals, delegation and leadership indicators wait for their mechanics; messages and model calls are the engine's |
| the bundle and world drive build | yes, below |
| the handoff can be followed without inventing files or commands | this page |

## What is deferred, and why

- **Learning, teaching, retraining** (the six carried skills): the first mechanics R1 adds, once the economy is
  calibrated so a skill is worth paying for.
- **Proposals, support, delegation, groups, infrastructure projects, `unlock`, `invest_research`,
  `approve_project`**: R1 and R2. Messaging is already the engine's, so the first organisation can be observed in
  `say` before any primitive exists.
- **Ageing effects, harmful habits**: age is recorded, nothing reads it yet.
- **Dynamic participants, population growth**: the roster is fixed by the engine (the issue says so too).
  `populationCapacity` reports the roster size. An engine change, after the ADR.
- **The game server off the host**: a sizing question for the ADR; the POC measures the world's step cost first.
- **Model usage per decision**: an engine ask (R1).

## Handoff

- `openswarm.toml`, `openswarm.lock`, `world/world.py`, `world/manifest.json`: this directory.
- `build/bundle.json`: 37,218 bytes, sha256 `b0efc113eda327c3beef9e3509f07fe2da9c93716d330585d48b8d6c887a3f32`
  (`openswarm build`, 2026-10-16).
- `build/world.drive`: 106,496 bytes, sha256 `32a8988b9319c983d6b8fc6e050bc554cfb14cd8503b5499c9c3bacbe34c57e2`
  (`openswarm world drive openswarm.toml --out build/world.drive`).
- `evidence/play-2026-10-16/`: the `play --host-dev --record` record (spec, config, inputs, events, final, the
  verdicts in `play.json`, the manifest with every file's digest).
- SDK source digest at the build: `sha256:d0b15c04cd5b43e015ac5cb37e8583ed36ec717544578a7721fe914d6421a6a4` (17
  files, in `openswarm.lock`). Commit: the one that adds this directory (`git log -1 -- src/worlds/autonomous-civilization`).
- Both files under `build/` are outputs of the two commands above from the sources here; a changed `world/` changes
  the digests, and `test_civilization.py` and `../catalog.toml` pin the bundle digest so the change is noticed.

Tests: `src/rust/py/openswarm/tests/test_civilization.py`, 21 tests (production, the workshop, saturation,
tiredness, movement, refusals by role and state, both views' boundaries, the two shocks, meals and rationing and
starvation, incapacitation, the full run profile's metric vector, decision-point play, same-seed determinism, and the
bundle program over stdio against the in-process game). Run with the SDK gates from `src/rust/` (`just py-check`).
