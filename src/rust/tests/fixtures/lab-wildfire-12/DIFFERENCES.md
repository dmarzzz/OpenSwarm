# lab-wildfire-12: differences between the lab's record and OpenSwarm's replay

**None.** `crates/openswarm-engine/tests/parity.rs` (`parity_wildfire`) replays `inputs.jsonl` through the Rust engine hosting the
ported world `wildfire` (`py/openswarm/src/openswarm/worlds/`) and compares every event and the final state byte for byte
after canonical JSON, with no normalisation on either side. First passing run: 2026-10-13, lane codex/rust-worlds,
Python 3.12.13, lab reference 1e29369b.

## The fixture

Recorded by `tests/parity/record_lab.py --task wildfire` with the lab's own engine and scripted bots at commit
1e29369b4a48934dd6d9d6c537dbccfbc2944ff2 (see `tests/fixtures/README.md` for the configuration). Never regenerated
silently: a change to this golden is a deliberate, stated change to the recorded game.
