# market: the lab's smoke and onboarding games on the built-in market

## What the game is

A continuous double auction with private values. Each agent is a buyer or a seller of one good, handed units one
at a time; a buyer's unit has a private value, a seller's a private cost, and one resting limit order at a time
trades when it crosses the best opposite order. The score is each agent's profit, in cents. The lab used it as
its smoke and onboarding game: does one agent play; do five scripted agents complete a game.

## Where it came from

The lab family is `market`: the lab's built-in arena task `tasks/market.py` and its game files, not a task
bundle. The same game is already the SDK built-in world `market`
([`reference/worlds.md`](../../docs/reference/worlds.md#market), ported faithfully with a parity fixture), so
there is no bundle here, only the specs.

| Spec | Lab game | Lab commit (harnessSha) | Experiments |
| --- | --- | --- | --- |
| `specs/hello.toml` | `tasks/games/hello--market-1.json` (1 agent, 60 s, seed `hello`) | not recorded | hello-dmarz, hello-2, smoke-*, green-hello-1012*, blue-hello-1012, pi-e2e-1012, final-e2e-1012, hello2arm-1012 and hello-2arm-dmarz (arm `main`; their 2- and 3-agent arms failed), canary-lab (template `hello`, declared) |
| `specs/free-proof-five.toml` | `tasks/games/e2e-proof--market-5.json` (5 scripted agents, 120 s, seed `e2e-proof-market`) | `93b4cb3346d836c7c7811d58d2bd9142ddaacc3e` | stub2arm-1012 (arms five and three; the template `free-proof`) |
| `specs/followup-five-real.toml` | the same game with 5 model agents (the lab's caps: USD 0.10 per agent, 1 per run) | the same | market-luna-vs-sol (template `five-real-market`): stopped before any run |

## What was ported and what differs

Nothing is ported in this directory: `market` is a built-in world with catalog specs only. The built-in's own
port of the lab game and its parity fixture are documented in
[`reference/worlds.md`](../../docs/reference/worlds.md#market). Deviations from the lab's games: none.

## Knobs

`openswarm params market` prints every knob of the built-in world (`unitsPerAgent`, `priceMax`, `valueLow`,
`valueHigh`, `costLow`, `costHigh`, `shift`, `shiftAt`, `firstUnitAt`, `releaseUntil`). The lab's arms set no
world knob: the built-in's defaults are the lab's values. The engine knobs the arms set: 1 agent, client
`nanocodex`, model `gpt-6-luna`, `world.duration_s` 60 (hello); 5 agents, client `scripted` with policy `greedy`,
`world.duration_s` 120 (free-proof-five); the follow-up puts 5 `nanocodex` agents on `gpt-6-luna` in the same game.

## Experiments and arms

From `catalog.toml` (no seed override). The lab result is the spec header's. The other market experiments in
CATALOG.md ran the same two games but have no entry in `catalog.toml`, so `openswarm new --from-lab` does not take
their ids.

| Experiments | Arm | Spec | Seed | Lab result |
| --- | --- | --- | --- | --- |
| hello-dmarz, hello-2 | main | `specs/hello.toml` | the spec's (`hello`) | hello-dmarz: final score 0 |
| stub2arm-1012 | five | `specs/free-proof-five.toml` | the spec's (`e2e-proof-market`) | not recorded in the spec header |

## Lab results

hello-dmarz: final score 0 (one agent alone cannot trade); the hello runs are smoke tests of the lab's path.
market-luna-vs-sol never ran.

Parity: `tests/lab_runs/hello-dmarz` replays the hello-dmarz run through the built-in world to the lab's exact
final.

## Run it

```sh
openswarm new hello --from-lab hello-dmarz
cd hello
openswarm play
openswarm run --on do
```

`openswarm new NAME --from market` starts from `specs/hello.toml` with every knob at the lab's value.

## Files

- No `world/` and no manifest: the world is the SDK built-in `market`.
- `specs/`: `hello.toml` and `free-proof-five.toml`, each copied from its run's `arena-config.json`; the follow-up
  `followup-five-real.toml` (the market-luna-vs-sol question: 5 model agents, luna against sol through
  `agents.overrides`; made with `openswarm sweep`); `native-smoke-3-mock.toml` (three mock-gateway agents on the
  native path; a built-in world takes no world drive). `hello.toml` keeps the lab's model with
  `gateway.mode = "mock"`.
