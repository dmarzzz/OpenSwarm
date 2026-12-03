# Engine fixtures: games recorded by the lab's Python engine

A fixture is one game as the lab's `tasks/engine.py` played it, in OpenSwarm's record shapes:

| File | What |
|---|---|
| `config.json` | the engine config (lab keys: `task, seed, agents, teams, params, budget, channels, durationS, ...`) |
| `inputs.jsonl` | the input log (`{seq, t, k, agent?, body?, why?}`), one record a line |
| `events.jsonl` | the event stream, one event a line, canonical JSON (`json.dumps(sort_keys=True, separators=(',', ':'))`) |
| `final.json` | `engine.final()` |
| `reads.json` | optional: views and a message page read at the end, for the read paths |

A test replays it with `openswarm_engine::replay(config, world, inputs)` and asserts
`compare(events, final, replayed, replayed_final) == None`: every event and the final state equal byte for byte after
`openswarm_proto::canonical`, which writes numbers and strings exactly as Python's `json.dumps` does.

## `echo-parity/`

Made by `gen_echo_parity.py` from the private lab harness at `1e29369b`
(`python3 -I gen_echo_parity.py <lab>/implementation/lab/harness echo-parity`). Its `EchoTask` is the Python twin of the
Rust `EchoWorld`, so the game tests the engine itself: every refusal, budgets and rates, `say` over `team` + public
with an inbox cap (evictions), world timers, team standings, frames and the time-limit close. Test:
`tests/engine.rs::echo_parity_with_the_lab_engine`.

## The market game (`tests/fixtures/lab-market-8/` at the repo root)

A market game the lab's engine played with its own scripted agents, recorded by `tests/parity/record_lab.py`. Test:
`openswarm-world-transport/tests/parity.rs::market_parity_with_the_lab_engine`, which replays it through the engine with the `market` world
program from `py/openswarm` (a `ProgramWorld`). The engine, not the world, owns everything in the stream but `task.*`
events and scores, so a mismatch in `score`, `task.refused`, `open`/`close`/`teams`/`msg` posts is an engine bug, and
one in a market post is a world bug. Differences by design: `DIFFERENCES.md` there (none today).

Known differences from the lab engine, by design: a world's view never replaces an engine key (the lab only enforces it
for bundles); a world's accepted-action fields never replace `ok, actionsLeft, cursor, heldMs`; frame ids, colours and
digests are matched strictly (the lab's regexes also accept one trailing newline). None of these show in an honest
market game.
