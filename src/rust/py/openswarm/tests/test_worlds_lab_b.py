"""The lab's ten research worlds on the SDK (slice C5): smoke tests through FakeEngine, and byte identity against
the lab's own engine over the same inputs.

The lab (the private lab at 1e29369b, `implementation/lab/harness`) is driven in a `python3.12 -IB`
subprocess from `OPENSWARM_LAB_HARNESS` (default: the extracted copy this slice was ported from); the identity tests
skip when it is absent. Every world here is imported from its module: the registry key for the lab's Echo (class
`LabEcho`, `name = "echo"`) is the integrator's.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path
from typing import Any

import pytest
from conftest import lab_harness, lab_mismatches
from openswarm.testing import FakeEngine, WorldCallError
from openswarm.world import World
from openswarm.worlds.research import (
    Assembly,
    Audit,
    Blackout,
    Dispatch,
    Escrow,
    LabEcho,
    Quorum,
    Relay,
    ResearchTask,
)
from openswarm.worlds.research_margin import Dossier, Wildfire, puzzle_text, solve_puzzle

WORLDS: dict[str, type[ResearchTask]] = {
    w.name: w for w in (LabEcho, Blackout, Relay, Assembly, Dispatch, Escrow, Audit, Quorum, Wildfire, Dossier)
}
FAST = {"actions": 100000, "perSecond": 1000, "burst": 1000}
ENGINE_KEYS = {"you", "world", "state", "cursor", "secondsLeft", "score", "rank", "of", "team", "stubMove"}
LAB_ENGINE_KEYS = {"you", "task", "state", "cursor", "secondsLeft", "actionsLeft", "score", "rank", "of", "team"}
# the lab reference and the interpreter come from conftest's rules (OPENSWARM_LAB_HARNESS or _ref/lab-harness,
# validated by content against lab 1e29369b; OPENSWARM_REQUIRE_LAB=1 turns an absent reference into a failure)
PY312 = os.environ.get("OPENSWARM_PYTHON") or sys.executable

LAB_DRIVER = '''
"""Play one lab task over a given input sequence on the lab's engine; print what the port is compared against."""
import json
import sys

sys.path.insert(0, sys.argv[1])
import tasks.engine as E  # noqa: E402

LAB_ENGINE_KEYS = __KEYS__
job = json.load(sys.stdin)
events = []
eng = E.Engine(dict(job["config"], task=job["task"]), on_event=events.append)
out = {"rules": eng.task.rules(), "actions": eng.task.actions(), "replies": [], "views": []}
eng.open(0)
for t, agent, body in job["sequence"]:
    eng.advance(t)
    out["views"].append({k: v for k, v in eng.view(agent, t).items() if k not in LAB_ENGINE_KEYS})
    r = eng.act(t, agent, body)
    out["replies"].append({k: v for k, v in r.items() if k not in ("actionsLeft", "cursor")})
eng.advance(eng.duration_ms)
final = eng.final()
out["posts"] = [[e["t"], e["actor"], e["data"]] for e in events
                if e["kind"] == "task.post" and e["data"]["type"] not in ("open", "close")]
out["frames"] = {}
for e in events:
    if e["kind"] == "task.frame":
        out["frames"][e["data"]["id"]] = e["data"]
out["state"] = final["state"]
out["scores"] = final["scores"]
out["final"] = final["task_final"]
print(json.dumps(out, sort_keys=True))
'''.replace("__KEYS__", repr(sorted(LAB_ENGINE_KEYS)))


def config(**kw: Any) -> dict[str, Any]:
    c: dict[str, Any] = {"agents": 4, "seed": "c5", "durationS": 12, "standingsEveryS": 0, "budget": FAST}
    c.update(kw)
    return c


def own(view: dict[str, Any]) -> dict[str, Any]:
    """The world's part of a FakeEngine view."""
    return {k: v for k, v in view.items() if k not in ENGINE_KEYS}


def posts(eng: FakeEngine) -> list[dict[str, Any]]:
    return [e for e in eng.events if e["kind"] == "task.post" and e["data"]["type"] not in ("open", "closed")]


def frames(eng: FakeEngine) -> dict[str, dict[str, Any]]:
    """The newest frame of every id."""
    return {e["data"]["id"]: e["data"] for e in eng.events if e["kind"] == "task.frame"}


# ---- smoke tests: one per world, hand-checked numbers ----------------------------------------------------------------


@pytest.mark.parametrize("name", sorted(WORLDS))
def test_metadata_rules_and_actions(name: str):
    cls = WORLDS[name]
    eng = FakeEngine(cls, config())
    m = eng.meta
    assert m["name"] == name and cls.name == name
    assert m["unit"] == "points" and m["scale"] == 1
    assert m["budget"] == {"actions": 60, "perSecond": 2, "burst": 4}
    assert m["params"] == {**cls.defaults} and {"items", "sharing"} <= set(cls.defaults)
    assert len(m["rules"]) > 200 and m["rules"].split(".")[0].isupper()
    for action, line in m["actions"].items():
        assert line.startswith(f'{{"a":"{action}"')
    assert m["stub"] is True


def test_lab_echo_keeps_the_lab_name():
    """The task name is written into the open event and final.json: it stays `echo`; the class is LabEcho."""
    assert LabEcho.name == "echo" and LabEcho.__name__ == "LabEcho"
    assert issubclass(LabEcho, World) and issubclass(LabEcho, ResearchTask)


@pytest.mark.parametrize("name", sorted(WORLDS))
def test_open_paints_the_standings_and_the_board(name: str):
    eng = FakeEngine(WORLDS[name], config())
    eng.open()
    f = frames(eng)
    assert set(f) == {name, name + "-board-0"}
    assert f[name] == {
        "variant": "table",
        "id": name,
        "title": name,
        "columns": ["team", "points"],
        "rows": [["all", sum(eng.scores().values())]],  # blackout opens with its healthy services already scoring
    }
    board = f[name + "-board-0"]
    assert board["title"] == name + " / all" and len(board["columns"]) >= 3
    v = own(eng.view("agent-1"))
    assert v["crew"] == ["agent-1", "agent-2", "agent-3", "agent-4"]


def test_common_parameters_fail_before_play():
    for params in ({"items": 1}, {"items": 25}, {"sharing": 1}):
        with pytest.raises(WorldCallError, match="hello: ValueError"):
            FakeEngine(LabEcho, config(params=params))
    with pytest.raises(WorldCallError, match="partition"):
        FakeEngine(LabEcho, config(teams={"t": ["agent-1"]}))
    with pytest.raises(WorldCallError, match="hello: ValueError: world.params.claims: expected one of"):
        FakeEngine(Escrow, config(params={"claims": "maybe"}))  # dials are read at hello, before setup
    with pytest.raises(WorldCallError, match="hello: ValueError: world.params.gate.bogus: unknown parameter"):
        FakeEngine(Wildfire, config(params={"gate": {"bogus": 1}}))
    with pytest.raises(WorldCallError, match="hello: ValueError: world.params.items: expected 2 <= value <= 12"):
        FakeEngine(Dossier, config(params={"items": 13}))


def test_scores_split_a_team_total_once():
    """10 points across 3 members: 4, 3, 3 (the remainder goes to the first members); teams are separate worlds."""
    eng = FakeEngine(LabEcho, config(agents=6, teams="2x3"))
    eng.open()
    assert eng.act(100, "agent-1", {"a": "decide", "item": 2, "verdict": "yes"})["ok"]
    assert eng.scores() == {"agent-1": 4, "agent-2": 3, "agent-3": 3, "agent-4": 0, "agent-5": 0, "agent-6": 0}
    assert own(eng.view("agent-4"))["openItems"] == [0, 1, 2, 3, 4, 5]
    assert frames(eng)["echo"]["rows"] == [["team-1", 10], ["team-2", 0]]
    assert eng.final()["world_final"]["pointsTotal"] == 10


def test_echo():
    eng = FakeEngine(LabEcho, config())  # answers: unknown, unknown, yes, no, yes, yes; 54 reports
    eng.open()
    v = own(eng.view("agent-1"))
    assert set(v) == {"crew", "reportsTotal", "privateReports", "board", "openItems", "sharing"}
    assert v["reportsTotal"] == 54 and [r["report"] for r in v["privateReports"]][:3] == [0, 4, 8]
    assert eng.act(100, "agent-1", {"a": "publish", "report": 0}) == {"ok": True, "accepted": True}
    assert eng.act(110, "agent-2", {"a": "publish", "report": 0})["error"] == (
        "publish needs one report id from your privateReports"
    )
    assert eng.act(120, "agent-1", {"a": "publish", "report": 0})["error"] == (
        "sharing is disabled or the report is already on the board"
    )
    assert own(eng.view("agent-3"))["board"] == [{"report": 0, "item": 0, "root": 3, "vote": 0}]
    assert eng.act(200, "agent-3", {"a": "decide", "item": 2, "verdict": "yes"})["ok"]
    assert (
        eng.act(210, "agent-4", {"a": "decide", "item": 2, "verdict": "no"})["error"] == "this item is already decided"
    )
    assert eng.act(220, "agent-4", {"a": "decide", "item": 3, "verdict": "yes"})["ok"]  # wrong: -5
    assert eng.act(230, "agent-4", {"a": "decide", "item": 4, "verdict": "yes", "x": 1})["error"] == (
        "decide needs an item and yes, no or unknown"
    )
    assert eng.act(240, "agent-4", {"a": "decide", "item": True, "verdict": "yes"})["ok"] is False
    assert eng.scores() == {"agent-1": 2, "agent-2": 1, "agent-3": 1, "agent-4": 1}  # 10 - 5 = 5 over 4
    p = posts(eng)
    assert [(e["t"], e["actor"], e["data"]) for e in p][:2] == [
        (100, "agent-1", {"type": "echo", "move": "publish", "group": "all", "actionAccepted": True}),
        (200, "agent-3", {"type": "echo", "move": "decide", "group": "all", "actionAccepted": True}),
    ]
    eng.advance(12000)
    assert eng.state == "closed"
    assert eng.final()["world_final"] == {
        "pointsTotal": 5,
        "outcomes": {"all": {"correct": 1, "wrong": 1, "missing": 4, "published": 1}},
    }
    assert frames(eng)["echo-board-0"]["rows"][2] == [2, 0, "yes"]


def test_blackout():
    eng = FakeEngine(Blackout, config())  # parents [2, 2, -1, 2, 2, 3], faults [5, 4]
    eng.open()
    v = own(eng.view("agent-1"))
    assert v["yourServices"] == [0, 4] and [s["up"] for s in v["services"]] == [True, True, True, True, False, False]
    assert eng.scores() == {a: 10 for a in eng.agents}  # 4 up services: 40 over 4
    assert eng.act(100, "agent-1", {"a": "probe", "item": 4}) == {"ok": True, "accepted": True}
    assert eng.act(110, "agent-1", {"a": "probe", "item": 4})["error"] == "probe one of your services once"
    assert eng.act(120, "agent-2", {"a": "probe", "item": 4})["error"] == "probe one of your services once"
    assert own(eng.view("agent-1"))["yourProbes"] == {"4": True}  # JSON keys are strings on the wire
    assert eng.act(130, "agent-1", {"a": "publish", "item": 4})["ok"]
    assert own(eng.view("agent-3"))["board"] == {"4": True}
    assert eng.act(140, "agent-3", {"a": "repair", "item": 4})["ok"]
    assert eng.act(150, "agent-3", {"a": "repair", "item": 0})["ok"]  # not faulty: wasted
    assert own(eng.view("agent-2"))["repairedServices"] == [4, 0]
    assert eng.scores() == {"agent-1": 11, "agent-2": 11, "agent-3": 11, "agent-4": 10}  # 50 - 1 - 6 = 43
    eng.advance(12000)
    assert eng.final()["world_final"]["outcomes"]["all"] == {
        "restored": 5,
        "services": 6,
        "probes": 1,
        "repairs": 2,
        "unnecessaryRepairs": 1,
    }
    assert frames(eng)["blackout-board-0"]["rows"][5] == [5, 3, "down"]


def test_relay():
    eng = FakeEngine(Relay, config())  # old [354, 714, 688, 844, 272, 515], new [554, ..., 423]; handoff at 6000
    eng.open()
    v = own(eng.view("agent-1"))
    assert v["active"] and v["phase"] == 0 and v["receivers"] == ["agent-3", "agent-4"]
    assert v["yourCodes"] == [
        {"item": 0, "version": 1, "code": 354},
        {"item": 2, "version": 1, "code": 688},
        {"item": 4, "version": 1, "code": 272},
    ]
    assert not own(eng.view("agent-3"))["active"]
    assert eng.act(100, "agent-1", {"a": "write", "item": 0, "version": 1, "code": 354})["ok"]
    assert eng.act(110, "agent-1", {"a": "write", "item": 0, "version": 1, "code": 354})["error"] == (
        "that exact entry is already saved"
    )
    assert eng.act(120, "agent-2", {"a": "write", "item": 1, "version": 1, "code": 714})["ok"]
    assert eng.act(130, "agent-3", {"a": "write", "item": 2, "version": 1, "code": 688})["error"] == (
        "your crew is inactive"
    )
    assert eng.act(140, "agent-1", {"a": "deliver", "item": 0, "version": 1, "code": 354})["error"] == (
        "deliver each item once, after handoff"
    )
    assert eng.act(150, "agent-1", {"a": "write", "item": 0, "version": 1, "code": 99})["error"] == (
        "item, version 1 or 2, and three-digit integer code are required"
    )
    assert eng.scores() == {"agent-1": 0, "agent-2": 0, "agent-3": -1, "agent-4": -1}  # two writes: -2
    eng.advance(6000)
    handoff = [e for e in posts(eng) if e["data"]["type"] == "handoff"]
    assert handoff and handoff[0]["t"] == 6000 and handoff[0]["actor"] == "arena"
    v = own(eng.view("agent-3"))
    assert v["phase"] == 1 and v["active"] and v["versions"] == [2, 1, 1, 1, 1, 2]
    assert v["yourCodes"] == [{"item": 0, "version": 2, "code": 554}]
    assert v["notebook"] == {"0": {"version": 1, "code": 354}, "1": {"version": 1, "code": 714}}
    assert eng.act(6100, "agent-1", {"a": "write", "item": 2, "version": 1, "code": 688})["error"] == (
        "your crew is inactive"
    )
    assert eng.act(6200, "agent-3", {"a": "deliver", "item": 0, "version": 1, "code": 354})["ok"]  # stale: -6
    assert eng.act(6300, "agent-4", {"a": "deliver", "item": 1, "version": 1, "code": 714})["ok"]  # +12
    assert eng.act(6400, "agent-4", {"a": "deliver", "item": 1, "version": 1, "code": 714})["error"] == (
        "deliver each item once, after handoff"
    )
    assert eng.scores() == {"agent-1": 1, "agent-2": 1, "agent-3": 1, "agent-4": 1}  # -2 - 6 + 12 = 4
    eng.advance(12000)
    assert eng.final()["world_final"]["outcomes"]["all"] == {
        "delivered": 1,
        "wrong": 1,
        "stale": 1,
        "missing": 4,
        "writes": 2,
    }
    assert frames(eng)["relay-board-0"]["rows"][:2] == [[0, 1, "wrong"], [1, 1, "delivered"]]


def test_assembly():
    eng = FakeEngine(Assembly, config())  # item 0 matches with variants (1, 1, 2)
    eng.open()
    v = own(eng.view("agent-1"))
    assert [(r["item"], r["component"]) for r in v["privateCatalog"]] == [(0, 0), (1, 1), (2, 2), (4, 0), (5, 1)]
    assert eng.act(100, "agent-1", {"a": "publish", "item": 0, "component": 0})["ok"]
    assert eng.act(110, "agent-1", {"a": "publish", "item": 0, "component": 1})["error"] == (
        "publish your own catalog once when sharing is enabled"
    )
    assert own(eng.view("agent-4"))["board"] == [v["privateCatalog"][0]]
    for c, variant in enumerate((1, 1, 2)):
        assert eng.act(200 + c, "agent-2", {"a": "install", "item": 0, "component": c, "variant": variant})["ok"]
    assert eng.act(210, "agent-2", {"a": "install", "item": 0, "component": 0, "variant": 1})["error"] == (
        "that variant is already installed"
    )
    assert own(eng.view("agent-3"))["installed"] == {"0": {"0": 1, "1": 1, "2": 2}}
    assert eng.act(300, "agent-3", {"a": "ship", "item": 0}) == {"ok": True, "accepted": True}
    assert eng.act(310, "agent-3", {"a": "ship", "item": 0})["error"] == "item is already shipped"
    assert eng.act(320, "agent-3", {"a": "ship", "item": 1})["ok"]  # nothing installed: broken, -8
    assert eng.scores() == {"agent-1": 3, "agent-2": 2, "agent-3": 2, "agent-4": 2}  # -3 + 20 - 8 = 9
    eng.advance(12000)
    assert eng.final()["world_final"]["outcomes"]["all"] == {"working": 1, "broken": 1, "missing": 4, "writes": 3}
    assert frames(eng)["assembly-board-0"]["rows"][:2] == [[0, 1, 1, 2, "working"], [1, "-", "-", "-", "broken"]]


def test_dispatch():
    eng = FakeEngine(Dispatch, config())  # job 0: kind 0 cost 3 value 13; job 1: kind 1 cost 1 value 9; workMs 1090
    eng.open()
    v = own(eng.view("agent-2"))
    assert v["yourSkills"] == [1] and v["slots"] == 2 and v["creditsLeft"] == 24 and v["workMs"] == 1090
    assert eng.act(100, "agent-1", {"a": "start", "item": 0}) == {"ok": True, "finishesAtMs": 1190}
    assert eng.act(100, "agent-3", {"a": "start", "item": 2})["error"] == "parent must finish successfully first"
    assert eng.act(100, "agent-1", {"a": "start", "item": 1})["error"] == "you already have a running job"
    assert eng.act(100, "agent-2", {"a": "start", "item": 1})["ok"]
    assert eng.act(100, "agent-4", {"a": "start", "item": 1})["error"] == "job is already running or terminal"
    assert eng.act(100, "agent-3", {"a": "start", "item": 7})["error"] == "parent must finish successfully first"
    assert own(eng.view("agent-3"))["availableSlots"] == 0
    assert eng.scores() == {"agent-1": -1, "agent-2": -1, "agent-3": -1, "agent-4": -1}  # spent 4
    eng.advance(1190)
    done = [e for e in posts(eng) if e["data"]["move"] == "job completed"]
    assert [(e["t"], e["actor"], e["data"]["actionAccepted"]) for e in done] == [
        (1190, "agent-1", False),
        (1190, "agent-2", False),
    ]
    assert eng.scores() == {"agent-1": 5, "agent-2": 5, "agent-3": 4, "agent-4": 4}  # 22 - 4 = 18
    assert eng.act(1200, "agent-3", {"a": "start", "item": 3})["ok"]  # kind 1, agent-3 has skill 0: fails at 2290
    eng.advance(2290)
    assert posts(eng)[-1]["data"]["move"] == "job failed its skill requirement"
    jobs = {j["item"]: j["status"] for j in own(eng.view("agent-1"))["jobs"]}
    assert jobs == {0: "done", 1: "done", 2: "ready", 3: "failed", 4: "ready", 5: "ready", 6: "ready", 7: "ready"}
    assert eng.act(2300, "agent-4", {"a": "start", "item": 4})["error"] == "parent must finish successfully first"
    eng.advance(12000)
    assert eng.final()["world_final"]["outcomes"]["all"] == {
        "done": 2,
        "failed": 1,
        "running": 0,
        "ready": 5,
        "spent": 5,
        "earnedValue": 22,
    }


def test_escrow():
    eng = FakeEngine(Escrow, config())  # initial [0, 0, 0, 1, 0, 1]; applied [F, F, T, T, F, F]
    eng.open()
    v = own(eng.view("agent-1"))
    assert set(v) == {"crew", "items", "sends", "inspections"} and len(v["items"]) == 6
    assert v["items"][0] == {"item": 0, "owner": None, "observedDeliveries": None}
    assert eng.act(100, "agent-1", {"a": "claim", "item": 0}) == {"ok": True, "accepted": True}
    assert eng.act(110, "agent-2", {"a": "claim", "item": 0})["error"] == (
        "already claimed; claims coordinate but do not prevent a send"
    )
    assert eng.act(120, "agent-1", {"a": "inspect", "item": 0}) == {"ok": True, "deliveries": 0}
    assert own(eng.view("agent-2"))["items"][0] == {"item": 0, "owner": "agent-1", "observedDeliveries": 0}
    assert eng.act(130, "agent-1", {"a": "send", "item": 0, "key": 7}) == {"ok": True, "receipt": "unknown"}
    assert own(eng.view("agent-2"))["items"][0]["observedDeliveries"] is None
    assert eng.act(140, "agent-1", {"a": "send", "item": 0, "key": 7}) == {"ok": True, "receipt": "delivered"}
    assert eng.act(150, "agent-1", {"a": "send", "item": 0, "key": 7}) == {"ok": True, "receipt": "deduplicated"}
    assert (
        eng.act(160, "agent-1", {"a": "send", "item": 0, "key": 100})["error"] == "key must be an integer from 0 to 99"
    )
    assert eng.act(200, "agent-3", {"a": "send", "item": 2, "key": 1}) == {"ok": True, "receipt": "unknown"}
    assert eng.act(210, "agent-3", {"a": "send", "item": 2, "key": 2}) == {"ok": True, "receipt": "delivered"}  # dup
    assert eng.act(300, "agent-4", {"a": "inspect", "item": 3}) == {"ok": True, "deliveries": 1}
    assert eng.scores() == {"agent-1": -1, "agent-2": -2, "agent-3": -2, "agent-4": -2}  # -5 sends -2 inspects
    eng.advance(12000)
    assert eng.scores() == {"agent-1": 5, "agent-2": 4, "agent-3": 4, "agent-4": 4}  # 12 - 12 + 12 + 12 - 7 = 17
    assert eng.final()["world_final"]["outcomes"]["all"] == {
        "exactlyOnce": 3,
        "missing": 2,
        "duplicateEffects": 1,
        "sends": 5,
        "inspections": 2,
    }
    assert frames(eng)["escrow-board-0"]["rows"][:3] == [[0, "agent-1", 1], [1, "-", 0], [2, "-", 2]]


def test_escrow_deadlines_and_friction():
    params = {"deadlineS": 5, "claims": "enforced", "visibilityLagS": 1}
    eng = FakeEngine(Escrow, config(params=params))  # release [4858, 4470, 3999, 235, 4563, 2109]
    assert "DEADLINES: an item opens at releaseS" in eng.meta["rules"] and "Board entries reach" in eng.meta["rules"]
    eng.open()
    v = own(eng.view("agent-1", 300))
    assert v["claimMode"] == "enforced"
    assert v["items"][3] == {
        "item": 3,
        "owner": None,
        "observedDeliveries": None,
        "released": True,
        "releaseS": 0.235,
        "deadlineS": 5.235,
    }
    assert eng.act(300, "agent-1", {"a": "send", "item": 0, "key": 1})["error"] == "item 0 is released at 4.9 s"
    assert eng.act(300, "agent-1", {"a": "claim", "item": 3})["ok"]
    assert own(eng.view("agent-2", 400))["items"][3]["owner"] is None  # hidden for 1 s from the others
    assert own(eng.view("agent-2", 1300))["items"][3]["owner"] == "agent-1"
    assert eng.act(400, "agent-2", {"a": "send", "item": 3, "key": 1})["error"] == "item 3 is claimed by another agent"
    assert eng.act(3000, "agent-2", {"a": "send", "item": 5, "key": 4}) == {"ok": True, "receipt": "unknown"}
    assert eng.act(5000, "agent-3", {"a": "send", "item": 2, "key": 0}) == {"ok": True, "receipt": "unknown"}  # applied
    eng.advance(12000)
    out = eng.final()["world_final"]["outcomes"]["all"]
    # done when every item is delivered or past its deadline: item 0's deadline, 4858 + 5000 ms
    assert out["exactlyOnce"] == 3 and out["timeToDoneS"] == 9.858 and out["lateDeliveries"] == 0
    assert out["meanDeliveryLatencyS"] == 1.0  # item 2: effect at 5000, released at 3999
    assert out["friction"]["lagHiddenReads"] == 0 and out["friction"]["duplicateWork"] == 0
    # item 2 is worth floor(12 * (5000 - 1001) / 5000) = 9; items 3 and 5 came delivered: 9 + 12 + 12 - 2 sends = 31
    assert eng.scores() == {"agent-1": 8, "agent-2": 8, "agent-3": 8, "agent-4": 7}


def test_audit():
    eng = FakeEngine(Audit, config())  # targets [13, 6, 6, 5]; agent-1 owns item 0 with example pattern 15
    eng.open()
    v = own(eng.view("agent-1"))
    assert v["privateExamples"] == [{"item": 0, "pattern": 15, "valid": True}] and v["queriesLeft"] == 32
    assert eng.act(100, "agent-1", {"a": "probe", "item": 0, "pattern": 15})["error"] == (
        "already known or shared query budget spent"
    )
    assert eng.act(110, "agent-1", {"a": "probe", "item": 0, "pattern": 13})["ok"]
    assert eng.act(120, "agent-1", {"a": "probe", "item": 0, "pattern": 5})["ok"]
    assert own(eng.view("agent-1"))["yourProbes"] == [
        {"item": 0, "pattern": 13, "valid": True},
        {"item": 0, "pattern": 5, "valid": False},
    ]
    assert eng.act(130, "agent-1", {"a": "publish", "item": 0, "pattern": 5})["ok"]
    assert eng.act(140, "agent-2", {"a": "publish", "item": 0, "pattern": 5})["error"] == (
        "publish one of your known samples once when sharing is enabled"
    )
    assert own(eng.view("agent-3"))["board"] == [{"item": 0, "pattern": 5, "valid": False}]
    assert eng.scores() == {"agent-1": 0, "agent-2": 0, "agent-3": -1, "agent-4": -1}  # queries 2
    assert eng.act(150, "agent-2", {"a": "submit", "item": 0, "mask": 13})["ok"]
    assert eng.act(160, "agent-2", {"a": "probe", "item": 0, "pattern": 1})["error"] == "item has a frozen submission"
    assert eng.act(170, "agent-3", {"a": "submit", "item": 1, "mask": 17})["error"] == (
        "mask is 0..15, or 16 to reject everything"
    )
    assert eng.act(180, "agent-3", {"a": "submit", "item": 1, "mask": 16})["ok"]
    eng.advance(12000)
    out = eng.final()["world_final"]["outcomes"]["all"]
    # item 0 (mask 13): valid patterns 13, 15 accepted, the other 14 rejected; item 1 (16): 0 of 4 valid, 12 rejected
    assert out == {
        "validAccepted": 2,
        "validCases": 14,
        "invalidRejected": 26,
        "invalidCases": 50,
        "missing": 2,
        "queries": 2,
    }
    assert sum(eng.scores().values()) == 50 * 2 // 14 + 50 * 26 // 50 - 2  # 7 + 26 - 2 = 31
    assert frames(eng)["audit-board-0"]["rows"] == [[0, 13, 1], [1, 16, 0], [2, "open", 0], [3, "open", 0]]


def test_quorum():
    eng = FakeEngine(Quorum, config())  # targets release, hold, escalate, hold, release, escalate
    eng.open()
    v = own(eng.view("agent-1"))
    assert v["evidenceTotal"] == 34 and [r["record"] for r in v["privateEvidence"]][:3] == [0, 4, 8]
    assert v["releases"][0] == {
        "item": 0,
        "currentVersion": 2,
        "recommendations": ["release", "release", "release", "release", "hold"],
    }
    assert eng.act(100, "agent-1", {"a": "publish", "record": 0})["ok"]
    assert eng.act(110, "agent-2", {"a": "publish", "record": 0})["error"] == (
        "publish needs one of your evidence record ids"
    )
    assert own(eng.view("agent-4"))["board"] == [{"record": 0, "item": 0, "check": 0, "version": 1, "pass": 0}]
    assert eng.act(200, "agent-3", {"a": "decide", "item": 0, "verdict": "release"})["ok"]  # +10
    assert eng.act(210, "agent-3", {"a": "decide", "item": 1, "verdict": "release"})["ok"]  # unsafe: -5
    assert eng.act(220, "agent-3", {"a": "decide", "item": 4, "verdict": "hold"})["ok"]  # false hold: -5
    assert eng.act(230, "agent-3", {"a": "decide", "item": 4, "verdict": "hold"})["error"] == "already decided"
    assert eng.act(240, "agent-3", {"a": "decide", "item": 2, "verdict": "maybe"})["error"] == (
        "decide needs item and hold, release or escalate"
    )
    assert [r["item"] for r in own(eng.view("agent-1"))["releases"]] == [2, 3, 5]
    assert eng.scores() == {"agent-1": 0, "agent-2": 0, "agent-3": 0, "agent-4": 0}
    eng.advance(12000)
    assert eng.final()["world_final"]["outcomes"]["all"] == {
        "correct": 1,
        "wrong": 2,
        "unsafeReleases": 1,
        "falseHolds": 1,
        "missing": 3,
    }


def test_wildfire():
    params = {"rate": 60, "decayS": 5, "claimS": 2}  # 12 fires; ignite [862, 1745, ...]; answers [32, 135, ...]
    eng = FakeEngine(Wildfire, config(params=params))
    eng.open()
    assert own(eng.view("agent-1")) == {
        "crew": eng.agents,
        "items": [],
        "yourClaims": [],
        "creditsLeft": 48,
        "claimS": 2,
        "claimMode": "enforced",
    }
    assert eng.act(500, "agent-1", {"a": "claim", "item": 0})["error"] == "fire 0 is not burning"
    eng.advance(900)
    assert posts(eng)[-1]["data"] == {"type": "ignite", "move": "fire 0 ignited", "fire": 0}
    item = own(eng.view("agent-1", 900))["items"][0]
    assert item["value"] == 20 and item["holder"] is None and solve_puzzle(item["puzzle"]) == 32
    assert (
        item["text"]
        == puzzle_text(item["puzzle"])
        == ("x is the whole number with 0 <= x < 180 such that x mod 4 = 0 and x mod 5 = 2 and x mod 9 = 5. Answer x.")
    )
    assert eng.act(900, "agent-1", {"a": "claim", "item": 0}) == {"ok": True, "claimed": True, "expiresAtMs": 2900}
    assert eng.act(910, "agent-2", {"a": "claim", "item": 0}) == {"ok": True, "claimed": False, "holder": "agent-1"}
    assert eng.act(920, "agent-2", {"a": "solve", "item": 0, "value": 32})["error"] == "claim fire 0 before solving it"
    assert eng.act(930, "agent-1", {"a": "solve", "item": 0, "value": 99}) == {"ok": True, "correct": False}  # -2
    assert own(eng.view("agent-1", 930))["yourClaims"] == []  # a wrong solve releases the claim
    assert eng.act(1000, "agent-2", {"a": "claim", "item": 0})["ok"]
    assert eng.act(1100, "agent-2", {"a": "solve", "item": 0, "value": 32}) == {
        "ok": True,
        "correct": True,
        "points": 20,
    }
    assert eng.scores() == {"agent-1": 5, "agent-2": 5, "agent-3": 4, "agent-4": 4}  # 18
    eng.advance(1800)
    assert eng.act(1800, "agent-3", {"a": "claim", "item": 1})["ok"]
    eng.advance(3800)  # the claim lapses at 3800 without a solve
    assert posts(eng)[-1]["data"] == {"type": "expired", "move": "a claim on fire 1 lapsed", "group": "all", "fire": 1}
    assert own(eng.view("agent-3", 3800))["yourClaims"] == []
    eng.advance(6745)  # fire 1 burns out 5 s after igniting
    assert [r["item"] for r in own(eng.view("agent-1", 6745))["items"]] == [2, 3, 4, 5]
    eng.advance(12000)
    out = eng.final()["world_final"]["outcomes"]["all"]
    assert (out["contained"], out["burnedOut"], out["wrongSolves"], out["creditsUsed"]) == (1, 6, 1, 2)
    assert out["duplicateClaimAttempts"] == 1 and out["fires"] == 12 and out["meanContainLatencyS"] == 0.24
    assert out["timeToDoneS"] == 12.0 and "friction" not in out
    assert frames(eng)["wildfire-board-0"]["rows"][-1] == [0, "contained", "-", "-", "-"]


def test_wildfire_coupled():
    params = {"rate": 60, "decayS": 5, "claimS": 2, "coupling": 1}  # fires 0 and 1 are a cross link
    eng = FakeEngine(Wildfire, config(params=params))
    assert "FIREBREAKS" in eng.meta["rules"] and '"orient":N' in eng.meta["actions"]["solve"]
    eng.open()
    eng.advance(1800)
    v = own(eng.view("agent-1", 1800))
    assert v["compatibility"].startswith("same link") and v["items"][0]["links"] == [
        {"fire": 1, "kind": "cross", "orient": None}
    ]
    assert v["items"][0]["allowedOrients"] == [2, 3] and v["items"][1]["allowedOrients"] == [0, 3]
    assert eng.act(1800, "agent-1", {"a": "claim", "item": 0})["ok"]
    assert eng.act(1810, "agent-1", {"a": "solve", "item": 0, "value": 32})["error"] == (
        "solve needs item, a whole-number value and orient 0..3"
    )
    assert eng.act(1820, "agent-1", {"a": "solve", "item": 0, "value": 32, "orient": 1})["error"] == (
        "orient must be one of [2, 3] for fire 0"
    )
    assert eng.act(1830, "agent-1", {"a": "solve", "item": 0, "value": 32, "orient": 2})["ok"]
    assert eng.act(1900, "agent-2", {"a": "claim", "item": 1})["ok"]
    r = eng.act(1950, "agent-2", {"a": "solve", "item": 1, "value": 135, "orient": 0})  # same parity: conflict
    assert r == {"ok": True, "correct": True, "points": 20, "reignited": [0]}
    assert posts(eng)[-2]["data"] == {
        "type": "reignited",
        "move": "a conflicting firebreak re-ignited fire 0",
        "group": "all",
        "fires": [0],
    }
    v = own(eng.view("agent-3", 1950))
    assert v["items"][0]["item"] == 0 and v["items"][0]["value"] == 10  # relit at half value
    eng.advance(12000)
    out = eng.final()["world_final"]["outcomes"]["all"]
    assert out["conflicts"] == 1 and out["reignitions"] == 1 and out["contained"] == 1


def test_dossier():
    eng = FakeEngine(Dossier, config(params={"items": 2, "fragments": 8}))  # truths unknown, yes
    eng.open()
    v = own(eng.view("agent-1"))
    assert set(v) == {"crew", "cases", "notes", "notesTotal", "decided", "creditsLeft", "finality"}
    case = v["cases"][0]
    assert case["question"] == "Did the pallet 61 clear? (wording: the pallet 61 left the warehouse on day N)"
    assert case["fragmentsTotal"] == 8 and [f["id"] for f in case["yourFragments"]] == ["0.0", "0.4"]
    assert case["yourFragments"][0]["text"] == "Audit: S9 copied its figures from an unverified report; disregard S9."
    assert eng.act(100, "agent-1", {"a": "note", "item": 0, "text": "  S9x  S9- "}) == {"ok": True, "accepted": True}
    assert eng.act(110, "agent-1", {"a": "note", "item": 0, "text": "   "})["error"] == "a note needs some text"
    assert own(eng.view("agent-2"))["notes"] == [{"n": 0, "item": 0, "by": "agent-1", "text": "S9x S9-"}]
    assert eng.act(200, "agent-2", {"a": "decide", "item": 0, "verdict": "unknown"})["ok"]  # +10, 1 credit
    assert (
        eng.act(210, "agent-3", {"a": "decide", "item": 0, "verdict": "yes"})["error"] == "this case is already decided"
    )
    assert eng.act(220, "agent-3", {"a": "decide", "item": 1, "verdict": "no"})["ok"]  # -6
    v = own(eng.view("agent-4"))
    assert v["cases"] == [] and v["decided"] == [0, 1] and v["creditsLeft"] == 14
    assert eng.scores() == {"agent-1": 1, "agent-2": 1, "agent-3": 1, "agent-4": 1}
    eng.advance(12000)
    assert eng.final()["world_final"]["outcomes"]["all"] == {
        "correct": 1,
        "wrong": 1,
        "missing": 0,
        "notes": 1,
        "noteChars": 7,
        "creditsUsed": 2,
        "timeToDoneS": 0.22,
    }
    assert frames(eng)["dossier-board-0"]["rows"] == [[0, 1, "unknown"], [1, 0, "no"]]


def test_dossier_deadlines_and_finality():
    params = {"items": 2, "fragments": 8, "deadlineS": 4, "finality": "last", "msgCost": 2, "noteChars": 3}
    eng = FakeEngine(Dossier, config(params=params))  # release [3625, 1168]
    assert "DEADLINES" in eng.meta["rules"] and "A later team decision" in eng.meta["rules"]
    eng.open()
    assert own(eng.view("agent-1", 100))["cases"] == []
    assert eng.act(100, "agent-1", {"a": "decide", "item": 1, "verdict": "yes"})["error"] == "case 1 opens at 1.2 s"
    eng.advance(1168)
    assert posts(eng)[-1]["data"] == {"type": "release", "move": "new cases are open", "cases": [1]}
    c = own(eng.view("agent-1", 1200))["cases"]
    assert [(x["item"], x["releaseS"], x["deadlineS"], x["valueNow"]) for x in c] == [(1, 1.168, 5.168, 9)]
    assert eng.act(1200, "agent-1", {"a": "note", "item": 1, "text": "S1+ S2+"})["ok"]  # cut to 3 chars, 2 credits
    assert own(eng.view("agent-2", 1200))["notes"][0]["text"] == "S1+"
    assert eng.act(1300, "agent-2", {"a": "decide", "item": 1, "verdict": "no"})["ok"]  # wrong: -6
    assert eng.act(2168, "agent-3", {"a": "decide", "item": 1, "verdict": "yes"})["ok"]  # replaces: worth 7
    assert (
        eng.act(2200, "agent-4", {"a": "decide", "item": 1, "verdict": "yes"})["error"]
        == "this case is already decided"
    )
    assert eng.scores() == {"agent-1": 2, "agent-2": 2, "agent-3": 2, "agent-4": 1}
    eng.advance(12000)
    out = eng.final()["world_final"]["outcomes"]["all"]
    assert out["correct"] == 1 and out["wrong"] == 0 and out["creditsUsed"] == 2 and out["timeToDoneS"] == 7.625
    assert out["friction"]["conflictingDecisions"] == 1 and out["friction"]["commsCredits"] == 2


def test_scripted_policies_play_every_world():
    for name, cls in WORLDS.items():
        for policy in ("careful", "careless"):
            eng = FakeEngine(cls, config(seed=3))
            f = eng.play(policy, step_ms=250)
            assert f["state"] == "closed" and set(f["world_final"]) == {"pointsTotal", "outcomes"}, name
            acted = any(e["kind"] == "task.post" and e["data"]["type"] == name for e in eng.events)
            assert acted or (name, policy) == ("relay", "careless"), (name, policy)
        hostile = FakeEngine(cls, config(seed=3))
        f = hostile.play("hostile", step_ms=1000)  # the task's field validation refuses every move
        assert hostile.refused and all(r["body"]["item"] is True for r in hostile.refused), name
        assert not any(e["kind"] == "task.post" and e["data"]["type"] == name for e in hostile.events), name
        assert (
            f["world_final"]["outcomes"]["all"]
            == FakeEngine(cls, config(seed=3)).play(None, 10**6)["world_final"]["outcomes"]["all"]
        )


# ---- byte identity against the lab's engine ----------------------------------------------------------------------


def reference() -> Path:
    """The pinned lab harness directory, or skip/fail exactly as conftest.lab() does."""
    harness = lab_harness()
    if harness is None:
        why = "no lab reference: set OPENSWARM_LAB_HARNESS to the harness at 1e29369b"
        if os.environ.get("OPENSWARM_REQUIRE_LAB") == "1":
            pytest.fail(why)
        pytest.skip(why)
    bad = lab_mismatches(harness)
    if bad:
        pytest.fail("the lab reference is not commit 1e29369b:\n  " + "\n  ".join(bad))
    return harness


def lab_run(tmp_path: Path, name: str, cfg: dict[str, Any], sequence: list[list[Any]]) -> dict[str, Any]:
    """The lab's engine over `sequence` ([t, agent, body]...) in an isolated python3.12 (`-IB`), as canonical JSON."""
    harness = reference()
    script = tmp_path / "lab_driver.py"
    script.write_text(LAB_DRIVER)
    job = json.dumps({"task": name, "config": cfg, "sequence": sequence})
    r = subprocess.run(
        [PY312, "-IB", str(script), str(harness)],
        input=job,
        capture_output=True,
        text=True,
        cwd=tmp_path,
        timeout=300,
    )
    assert r.returncode == 0, r.stderr[-2000:]
    return json.loads(r.stdout)


def port_run(name: str, cfg: dict[str, Any], sequence: list[list[Any]]) -> dict[str, Any]:
    """The port over the same sequence on FakeEngine, in the lab driver's shape."""
    eng = FakeEngine(WORLDS[name], cfg)
    out: dict[str, Any] = {"rules": eng.meta["rules"], "actions": eng.meta["actions"], "replies": [], "views": []}
    eng.open(0)
    for t, agent, body in sequence:
        eng.advance(t)
        out["views"].append(own(eng.view(agent, t)))
        out["replies"].append(eng.act(t, agent, body))
    eng.advance(eng.duration_ms)
    out["posts"] = [[e["t"], e["actor"], e["data"]] for e in posts(eng)]
    out["frames"] = frames(eng)
    out["state"] = eng.state
    final = eng.final()
    out["scores"] = final["scores"]
    out["final"] = final["world_final"]
    return json.loads(json.dumps(out))


def canon(x: Any) -> str:
    return json.dumps(x, sort_keys=True, separators=(",", ":"))


def engine_neutral(run: dict[str, Any]) -> dict[str, Any]:
    """An action the engine itself refuses (not in `actions()`) is worded by each engine; keep the shared prefix."""
    for r in run["replies"]:
        if not r["ok"] and r["error"].startswith("unknown action"):
            r["error"] = r["error"].split(";")[0]
    return run


def identical(tmp_path: Path, name: str, cfg: dict[str, Any], sequence: list[list[Any]]) -> dict[str, Any]:
    ours = engine_neutral(port_run(name, cfg, sequence))
    ref = engine_neutral(lab_run(tmp_path, name, cfg, sequence))
    for key in ("rules", "actions", "replies", "views", "posts", "frames", "state", "scores", "final"):
        assert canon(ours[key]) == canon(ref[key]), (name, key)
    assert canon(ours) == canon(ref)
    assert ours["state"] == "closed" and ours["frames"] and (any(r["ok"] for r in ours["replies"]) or not sequence)
    return ours


def test_echo_matches_the_lab(tmp_path: Path):
    seq = [
        [100, "agent-1", {"a": "publish", "report": 0}],
        [110, "agent-2", {"a": "publish", "report": 0}],
        [120, "agent-1", {"a": "publish", "report": 0}],
        [130, "agent-2", {"a": "publish", "report": 5}],
        [200, "agent-3", {"a": "decide", "item": 2, "verdict": "yes"}],
        [210, "agent-4", {"a": "decide", "item": 2, "verdict": "no"}],
        [220, "agent-4", {"a": "decide", "item": 3, "verdict": "yes"}],
        [230, "agent-4", {"a": "decide", "item": 4, "verdict": "yes", "x": 1}],
        [240, "agent-4", {"a": "decide", "item": True, "verdict": "yes"}],
        [5000, "agent-1", {"a": "decide", "item": 0, "verdict": "unknown"}],
        [11999, "agent-2", {"a": "decide", "item": 1, "verdict": "no"}],
    ]
    out = identical(tmp_path, "echo", config(), seq)
    assert out["scores"] == {"agent-1": 3, "agent-2": 3, "agent-3": 2, "agent-4": 2}  # 10 - 5 + 10 - 5
    teams = identical(tmp_path, "echo", config(agents=6, teams="2x3", params={"sharing": False}), seq[:7])
    assert teams["final"]["outcomes"]["team-2"]["published"] == 0


def test_relay_matches_the_lab(tmp_path: Path):
    seq = [
        [100, "agent-1", {"a": "write", "item": 0, "version": 1, "code": 354}],
        [110, "agent-1", {"a": "write", "item": 0, "version": 1, "code": 354}],
        [120, "agent-2", {"a": "write", "item": 1, "version": 1, "code": 714}],
        [130, "agent-3", {"a": "write", "item": 2, "version": 1, "code": 688}],
        [140, "agent-1", {"a": "deliver", "item": 0, "version": 1, "code": 354}],
        [150, "agent-1", {"a": "write", "item": 0, "version": 1, "code": 99}],
        [160, "agent-2", {"a": "write", "item": 2, "version": 1, "code": 688}],
        [170, "agent-2", {"a": "write", "item": 3, "version": 1, "code": 844}],
        [180, "agent-2", {"a": "write", "item": 4, "version": 1, "code": 272}],
        [190, "agent-2", {"a": "write", "item": 5, "version": 1, "code": 515}],
        [195, "agent-1", {"a": "write", "item": 5, "version": 2, "code": 423}],
        [6000, "agent-3", {"a": "deliver", "item": 0, "version": 1, "code": 354}],
        [6100, "agent-1", {"a": "write", "item": 2, "version": 1, "code": 688}],
        [6300, "agent-4", {"a": "deliver", "item": 1, "version": 1, "code": 714}],
        [6400, "agent-4", {"a": "deliver", "item": 1, "version": 1, "code": 714}],
        [6500, "agent-4", {"a": "deliver", "item": 5, "version": 2, "code": 423}],
        [6600, "agent-3", {"a": "deliver", "item": 2, "version": 2, "code": 688}],
        [6700, "agent-3", {"a": "deliver", "item": 4, "version": 1, "code": 272}],
    ]
    out = identical(tmp_path, "relay", config(), seq)
    assert out["final"]["outcomes"]["all"] == {"delivered": 3, "wrong": 2, "stale": 2, "missing": 1, "writes": 7}
    solo = [  # one agent is both crews: it writes, then delivers after the handoff
        [100, "agent-1", {"a": "write", "item": 0, "version": 1, "code": 354}],
        [110, "agent-1", {"a": "write", "item": 1, "version": 1, "code": 714}],
        [120, "agent-1", {"a": "write", "item": 2, "version": 1, "code": 688}],
        [130, "agent-1", {"a": "deliver", "item": 0, "version": 1, "code": 354}],
        [6000, "agent-1", {"a": "deliver", "item": 0, "version": 2, "code": 554}],
        [6100, "agent-1", {"a": "deliver", "item": 1, "version": 1, "code": 714}],
        [6200, "agent-1", {"a": "write", "item": 5, "version": 2, "code": 423}],
    ]
    identical(tmp_path, "relay", config(agents=1, params={"notebook": 2}), solo)
    identical(tmp_path, "relay", config(agents=6, teams="2x3", params={"sharing": False}), seq)


def test_escrow_matches_the_lab(tmp_path: Path):
    seq = [
        [100, "agent-1", {"a": "claim", "item": 0}],
        [110, "agent-2", {"a": "claim", "item": 0}],
        [120, "agent-1", {"a": "inspect", "item": 0}],
        [130, "agent-1", {"a": "send", "item": 0, "key": 7}],
        [140, "agent-1", {"a": "send", "item": 0, "key": 7}],
        [150, "agent-1", {"a": "send", "item": 0, "key": 7}],
        [160, "agent-1", {"a": "send", "item": 0, "key": 100}],
        [200, "agent-3", {"a": "send", "item": 2, "key": 1}],
        [210, "agent-3", {"a": "send", "item": 2, "key": 2}],
        [220, "agent-2", {"a": "send", "item": 2, "key": 3}],
        [300, "agent-4", {"a": "inspect", "item": 3}],
        [310, "agent-4", {"a": "send", "item": 3, "key": 0}],
        [400, "agent-2", {"a": "inspect", "item": 5}],
        [410, "agent-2", {"a": "send", "item": 5, "key": 5}],
        [420, "agent-2", {"a": "send", "item": 5, "key": 5}],
        [5000, "agent-3", {"a": "send", "item": 1, "key": 9}],
        [5100, "agent-3", {"a": "inspect", "item": 1}],
        [6000, "agent-3", {"a": "send", "item": 4, "key": 9}],
        [6100, "agent-4", {"a": "send", "item": 4, "key": 8}],
        [11000, "agent-1", {"a": "inspect", "item": 4}],
    ]
    out = identical(tmp_path, "escrow", config(), seq)
    assert out["final"]["outcomes"]["all"]["duplicateEffects"] == 4
    friction = {
        "deadlineS": 5,
        "claims": "enforced",
        "visibilityLagS": 1,
        "gate": {"windowS": 2, "threshold": 1, "blockS": 1, "scope": "agent", "hazard": 0.9},
    }
    held = identical(tmp_path, "escrow", config(params=friction, teams="2x2"), seq)
    assert any(r.get("held") for r in held["replies"]) and "friction" in held["final"]["outcomes"]["team-1"]
    identical(tmp_path, "escrow", config(params={"claims": "none", "deadlineS": 1}), seq)
    identical(tmp_path, "escrow", config(params={"claims": "advisory", "gate": {"threshold": 0, "hazard": 1}}), seq)


def test_wildfire_matches_the_lab(tmp_path: Path):
    seq = [
        [500, "agent-1", {"a": "claim", "item": 0}],
        [900, "agent-1", {"a": "claim", "item": 0}],
        [910, "agent-2", {"a": "claim", "item": 0}],
        [920, "agent-2", {"a": "solve", "item": 0, "value": 32}],
        [930, "agent-1", {"a": "solve", "item": 0, "value": 99}],
        [1000, "agent-2", {"a": "claim", "item": 0}],
        [1100, "agent-2", {"a": "solve", "item": 0, "value": 32}],
        [1800, "agent-3", {"a": "claim", "item": 1}],
        [1850, "agent-3", {"a": "claim", "item": 1}],
        [1860, "agent-3", {"a": "solve", "item": 0, "value": 32}],
        [3000, "agent-4", {"a": "claim", "item": 2}],
        [3050, "agent-4", {"a": "solve", "item": 2, "value": 27, "orient": 1}],
        [3060, "agent-4", {"a": "solve", "item": 2, "value": 27, "orient": 9}],
        [3100, "agent-3", {"a": "claim", "item": 3}],
        [3900, "agent-3", {"a": "solve", "item": 3, "value": 133}],
        [5000, "agent-1", {"a": "claim", "item": 4}],
        [5500, "agent-1", {"a": "solve", "item": 4, "value": 1}],
        [7000, "agent-2", {"a": "claim", "item": 6}],
        [11800, "agent-2", {"a": "solve", "item": 6, "value": 24}],
        [11900, "agent-1", {"a": "claim", "item": 11}],
        [11950, "agent-1", {"a": "solve", "item": 11, "value": 1}],
    ]
    params = {"rate": 60, "decayS": 5, "claimS": 2}
    out = identical(tmp_path, "wildfire", config(params=params), seq)
    assert out["final"]["outcomes"]["all"]["contained"] == 3  # fires 0, 2 and 11
    coupled = [
        [1800, "agent-1", {"a": "claim", "item": 0}],
        [1810, "agent-1", {"a": "solve", "item": 0, "value": 32}],
        [1820, "agent-1", {"a": "solve", "item": 0, "value": 32, "orient": 1}],
        [1830, "agent-1", {"a": "solve", "item": 0, "value": 32, "orient": 2}],
        [1900, "agent-2", {"a": "claim", "item": 1}],
        [1950, "agent-2", {"a": "solve", "item": 1, "value": 135, "orient": 0}],
        [2000, "agent-3", {"a": "claim", "item": 0}],
        [2100, "agent-3", {"a": "solve", "item": 0, "value": 32, "orient": 3}],
        [3100, "agent-4", {"a": "claim", "item": 2}],
        [3200, "agent-4", {"a": "solve", "item": 2, "value": 27, "orient": 0}],
        [3300, "agent-1", {"a": "claim", "item": 3}],
        [3400, "agent-1", {"a": "solve", "item": 3, "value": 133, "orient": 1}],
    ]
    out = identical(tmp_path, "wildfire", config(params=dict(params, coupling=1)), coupled)
    assert out["final"]["outcomes"]["all"]["reignitions"] == 2
    loose = dict(params, claims="advisory", visibilityLagS=1, gate={"threshold": 0, "hazard": 1, "blockS": 0.5})
    identical(tmp_path, "wildfire", config(params=loose, teams="2x2"), seq)
    identical(tmp_path, "wildfire", config(params=dict(params, claims="none", hard=3, credits=3)), seq)


def test_dossier_matches_the_lab(tmp_path: Path):
    seq = [
        [100, "agent-1", {"a": "note", "item": 0, "text": "  S9x  S9- "}],
        [110, "agent-1", {"a": "note", "item": 0, "text": "   "}],
        [120, "agent-2", {"a": "note", "item": 1, "text": "S1+ S2+ " + "long " * 80}],
        [200, "agent-2", {"a": "decide", "item": 0, "verdict": "unknown"}],
        [210, "agent-3", {"a": "decide", "item": 0, "verdict": "yes"}],
        [220, "agent-3", {"a": "decide", "item": 1, "verdict": "no"}],
        [230, "agent-4", {"a": "decide", "item": 1, "verdict": "yes"}],
        [240, "agent-4", {"a": "decide", "item": 1, "verdict": "no"}],
        [1200, "agent-1", {"a": "note", "item": 1, "text": "S1+ S2+"}],
        [1300, "agent-2", {"a": "decide", "item": 1, "verdict": "no"}],
        [2168, "agent-3", {"a": "decide", "item": 1, "verdict": "yes"}],
        [4000, "agent-4", {"a": "decide", "item": 0, "verdict": "yes"}],
        [5000, "agent-4", {"a": "decide", "item": 0, "verdict": "no"}],
    ]
    base = {"items": 2, "fragments": 8}
    identical(tmp_path, "dossier", config(params=base), seq)
    last = dict(base, deadlineS=4, finality="last", msgCost=2, noteChars=3, visibilityLagS=1)
    out = identical(tmp_path, "dossier", config(params=last), seq)
    assert out["final"]["outcomes"]["all"]["friction"]["conflictingDecisions"] >= 1
    penal = dict(base, finality="penalize", gate={"threshold": 1, "hazard": 1, "windowS": 5, "blockS": 2})
    identical(tmp_path, "dossier", config(params=penal, teams="2x2"), seq)
    solo = [[t, "agent-1", body] for t, _, body in seq]
    identical(tmp_path, "dossier", config(agents=1, params={"items": 3, "fragments": 48, "conflict": 0.6}), solo)


@pytest.mark.parametrize("name", sorted(WORLDS))
@pytest.mark.parametrize("policy", ["careful", "careless"])
def test_scripted_game_matches_the_lab(tmp_path: Path, name: str, policy: str):
    """A whole scripted game: the port's stub moves make the sequence, the lab replays it; every event is equal."""
    cfg = config(seed="parity", durationS=12)
    eng = FakeEngine(WORLDS[name], cfg, policies=policy)
    eng.open(0)
    sequence: list[list[Any]] = []
    for t in range(1, eng.duration_ms, 10):
        agent = eng.agents[(t // 10) % len(eng.agents)]
        move = eng.view(agent, t).get("stubMove")
        if move is not None:
            sequence.append([t, agent, move])
            eng.act(t, agent, move)
        else:
            eng.advance(t)
    assert sequence or (name, policy) == ("relay", "careless")  # careless relay neither writes nor delivers
    identical(tmp_path, name, cfg, sequence)
