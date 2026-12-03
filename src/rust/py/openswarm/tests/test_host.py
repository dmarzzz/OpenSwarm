"""The world program over real stdio: `python -m openswarm.host <world>` as a subprocess."""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

import pytest
from openswarm.bundle import canonical
from openswarm.testing import FakeEngine, Program
from openswarm.world import Eng, World, WorldError

BAD_WORLD = """
from openswarm.world import World


class Bad(World):
    name = "bad"

    def setup(self):
        print("a stray print must not reach the protocol")

    def act(self, t, agent, action, body):
        raise RuntimeError("boom in act")

    def view(self, agent, t):
        return {"big": "x" * 70000}

    def actions(self):
        return {"go": '{"a":"go"}'}
"""

HELLO = {"op": "hello", "api": 1, "config": {"agents": 2, "seed": 1, "durationS": 10}}


def market_game() -> list[tuple[str, str]]:
    with Program("market") as prog:
        f = FakeEngine(prog, {"agents": 8, "seed": 7, "durationS": 120}).play("greedy")
        assert f["world_final"]["trades"] > 10
        assert prog.close() == 0
        return prog.transcript


def test_market_game_over_stdio_is_deterministic():
    first, second = market_game(), market_game()
    assert len(first) > 1000
    assert first == second  # every request and every answer line, byte for byte


def test_stdio_matches_in_process():
    with Program("market") as prog:
        over_stdio = FakeEngine(prog, {"agents": 8, "seed": 7, "durationS": 60}).play("random")
    in_process = FakeEngine("market", {"agents": 8, "seed": 7, "durationS": 60}).play("random")
    assert over_stdio == in_process


@pytest.fixture
def bad(tmp_path: Path):
    """The hostile world as a custom bundle, run the way the guest runs one: `--bundle DIR --entry M:C`."""
    doc = {
        "schema": "openswarm.world-bundle.v1",
        "manifest": {"name": "bad", "entry": "bad_world:Bad", "api": 1},
        "files": {"bad_world.py": BAD_WORLD},
    }
    (tmp_path / "bundle.json").write_bytes(canonical(doc))
    with Program(["--bundle", str(tmp_path), "--entry", "bad_world:Bad"]) as prog:
        yield prog


def test_legacy_positional_file_target_still_loads(tmp_path: Path):
    """The record crate's `dev` resolution passes `path/to/file.py:Class` positionally; it stays until it moves."""
    path = tmp_path / "bad_world.py"
    path.write_text(BAD_WORLD)
    with Program([f"{path}:Bad"]) as prog:
        assert ask(prog, dict(HELLO, id=1))["result"]["name"] == "bad"
        assert prog.close() == 0


def ask(prog: Program, req: dict) -> dict:
    return json.loads(prog.send_line(json.dumps(req)))


def test_robustness(bad: Program):
    assert json.loads(bad.send_line("{not json")) == {"id": None, "ok": False, "error": "not JSON"}
    assert json.loads(bad.send_line("[1,2]")) == {"id": None, "ok": False, "error": "a request is a JSON object"}
    for const in ("NaN", "Infinity", "-Infinity"):
        line = bad.send_line('{"id":' + const + ',"op":"wat"}')
        assert json.loads(line, parse_constant=pytest.fail) == {"id": None, "ok": False, "error": "not JSON"}
    assert ask(bad, {"id": 1, "op": "setup"}) == {"id": 1, "ok": False, "error": "WorldError: hello first"}
    hello = ask(bad, dict(HELLO, id=2))
    assert hello["ok"] and hello["result"]["name"] == "bad" and hello["result"]["stub"] is False
    assert ask(bad, dict(HELLO, id=3)) == {"id": 3, "ok": False, "error": "WorldError: hello was already said"}
    assert ask(bad, {"id": 4, "op": "explode"}) == {"id": 4, "ok": False, "error": "unknown op 'explode'"}
    assert ask(bad, {"id": 5, "op": "setup", "t": 0}) == {"id": 5, "ok": True, "result": None, "effects": []}
    act = {"id": 6, "op": "act", "t": 5, "agent": "agent-1", "action": "go", "body": {}}
    assert ask(bad, act) == {"id": 6, "ok": False, "error": "RuntimeError: boom in act"}
    assert ask(bad, dict(act, id=7, agent="agent-9")) == {
        "id": 7,
        "ok": False,
        "error": "ValueError: unknown agent 'agent-9'",
    }
    view = ask(bad, {"id": 8, "op": "view", "t": 5, "agent": "agent-1"})
    assert view == {"id": 8, "ok": False, "error": "WorldError: view must answer an object of at most 65536 bytes"}
    assert ask(bad, {"id": 9, "op": "scores"}) == {
        "id": 9,
        "ok": True,
        "result": {"agent-1": 0, "agent-2": 0},
        "effects": [],
    }
    assert bad.proc.poll() is None  # still alive after every error
    assert bad.close() == 0


def test_bad_world_target_exits_with_usage():
    r = subprocess.run([sys.executable, "-m", "openswarm.host", "nowhere"], capture_output=True, text=True, timeout=30)
    assert r.returncode == 2 and r.stdout == ""
    # the usage line names every registered world, so it grows as worlds land; check its shape and two anchors
    assert "a world is a built-in name (" in r.stderr and ", market, " in r.stderr
    assert ") or path/to/file.py:ClassName" in r.stderr


def test_effects_come_back_with_the_answer():
    with Program("echo") as prog:
        assert ask(prog, dict(HELLO, id=1))["ok"]
        assert ask(prog, {"id": 2, "op": "setup", "t": 0})["ok"]
        ans = ask(prog, {"id": 3, "op": "act", "t": 7, "agent": "agent-2", "action": "ping", "body": {"x": 5}})
    assert ans == {
        "id": 3,
        "ok": True,
        "result": {"accepted": True, "out": {"x": 5, "pings": 1}},
        "effects": [
            {
                "emit": {
                    "actor": "agent-2",
                    "kind": "task.ping",
                    "data": {"x": 5, "pings": 1},
                    "wake": [["agent-2", "mine"]],
                }
            }
        ],
    }


def test_stub_reads_its_own_stream():
    with Program("commons") as prog:
        assert ask(prog, dict(HELLO, id=1))["ok"]
        assert ask(prog, {"id": 2, "op": "setup", "t": 0})["ok"]
        view = {"cursor": 4, "yourContribution": None, "lastRound": None}
        req = {"op": "stub", "t": 0, "agent": "agent-1", "view": view, "policy": "random"}
        a, b = ask(prog, dict(req, id=3)), ask(prog, dict(req, id=4))
    assert a["ok"] and a["result"] == b["result"] and a["effects"] == []
    from openswarm.det import Rng

    assert a["result"] == {"a": "contribute", "amount": Rng(1, "stub", "agent-1", 4).between(0, 10)}


def test_fake_engine_passes_complete_action_body():
    class BodyWorld(World):
        name = "body"

        def actions(self):
            return {"go": '{"a":"go"}'}

        def act(self, t, agent, action, body):
            return True, dict(body)

    engine = FakeEngine(BodyWorld, {"agents": 1, "durationS": 10})
    engine.open()
    body = {"a": "go", "x": 5}
    reply = engine.act(1, "agent-1", body)
    assert reply == {"a": "go", "x": 5, "ok": True}
    assert body == {"a": "go", "x": 5}


@pytest.mark.parametrize("due", [-1, 70_001])
def test_sdk_refuses_timer_outside_rust_host_window(due: int):
    engine = Eng({"agents": 1, "durationS": 10}, "test")
    with pytest.raises(WorldError, match=r"between 0 and duration_ms \+ 60000"):
        engine.at(due, "tick")
    assert engine.fx == []


@pytest.mark.parametrize("due", [0, 70_000])
def test_sdk_accepts_timer_window_endpoints(due: int):
    engine = Eng({"agents": 1, "durationS": 10}, "test")
    engine.at(due, "tick")
    assert engine.fx == [{"at": {"t": due, "kind": "tick", "payload": None}}]
