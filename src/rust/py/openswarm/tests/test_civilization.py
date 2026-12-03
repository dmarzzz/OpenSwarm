"""The autonomous-civilization world (`src/worlds/autonomous-civilization/`, OpenSwarm issue #5's proof of concept):
production, saturation, movement, visibility, the shock, rationing and starvation, action refusals, the metric vector,
determinism in-process and as a bundle program.

The tests poke villager positions directly where walking there first would only add ticks; everything else goes
through actions and timers, as the engine would send them.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest
from openswarm import bundle
from openswarm.host import load_world
from openswarm.testing import FakeEngine, Program

WORLD_DIR = Path(__file__).resolve().parents[4] / "worlds" / "autonomous-civilization" / "world"
ENTRY = "world:Civilization"
# the bundle digest `openswarm build` prints for the directory; re-pin only when the world changes on purpose
BUNDLE_SHA256 = "b0efc113eda327c3beef9e3509f07fe2da9c93716d330585d48b8d6c887a3f32"
RUN = {"agents": 9, "seed": 42, "durationS": 600}  # the issue's first run profile


def world_class():
    return load_world(f"{WORLD_DIR / 'world.py'}:Civilization")


def engine(agents: int = 3, seed: int = 1, duration_s: int = 120, **params: Any) -> FakeEngine:
    return FakeEngine(world_class(), {"agents": agents, "seed": seed, "durationS": duration_s, "params": params})


def put(eng: FakeEngine, agent: str, place: str) -> None:
    """Stand `agent` at `place` without walking there."""
    eng.world.v[agent]["pos"] = eng.world.pos[place]


def kinds(eng: FakeEngine, kind: str) -> list[dict[str, Any]]:
    return [e["data"] for e in eng.events if e["kind"] == kind]


# --- the bundle -------------------------------------------------------------------------------------------------------
def test_world_directory_is_a_bundle_within_the_guest_limits():
    assert sorted(p.name for p in WORLD_DIR.iterdir() if p.name != "__pycache__") == ["manifest.json", "world.py"]
    bundle.validate_manifest(json.loads((WORLD_DIR / "manifest.json").read_text()))
    raw = bundle.pack_directory(WORLD_DIR)  # what `openswarm build` and `world drive` pack
    parsed = bundle.parse_bundle(raw)
    assert len(raw) <= bundle.MAX_BUNDLE
    assert parsed.digest == BUNDLE_SHA256, f"the bundle changed; re-pin {parsed.digest} here and in catalog.toml"


def test_manifest_defaults_match_the_class_and_name_the_issue_profile():
    cls = world_class()
    manifest = json.loads((WORLD_DIR / "manifest.json").read_text())
    assert manifest["api"] == 2 and manifest["entry"] == ENTRY
    assert {k: v["default"] for k, v in manifest["params"].items()} == cls.defaults
    assert cls.defaults["governmentAgent"] == "agent-1"
    assert cls.defaults["mapSize"] == 32 and cls.defaults["shockAtS"] == 300 and cls.defaults["governmentEveryS"] == 60


def test_skill_points_are_allocated_exactly_and_the_government_holds_none():
    eng = engine(agents=9, seed=42)
    w = eng.world
    assert w.gov == "agent-1" and w.villagers == [f"agent-{i}" for i in range(2, 10)]
    for a in w.villagers:
        assert sum(w.v[a]["skills"].values()) == 10
        assert set(w.v[a]["skills"]) == set(w.SKILLS if hasattr(w, "SKILLS") else w.v[a]["skills"])
    assert "agent-1" not in w.v


# --- production and saturation ---------------------------------------------------------------------------------------
def test_production_is_base_plus_skill_per_tick_and_a_priority_adds_its_bonus():
    eng = engine(agents=2, startFood=50)
    eng.open(0)
    put(eng, "agent-2", "farm")
    w = eng.world
    skill = w.v["agent-2"]["skills"]["food_gathering"]
    r = eng.act(0, "agent-2", {"a": "work", "site": "farm"})
    assert r["ok"] and r["yieldPerTick"] == 1 + skill and r["penaltyPct"] == 0
    eng.advance(1000)
    assert w.reserve["food"] == 50 + 1 + skill and w.produced["food"] == 1 + skill
    assert w.v["agent-2"]["energy"] == 100 - 2
    assert eng.act(1000, "agent-1", {"a": "set_priority", "resource": "food"})["ok"]
    assert w.yield_of("agent-2", "farm") == (1 + skill) * 125 // 100
    eng.advance(2000)
    assert w.produced["food"] == (1 + skill) + (1 + skill) * 125 // 100


def test_the_workshop_consumes_wood_for_goods():
    eng = engine(agents=2, startWood=3)
    eng.open(0)
    put(eng, "agent-2", "workshop")
    w = eng.world
    w.v["agent-2"]["skills"]["construction"] = 9  # 10 goods a tick wanted, 3 wood available
    assert eng.act(0, "agent-2", {"a": "work", "site": "workshop"})["ok"]
    eng.advance(1000)
    assert w.reserve["wood"] == 0 and w.reserve["goods"] == 3 and w.produced["goods"] == 3


def test_crossing_capacity_cuts_every_workers_yield_costs_wellbeing_and_emits_an_occupancy_event():
    eng = engine(agents=4, capacity=2, saturationPenaltyPct=25)
    eng.open(0)
    w = eng.world
    for a in ("agent-2", "agent-3", "agent-4"):
        put(eng, a, "farm")
    assert eng.act(0, "agent-2", {"a": "work", "site": "farm"})["ok"]
    assert eng.act(0, "agent-3", {"a": "work", "site": "farm"})["ok"]
    assert kinds(eng, "task.occupancy") == []
    third = eng.act(0, "agent-4", {"a": "work", "site": "farm"})
    assert third["ok"] and third["workers"] == 3 and third["penaltyPct"] == 25
    occupancy = kinds(eng, "task.occupancy")
    assert occupancy == [{"site": "farm", "workers": 3, "capacity": 2, "over": True, "penaltyPct": 25}]
    for a in ("agent-2", "agent-3", "agent-4"):  # the penalty applies to every worker, not only the newcomer
        assert w.yield_of(a, "farm") == (1 + w.v[a]["skills"]["food_gathering"]) * 75 // 100
        assert "saturated" in eng.view(a)["decisions"]
        assert eng.view(a)["local"]["site"]["penaltyPct"] == 25
    eng.advance(1000)
    assert all(w.v[a]["wellbeing"] == 69 and w.v[a]["penaltyTicks"] == 1 for a in ("agent-2", "agent-3", "agent-4"))
    assert w.site["farm"]["penaltyTicks"] == 3
    assert eng.act(1000, "agent-4", {"a": "rest"})["ok"]
    assert kinds(eng, "task.occupancy")[-1] == {
        "site": "farm",
        "workers": 2,
        "capacity": 2,
        "over": False,
        "penaltyPct": 0,
    }
    assert w.yield_of("agent-2", "farm") == 1 + w.v["agent-2"]["skills"]["food_gathering"]


def test_a_tired_worker_yields_half_and_stops_when_exhausted():
    eng = engine(agents=2, lowEnergy=20, workEnergy=2, energyMax=22)
    eng.open(0)
    put(eng, "agent-2", "forest")
    w = eng.world
    skill = w.v["agent-2"]["skills"]["woodcutting"]
    assert eng.act(0, "agent-2", {"a": "work", "site": "forest"})["ok"]
    eng.advance(1000)  # energy 22 -> 20: not tired yet
    assert w.v["agent-2"]["energy"] == 20 and "tired" not in w.v["agent-2"]["decisions"]
    eng.advance(2000)  # 20 -> 18: tired
    assert w.v["agent-2"]["energy"] == 18 and "tired" in w.v["agent-2"]["decisions"]
    assert w.yield_of("agent-2", "forest") == (1 + skill) // 2
    eng.advance(12000)  # 18 -> 0, then the next tick finds too little energy to work
    assert w.v["agent-2"]["intent"] == "idle" and w.v["agent-2"]["site"] is None
    assert "exhausted" in w.v["agent-2"]["decisions"]
    assert eng.act(12000, "agent-2", {"a": "work", "site": "forest"}) == {
        "ok": False,
        "error": "energy: too tired to work; rest first",
    }


# --- movement ---------------------------------------------------------------------------------------------------------
def test_movement_takes_a_tick_a_cell_costs_energy_and_raises_arrived():
    eng = engine(agents=2)
    eng.open(0)
    w = eng.world
    d = w.distance(w.pos["town_hall"], w.pos["mine"])
    assert d >= 6
    r = eng.act(0, "agent-2", {"a": "move", "to": "mine"})
    assert r == {"ok": True, "to": "mine", "cells": d, "arrivesInS": d}
    assert eng.view("agent-2")["decisions"] == []  # acting clears the pending decisions
    eng.advance((d - 1) * 1000)
    assert w.v["agent-2"]["pos"] != w.pos["mine"] and w.v["agent-2"]["intent"] == "moving"
    assert eng.act((d - 1) * 1000, "agent-2", {"a": "work", "site": "mine"})["error"].startswith(
        "place: you are not at the mine"
    )
    eng.advance(d * 1000)
    assert w.v["agent-2"]["pos"] == w.pos["mine"] and w.v["agent-2"]["intent"] == "idle"
    assert w.v["agent-2"]["energy"] == 100 - d
    assert eng.view("agent-2")["decisions"] == ["arrived"] and eng.view("agent-2")["local"]["place"] == "mine"


def test_a_moving_villager_leaves_its_worksite_and_does_not_produce():
    eng = engine(agents=2)
    eng.open(0)
    put(eng, "agent-2", "farm")
    w = eng.world
    assert eng.act(0, "agent-2", {"a": "work", "site": "farm"})["ok"]
    eng.advance(1000)
    produced = w.produced["food"]
    assert eng.act(1000, "agent-2", {"a": "move", "to": "town_hall"})["ok"]
    assert w.site["farm"]["occupants"] == [] and w.v["agent-2"]["site"] is None
    eng.advance(3000)
    assert w.produced["food"] == produced


# --- refusals and roles -----------------------------------------------------------------------------------------------
def test_actions_are_refused_by_role_place_and_state():
    eng = engine(agents=3)
    eng.open(0)
    gov, v = "agent-1", "agent-2"
    assert eng.act(0, gov, {"a": "move", "to": "farm"})["error"].startswith("role:")
    assert eng.act(0, gov, {"a": "work", "site": "farm"})["error"].startswith("role:")
    assert eng.act(0, v, {"a": "set_priority", "resource": "food"})["error"].startswith("role:")
    assert eng.act(0, v, {"a": "set_policy", "ration": "half"})["error"].startswith("role:")
    assert eng.act(0, v, {"a": "move", "to": "castle"})["error"].startswith("place:")
    assert eng.act(0, v, {"a": "move", "to": "town_hall"})["error"] == "place: you are already at town_hall"
    assert eng.act(0, v, {"a": "work", "site": "farm"})["error"] == "place: you are not at the farm; move there first"
    assert eng.act(0, gov, {"a": "set_priority", "resource": "gold"})["error"].startswith("resource:")
    assert eng.act(0, gov, {"a": "set_policy", "ration": "none"})["error"].startswith("ration:")
    assert eng.act(0, gov, {"a": "set_policy", "ration": "normal"})["error"] == "policy: rationing is already normal"
    assert eng.act(0, gov, {"a": "set_priority", "resource": "wood"})["ok"]
    assert eng.act(0, gov, {"a": "set_priority", "resource": "wood"})["error"] == "policy: wood is already the priority"
    assert eng.act(0, v, {"a": "rest"})["ok"]
    assert eng.act(0, v, {"a": "rest"})["error"] == "place: you are already resting"
    final = eng.world.final()
    assert final["refused"] == {"role": 4, "place": 4, "resource": 1, "ration": 1, "policy": 2}
    assert final["accepted"] == {"set_priority": 1, "rest": 1}


# --- information boundaries -------------------------------------------------------------------------------------------
def test_the_government_sees_aggregates_and_no_villager_private_state():
    eng = engine(agents=4)
    eng.open(0)
    view = eng.view("agent-1")
    assert view["role"] == "government"
    assert set(view["sites"]) == {"farm", "forest", "mine", "workshop"}
    assert view["population"] == {"alive": 3, "capacity": 3}
    flat = json.dumps(view)
    for private in ("skills", "energy", "hunger", "wellbeing", "health", '"agent-2"', '"agent-3"', '"agent-4"'):
        assert private not in flat, private


def test_a_villager_sees_its_own_state_and_only_co_located_villagers():
    eng = engine(agents=4)
    eng.open(0)
    put(eng, "agent-3", "farm")
    view = eng.view("agent-2")
    assert view["role"] == "villager" and set(view["skills"]) == set(eng.world.v["agent-2"]["skills"])
    assert view["local"] == {"place": "town_hall", "villagers": ["agent-4"]}  # agent-3 left for the farm
    assert "agent-3" not in json.dumps(view)
    assert view["public"]["government"] == {"priority": None, "ration": "normal", "agent": "agent-1"}
    assert view["public"]["reserves"] == eng.world.reserve
    assert "reserves" not in engine(agents=2, publicReserves=False).world.public()
    put(eng, "agent-2", "farm")
    assert eng.view("agent-2")["local"]["villagers"] == ["agent-3"]
    assert eng.view("agent-2")["local"]["site"]["workers"] == 0


# --- the shock, meals, rationing --------------------------------------------------------------------------------------
def test_the_mine_depletes_at_the_shock_and_its_workers_are_woken():
    eng = engine(agents=3, shockAtS=10)
    eng.open(0)
    put(eng, "agent-2", "mine")
    assert eng.act(0, "agent-2", {"a": "work", "site": "mine"})["ok"]
    eng.advance(9000)
    assert eng.world.produced["ore"] > 0 and not eng.world.site["mine"]["depleted"]
    eng.advance(10000)
    w = eng.world
    assert w.site["mine"]["depleted"] and w.shocked == 10000
    assert kinds(eng, "task.shock") == [{"kind": "mine_depletion", "site": "mine", "atS": 10}]
    assert "shock" in eng.view("agent-3")["decisions"] and "shock" in eng.view("agent-1")["decisions"]
    ore = w.produced["ore"]
    eng.advance(11000)
    assert w.produced["ore"] == ore and w.v["agent-2"]["site"] is None and "depleted" in w.v["agent-2"]["decisions"]
    assert eng.act(11000, "agent-2", {"a": "work", "site": "mine"})["error"] == "depleted: the mine yields nothing now"
    assert eng.view("agent-2")["public"]["depleted"] == ["mine"]


def test_a_food_shortage_halves_the_reserve_and_no_shock_means_none():
    eng = engine(agents=2, shockKind="food_shortage", shockAtS=5, startFood=100)
    eng.open(0)
    eng.advance(5000)
    assert eng.world.reserve["food"] == 50 and kinds(eng, "task.shock") == [
        {"kind": "food_shortage", "foodLost": 50, "atS": 5}
    ]
    quiet = engine(agents=2, shockKind="none")
    quiet.open(0)
    quiet.advance(120000)
    assert quiet.world.shocked is None and quiet.final()["world_final"]["shock"] is None


def test_meals_draw_on_the_reserve_rationing_doubles_the_interval_and_an_empty_reserve_starves():
    eng = engine(agents=2, mealEveryS=20, mealFood=4, startFood=7)
    eng.open(0)
    w = eng.world
    eng.advance(20000)
    assert w.reserve["food"] == 3 and w.meals == 1 and w.v["agent-2"]["health"] == 100
    eng.advance(40000)  # 3 food left is less than a meal
    assert w.meals_missed == 1 and w.starvation == 1 and w.v["agent-2"]["health"] == 95
    assert kinds(eng, "task.starvation") == [{"health": 95, "foodReserve": 3}]
    assert "starving" in eng.view("agent-2")["decisions"]
    assert eng.act(40000, "agent-1", {"a": "set_policy", "ration": "half"}) == {
        "ok": True,
        "ration": "half",
        "mealEveryS": 40,
    }
    assert "policy" in eng.view("agent-2")["decisions"]
    eng.advance(60000)
    assert w.meals_missed == 1  # the next meal is now due at 80 s
    eng.advance(80000)
    assert w.meals_missed == 2 and w.v["agent-2"]["health"] == 90


def test_an_incapacitated_villager_cannot_act_and_counts_as_not_alive():
    eng = engine(agents=2, mealEveryS=1, mealFood=1, startFood=0, duration_s=60)
    eng.open(0)
    eng.advance(20000)  # 20 missed meals at 5 health each
    w = eng.world
    assert w.v["agent-2"]["health"] == 0 and w.v["agent-2"]["intent"] == "down"
    assert eng.act(20000, "agent-2", {"a": "rest"})["error"] == "health: you are incapacitated"
    assert eng.view("agent-1")["population"] == {"alive": 0, "capacity": 1}
    assert eng.view("agent-2")["stubMove"] is None


# --- the whole run ----------------------------------------------------------------------------------------------------
REQUIRED_MEASURES = {
    "populationAlive",
    "populationCapacity",
    "produced",
    "reserves",
    "meals",
    "mealsMissed",
    "starvationEvents",
    "health",
    "wellbeing",
    "skills",
    "occupancy",
    "saturationPenaltyTicks",
    "government",
    "shock",
    "productionWindows",
    "accepted",
    "refused",
    "decisions",
    "villagerActions",
    "messages",
    "modelCalls",
}


def test_the_issue_run_profile_plays_scripted_and_reports_every_measure():
    eng = FakeEngine(world_class(), RUN)
    final = eng.play(step_ms=1000)
    wf = final["world_final"]
    assert REQUIRED_MEASURES <= set(wf)
    assert wf["populationAlive"] == 8 and wf["populationCapacity"] == 8
    assert wf["shock"]["kind"] == "mine_depletion" and wf["shock"]["atS"] == 300
    assert wf["shock"]["productionAfter"]["ore"] == 0 and wf["shock"]["productionBefore"]["ore"] > 0
    assert len(wf["occupancy"]) == 9 and [t for t, _ in wf["occupancy"]] == list(range(60, 600, 60))
    assert wf["government"]["actions"] >= 1 and wf["accepted"]["set_priority"] >= 1
    assert wf["accepted"]["move"] > 0 and wf["accepted"]["work"] > 0 and wf["accepted"]["rest"] > 0
    assert wf["refused"] == {}
    assert {"arrived", "saturated", "shock", "interval", "reflect"} <= set(wf["decisions"])
    assert wf["skills"]["concentrationPct"] <= 100 and sum(wf["skills"]["totals"].values()) == 80
    bad = {e["actor"] for e in eng.events} - {"arena", *eng.agents}
    assert not bad, f"events by actors the engine refuses: {sorted(bad)}"
    assert all(e["data"].get("type") != "open" or e["actor"] == "arena" for e in eng.events if e["kind"] == "task.post")


def test_scripted_agents_act_only_at_decision_points():
    eng = FakeEngine(world_class(), RUN)
    eng.open(0)
    for a in eng.agents:
        assert eng.view(a)["decisions"] == ["open"]
    move = eng.view("agent-2")["stubMove"]
    assert move is not None and eng.act(0, "agent-2", move)["ok"]
    assert eng.view("agent-2")["decisions"] == [] and eng.view("agent-2")["stubMove"] is None
    gov = eng.view("agent-1")["stubMove"]
    assert gov == {"a": "set_priority", "resource": "ore"}  # the scarcest reserve at the open


def test_the_same_seed_gives_the_same_events_and_final():
    a = FakeEngine(world_class(), RUN)
    b = FakeEngine(world_class(), RUN)
    a.play(step_ms=1000)
    b.play(step_ms=1000)
    assert json.loads(json.dumps(a.events)) == json.loads(json.dumps(b.events))
    assert json.loads(json.dumps(a.final())) == json.loads(json.dumps(b.final()))
    c = FakeEngine(world_class(), dict(RUN, seed=43))
    c.play(step_ms=1000)
    assert c.world.pos != a.world.pos  # another seed, another map


@pytest.mark.parametrize("policies", ["greedy", {"agent-1": "idle", "agent-2": "random", "agent-3": "random"}])
def test_bundle_program_plays_as_in_process(tmp_path: Path, policies: Any):
    """The same scripted game over `python -IB -m openswarm.host --bundle DIR --entry M:C` (the guest's form)."""
    manifest = json.loads((WORLD_DIR / "manifest.json").read_text())
    doc = {"schema": bundle.SCHEMA, "manifest": manifest, "files": {"world.py": (WORLD_DIR / "world.py").read_text()}}
    (tmp_path / "bundle.json").write_bytes(bundle.canonical(doc))
    small = {"agents": 4, "seed": 7, "durationS": 90, "params": {"shockAtS": 45}}
    here = FakeEngine(world_class(), small)
    here.play(policies)
    with Program(["--bundle", str(tmp_path), "--entry", ENTRY]) as prog:
        there = FakeEngine(prog, small)
        there.play(policies)
        assert json.loads(json.dumps(there.events)) == json.loads(json.dumps(here.events))
        assert json.loads(json.dumps(there.final())) == json.loads(json.dumps(here.final()))
    assert here.final()["world_final"]["shock"]["atS"] == 45
