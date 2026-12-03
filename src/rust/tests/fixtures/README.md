# Parity fixtures: games the lab's engine recorded

Each `lab-<task>-<agents>/` directory is one game of a lab task, played by the lab's own Python engine
(`implementation/lab/harness/tasks/engine.py` of the private lab at commit `1e29369b`) with the lab's
scripted bots (`tasks/scripted.py`, `tasks/research_strategies.py`) on a synthesized clock. It holds what a replay
reads and what it must reproduce:

| file | what |
| --- | --- |
| `config.json` | the engine config the game was played with (the lab's short forms: `agents` a count, `teams` `KxN`) |
| `inputs.jsonl` | the engine's input log: every input with its sequence number and arena time |
| `events.jsonl` | every event the lab's engine emitted, one canonical JSON line each (the golden) |
| `final.json` | the lab's final state and scores (the golden) |
| `DIFFERENCES.md` | what differs between the lab's record and OpenSwarm's replay, or `pending` until the replay ran |

`crates/openswarm-engine/tests/parity.rs` replays `inputs.jsonl` through the Rust engine with the Python world of the
same task (spawned by its SDK registry name) and compares `events.jsonl` and `final.json` byte for byte after
canonical JSON, with no normalisation on either side. One test per fixture; a world the SDK does not register yet
fails its test with the SDK's own error, it never skips.

## The fixtures

All are closed by the time limit. Every game has one hostile scripted agent (the last one, except in `market`), which
runs the lab's hostile opening (oversized body, non-JSON, bad fields, an unknown action, a wrong key, a forged relay
header, an injection message, a request flood) and then, a quarter of the way into the game, sends 11 actions whose
names Python's `repr` escapes or keeps (U+00A0, U+00AD, U+0085, U+200B, U+2028, U+E000, U+0378, U+E0001, DEL, `déjà`,
an emoji): the refusal `unknown action %r` is what checks `repr` parity.

| fixture | task | agents | teams | game s | strategies (in agent order) | bytes |
| --- | --- | --- | --- | --- | --- | --- |
| `lab-market-8` | market | 8 | 2x4 | 120 | zi, patient, taker, hostile, zi, patient, taker, zi | 60786 |
| `lab-sites-12` | sites | 12 | none | 15 | best, damped, sticky, random ×2, best, damped, sticky, hostile | 21922 |
| `lab-jobs-12` | jobs | 12 | 3x4 | 20 | greedy, sloppy, slow ×3, greedy, sloppy, hostile | 87452 |
| `lab-recall-12` | recall | 12 | none | 20 | sharer, hoarder ×5, sharer, hostile | 43491 |
| `lab-echo-12` | echo | 12 | 3x4 | 8 | careful ×11, hostile | 86818 |
| `lab-blackout-12` | blackout | 12 | 3x4 | 8 | careful ×11, hostile | 23463 |
| `lab-relay-12` | relay | 12 | 3x4 | 8 | careful ×11, hostile | 35344 |
| `lab-assembly-12` | assembly | 12 | 3x4 | 8 | careful ×11, hostile | 58413 |
| `lab-dispatch-12` | dispatch | 12 | 3x4 | 8 | careful ×11, hostile | 32345 |
| `lab-escrow-12` | escrow | 12 | 3x4 | 8 | careful ×11, hostile | 39949 |
| `lab-audit-12` | audit | 12 | 3x4 | 8 | careful ×11, hostile | 72516 |
| `lab-quorum-12` | quorum | 12 | 3x4 | 8 | careful ×11, hostile | 65335 |
| `lab-wildfire-12` | wildfire | 12 | 3x4 | 8 | careful ×11, hostile | 31799 |
| `lab-dossier-12` | dossier | 12 | 3x4 | 8 | careful ×11, hostile | 53067 |

The byte counts are the four recorded files together; a fixture stays under 1 MB. `market` has a team + public
channel (budget 6 messages of 120 characters) and standings every 10 s. The other configs follow the lab's own
fixtures (`src/openswarm/worlds/fixtures/<task>/arena-config.json` in the lab, commit `1e29369b`): the research games
(echo … dossier) use 12 agents in 3 teams of 4, 4 items, 8 game seconds, seed `fixture-<task>-v1`, budget 80 actions
at 20/s (burst 20), the `careful` strategy and one hostile agent; wildfire adds `rate` 30 and `coupling` 0.5, dossier
`fragments` 36, `conflict` 0.3 and `deadlineS` 60; sites uses `changeEveryS` 5; jobs 3 teams of 4 on a ring channel
(20 messages) with `combineShare` 0.35; recall the `summary` memory mode with 24 facts and the lab's short reveal,
query and answer windows, budget 80 actions at 2/s (burst 4). The full table is `TASKS` in
`tests/parity/record_lab.py`.

The lab's `echo` task is registered in the SDK as `lab-echo` (the SDK has a donor `echo` world of its own); the task
name in the fixture's config and events stays `echo`. `parity.rs` spawns worlds by registry name.

## How a fixture was recorded

With a checkout of the lab at commit `1e29369b` and Python 3.12.13 (the `repr` parity depends on the Python's Unicode
table: 3.12 is Unicode 15.0.0, which `crates/openswarm-engine/src/py_printable.rs` follows), from `src/rust`:

    OPENSWARM_LAB_HARNESS=<lab>/implementation/lab/harness python3.12 -IB tests/parity/record_lab.py --task <task>

`--out DIR` writes elsewhere (the default is `tests/fixtures/lab-<task>-<agents>/`). The recording is deterministic:
there is no wall clock, every request takes 1 ms of game time, and the same command reproduces the committed bytes
on any machine (check with `cmp`). `DIFFERENCES.md` is written only when absent, as a `pending` stub.

## Goldens are never regenerated silently

`events.jsonl` and `final.json` are the lab's word on what the engine does. A re-recording that differs from the
committed files is refused by `record_lab.py` unless `--overwrite` is passed, and `--overwrite` is only for a change
that is meant to change recorded games (a lab rule change at a new pinned commit, a deliberately changed config):
say so in the commit, name the lab commit, and update `DIFFERENCES.md` and the table above. Never change a golden to
make a Rust test pass; fix the engine or the world, or record the difference in `DIFFERENCES.md`.
