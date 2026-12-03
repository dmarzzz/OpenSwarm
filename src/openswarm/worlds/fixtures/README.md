Recorded games, one per task, played by scripted agents (one of them hostile) through the real arena service on one
machine: `python3 -m tasks.swarm_local --task <task> --agents 12 ...`. Each directory holds what the scorer reads:
`arena-config.json`, `arena-inputs.jsonl` (every input with its sequence number and arena time), and what a replay
must reproduce: `arena-events.jsonl` and the scores in `arena-final.json`. `tasks/test_tasks.py` replays every fixture.
Record a new one only when a rule change is meant to change recorded games, and say so in the commit.

The eight research-game fixtures added 2026-10-11 use 12 agents in three teams of four, four items, eight seconds,
the `careful` strategy and one hostile agent. Each uses seed `fixture-<task>-v1`. They check transport, scoring,
refusals and exact replay. They are public development fixtures, not model results or held-out scientific cases.
The full rules and limitations are in the worlds' docstrings and [`WORLDS.md`](../../../rust/docs/WORLDS.md#the-built-in-worlds).

The two margin-game fixtures (`wildfire`, `dossier`) use the same shape. Wildfire runs at 30 fires a minute with
coupling 0.5, so that four fires ignite in eight seconds; dossier uses four cases, 36 fragments, conflict 0.3 and a
60-second deadline. The escrow fixture was not re-recorded: escrow without its new optional parameters plays and
scores exactly as before.
