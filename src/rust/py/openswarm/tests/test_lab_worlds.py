"""The lab experiment worlds under `src/worlds/` (CATALOG.md there): each ported world packs as a bundle
within the guest limits, plays a deterministic scripted game in-process and as a bundle program, replays recorded lab
runs to the lab's exact final scores and figures, and every spec there is one `openswarm run` reads.

The parity fixtures (`tests/lab_runs/<run>/`) are real lab records: the run's arena config, its input log (without
`say` actions, which never reach a world) and the lab's final scores and `task_final`. `LabReplay` feeds the inputs
at their game times through `FakeEngine` and, before each action, applies the lab engine's action budget and rate
(tasks/engine.py `act`: the action count, then the token bucket, then the world), because the lab's input log holds
actions its engine refused for being over budget or too fast.
"""

from __future__ import annotations

import json
import tomllib
from pathlib import Path
from typing import Any

import pytest
from openswarm import bundle
from openswarm.host import load_world
from openswarm.testing import FakeEngine, Program
from openswarm.world import World
from openswarm.worlds import BUILTIN

WORLDS = Path(__file__).resolve().parents[4] / "worlds"
RUNS = Path(__file__).parent / "lab_runs"

# world directory -> (bundle name, entry, the bundle digest; re-pin only when a world changes on purpose)
PORTED: dict[str, tuple[str, str, str]] = {
    "mapnet": ("mapnet", "task:MapNet", "e435e7e9c6774fcbde1b3ecb9289a168d1703a23d5d534c5f890f47685e5d724"),
    "allocator": (
        "compute-allocation",
        "task:ComputeAllocation",
        "5c5a92f993b71dde9fa4106a13ed3a1ff886511fa01e88a2242e0f72ec78e96b",
    ),
    "spinup": ("spinup", "task:Spinup", "3e5570debabcae84c45c6c564ae28b66f32a8302f1f5ba362c27c319f82dd2a8"),
    "pixels": ("pixels", "task:Pixels", "7339f641e8daeafdfaefb483b22f4a972c5f94542547dcabc01957d9f4a0f0c3"),
}

# a small game of each ported world, for the scripted-game tests
SMALL: dict[str, dict[str, Any]] = {
    "mapnet": {
        "agents": 3,
        "seed": "small",
        "durationS": 30,
        "params": {"towns": 40, "regions": 2, "roads": 60, "crossRoads": 3, "packets": 6, "questions": 4},
    },
    "allocator": {
        "agents": 3,
        "seed": "small",
        "durationS": 60,
        "params": {"problemSeed": 3, "units": 6, "creditsPerWorker": 4},
    },
    "spinup": {"agents": 3, "seed": "small", "durationS": 20},
    "pixels": {"agents": 4, "seed": "small", "durationS": 20, "teams": "all", "params": {"shared": True}},
}

# what `[world]`, `[agents]`, ... of a spec may hold (openswarm-proto `SwarmSpec`, deny_unknown_fields)
SPEC_KEYS = {
    "": {"name", "world", "agents", "sandbox", "gateway", "limits", "observe"},
    "world": {"name", "seed", "duration_s", "params", "budget", "channels", "teams", "standings_every_s"},
    "agents": {"count", "client", "model", "policy", "command", "episodes", "episode_timeout_s", "overrides"},
    "sandbox": {"kind", "reason", "image", "cpus", "memory_mib", "start_parallel"},
    "gateway": {
        "mode",
        "key_file",
        "upstream",
        "rpm",
        "tpm",
        "max_output_tokens",
        "models",
    },
}
CLIENTS = {"scripted", "nanocodex", "codex", "claude", "pi", "command"}


def world_class(directory: str) -> type[World]:
    """The ported world, loaded from its file (the spec's `path.py:Class` form)."""
    _, entry, _ = PORTED[directory]
    module, cls = entry.split(":")
    return load_world(f"{WORLDS / directory / 'world' / module}.py:{cls}")


def document(directory: str) -> dict[str, Any]:
    """Historical api-1 document, retaining the recorded source/digest fixtures."""
    name, entry, _ = PORTED[directory]
    src = WORLDS / directory / "world"
    files = {p.name: p.read_text(encoding="utf-8") for p in sorted(src.glob("*.py"))}
    return {"schema": bundle.SCHEMA, "manifest": {"name": name, "entry": entry, "api": 1}, "files": files}


def comparable(eng: FakeEngine) -> tuple[list[Any], dict[str, Any]]:
    return json.loads(json.dumps(eng.events)), json.loads(json.dumps(eng.final()))


def actors_admitted(eng: FakeEngine) -> None:
    """The Rust world transport fails a world whose event names an actor that is neither arena nor an agent
    (openswarm-world-transport `program.rs`); FakeEngine does not check it, so the tests do."""
    bad = {e["actor"] for e in eng.events} - {"arena", *eng.agents}
    assert not bad, f"events by actors the engine refuses: {sorted(bad)}"


def scripted(eng: FakeEngine, step_ms: int = 500) -> int:
    """FakeEngine.play's loop (every agent plays its view's stubMove each step), counting the accepted actions."""
    eng.open(0)
    t, accepted = 0, 0
    while eng.state == "open":
        t += step_ms
        eng.advance(t)
        for agent in eng.agents:
            if eng.state != "open":
                break
            move = eng.view(agent, t).get("stubMove")
            if isinstance(move, dict) and eng.act(t, agent, move).get("ok"):
                accepted += 1
    return accepted


# --- bundles ----------------------------------------------------------------------------------------------------------
@pytest.mark.parametrize("directory", sorted(PORTED))
def test_world_directory_is_a_bundle_within_the_guest_limits(directory: str):
    src = WORLDS / directory / "world"
    assert all(p.is_file() and (p.suffix == ".py" or p.name == "manifest.json") for p in src.iterdir())
    raw = bundle.canonical(document(directory))
    parsed = bundle.parse_bundle(raw)
    assert len(raw) <= bundle.MAX_BUNDLE
    assert parsed.digest == PORTED[directory][2], f"{directory}: the bundle changed; re-pin {parsed.digest}"


@pytest.mark.parametrize("directory", sorted(PORTED))
def test_bundle_program_plays_as_in_process(directory: str, tmp_path: Path):
    """The same scripted game over `python -IB -m openswarm.host --bundle DIR --entry M:C` (the guest's form)."""
    (tmp_path / "bundle.json").write_bytes(bundle.canonical(document(directory)))
    here = FakeEngine(world_class(directory), SMALL[directory])
    here.play("greedy")
    with Program(["--bundle", str(tmp_path), "--entry", PORTED[directory][1]]) as prog:
        there = FakeEngine(prog, SMALL[directory])
        there.play("greedy")
        assert comparable(there) == comparable(here)


# --- scripted games ---------------------------------------------------------------------------------------------------
@pytest.mark.parametrize("directory", sorted(PORTED))
def test_scripted_game_is_deterministic_and_scores(directory: str):
    cls = world_class(directory)
    one = FakeEngine(cls, SMALL[directory])
    accepted = scripted(one)
    two = FakeEngine(cls, SMALL[directory])
    assert scripted(two) == accepted
    assert comparable(one) == comparable(two)
    assert one.meta["stub"] and one.meta["rules"] and one.meta["actions"]
    assert accepted > 0, f"{directory}: the stub moves played no accepted action"
    actors_admitted(one)


def test_rules_before_setup_equal_the_rules_after_it():
    """The adaptation: hello asks for the rules before setup(); they are the text the lab showed after setup()."""
    for directory in ("mapnet", "allocator", "pixels"):
        eng = FakeEngine(world_class(directory), SMALL[directory])
        assert eng.meta["rules"] == eng.world.rules()
        assert eng.meta["actions"] == eng.world.actions()


def test_allocator_agent_allocator_and_cuts_play():
    cls = world_class("allocator")
    for params in ({"allocator": "agent"}, {"allocator": "cut", "cutAt": [0.2, 0.333]}, {"allocator": "proportional"}):
        cfg = dict(SMALL["allocator"], agents=4, params=dict(SMALL["allocator"]["params"], **params))
        eng = FakeEngine(cls, cfg)
        f = eng.play("greedy")
        assert f["state"] == "closed" and f["world_final"], params


# --- the lab's own runs -----------------------------------------------------------------------------------------------
class LabReplay:
    """A recorded lab run fed through FakeEngine with the lab engine's budget and rate in front of the world."""

    def __init__(self, world: type[World] | str, run: Path) -> None:
        self.config = json.loads((run / "config.json").read_text())
        self.inputs = [json.loads(line) for line in (run / "inputs.jsonl").read_text().splitlines() if line]
        self.eng = FakeEngine(world, {k: v for k, v in self.config.items() if k != "task"})
        budget = dict(self.eng.meta["budget"])
        budget.update(self.config.get("budget") or {})
        self.cap, self.rate, self.burst = int(budget["actions"]), float(budget["perSecond"]), float(budget["burst"])
        self.used: dict[str, int] = {}
        self.bucket: dict[str, list[float]] = {}
        self.refused_by_engine = 0

    def allowed(self, agent: str, g: int) -> bool:
        """tasks/engine.py: the action budget, then the token bucket (taken even when the world then refuses)."""
        if self.used.get(agent, 0) >= self.cap:
            return False
        b = self.bucket.setdefault(agent, [self.burst, 0])
        b[0] = min(self.burst, b[0] + (g - b[1]) * self.rate / 1000.0)
        b[1] = g
        if b[0] < 1.0:
            return False
        b[0] -= 1.0
        return True

    def run(self) -> FakeEngine:
        t0 = 0
        for i in self.inputs:
            if i["k"] == "open":
                t0 = i["t"]
                self.eng.open(0)
                continue
            assert i["k"] == "act", f"an input this replay does not know: {i['k']}"
            agent, g, body = i["agent"], i["t"] - t0, i["body"]
            if not isinstance(body, dict) or body.get("a") not in self.eng.meta["actions"]:
                continue  # refused by the engine before the budget (unknown action)
            if not self.allowed(agent, g):
                self.refused_by_engine += 1
                continue
            if self.eng.act(g, agent, body).get("ok"):
                self.used[agent] = self.used.get(agent, 0) + 1
        self.eng.advance(self.eng.duration_ms)
        self.eng.close(self.eng.duration_ms, "time limit")
        return self.eng


def lab_runs() -> list[Any]:
    return [pytest.param(run, id=run.name) for run in sorted(RUNS.iterdir())]


def replay_world(run: Path) -> type[World] | str:
    world = json.loads((run / "expected.json").read_text())["world"]
    return world if world in BUILTIN else world_class(world)


@pytest.mark.parametrize("run", lab_runs())
def test_lab_run_replays_to_the_labs_final(run: Path):
    want = json.loads((run / "expected.json").read_text())
    eng = LabReplay(replay_world(run), run).run()
    final = eng.final()
    assert final["scores"] == want["scores"]
    assert final["world_final"] == want["taskFinal"]
    actors_admitted(eng)


TWICE = ("mapnet-topo-stack-m1", "spinup-solo-omp")


@pytest.mark.parametrize("run", [p for p in lab_runs() if p.values[0].name in TWICE])
def test_lab_run_replay_is_identical_twice(run: Path):
    one = LabReplay(replay_world(run), run).run()
    two = LabReplay(replay_world(run), run).run()
    assert comparable(one) == comparable(two)


# --- specs ------------------------------------------------------------------------------------------------------------
def specs() -> list[Any]:
    return [pytest.param(p, id=f"{p.parent.parent.name}/{p.stem}") for p in sorted(WORLDS.glob("*/specs/*.toml"))]


def spec_config(spec: dict[str, Any]) -> dict[str, Any]:
    """The engine config `openswarm run` derives from a spec (bin/openswarm/src/run.rs `engine_config`)."""
    w = spec["world"]
    c: dict[str, Any] = {"agents": spec["agents"]["count"], "durationS": w["duration_s"]}
    for k in ("seed", "teams", "params", "budget", "channels"):
        if k in w:
            c[k] = w[k]
    return c


@pytest.mark.parametrize("path", specs())
def test_spec_is_a_swarm_spec_whose_world_opens(path: Path):
    spec = tomllib.loads(path.read_text())
    assert set(spec) <= SPEC_KEYS[""]
    for section in ("world", "agents", "sandbox", "gateway"):
        assert set(spec.get(section, {})) <= SPEC_KEYS[section], f"{path.name}: unknown keys in [{section}]"
    assert 1 <= len(spec["name"]) <= 48
    assert spec["agents"]["client"] in CLIENTS
    assert spec["sandbox"]["kind"] == "firecracker"
    assert not {"usd_per_agent", "usd_total"} & set(spec.get("gateway", {})), "there are no spend caps"
    name = spec["world"]["name"]
    if name in BUILTIN:
        world: type[World] | str = name
    else:
        file, _, cls = name.rpartition(":")
        target = (path.parent / file).resolve()
        assert target.is_file(), f"{path.name}: {file} does not exist"
        world = load_world(f"{target}:{cls}")
    eng = FakeEngine(world, spec_config(spec))  # hello and setup on the arm's own config
    eng.open(0)
    assert len(eng.agents) == spec["agents"]["count"]


# --- parameters (the constants lifted into params; CATALOG.md "Parameters") -------------------------------------------
def game(directory: str, **params: Any) -> FakeEngine:
    cfg = dict(SMALL[directory])
    cfg["params"] = dict(cfg.get("params") or {}, **params)
    return FakeEngine(world_class(directory), cfg)


def test_mapnet_content_seed_fixes_the_map_apart_from_the_game_seed():
    base: Any = game("mapnet").world
    same: Any = game("mapnet", contentSeed=SMALL["mapnet"]["seed"]).world
    other: Any = game("mapnet", contentSeed="another-map").world
    assert same.roads == base.roads, "contentSeed equal to the seed is the default map"
    assert other.roads != base.roads


def test_mapnet_block_packets_keep_each_agents_clues_in_one_region():
    cfg = dict(SMALL["mapnet"], agents=2)
    regional = FakeEngine(world_class("mapnet"), dict(cfg, params=dict(cfg["params"], packetAssign="block")))
    w: Any = regional.world
    per = len(w.names) // int(w.p["regions"])
    for agent in w.eng.agents:
        regions = {w.index[c["a"]] // per for c in w.my_packets(agent) if c.get("a")}
        assert len(regions) <= 2, regions  # its own region, plus the far ends of cross-region roads
    mixed: Any = FakeEngine(world_class("mapnet"), cfg).world
    assert w.my_packets("agent-1") != mixed.my_packets("agent-1")


def test_mapnet_question_mix_submit_size_and_scoring_follow_their_params():
    w: Any = game("mapnet", questions=10, crossQuestionPct=0).world
    assert not any(q["across"] for q in w.questions)
    eng = game("mapnet", maxRoadsPerSubmit=2)
    eng.open(0)
    world: Any = eng.world
    names: list[str] = world.names
    roads = [[a, b, 5] for a, b in zip(names[:3], names[3:6], strict=True)]
    refused = eng.act(1000, "agent-1", {"a": "submit", "roads": roads})
    assert refused["error"] == '"roads" must be a list of 1 to 2 roads'
    assert eng.act(2000, "agent-1", {"a": "submit", "roads": roads[:2]})["ok"]
    m: Any = game("mapnet", mapWeightPct=100, inventedPenalty=3).world
    assert m.combined(40.0, 0.0) == 40.0
    assert "100% map accuracy" in m.rules() and "3 correct road(s)" in m.rules()
    assert "SCORING IN THIS GAME" not in game("mapnet").world.rules()


def test_allocator_content_seed_difficulty_and_check_sets_follow_their_params():
    base: Any = game("allocator").world
    alias: Any = game("allocator", contentSeed=SMALL["allocator"]["params"]["problemSeed"]).world
    assert alias.units == base.units, "contentSeed is the shared name of problemSeed"
    easy: Any = game("allocator", depthMix=[2], examples=5, devChecks=4, testChecks=6).world
    assert {len(u[0]) for u in easy.units} == {2}
    assert {(len(u[1]), len(u[2]), len(u[3])) for u in easy.units} == {(5, 4, 6)}
    assert "there are 6 hidden functions, each turns a list" in easy.rules() and "For each there are 5" in easy.rules()


def test_allocator_tranches_costs_and_wake_spread_follow_their_params():
    eng = game("allocator", tranches=[0.0, 0.5], probeCost=2, submitCost=3, wakeSpreadS=0)
    w: Any = eng.world
    eng.open(0)
    assert w.released == round(w.pool * 0.5), "the first of two tranches is half the pool"
    held = w.credits["agent-1"]
    r = eng.act(1000, "agent-1", {"a": "probe", "unit": 0, "input": [1, 2]})
    assert r["ok"] and w.credits["agent-1"] == held - 2
    w.credits["agent-1"] = 2
    assert not eng.act(2000, "agent-1", {"a": "submit", "unit": 0, "code": "def f(xs):\n    return xs\n"})["ok"]
    assert "A probe costs 2 credits and a submit 3" in w.rules()
    eng.advance(eng.duration_ms - 1)
    assert len(w.decisions) == 2, "one tranche at 0 and one at half time"
    wakes = [e for e in eng.events if e["kind"] == "task.credits"]
    assert wakes and all(e["t"] in (0, eng.duration_ms // 2) for e in wakes), "no spread: every wake at the tranche"


def test_spinup_tasks_words_and_content_seed_follow_their_params():
    eng = game("spinup", tasks=["token"], phraseWords=7, contentSeed="fixed")
    w: Any = eng.world
    assert all(len(p.split()) == 7 for p in w.phrase.values())
    eng.open(0)
    assert eng.act(1000, "agent-1", {"a": "answer", "task": "token", "value": w.token["agent-1"]})["ok"]
    assert eng.final()["world_final"]["solvedPct"] > 0, "one task is the whole game"
    assert eng.view("agent-1")["left"] == []
    assert "only the token task counts" in w.rules()
    again: Any = game("spinup", contentSeed="fixed", phraseWords=7).world  # same seed, same draws
    assert again.token == w.token


def test_pixels_hint_cells_set_how_many_wrong_cells_the_view_names():
    for k in (0, 3, 8):
        eng = game("pixels", hintCells=k)
        eng.open(0)
        assert len(eng.view("agent-1")["someWrongCells"]) == k
    assert "compare target and board yourself" in game("pixels", hintCells=0).world.rules()


# --- sweeps -----------------------------------------------------------------------------------------------------------
def test_sweep_writes_one_spec_per_combination_that_opens(tmp_path: Path):
    import importlib.util

    spec = importlib.util.spec_from_file_location("lab_worlds_sweep", WORLDS / "sweep.py")
    assert spec is not None and spec.loader is not None
    sweep = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(sweep)
    base = WORLDS / "mapnet" / "specs" / "topo-hubs.toml"
    out = tmp_path / "sweep"
    paths = sweep.variants(
        base,
        ['world.params.packetAssign=["mod", "block"]', "agents.count=[10, 20]"],
        ["world.duration_s=60", 'world.teams="all"'],
        out,
    )
    assert len(paths) == 4
    seen = set()
    for p in paths:
        s = tomllib.loads(p.read_text())
        assert s["world"]["duration_s"] == 60 and s["world"]["params"]["towns"] == 200
        seen.add((s["world"]["params"]["packetAssign"], s["agents"]["count"]))
        assert p.read_text().startswith("# mapnet / topo-hubs")
    assert seen == {("mod", 10), ("mod", 20), ("block", 10), ("block", 20)}
    with pytest.raises(FileExistsError):
        sweep.variants(base, [], [], out)


def test_sweep_refuses_invalid_later_arm_without_partial_output(tmp_path: Path):
    import importlib.util

    spec = importlib.util.spec_from_file_location("lab_sweep_invalid", WORLDS / "sweep.py")
    assert spec is not None and spec.loader is not None
    sweep = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(sweep)
    base = WORLDS / "mapnet" / "specs" / "topo-hubs.toml"
    out = tmp_path / "invalid-sweep"
    with pytest.raises(SystemExit, match="sweep arm 2.*invalid"):
        sweep.variants(base, ["world.params.inventedPenalty=[1,100000]"], [], out)
    assert not out.exists()
