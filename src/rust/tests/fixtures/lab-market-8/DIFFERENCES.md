# lab-market-8: differences between the lab's record and OpenSwarm's replay

**None.** `crates/openswarm-world-transport/tests/parity.rs` compares every event and the final state byte for byte after
canonical JSON, with no normalisation on either side.

## The fixture

Recorded by `tests/parity/record_lab.py` with the lab's own engine (`tasks/engine.py`), `market` task and scripted
agents (`tasks/scripted.py`) from the lab harness (`OPENSWARM_LAB_HARNESS`), under Python 3.12:

    OPENSWARM_LAB_HARNESS=<lab>/implementation/lab/harness python3.12 -I tests/parity/record_lab.py

8 agents (`zi`, `patient`, `taker`, `hostile`, `zi`, `patient`, `taker`, `zi`), 2 teams of 4, a team + public channel,
120 game seconds, closed by the time limit. 125 inputs, 296 events, 22 trades, 17 refusals (the hostile agent's bad
fields, an unknown action, raw non-JSON, and 11 action names whose `repr` Python escapes or keeps: U+00A0, U+00AD,
U+0085, U+200B, U+2028, U+E000, U+0378, U+E0001, DEL, `déjà`, an emoji).

## How the record was made (not differences in the engine)

- **No wall clock.** A discrete-event loop stands in for the lab's arena service (`tasks/service.py`): every request
  takes 1 ms of game time, an early action is held up to 6 s for its rate as the service does, waits park until a
  topic changes or they time out, and engine timers fire when due. The service delays broadcast wakes by up to 250 ms;
  the loop does not. This only changes when a bot acts, never what the engine does with an input, and the parity test
  checks the engine against the input log, not the bots.
- **The hostile agent's HTTP attacks** (oversized body → 413, wrong key / forged relay header → 403, the view flood)
  never reach the engine in the lab either; the loop answers them as the service does. Its non-JSON body reaches the
  engine as `{"a": null}`, as in the service.
- **Python's Unicode table.** `repr` escapes what `str.isprintable()` rejects, which depends on the Python's Unicode
  version. The engine's table (`crates/openswarm-engine/src/py_printable.rs`) is Python 3.12's (Unicode 15.0.0); a
  record made with another Python can differ only for code points assigned between Unicode versions.
