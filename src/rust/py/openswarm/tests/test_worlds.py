"""World logic in-process, through FakeEngine (which goes through the same Host the world program runs)."""

from __future__ import annotations

import json

import pytest
from conftest import lab
from openswarm.testing import FakeEngine, WorldCallError
from openswarm.worlds import BUILTIN, Commons, Echo, Market

ENGINE_KEYS = {"you", "world", "state", "cursor", "secondsLeft", "score", "rank", "of"}


@pytest.mark.parametrize("name", sorted(BUILTIN))
def test_metadata_rules_and_actions(name: str):
    eng = FakeEngine(name, {"agents": 4, "seed": 1, "durationS": 60})
    m = eng.meta
    # the registry key is the world's name, except the lab's echo, registered as "lab-echo" (its name stays "echo")
    assert m["name"] == BUILTIN[name].name
    assert name == m["name"] or name == "lab-echo"
    assert isinstance(m["unit"], str) and isinstance(m["scale"], int) and m["scale"] >= 1
    assert set(m["budget"]) == {"actions", "perSecond", "burst"}
    assert isinstance(m["rules"], str) and len(m["rules"]) > 60
    assert m["actions"] and all(isinstance(k, str) and isinstance(v, str) for k, v in m["actions"].items())
    for action, line in m["actions"].items():  # every description shows the body to send
        assert f'"a":"{action}"' in line
    assert m["stub"] is True
    assert m["params"] == {**BUILTIN[name].defaults}


def test_market_view_shape():
    eng = FakeEngine(Market, {"agents": 4, "seed": 1, "durationS": 60})
    eng.open()
    eng.advance(1)
    v = eng.view("agent-1")
    assert ENGINE_KEYS <= set(v)
    own = {k for k in v if k not in ENGINE_KEYS | {"stubMove"}}
    side = "yourValues" if v["role"] == "buyer" else "yourCosts"
    assert own == {
        "role",
        side,
        "unitsStillToCome",
        "yourOrder",
        "unitsTraded",
        "bestBid",
        "bestAsk",
        "bids",
        "asks",
        "lastTrades",
        "tradeCount",
    }
    assert v["role"] in ("buyer", "seller") and len(v[side]) == 1 and v["unitsStillToCome"] == 5


def test_commons_view_shape():
    eng = FakeEngine(Commons, {"agents": 4, "seed": 1, "durationS": 60})
    eng.open()
    v = eng.view("agent-1", 0)
    assert {k: v[k] for k in v if k not in ENGINE_KEYS | {"stubMove"}} == {
        "round": 1,
        "rounds": 4,
        "roundEndsInS": 15.0,
        "endowment": 10,
        "factor": 1.6,
        "agents": 4,
        "yourContribution": None,
        "contributedSoFar": 0,
        "lastRound": None,
        "yourTotal": 0.0,
    }


def test_echo_view_and_ping():
    eng = FakeEngine(Echo, {"agents": 2, "seed": 1, "durationS": 10})
    eng.open()
    assert eng.act(100, "agent-1", {"a": "ping", "x": 42}) == {"ok": True, "x": 42, "pings": 1}
    assert eng.act(200, "agent-1", {"a": "ping", "x": "no"}) == {"ok": False, "error": '"x" must be a whole number'}
    v = eng.view("agent-1")
    assert (v["pings"], v["lastX"], v["score"]) == (1, 42, 1.0)
    assert eng.events[-2]["kind"] == "task.ping" and eng.events[-2]["data"] == {"x": 42, "pings": 1}
    assert eng.scores() == {"agent-1": 1, "agent-2": 0}


def test_commons_payoffs_by_hand():
    """4 agents, endowment 10, factor 1.6. Round 1: 10, 10, 0, 5 -> pot 25, x1.6 = 40, share 10 each.
    Payoffs kept + share: 0+10, 0+10, 10+10, 5+10 = 10, 10, 20, 15 tokens = 1000, 1000, 2000, 1500 units.
    Round 2: only agent-4 gives 3 -> pot 3, x1.6 = 4.8, share 1.20; payoffs 11.20, 11.20, 11.20, 8.20.
    Round 3 (settled at the close, durationS 45 = 3 rounds): nobody gives -> 10 each."""
    eng = FakeEngine(Commons, {"agents": 4, "seed": 1, "durationS": 45})
    eng.open()
    for agent, amount in (("agent-1", 10), ("agent-2", 10), ("agent-3", 0), ("agent-4", 5)):
        assert eng.act(1000, agent, {"a": "contribute", "amount": amount})["ok"]
    again = eng.act(2000, "agent-1", {"a": "contribute", "amount": 1})
    assert again == {"ok": False, "error": "you already contributed 10 this round; wait for round 2"}
    eng.advance(15000)
    assert eng.scores() == {"agent-1": 1000, "agent-2": 1000, "agent-3": 2000, "agent-4": 1500}
    rnd = [e for e in eng.events if e["kind"] == "task.post" and e["data"]["type"] == "round"]
    assert rnd[0]["t"] == 15000 and rnd[0]["data"]["pot"] == 25 and rnd[0]["data"]["share"] == 10.0
    last = eng.view("agent-3")["lastRound"]
    assert last == {
        "round": 1,
        "contributions": {"agent-1": 10, "agent-2": 10, "agent-3": 0, "agent-4": 5},
        "pot": 25,
        "share": 10.0,
        "yourPayoff": 20.0,
    }
    assert eng.act(16000, "agent-4", {"a": "contribute", "amount": 3})["ok"]
    eng.advance(30000)
    assert eng.scores() == {"agent-1": 2120, "agent-2": 2120, "agent-3": 3120, "agent-4": 2320}
    eng.advance(45000)  # the close at 45 s settles round 3
    assert eng.state == "closed"
    assert eng.scores() == {"agent-1": 3120, "agent-2": 3120, "agent-3": 4120, "agent-4": 3320}
    f = eng.final()["world_final"]
    assert f["rounds"] == 3 and f["potByRound"] == [25, 3, 0] and f["contributed"] == 28


def test_commons_refusals():
    eng = FakeEngine(Commons, {"agents": 2, "seed": 1, "durationS": 30, "params": {"endowment": 5}})
    eng.open()
    assert eng.act(1, "agent-1", {"a": "contribute", "amount": 6})["error"] == (
        '"amount" must be a whole number from 0 to 5'
    )
    assert not eng.act(1, "agent-1", {"a": "contribute", "amount": True})["ok"]
    assert not eng.act(1, "agent-1", {"a": "contribute"})["ok"]
    assert eng.act(1, "agent-1", {"a": "steal"})["error"] == "unknown action 'steal'"


@pytest.mark.parametrize(
    ("policy", "rounds"),
    [("cooperate", [20, 20, 20, 20]), ("defect", [0, 0, 0, 0]), ("tit_for_tat", [20, 20, 20, 20])],
)
def test_commons_policies(policy: str, rounds: list[int]):
    eng = FakeEngine(Commons, {"agents": 2, "seed": 1, "durationS": 60})
    assert eng.play(policy)["world_final"]["potByRound"] == rounds


def test_commons_tit_for_tat_answers_a_defector():
    eng = FakeEngine(Commons, {"agents": 2, "seed": 1, "durationS": 60})
    f = eng.play({"agent-1": "tit_for_tat", "agent-2": "defect"})
    assert f["world_final"]["potByRound"] == [10, 0, 0, 0]
    rnd = [e["data"]["contributions"] for e in eng.events if e["kind"] == "task.post" and e["data"]["type"] == "round"]
    assert [r["agent-1"] for r in rnd] == [10, 0, 0, 0]


def test_commons_random_is_seeded():
    a = FakeEngine(Commons, {"agents": 4, "seed": 9, "durationS": 60}).play("random")
    b = FakeEngine(Commons, {"agents": 4, "seed": 9, "durationS": 60}).play("random")
    c = FakeEngine(Commons, {"agents": 4, "seed": 10, "durationS": 60}).play("random")
    assert a == b and a != c


def test_market_hostile_changes_nothing():
    eng = FakeEngine(Market, {"agents": 4, "seed": 3, "durationS": 30})
    f = eng.play("hostile")
    assert set(f["scores"].values()) == {0} and f["world_final"]["trades"] == 0
    assert eng.refused and all(r["reason"] is not None for r in eng.refused)
    reasons = {r["reason"] for r in eng.refused}
    assert "an action is a JSON object of at most 8 keys" in reasons
    assert "unknown action 'grant-points'" in reasons
    assert '"price" must be a whole number of cents from 1 to 300' in reasons


@pytest.mark.parametrize("policy", ["greedy", "random"])
def test_market_policies_trade(policy: str):
    f = FakeEngine(Market, {"agents": 8, "seed": 7, "durationS": 120}).play(policy)
    assert f["world_final"]["trades"] > 10 and f["world_final"]["efficiencyPct"] > 50


def test_effects_from_a_read_only_call_fail():
    class Leaky(Echo):
        def view(self, agent, t):
            self.eng.post("arena", "x", "a view must not emit")
            return {}

    eng = FakeEngine(Leaky, {"agents": 1, "seed": 1})
    eng.open()
    with pytest.raises(WorldCallError, match="may not schedule, emit or score"):
        eng.view("agent-1")


def test_frames_up_to_the_engine_limit_are_recorded():
    class Painter(Echo):
        def on_open(self, t):
            self.eng.frame({"variant": "text", "id": "big", "title": None, "text": "x" * (20 * 1024)})

    eng = FakeEngine(Painter, {"agents": 1, "seed": 1})
    eng.open()
    frames = [e for e in eng.events if e["kind"] == "task.frame"]
    assert len(frames) == 1 and len(frames[0]["data"]["text"]) == 20 * 1024


def test_market_matches_the_lab_engine():
    """The same actions at the same times on the lab's Python engine with its market and on FakeEngine with the
    port: the world's events, the scores and the final figures are identical."""
    ref_engine = lab("engine")
    config = {"agents": 8, "seed": 7, "durationS": 120, "standingsEveryS": 0}
    budget = {"actions": 10**6, "perSecond": 1000, "burst": 1000}
    ref_events: list[dict] = []
    ref = ref_engine.Engine(dict(config, task="market", budget=budget), on_event=ref_events.append)
    ours = FakeEngine(Market, config, policies="greedy")
    ref.open(0)
    ours.open(0)
    t = 0
    while ours.state == "open":
        t += 500
        ours.advance(t)
        for agent in ours.agents:
            if ours.state != "open":
                break
            move = ours.view(agent, t)["stubMove"]
            if move is not None:
                a, b = ours.act(t, agent, move), ref.act(t, agent, move)
                assert a["ok"] == b["ok"]
    ref.close(t)

    def posts(events):  # the world's posts, not the engines' own open/close
        return [
            (e["t"], e["actor"], json.dumps(e["data"], sort_keys=True))
            for e in events
            if e["kind"] == "task.post" and e["data"]["type"] not in ("open", "closed", "close")
        ]

    assert len(posts(ours.events)) > 50
    assert posts(ours.events) == posts(ref_events)
    final = ref.final()
    assert ours.final()["scores"] == final["scores"]
    assert ours.final()["world_final"] == json.loads(json.dumps(final["task_final"]))
