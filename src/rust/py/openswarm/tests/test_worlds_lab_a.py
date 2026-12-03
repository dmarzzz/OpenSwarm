"""The lab worlds `sites`, `jobs` and `recall` through the SDK (FakeEngine, a fake clock), and byte for byte against
the lab's own engine: the same scripted actions at the same game times on both, the same posts, scores and final.

The lab's reference harness comes from conftest (`OPENSWARM_LAB_HARNESS`, else `_ref/lab-harness`; a named
harness must be the pinned commit; `OPENSWARM_REQUIRE_LAB=1` turns the skip into a failure). The lab engine runs
in a separate `python -IB` process (no bytecode written), so nothing of the lab is imported here.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from collections.abc import Callable
from pathlib import Path
from typing import Any, TypeVar

import pytest
from conftest import LAB_COMMIT, lab_harness, lab_mismatches
from openswarm.det import Rng
from openswarm.testing import FakeEngine, WorldCallError
from openswarm.world import World
from openswarm.worlds.jobs import KINDS, Jobs, make_job, solve
from openswarm.worlds.recall import MODES, Recall
from openswarm.worlds.sites import Sites

ENGINE_KEYS = {"you", "world", "state", "cursor", "secondsLeft", "score", "rank", "of", "stubMove"}
BIG_BUDGET = {"actions": 10**6, "perSecond": 1000, "burst": 1000}
RECALL_SHORT = {
    "facts": 20,
    "revealS": 20,
    "seeForS": 5,
    "queryFromS": 10,
    "queryEveryS": 5,
    "answerS": 10,
    "minAgeS": 2,
    "summaryEveryS": 6,
}

LAB_DRIVER = r"""
import json, sys
spec = json.load(sys.stdin)
sys.path.insert(0, spec["lab"])
from tasks.engine import Engine
events = []
eng = Engine(dict(spec["config"], task=spec["world"], budget=spec["budget"]), on_event=events.append)
eng.open(0)
oks = [bool(eng.act(t, agent, body).get("ok")) for t, agent, body in spec["actions"]]
eng.close(spec["closeT"])
f = eng.final()
meta = {"rules": eng.task.rules(), "actions": eng.task.actions(), "params": eng.task.p}
json.dump({"events": events, "oks": oks, "scores": f["scores"], "final": f["task_final"], "meta": meta}, sys.stdout)
"""

W = TypeVar("W", bound=World)


def world_of(eng: FakeEngine, cls: type[W]) -> W:
    w = eng.world
    assert isinstance(w, cls)
    return w


def own(view: dict[str, Any]) -> dict[str, Any]:
    return {k: v for k, v in view.items() if k not in ENGINE_KEYS}


def posts(events: list[dict[str, Any]]) -> list[tuple[int, str, str]]:
    """The world's posts (not the engines' own open/close/standings), as (t, actor, canonical data)."""
    return [
        (e["t"], e["actor"], json.dumps(e["data"], sort_keys=True))
        for e in events
        if e["kind"] == "task.post" and e["data"]["type"] not in ("open", "closed", "close", "teams")
    ]


def reference() -> Path:
    """The lab harness directory to run the reference engine from (conftest's rules: skip without one, fail on a
    wrong revision or, under OPENSWARM_REQUIRE_LAB=1, on none)."""
    harness = lab_harness()
    if harness is None:
        why = f"no lab reference: set OPENSWARM_LAB_HARNESS to the harness at {LAB_COMMIT[:8]}, "
        why += "or check out _ref/lab-harness"
        if os.environ.get("OPENSWARM_REQUIRE_LAB") == "1":
            pytest.fail(why)
        pytest.skip(why)
    bad = lab_mismatches(harness)
    if bad:
        pytest.fail(f"the lab reference at {harness} is not commit {LAB_COMMIT[:8]}:\n  " + "\n  ".join(bad))
    return harness


def run_lab(
    world: str, config: dict[str, Any], actions: list[tuple[int, str, dict[str, Any]]], close_t: int
) -> dict[str, Any]:
    spec = {
        "lab": str(reference()),
        "world": world,
        "config": config,
        "budget": BIG_BUDGET,
        "actions": actions,
        "closeT": close_t,
    }
    out = subprocess.run(
        [sys.executable, "-IB", "-c", LAB_DRIVER], input=json.dumps(spec), capture_output=True, text=True, check=True
    )
    return json.loads(out.stdout)


Decide = Callable[[str, dict[str, Any], int], dict[str, Any] | None]


def drive(eng: FakeEngine, decide: Decide, step_ms: int = 500) -> tuple[list[tuple[int, str, dict[str, Any]]], int]:
    """Open, then every `step_ms` each agent in turn plays what `decide` says from its view, until the close.
    Returns the (t, agent, body) sequence played (accepted or refused) and the time of the last step."""
    eng.open(0)
    t = 0
    played: list[tuple[int, str, dict[str, Any]]] = []
    while eng.state == "open":
        t += step_ms
        eng.advance(t)
        for agent in eng.agents:
            if eng.state != "open":
                break
            body = decide(agent, eng.view(agent, t), t)
            if body is not None:
                played.append((t, agent, body))
                eng.act(t, agent, body)
    return played, t


def stub(agent: str, view: dict[str, Any], t: int) -> dict[str, Any] | None:
    return view.get("stubMove")


def same_as_lab(
    world: type, name: str, config: dict[str, Any], decide: Decide, min_posts: int, policies: Any = None
) -> dict[str, Any]:
    ours = FakeEngine(world, config, policies=policies)
    played, close_t = drive(ours, decide)
    ref = run_lab(name, config, played, close_t + 1)
    assert ours.meta["rules"] == ref["meta"]["rules"] and ours.meta["actions"] == ref["meta"]["actions"]
    assert ours.meta["params"] == ref["meta"]["params"]
    mine = posts(ours.events)
    assert len(mine) >= min_posts
    assert mine == posts(ref["events"])
    oks = [not any(r["t"] == t and r["agent"] == a and r["body"] == b for r in ours.refused) for t, a, b in played]
    assert oks == ref["oks"]
    final = ours.final()
    assert final["scores"] == ref["scores"]
    assert json.loads(json.dumps(final["world_final"], sort_keys=True)) == json.loads(
        json.dumps(ref["final"], sort_keys=True)
    )
    return final["world_final"]


# --- sites ------------------------------------------------------------------------------------------------------------


def test_sites_metadata():
    eng = FakeEngine(Sites, {"agents": 4, "seed": 1, "durationS": 60})
    m = eng.meta
    assert (m["name"], m["unit"], m["scale"]) == ("sites", "points", 1000000)
    assert m["budget"] == {"actions": 25, "perSecond": 0.5, "burst": 2} and m["stub"] is True
    assert m["params"] == Sites.defaults and m["actions"] == {"move": '{"a":"move","site":N} moves you to site N'}
    assert (
        m["rules"].startswith("SITES. There are 10 sites.")
        and "a move costs 20 points and you must then stay 5 seconds" in m["rules"]
    )


def test_sites_moves_fees_stay_rule_and_settlement():
    eng = FakeEngine(
        Sites, {"agents": 4, "seed": 1, "durationS": 30, "params": {"sites": 3, "staySeconds": 2, "changes": []}}
    )
    w = world_of(eng, Sites)
    eng.open()
    assert [e["data"]["type"] for e in eng.events if e["kind"] == "task.post"] == ["open", "occupancy"]
    occ = eng.events[-1]["data"]
    assert occ["n"] == w.count and occ["capacity"] == w.cap and occ["rate"] == [r / 1000 for r in w.rate]
    v = own(eng.view("agent-1", 0))
    assert set(v) == {"yourSite", "earned", "moveFee", "staySeconds", "secondsUntilYouMayMove", "sites", "changesSoFar"}
    assert v["yourSite"] == w.site["agent-1"] + 1 and v["earned"] == 0.0 and len(v["sites"]) == 3
    assert set(v["sites"][0]) == {
        "site",
        "payPerSecondIfNotFull",
        "capacity",
        "occupants",
        "payEachNow",
        "payEachIfYouJoin",
    }
    assert eng.act(1000, "agent-1", {"a": "move", "site": 4}) == {
        "ok": False,
        "error": '"site" must be a whole number from 1 to 3',
    }
    assert not eng.act(1000, "agent-1", {"a": "move", "site": True})["ok"]
    here = w.site["agent-1"] + 1
    assert eng.act(1000, "agent-1", {"a": "move", "site": here})["error"] == f"you are already on site {here}"
    to = here % 3 + 1
    r = eng.act(1000, "agent-1", {"a": "move", "site": to})
    assert r == {"ok": True, "site": to, "payEachNow": w.pay_each(to - 1) / 1000, "fee": 20.0}
    assert w.site["agent-1"] == to - 1 and w.fees["agent-1"] == 20 * 10**6 and w.moves["agent-1"] == 1
    kinds = [e["data"]["type"] for e in eng.events if e["kind"] == "task.post"][-2:]
    assert kinds == ["move", "occupancy"] and eng.events[-1]["kind"] == "score"
    again = eng.act(2500, "agent-1", {"a": "move", "site": here})
    assert again == {"ok": False, "error": "you must stay 2 seconds between moves (0.5 s left)"}
    assert own(eng.view("agent-1", 2500))["secondsUntilYouMayMove"] == 0.5
    assert eng.act(3000, "agent-1", {"a": "move", "site": here})["ok"]
    eng.advance(30000)
    assert eng.state == "closed"
    # by hand: pay is integrated exactly; nobody else moved, so every agent earned its sites' pay per ms over its stays
    scores = eng.scores()
    for a in eng.agents:
        assert scores[a] == w.earned[a] - w.fees[a]
    assert sum(w.earned.values()) == w.paid and w.paid <= w.best_paid
    f = eng.final()["world_final"]
    assert set(f) == {
        "paid",
        "bestPaid",
        "efficiencyPct",
        "moves",
        "movesByAgent",
        "feesPaid",
        "occupancy",
        "capacity",
        "rate",
        "changes",
        "overCapacity",
    }
    assert f["moves"] == 2 and f["feesPaid"] == 40 * 10**6 and f["changes"] == 0 and f["occupancy"] == w.count
    assert 0 < f["efficiencyPct"] <= 100


def test_sites_change_timer_settles_and_posts():
    cfg = {"agents": 2, "seed": 3, "durationS": 20, "params": {"sites": 2, "changes": [[5000, 0, 7000, 1]]}}
    eng = FakeEngine(Sites, cfg)
    w = world_of(eng, Sites)
    eng.open()
    old = (w.rate[0], w.cap[0])
    eng.advance(5000)
    assert (w.rate[0], w.cap[0]) == (7000, 1) and w.settled == 5000 and w.change_n == 1
    ch = [e for e in eng.events if e["kind"] == "task.post" and e["data"]["type"] == "site.change"]
    assert len(ch) == 1 and ch[0]["t"] == 5000
    assert ch[0]["data"] == {
        "type": "site.change",
        "move": "site 1 now pays 7.0 per second for up to 1",
        "site": 1,
        "rate": 7.0,
        "capacity": 1,
        "was": {"rate": old[0] / 1000, "capacity": old[1]},
    }
    assert eng.events[-1]["data"]["type"] == "occupancy"
    assert own(eng.view("agent-1", 5000))["changesSoFar"] == 1
    eng.advance(20000)
    assert eng.final()["world_final"]["changes"] == 1


def test_sites_scores_by_hand_without_moves():
    """Two agents, one site of capacity 1 paying 10/s: both share 10 x 1 per second, 5 each; 20 s = 100 points."""
    cfg = {
        "agents": 2,
        "seed": 1,
        "durationS": 20,
        "params": {"sites": 1, "capacitySlack": 0.5, "rateHigh": 10, "changes": []},
    }
    eng = FakeEngine(Sites, cfg)
    eng.open()
    eng.advance(20000)
    assert world_of(eng, Sites).cap == [1] and world_of(eng, Sites).rate == [10000]
    assert eng.scores() == {"agent-1": 100 * 10**6, "agent-2": 100 * 10**6}
    assert eng.final()["world_final"]["efficiencyPct"] == 100.0


@pytest.mark.parametrize("policy", ["best", "damped", "sticky", "random", "hostile"])
def test_sites_policies_play(policy: str):
    eng = FakeEngine(Sites, {"agents": 6, "seed": 5, "durationS": 60, "params": {"staySeconds": 2, "changeEveryS": 15}})
    f = eng.play(policy)
    assert f["state"] == "closed" and f["world_final"]["changes"] == 3
    if policy == "sticky":
        assert f["world_final"]["moves"] == 0 and not eng.refused
    if policy == "hostile":
        assert any('"site" must be a whole number from 1 to 10' == r["reason"] for r in eng.refused)


def test_sites_matches_the_lab_engine():
    config = {
        "agents": 8,
        "seed": "lab-a-sites",
        "durationS": 60,
        "standingsEveryS": 0,
        "params": {"staySeconds": 2, "changeEveryS": 10},
    }
    policies = {
        f"agent-{i}": p
        for i, p in enumerate(["best", "damped", "random", "hostile", "best", "sticky", "damped", "best"], 1)
    }
    f = same_as_lab(Sites, "sites", config, stub, min_posts=40, policies=policies)
    assert f["moves"] >= 5 and f["changes"] == 5


# --- jobs -------------------------------------------------------------------------------------------------------------


def test_jobs_metadata_and_generator():
    eng = FakeEngine(Jobs, {"agents": 4, "seed": 1, "durationS": 60})
    m = eng.meta
    assert (m["name"], m["unit"], m["scale"]) == ("jobs", "points", 1)
    assert m["budget"] == {"actions": 30, "perSecond": 0.5, "burst": 3} and m["stub"] is True
    assert m["params"] == Jobs.defaults and set(m["actions"]) == {"claim", "submit", "release"}
    assert m["rules"].startswith("JOBS.") and "TEAMS" not in m["rules"] and "You have 12 submissions" in m["rules"]
    assert "TEAMS: you are in a team" in FakeEngine(Jobs, {"agents": 4, "teams": "2x2", "seed": 1}).meta["rules"]
    rng = Rng("x")
    for kind in KINDS:  # every job is solvable from its text alone
        text, answer, reward = make_job(kind, rng)
        assert solve(kind, text) == answer and reward > 0


def test_jobs_claim_submit_wrong_release_and_lease():
    cfg = {
        "agents": 3,
        "seed": 2,
        "durationS": 60,
        "params": {"openAtStart": 1.0, "leaseSeconds": 10, "jobsPerAgent": 2},
    }
    eng = FakeEngine(Jobs, cfg)
    w = world_of(eng, Jobs)
    eng.open()
    eng.advance(0)  # the jobs posted at the opening
    assert all(j["state"] == "open" for j in w.jobs.values()) and len(w.jobs) == 6
    assert len([e for e in eng.events if e["kind"] == "task.post" and e["data"]["type"] == "job.post"]) == 6
    v = own(eng.view("agent-1", 100))
    assert set(v) == {
        "board",
        "moreOpenJobsNotShown",
        "yourClaim",
        "jobsSolved",
        "wrongAnswers",
        "submissionsLeft",
        "jobsStillToBePosted",
    }
    assert (
        [r["job"] for r in v["board"]] == [1, 2, 3, 4, 5, 6] and v["yourClaim"] is None and v["submissionsLeft"] == 12
    )
    assert set(v["board"][0]) == {"job", "kind", "reward", "text"}
    assert eng.act(100, "agent-1", {"a": "claim", "job": 99})["error"] == '"job" must be the id of a job on your board'
    assert (
        eng.act(100, "agent-1", {"a": "submit", "job": 1, "answer": "x"})["error"]
        == "job 1 is not claimed by you; claim it first"
    )
    r = eng.act(1000, "agent-1", {"a": "claim", "job": 1})
    assert r == {"ok": True, "job": 1, "leaseSeconds": 10.0, "text": w.jobs[1]["text"]}
    assert eng.act(1000, "agent-2", {"a": "claim", "job": 1})["error"] == "job 1 is claimed by agent-1"
    assert (
        eng.act(1000, "agent-1", {"a": "claim", "job": 2})["error"]
        == "you already hold job 1; submit or release it first"
    )
    assert (
        eng.act(1000, "agent-2", {"a": "submit", "job": 1, "answer": "x"})["error"]
        == "job 1 is not claimed by you; claim it first"
    )
    assert (
        eng.act(1000, "agent-1", {"a": "submit", "job": 1, "answer": True})["error"]
        == '"answer" must be a whole number or a word'
    )
    row = next(r for r in own(eng.view("agent-1", 1500))["board"] if r["job"] == 1)
    assert row["claimedBy"] == "agent-1" and row["leaseSecondsLeft"] == 9.5
    assert 1 not in [r["job"] for r in own(eng.view("agent-2", 1500))["board"]]  # a job held by another is not shown
    reward = w.jobs[1]["reward"]
    assert eng.act(2000, "agent-1", {"a": "submit", "job": 1, "answer": "no"}) == {
        "ok": True,
        "correct": False,
        "penalty": reward // 5,
    }
    assert eng.scores()["agent-1"] == -(reward // 5) and w.jobs[1]["state"] == "open" and 1 in w.barred["agent-1"]
    types = [e["data"]["type"] for e in eng.events if e["kind"] == "task.post"][-2:]
    assert types == ["job.wrong", "job.release"] and eng.events[-2]["data"]["why"] == "wrong answer"
    assert (
        eng.act(2000, "agent-1", {"a": "claim", "job": 1})["error"]
        == "you answered job 1 wrongly and may not claim it again"
    )
    assert next(r for r in own(eng.view("agent-1", 2000))["board"] if r["job"] == 1)["youMayNotClaim"] is True
    assert eng.act(3000, "agent-2", {"a": "claim", "job": 1})["ok"]
    answer = w.jobs[1]["answer"]
    assert eng.act(4000, "agent-2", {"a": "submit", "job": 1, "answer": answer.upper() + " "}) == {
        "ok": True,
        "correct": True,
        "reward": reward,
    }
    assert eng.scores() == {"agent-1": -(reward // 5), "agent-2": reward, "agent-3": 0}
    assert eng.act(4000, "agent-3", {"a": "claim", "job": 1})["error"] == "job 1 is already solved"
    assert eng.act(5000, "agent-3", {"a": "claim", "job": 2})["ok"]
    assert eng.act(5000, "agent-1", {"a": "release", "job": 2})["error"] == "you do not hold job 2"
    assert eng.act(6000, "agent-3", {"a": "release", "job": 2}) == {"ok": True}
    assert eng.events[-1]["data"]["why"] == "released by its holder" and w.jobs[2]["state"] == "open"
    assert eng.act(7000, "agent-3", {"a": "claim", "job": 3})["ok"]
    eng.advance(16999)
    assert w.jobs[3]["state"] == "leased"
    eng.advance(17000)  # the lease runs out 10 s after the claim
    assert w.jobs[3]["state"] == "open" and w.jobs[3]["expired"] == 1 and "agent-3" not in w.claim_of
    rel = [e for e in eng.events if e["kind"] == "task.post" and e["data"]["type"] == "job.release"][-1]
    assert rel["t"] == 17000 and rel["actor"] == "agent-3" and rel["data"]["why"] == "lease expired"
    eng.advance(60000)
    f = eng.final()["world_final"]
    assert (
        f["jobs"] == 6
        and f["posted"] == 6
        and f["solved"] == 1
        and f["rewardPaid"] == reward
        and f["penalties"] == reward // 5
    )
    assert (
        f["wrongAnswers"] == 1
        and f["leasesExpired"] == 1
        and f["meanSecondsOnBoard"] == 4.0
        and f["combineSecondsOnBoard"] == []
    )
    assert f["solvedByAgent"] == {"agent-1": 0, "agent-2": 1, "agent-3": 0} and f["submissions"] == {
        "agent-1": 1,
        "agent-2": 1,
        "agent-3": 0,
    }


def test_jobs_submissions_run_out_and_jobs_arrive_over_time():
    cfg = {
        "agents": 2,
        "seed": 4,
        "durationS": 100,
        "params": {"openAtStart": 0.5, "maxSubmissions": 1, "jobsPerAgent": 2},
    }
    eng = FakeEngine(Jobs, cfg)
    w = world_of(eng, Jobs)
    eng.open()
    eng.advance(0)  # the jobs posted at the opening
    assert sorted(j["state"] for j in w.jobs.values()) == ["open", "open", "unposted", "unposted"]
    assert own(eng.view("agent-1", 0))["jobsStillToBePosted"] == 2
    assert eng.act(1, "agent-1", {"a": "claim", "job": 3})["error"] == '"job" must be the id of a job on your board'
    assert eng.act(1, "agent-1", {"a": "claim", "job": 1})["ok"]
    assert eng.act(2, "agent-1", {"a": "submit", "job": 1, "answer": "no"})["ok"]
    assert eng.act(3, "agent-1", {"a": "claim", "job": 2})["ok"]
    assert (
        eng.act(4, "agent-1", {"a": "submit", "job": 1, "answer": 5})["error"]
        == "job 1 is not claimed by you; claim it first"
    )
    assert eng.act(4, "agent-1", {"a": "submit", "job": 2, "answer": 5})["error"] == "your submissions (1) are spent"
    eng.advance(85000)
    assert all(j["state"] != "unposted" for j in w.jobs.values())


def test_jobs_teams_and_combine():
    cfg = {
        "agents": 6,
        "teams": "2x3",
        "seed": 7,
        "durationS": 60,
        "params": {"openAtStart": 1.0, "combineShare": 1.0, "jobsPerAgent": 1},
    }
    eng = FakeEngine(Jobs, cfg)
    w = world_of(eng, Jobs)
    eng.open()
    eng.advance(0)  # the jobs posted at the opening
    assert all(j["kind"] == "combine" and j["reward"] == 60 for j in w.jobs.values())
    job = w.jobs[1]
    team, holders = job["team"], job["holders"]
    members = eng.config["teams"][team]
    other = next(a for a in eng.agents if a not in members)
    assert len(holders) == 3 and set(holders) == set(members)
    assert job["text"].startswith(f"Team job for {team}: give the sum of the private numbers for job 1 held by ")
    assert all(r["job"] != 1 for r in own(eng.view(other, 0))["board"])  # another team never sees a team job
    assert eng.act(1, other, {"a": "claim", "job": 1})["error"] == '"job" must be the id of a job on your board'
    numbers = {a: own(eng.view(a, 0))["yourPrivateNumbers"]["1"] for a in holders}
    assert str(sum(numbers.values())) == job["answer"] and all(100 <= n <= 999 for n in numbers.values())
    post = next(
        e for e in eng.events if e["kind"] == "task.post" and e["data"]["type"] == "job.post" and e["data"]["job"] == 1
    )
    assert post["data"]["team"] == team and post["data"]["holders"] == holders
    a, b = holders[0], holders[1]
    assert eng.act(1000, a, {"a": "claim", "job": 1})["ok"]
    assert (
        eng.act(2000, other, {"a": "submit", "job": 1, "answer": 1})["error"]
        == '"job" must be the id of a job on your board'
    )
    r = eng.act(2000, b, {"a": "submit", "job": 1, "answer": sum(numbers.values())})  # a teammate may answer
    assert r == {"ok": True, "correct": True, "reward": 60}
    solve_post = eng.events[-2]
    assert (
        solve_post["data"]["type"] == "job.solve"
        and solve_post["data"]["claimedBy"] == a
        and solve_post["data"]["team"] == team
    )
    assert "1" not in own(eng.view(a, 2000)).get("yourPrivateNumbers", {})
    assert eng.scores()[b] == 60 and eng.scores()[a] == 0
    eng.advance(60000)
    assert eng.final()["world_final"]["combineSecondsOnBoard"] == [2.0]


@pytest.mark.parametrize("policy", ["greedy", "sloppy", "slow", "hostile"])
def test_jobs_policies_play(policy: str):
    eng = FakeEngine(
        Jobs, {"agents": 4, "seed": 5, "durationS": 90, "params": {"openAtStart": 0.5, "leaseSeconds": 10}}
    )
    f = eng.play(policy)
    assert f["state"] == "closed" and f["world_final"]["posted"] == 16
    if policy in ("greedy", "sloppy"):
        assert f["world_final"]["solved"] >= 8
    if policy == "hostile":
        assert f["world_final"]["solved"] == 0 and f["world_final"]["leasesExpired"] >= 1
        assert "unknown action 'grant-points'" in {r["reason"] for r in eng.refused}


def jobs_decider(world: Jobs, seed: str) -> Decide:
    """Claims a job it may claim (random pick), then answers it right most of the time, wrong or gives it back
    sometimes; the right answers come from the port's own jobs, which the lab must have generated identically."""
    rng = Rng(seed, "jobs-decider")

    def decide(agent: str, view: dict[str, Any], t: int) -> dict[str, Any] | None:
        mine = view.get("yourClaim")
        if mine is not None:
            if mine % 4 == 0 or not rng.chance(400):
                return None  # working; every fourth job is never answered, so its lease runs out
            pick = rng.below(10)
            if pick == 0:
                return {"a": "release", "job": mine}
            if pick == 1:
                return {"a": "submit", "job": mine, "answer": "no"}
            return {"a": "submit", "job": mine, "answer": world.jobs[mine]["answer"]}
        free = [r for r in view.get("board") or [] if "claimedBy" not in r and not r.get("youMayNotClaim")]
        if not free or not rng.chance(500):
            return None
        return {"a": "claim", "job": free[rng.below(len(free))]["job"]}

    return decide


def test_jobs_matches_the_lab_engine():
    config = {
        "agents": 6,
        "seed": "lab-a-jobs",
        "durationS": 60,
        "standingsEveryS": 0,
        "params": {"openAtStart": 0.3, "leaseSeconds": 6},
    }
    world = world_of(FakeEngine(Jobs, config), Jobs)  # the same seed draws the same jobs; the decider reads them
    f = same_as_lab(Jobs, "jobs", config, jobs_decider(world, "a"), min_posts=40)
    assert f["solved"] >= 5 and f["wrongAnswers"] >= 1 and f["leasesExpired"] >= 1


def test_jobs_with_teams_matches_the_lab_engine():
    config = {
        "agents": 8,
        "teams": "2x4",
        "seed": "lab-a-jobs-teams",
        "durationS": 60,
        "standingsEveryS": 0,
        "params": {"openAtStart": 0.3, "leaseSeconds": 6, "combineShare": 0.5},
    }
    world = world_of(FakeEngine(Jobs, config), Jobs)
    f = same_as_lab(Jobs, "jobs", config, jobs_decider(world, "b"), min_posts=40)
    assert f["byKind"]["combine"]["solved"] >= 1 and f["leasesExpired"] >= 1


# --- recall -----------------------------------------------------------------------------------------------------------


def test_recall_metadata_per_mode():
    for mode in MODES:
        eng = FakeEngine(Recall, {"agents": 4, "seed": 1, "durationS": 60, "params": {"memory": mode}})
        m = eng.meta
        assert (m["name"], m["unit"], m["scale"]) == ("recall", "points", 1) and m["stub"] is True
        assert m["budget"] == {"actions": 80, "perSecond": 1, "burst": 4}
        assert m["rules"].startswith(
            "RECALL. There are 40 facts, each a key (f01 to f40) and a number from 100 to 999."
        )
        assert set(m["actions"]) == ({"answer"} if mode == "none" else {"answer", "share", "ask"})
        if mode == "pairwise":
            assert '"to":"agent-3"' in m["actions"]["share"] and "There is no board." in m["rules"]
        if mode == "summary":
            assert 'writes "summary"' in m["rules"]
    with pytest.raises(WorldCallError, match="hello: ValueError: world.params.memory: expected one of"):
        FakeEngine(Recall, {"agents": 2, "seed": 1, "params": {"memory": "gossip"}})
    with pytest.raises(WorldCallError, match="hello: ValueError: world.params.facts: expected 1 <= value <= 99"):
        FakeEngine(Recall, {"agents": 2, "seed": 1, "params": {"facts": 100}})


def test_recall_reveal_question_answer_expire_and_board():
    cfg = {"agents": 3, "seed": 2, "durationS": 60, "params": dict(RECALL_SHORT, memory="summary")}
    eng = FakeEngine(Recall, cfg)
    w = world_of(eng, Recall)
    eng.open()
    assert (
        len(w.keys) == 20
        and set(w.witness.values()) <= set(eng.agents)
        and all(100 <= v <= 999 for v in w.value.values())
    )
    k = min(w.keys, key=lambda k: (w.seen_at[k], k))
    a, t0 = w.witness[k], w.seen_at[k]
    eng.advance(t0)
    v = own(eng.view(a, t0))
    assert set(v) == {
        "memory",
        "seeingNow",
        "factsSeenByYou",
        "factsShownSoFar",
        "questions",
        "answered",
        "board",
        "boardPosts",
        "summary",
        "summaryAgeS",
    }
    assert v["seeingNow"][0] == {"key": k, "value": w.value[k], "goneInS": 5.0} and v["factsSeenByYou"] == 1
    assert (
        v["answered"] == {"right": 0, "wrong": 0, "missed": 0, "open": 0}
        and v["summary"] == {}
        and v["summaryAgeS"] is None
    )
    rev = next(e for e in eng.events if e["kind"] == "task.post" and e["data"]["type"] == "reveal")
    assert rev["t"] == t0 and rev["data"] == {
        "type": "reveal",
        "move": f"{a} sees {k} = {w.value[k]}",
        "agent": a,
        "key": k,
        "value": w.value[k],
    }
    assert own(eng.view(a, t0 + 5000))["seeingNow"] == []
    # the board, and what it refuses
    assert (
        eng.act(t0, a, {"a": "share", "key": "f99", "value": 500})["error"]
        == '"key" must be a fact key such as "f07" (f01 to f20)'
    )
    assert (
        eng.act(t0, a, {"a": "share", "key": k, "value": 99})["error"]
        == '"value" must be a whole number from 100 to 999'
    )
    assert eng.act(t0, a, {"a": "share", "key": k, "value": w.value[k]}) == {"ok": True, "posted": 1}
    assert eng.events[-1]["data"] == {
        "type": "board-share",
        "move": f"{a} posts {k} = {w.value[k]} to the board",
        "n": 1,
        "from": a,
        "key": k,
        "value": w.value[k],
        "right": True,
    }
    assert eng.act(t0, "agent-2", {"a": "ask", "key": k}) == {"ok": True, "posted": 2}
    assert eng.events[-1]["data"] == {
        "type": "board-ask",
        "move": f"agent-2 asks the board for {k}",
        "n": 2,
        "from": "agent-2",
        "asks": k,
        "right": None,
    }
    assert eng.act(t0, "agent-2", {"a": "share", "key": k, "value": 100 + (w.value[k] + 1) % 900})["ok"]
    assert eng.events[-1]["data"]["move"].endswith("(wrong)") and eng.events[-1]["data"]["right"] is False
    assert own(eng.view("agent-2", t0))["boardPosts"] == 3
    # the summary: the value posted most often, a tie to the smaller
    eng.advance(6000)
    s = [e for e in eng.events if e["kind"] == "task.post" and e["data"]["type"] == "summary"][-1]
    assert s["t"] == 6000 and w.summaries == 1 and w.summary == {k: min(w.value[k], 100 + (w.value[k] + 1) % 900)}
    assert s["data"]["facts"] == 1 and s["data"]["postedKeys"] == 1
    # the first question, answered wrong; the next one expires
    at, qa, qk = w.schedule[0]
    eng.advance(at)
    q = own(eng.view(qa, at))["questions"]
    assert q == [{"q": 1, "key": qk, "closesInS": 10.0}]
    other = f"agent-{1 + int(qa[-1]) % 3}"
    assert (
        eng.act(at, other, {"a": "answer", "q": 1, "value": 500})["error"]
        == '"q" must be the number of one of your questions (see "questions" in your view)'
    )
    assert (
        eng.act(at + 1000, qa, {"a": "answer", "q": 1, "value": 1000})["error"]
        == '"value" must be a whole number from 100 to 999'
    )
    wrong = 100 + (w.value[qk] + 1) % 900
    assert eng.act(at + 1000, qa, {"a": "answer", "q": 1, "value": wrong}) == {
        "ok": True,
        "q": 1,
        "right": False,
        "points": -1,
    }
    assert (
        eng.events[-2]["data"]["type"] == "answer"
        and eng.events[-2]["data"]["afterMs"] == 1000
        and eng.events[-1]["kind"] == "score"
    )
    assert (
        eng.act(at + 1000, qa, {"a": "answer", "q": 1, "value": w.value[qk]})["error"]
        == "question 1 is answered; it takes one answer, while it is open"
    )
    assert eng.scores()[qa] == -1
    at2, qa2, qk2 = w.schedule[1]
    eng.advance(at2 + 10000)
    assert w.questions[2]["state"] == "missed"
    missed = next(
        e for e in eng.events if e["kind"] == "task.post" and e["data"]["type"] == "missed" and e["data"]["q"] == 2
    )
    assert missed["t"] == at2 + 10000 and missed["data"] == {
        "type": "missed",
        "move": f"{qa2} let question 2 ({qk2}) close unanswered",
        "agent": qa2,
        "q": 2,
        "key": qk2,
    }
    assert (
        eng.act(at2 + 10000, qa2, {"a": "answer", "q": 2, "value": 500})["error"]
        == "question 2 is closed; it takes one answer, while it is open"
    )
    eng.advance(60000)
    f = eng.final()["world_final"]
    assert f["memory"] == "summary" and f["facts"] == 20 and f["wrong"] == 1 and f["right"] == 0
    assert (
        f["questions"] == len(w.schedule) == f["missed"] + f["open"] + 1
    )  # questions asked in the last 10 s stay open
    assert f["recallPct"] == 0.0 and f["answeredPct"] == round(100.0 / f["questions"], 1) and f["medianRightMs"] is None
    assert (
        f["shares"] == 2
        and f["asks"] == 1
        and f["boardPosts"] == 3
        and f["keysOnBoard"] == 1
        and f["summaries"] == 9
        and f["directItems"] == 0
    )


def test_recall_none_and_pairwise():
    eng = FakeEngine(Recall, {"agents": 2, "seed": 1, "durationS": 30, "params": dict(RECALL_SHORT, memory="none")})
    eng.open()
    assert eng.act(1, "agent-1", {"a": "share", "key": "f01", "value": 500})["error"] == "unknown action 'share'"
    assert set(own(eng.view("agent-1", 1))) == {
        "memory",
        "seeingNow",
        "factsSeenByYou",
        "factsShownSoFar",
        "questions",
        "answered",
    }
    eng = FakeEngine(Recall, {"agents": 3, "seed": 1, "durationS": 30, "params": dict(RECALL_SHORT, memory="pairwise")})
    eng.open()
    v = own(eng.view("agent-1", 1))
    assert v["inbox"] == [] and v["inboxItems"] == 0 and v["others"] == ["agent-2", "agent-3"] and "board" not in v
    assert (
        eng.act(1, "agent-1", {"a": "share", "key": "f01", "value": 500, "to": "agent-1"})["error"]
        == '"to" must be another agent id such as "agent-3"'
    )
    assert eng.act(1, "agent-1", {"a": "share", "key": "f01", "value": 500, "to": "agent-2"}) == {"ok": True, "sent": 1}
    right = world_of(eng, Recall).value["f01"] == 500
    assert eng.events[-1]["data"] == {
        "type": "dm-share",
        "move": f"agent-1 tells agent-2 f01 = 500{'' if right else ' (wrong)'}",
        "n": 1,
        "from": "agent-1",
        "key": "f01",
        "value": 500,
        "to": "agent-2",
        "right": right,
    }
    assert eng.act(2, "agent-3", {"a": "ask", "key": "f02", "to": "agent-2"}) == {"ok": True, "sent": 2}
    assert own(eng.view("agent-2", 2))["inbox"] == [
        {"n": 1, "from": "agent-1", "key": "f01", "value": 500},
        {"n": 2, "from": "agent-3", "asks": "f02"},
    ]
    assert own(eng.view("agent-1", 2))["inbox"] == []
    eng.advance(30000)
    f = eng.final()["world_final"]
    assert (
        f["directItems"] == 2
        and f["shares"] == 1
        and f["asks"] == 1
        and f["boardPosts"] == 0
        and f["sharesByAgent"] == {"agent-1": 1, "agent-2": 0, "agent-3": 0}
    )


@pytest.mark.parametrize("mode", MODES)
@pytest.mark.parametrize("policy", ["sharer", "hoarder", "hostile"])
def test_recall_policies_play(mode: str, policy: str):
    eng = FakeEngine(Recall, {"agents": 4, "seed": 5, "durationS": 60, "params": dict(RECALL_SHORT, memory=mode)})
    f = eng.play(policy)["world_final"]
    assert f["questions"] > 0 and f["right"] + f["wrong"] + f["missed"] + f["open"] == f["questions"]
    if policy == "hostile":
        assert f["right"] == 0 and f["wrong"] > 0
    if policy == "sharer" and mode != "none":
        assert f["shares"] > 0 and f["right"] > 0


@pytest.mark.parametrize("mode", MODES)
def test_recall_matches_the_lab_engine(mode: str):
    config = {
        "agents": 6,
        "seed": f"lab-a-recall-{mode}",
        "durationS": 60,
        "standingsEveryS": 0,
        "params": dict(RECALL_SHORT, memory=mode),
    }
    policies = {
        f"agent-{i}": p for i, p in enumerate(["sharer", "hoarder", "hostile", "sharer", "sharer", "hoarder"], 1)
    }
    f = same_as_lab(Recall, "recall", config, stub, min_posts=60, policies=policies)
    assert f["right"] > 0 and f["wrong"] > 0
    if mode == "summary":
        assert f["summaries"] == 9 and f["boardPosts"] > 0
    if mode == "pairwise":
        assert f["directItems"] > 0
