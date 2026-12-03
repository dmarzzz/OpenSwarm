# recall-memory: which shared memory lets agents recall what another agent saw

## What the game is

Ten agents each see facts for a while; later they are asked about facts, including ones another agent saw. The
arms vary the shared memory: none, a board, a board with summaries, pairwise messages. The lab's measure is recall,
in percent; the world's own score is points (a right answer +2, a wrong one -1, no answer 0).

## Where it came from

The lab family is `recall-memory`: the lab's built-in arena task `recall` and its game files
`tasks/games/recall-memory--{none,board,summary,pairwise}.json`, not a task bundle. The same game is already the
SDK built-in world `recall` ([`reference/worlds.md`](../../docs/reference/worlds.md#recall), parity-tested against
the lab at lab commit `1e29369b`), so there is no bundle here, only the specs. The one experiment is
recall-memory-10 (4 arms, 10 agents, `gpt-6-luna`); the spec headers record no lab commit for its runs.

## What was ported and what differs

Nothing is ported in this directory: `recall` is a built-in world with catalog specs only. The built-in's own port
of the lab game and its parity fixture are documented in
[`reference/worlds.md`](../../docs/reference/worlds.md#recall). Deviations from the lab's games: none.

## Knobs

`openswarm params recall` prints every knob of the built-in world. The lab's arms set these (`world.params` in
`specs/`, the same in every arm but `memory`):

| Knob | Lab value |
| --- | --- |
| `memory` | `"none"`, `"board"`, `"summary"`, `"pairwise"` (one per arm) |
| `facts` | 40 |
| `revealS`, `seeForS` | 150, 40 |
| `queryFromS`, `queryEveryS`, `answerS`, `minAgeS` | 45, 25, 60, 10 |
| `summaryEveryS`, `summaryMax` | 30, 30 |
| `boardShow`, `inboxShow` | 12, 12 |

The built-in's `ownPerMille`, `right` and `wrong` stay at their defaults. The engine knobs the arms set:
10 agents, client `nanocodex`, model `gpt-6-luna`, `world.duration_s` 300, `world.budget` 80 actions at 1 per
second, burst 4, `world.seed` `recall-memory`.

## Experiments and arms

From `catalog.toml` (no seed override). The lab result is the spec header's.

| Experiment | Arm | Spec | Seed | Lab result (recall; recall of facts another agent saw; questions answered, percent) |
| --- | --- | --- | --- | --- |
| recall-memory-10 | none | `specs/none.toml` | the spec's | 20; 0; 20 |
| recall-memory-10 | board | `specs/board.toml` | the spec's | 100; 100; 100 |
| recall-memory-10 | summary | `specs/summary.toml` | the spec's | 100; 100; 100 |
| recall-memory-10 | pairwise | `specs/pairwise.toml` | the spec's | 52; 40; 52 |

## Lab results

recall-memory-10, recall in percent: none 20, board 100, summary 100, pairwise 52.
`lab-measures/recall-memory-10.json` is the lab's own measures for the experiment, which `compare --lab` reads.

Parity: `tests/lab_runs/recall-memory-10-pairwise` replays the pairwise run through the built-in world to the lab's
exact final.

## Run it

```sh
openswarm new remember --from-lab recall-memory-10
cd remember
openswarm play
openswarm run --on do
```

`--arm pairwise` picks another arm. `openswarm new NAME --from recall` starts from `specs/board.toml` with every
knob at the lab's value.

## Files

- No `world/` and no manifest: the world is the SDK built-in `recall`.
- `specs/`: `none.toml`, `board.toml`, `summary.toml` and `pairwise.toml`, each copied from its run's
  `arena-config.json`; the follow-up `followup-board-40.toml` (the board arm at 40 agents, made with
  `openswarm sweep`). Every spec keeps the lab's model with `gateway.mode = "mock"`.
- `lab-measures/recall-memory-10.json`: the lab's measures fixture for `compare --lab`.
