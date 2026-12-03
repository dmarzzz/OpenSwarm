"""The world state record's SDK side (OpenSwarm #8 A12): the `state` op answers a world's `state()`, an accepted action
answers its `diff()` when the run records state (the config has a `state` object), and the diffs are merge patches
that rebuild every move's state from the snapshot before it. The tic-tac-toe test world is the fixture the end-to-end
journey runs (`src/rust/tests/fixtures/world-state/`); pixels is the E2E-2 world."""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest
from openswarm.host import Host, load_world
from openswarm.testing import FakeEngine
from openswarm.world import MAX_STATE, World, merge_patch, state_digest

RUST = Path(__file__).resolve().parents[3]
TICTACTOE = str(RUST / "tests" / "fixtures" / "world-state" / "tictactoe.py") + ":TicTacToe"
PIXELS = str(RUST.parents[0] / "worlds" / "pixels" / "world" / "task.py") + ":Pixels"
RECORD = {"every": 4, "maxBytes": 262144}


def play(world: str, config: dict[str, Any], moves: int) -> tuple[FakeEngine, list[tuple[dict, dict | None]]]:
    """Play scripted moves; after each accepted one, (the world's state, the diff its answer carried)."""
    eng = FakeEngine(load_world(world), config)
    eng.open()
    out: list[tuple[dict, dict | None]] = []
    t = 0
    while len(out) < moves and t < 600_000:
        t += 100
        for agent in eng.agents:
            if len(out) == moves:
                break
            move = eng.view(agent, t).get("stubMove")
            if move and eng.act(t, agent, move)["ok"]:
                out.append((eng.world_state()["state"], eng.last_diff))
    return eng, out


@pytest.mark.parametrize(
    ("world", "config"),
    [
        (TICTACTOE, {"agents": 2, "seed": 1, "durationS": 600, "stubMoves": True}),
        (PIXELS, {"agents": 4, "seed": "s", "durationS": 600, "teams": "all", "stubMoves": True}),
        (PIXELS, {"agents": 3, "seed": "s", "durationS": 600, "stubMoves": True, "params": {"shared": False}}),
    ],
)
def test_every_move_rebuilds_from_the_open_snapshot_and_the_diffs(world: str, config: dict[str, Any]) -> None:
    eng, moves = play(world, dict(config, state=RECORD), 60)
    assert len(moves) == 60
    start = FakeEngine(load_world(world), dict(config, state=RECORD))
    start.open()
    state = start.world_state()["state"]
    for i, (want, diff) in enumerate(moves, 1):
        assert diff is not None, f"move {i} answered no diff"
        state = merge_patch(state, diff)
        assert state == want, f"move {i}"
        assert state_digest(state) == state_digest(want)


def test_no_diff_unless_the_run_records_state() -> None:
    _, moves = play(TICTACTOE, {"agents": 2, "seed": 1, "stubMoves": True}, 3)
    assert [d for _, d in moves] == [None, None, None], "an act answer is as it was without a state object"


def test_a_world_without_state_answers_none_and_a_large_one_is_skipped() -> None:
    class Plain(World):
        name = "plain"

    class Huge(World):
        name = "huge"

        def state(self) -> dict[str, Any]:
            return {"x": "y" * 300_000}

    def ask(cls: type[World], **req: Any) -> dict[str, Any]:
        host = Host(cls)
        host.handle({"id": 1, "op": "hello", "api": 1, "config": {"agents": 1}})
        return host.handle(dict({"id": 2, "op": "state"}, **req))

    assert ask(Plain) == {"id": 2, "ok": True, "result": None, "effects": []}
    huge = ask(Huge, max=MAX_STATE)["result"]
    assert huge == {"skipped": "too-large", "bytes": 300_008}
    assert ask(Huge, max=1024)["result"]["skipped"] == "too-large"


def test_state_and_diff_are_reads_and_a_failing_diff_never_fails_the_action() -> None:
    class Bad(World):
        name = "bad"

        def actions(self) -> dict[str, str]:
            return {"go": "go"}

        def act(self, t: int, agent: str, action: str, body: dict[str, Any]) -> tuple[bool, dict[str, Any] | str]:
            return True, {}

        def state(self) -> dict[str, Any]:
            self.eng.post("arena", "x", "a state that writes")
            return {}

        def diff(self) -> dict[str, Any]:
            raise RuntimeError("no diff today")

    host = Host(Bad)
    host.handle({"id": 1, "op": "hello", "api": 1, "config": {"agents": 1, "state": RECORD}})
    act = host.handle({"id": 2, "op": "act", "agent": "agent-1", "action": "go", "body": {"a": "go"}})
    assert act["ok"] and act["result"]["accepted"] is True
    assert act["result"]["diffSkipped"] == "world error: RuntimeError"
    state = host.handle({"id": 3, "op": "state"})
    assert state["ok"] is False and "may not schedule, emit or score" in state["error"]


def test_merge_patch_is_rfc_7396() -> None:
    assert merge_patch({"a": "b", "c": {"d": "e", "f": "g"}}, {"a": "z", "c": {"f": None}}) == {
        "a": "z",
        "c": {"d": "e"},
    }
    assert merge_patch({"a": [1]}, {"a": [2]}) == {"a": [2]}
    assert merge_patch({"a": 1}, ["x"]) == ["x"]
    assert state_digest({"b": 1, "a": "é"}) == state_digest({"a": "é", "b": 1})


def test_a_world_that_keeps_data_in_self_state_has_no_record() -> None:
    class Data(World):
        name = "data"

        def setup(self) -> None:
            self.state = {"mine": 1}  # type: ignore[assignment]  # pyright: ignore[reportAttributeAccessIssue]

    host = Host(Data)
    host.handle({"id": 1, "op": "hello", "api": 1, "config": {"agents": 1}})
    host.handle({"id": 2, "op": "setup", "t": 0})
    assert host.handle({"id": 3, "op": "state"}) == {"id": 3, "ok": True, "result": None, "effects": []}
