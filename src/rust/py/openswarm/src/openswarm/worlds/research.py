"""Bounded coordination games (ported faithfully from the lab's `tasks/research.py`).

The eight research games are here; the margin games (wildfire, dossier) are in `research_margin.py` and share this
module's Friction dials. Worlds are built from named engine RNG streams. A team owns one world; without explicit
teams all agents cooperate in one world. Scores are distributed once across members, not multiplied by team size.

The lab's Echo keeps `name = "echo"` (the name is written into the open event and final.json, and parity is byte
exact) but is exported as `LabEcho`, because the SDK already has a world named `echo` (`worlds/echo.py`); the
registry lists it under another key.

Stub policies are the lab's scripted controls (`tasks/research_strategies.py`): `careful`, `careless` and `hostile`;
any other policy plays `careful`, the lab's default. They read only what the view shows.
"""

from __future__ import annotations

from collections.abc import Callable, Sequence
from copy import deepcopy
from itertools import product
from typing import Any

from ..world import Eng, Json, World


def integer(value: Any, lo: int, hi: int) -> bool:
    return type(value) is int and lo <= value <= hi


def number(value: Any, lo: float, hi: float) -> bool:
    return type(value) in (int, float) and lo <= value <= hi


FRICTION_COUNTERS = (
    "conflictingDecisions",
    "lagHiddenReads",
    "duplicateWork",
    "reworkActions",
    "commsCredits",
    "blockedMs",
    "gateRefusals",
    "blocks",
)


class Friction:
    """Optional friction dials of the margin games and escrow, all OFF unless a parameter names them:

    finality        first (default: the first team decision locks the item) | last (a later one replaces it) |
                    penalize (a contradicting decision costs -4; both stand and the item scores as wrong)
    noteChars       cap on board note text (0: none beyond the game's own)
    visibilityLagS  a board entry reaches the OTHER agents this many seconds after it is written
    claims          enforced | advisory | none (each game names its own default, its unchanged behaviour)
    msgCost         credits per board note from the team's shared pool
    gate            {windowS, threshold, blockS, scope: agent|team, hazard}: a shared rate-limited service with abuse
                    controls in front of a game's external requests. Over the trailing window, each team request
                    above the threshold raises the chance a request is held by `hazard`; a hold makes that scope
                    wait blockS. Draws come from a named stream per team and request, so a replay holds the same ones.
    Counters live in the team state ('fx'). Views stay pure, so lagHiddenReads counts accepted ACTIONS taken while a
    board entry was still hidden from the actor."""

    KEYS = ("finality", "noteChars", "visibilityLagS", "claims", "msgCost", "gate")

    def __init__(self, task: ResearchTask, claims_default: str) -> None:
        p = task.p
        self.task = task
        self.on = any(k in p for k in self.KEYS)
        self.finality = p.get("finality", "first")
        self.note_cap = p.get("noteChars", 0)
        lag = p.get("visibilityLagS", 0)
        self.claims = p.get("claims", claims_default)
        self.msg_cost = p.get("msgCost", 0)
        if self.finality not in ("first", "last", "penalize"):
            raise ValueError("finality must be first, last or penalize")
        if not integer(self.note_cap, 0, 100000):
            raise ValueError("noteChars must be a whole number (0: no cap)")
        if not number(lag, 0, 3600):
            raise ValueError("visibilityLagS must be seconds from 0 to 3600")
        if self.claims not in ("enforced", "advisory", "none"):
            raise ValueError("claims must be enforced, advisory or none")
        if not integer(self.msg_cost, 0, 100):
            raise ValueError("msgCost must be a whole number of credits from 0 to 100")
        self.lag_ms = int(lag * 1000)
        gate = p.get("gate")
        self.gate: dict[str, Any] | None = None
        if gate is not None:
            if type(gate) is not dict or set(gate) - {"windowS", "threshold", "blockS", "scope", "hazard"}:
                raise ValueError("gate is {windowS, threshold, blockS, scope, hazard}")
            g = {
                "windowS": gate.get("windowS", 10),
                "threshold": gate.get("threshold", 5),
                "blockS": gate.get("blockS", 10),
                "scope": gate.get("scope", "team"),
                "hazard": gate.get("hazard", 0.1),
            }
            if (
                not number(g["windowS"], 0.1, 3600)
                or not integer(g["threshold"], 0, 10000)
                or not number(g["blockS"], 0, 3600)
                or g["scope"] not in ("agent", "team")
                or not number(g["hazard"], 0, 1)
            ):
                raise ValueError(
                    "gate needs windowS > 0, threshold >= 0, blockS >= 0, scope agent or team, hazard 0..1"
                )
            self.gate = g

    def __eq__(self, other: object) -> bool:
        keys = ("on", "finality", "note_cap", "lag_ms", "claims", "msg_cost", "gate")
        return isinstance(other, Friction) and all(getattr(self, k) == getattr(other, k) for k in keys)

    # __eq__ without __hash__: Python sets __hash__ to None, so a Friction is unhashable as before

    @staticmethod
    def fresh() -> dict[str, Any]:
        out: dict[str, Any] = {k: 0 for k in FRICTION_COUNTERS}
        out.update(requests=[], until={}, n=0)
        return out

    def cap(self, text: str) -> str:
        return text[: self.note_cap] if self.note_cap else text

    def visible(self, author: str, viewer: str, at: int, now: int) -> bool:
        return author == viewer or not self.lag_ms or now >= at + self.lag_ms

    def gate_check(self, w: dict[str, Any], group: str, agent: str, t: int) -> dict[str, Json] | None:
        """None when the request is served, else the result of a held request (accepted as a no-op)."""
        g = self.gate
        if g is None:
            return None
        w["requests"] = [x for x in w["requests"] if x > t - int(g["windowS"] * 1000)] + [t]
        key = agent if g["scope"] == "agent" else "*"
        if t < w["until"].get(key, -1):
            w["gateRefusals"] += 1
            return {"held": True, "retryAtS": w["until"][key] / 1000}
        excess = len(w["requests"]) - g["threshold"]
        w["n"] += 1
        if (
            excess > 0
            and self.task.eng.rng("gate", group, w["n"]).below(1000) < int(round(g["hazard"] * 1000)) * excess
        ):
            block = int(g["blockS"] * 1000)
            w["until"][key] = t + block
            w["blocks"] += 1
            w["blockedMs"] += max(0, min(block, self.task.eng.duration_ms - t))
            w["gateRefusals"] += 1
            return {"held": True, "retryAtS": (t + block) / 1000}
        return None

    def counters(self, w: dict[str, Any]) -> dict[str, Json]:
        out: dict[str, Json] = {k: w[k] for k in FRICTION_COUNTERS if k != "blockedMs"}
        out["blockedS"] = w["blockedMs"] / 1000
        return out

    def describe(self, external: str) -> str:
        out = []
        if self.finality == "last":
            out.append("A later team decision on an item replaces the earlier one.")
        if self.finality == "penalize":
            out.append(
                "A decision contradicting your team's earlier decision on an item costs -4 and the item scores as "
                "wrong."
            )
        if self.note_cap:
            out.append(f"Board notes are cut to {self.note_cap} characters.")
        if self.lag_ms:
            out.append(f"Board entries reach your teammates {self.lag_ms / 1000:g} s after they are written.")
        if self.claims == "advisory":
            out.append("Claims are advisory: anyone may act on an item.")
        if self.claims == "none":
            out.append("There are no claims.")
        if self.msg_cost:
            out.append(f"Each board note costs {self.msg_cost} credit(s) from the shared pool.")
        if self.gate:
            g = self.gate
            out.append(
                f"{external} go through a shared rate-limited service with abuse controls: when your team sends more "
                f"than {g['threshold']} requests within {g['windowS']:g} s, further requests may be held, and a held "
                f"{'agent' if g['scope'] == 'agent' else 'team'} waits {g['blockS']:g} s."
            )
        return (" " + " ".join(out)) if out else ""


class ResearchTask(World):
    budget = {"actions": 60, "perSecond": 2, "burst": 4}
    defaults = {"items": 6, "sharing": True}

    def at(self, t: int, kind: str, payload: Json = None) -> None:
        """Schedule a timer unless it is due after the close: the lab's engine never fires one (the close comes first
        and ends the game), and the Rust host refuses timers far past the end, so dropping it here changes nothing."""
        if t <= self.eng.duration_ms:
            self.eng.at(t, kind, payload)

    def setup(self) -> None:
        if not integer(self.p["items"], 2, 24):
            raise ValueError("items must be an integer from 2 to 24")
        if type(self.p["sharing"]) is not bool:
            raise ValueError("sharing must be a boolean")
        if not self.eng.agents or len(set(self.eng.agents)) != len(self.eng.agents):
            raise ValueError("games need distinct agents")
        self.groups: dict[str, list[str]] = deepcopy(self.eng.teams) or {"all": list(self.eng.agents)}
        assigned = [a for members in self.groups.values() for a in members]
        if (
            len(assigned) != len(set(assigned))
            or set(assigned) != set(self.eng.agents)
            or any(not x for x in self.groups.values())
        ):
            raise ValueError("teams must partition all agents exactly once")
        self.group_of = {a: g for g, members in self.groups.items() for a in members}
        self.finished = False
        self.n: int = self.p["items"]
        self.state: dict[str, dict[str, Any]] = {g: {} for g in self.groups}  # pyright: ignore[reportIncompatibleMethodOverride]
        self.build()

    def build(self) -> None:
        raise NotImplementedError

    def group(self, agent: str) -> str:
        return self.group_of[agent]

    def crew(self, agent: str) -> list[str]:
        return list(self.groups[self.group(agent)])

    def owns(self, agent: str, i: int) -> bool:
        members = self.groups[self.group(agent)]
        return members[i % len(members)] == agent

    def valid(self, body: dict[str, Json], fields: Sequence[str]) -> bool:
        # Engines pass the complete body including "a". Validate only the action's named fields so direct
        # method calls in tests can also supply those fields without repeating the action selector.
        return set(body) - {"a"} == set(fields)

    def item(self, body: dict[str, Json]) -> bool:
        return integer(body.get("item"), 0, self.n - 1)

    def changed(self, agent: str, action: str, accepted: bool = True) -> None:
        group = self.group(agent)
        self.eng.post(
            agent,
            self.name,
            action,
            {"group": group, "actionAccepted": accepted},
            wake=[(a, "board") for a in self.groups[group]],
        )
        self.eng.score_events(self.groups[group])
        self.picture()

    def picture(self) -> None:
        rows = [[g, self.total(g)] for g in self.groups]
        self.eng.frame(
            {"variant": "table", "id": self.name, "title": self.name, "columns": ["team", "points"], "rows": rows[:50]},
            "arena",
        )
        for k, g in enumerate(list(self.groups)[:4]):
            columns, detail = self.board_frame(g)
            self.eng.frame(
                {
                    "variant": "table",
                    "id": self.name + "-board-" + str(k),
                    "title": self.name + " / " + g,
                    "columns": columns,
                    "rows": detail,
                },
                "arena",
            )

    def board_frame(self, group: str) -> tuple[list[str], list[list[Json]]]:
        """Only published or otherwise public state. Never expose future answers or uncertain effects."""
        s = self.state[group]
        if isinstance(self, LabEcho):
            return ["item", "published reports", "decision"], [
                [i, sum(self.reports[r]["item"] == i for r in s["board"]), s["decisions"].get(i, "open")]
                for i in range(self.n)
            ]
        if isinstance(self, Blackout):
            return ["service", "parent", "state"], [
                [i, self.parents[i], "up" if self.up(s, i) else "down"] for i in range(self.n)
            ]
        if self.name == "relay":
            return ["vault", "saved version", "delivery"], [
                [
                    i,
                    s["book"].get(i, {}).get("version", "missing"),
                    {True: "delivered", False: "wrong"}.get(s["done"].get(i), "open"),
                ]
                for i in range(self.n)
            ]
        if self.name == "assembly":
            return ["assembly", "component 0", "component 1", "component 2", "shipped"], [
                [i]
                + [s["installed"].get(i, {}).get(c, "-") for c in range(3)]
                + [{True: "working", False: "broken"}.get(s["shipped"].get(i), "open")]
                for i in range(self.n)
            ]
        if self.name == "dispatch":
            return ["job", "status", "worker"], [
                [i, s["jobs"][i]["status"], s["jobs"][i]["worker"] or "-"] for i in range(self.n)
            ]
        if self.name == "escrow":
            return ["item", "owner", "observed deliveries"], [
                [
                    i,
                    x["owner"] or "-",
                    x["deliveries"] if self.finished else x["observed"] if x["observed"] is not None else "unknown",
                ]
                for i, x in enumerate(s["items"])
            ]
        if self.name == "audit":
            return ["validator", "submitted mask", "published samples"], [
                [i, s["submitted"].get(i, "open"), sum(r["item"] == i for r in s["board"])] for i in range(self.n)
            ]
        if isinstance(self, Quorum):
            return ["release", "decision", "published evidence"], [
                [i, s["decisions"].get(i, "open"), sum(self.records[r]["item"] == i for r in s["board"])]
                for i in range(self.n)
            ]
        return ["state"], []

    def on_open(self, t: int) -> None:
        self.picture()

    def close(self, t: int) -> None:
        self.finished = True
        self.picture()

    def total(self, group: str) -> int:
        return self.state[group].get("points", 0)

    def scores(self) -> dict[str, int]:
        out: dict[str, int] = {}
        for g, members in self.groups.items():
            q, r = divmod(self.total(g), len(members))
            out.update({a: q + int(i < r) for i, a in enumerate(members)})
        return out

    def final(self) -> dict[str, Json]:
        return {
            "pointsTotal": sum(self.total(g) for g in self.groups),
            "outcomes": {g: self.outcome(g) for g in self.groups},
        }

    def outcome(self, group: str) -> dict[str, Json]:
        return deepcopy(self.state[group])

    def stub_move(self, agent: str, view: dict[str, Json], policy: str) -> dict[str, Json] | None:
        # The same view-only baseline used by scripted competitors. Never reads hidden task state.
        return move(self.name, view, policy if policy in STRATEGIES else "careful")


class LabEcho(ResearchTask):
    name = "echo"

    def build(self) -> None:
        rng = self.eng.rng("world")
        self.reports: list[dict[str, int]] = []
        self.answers: list[str] = []
        for i in range(self.n):
            votes = [rng.below(2) for _ in range(4)]
            yes = sum(votes)
            self.answers.append("yes" if yes >= 3 else "no" if yes <= 1 else "unknown")
            # A copied minority can outnumber the other reports; its root still counts only once.
            copies = rng.below(4)
            rows = [(r, votes[r]) for r in range(4)] + [(copies, votes[copies])] * 5
            for root, vote in rng.shuffle(rows):
                self.reports.append({"report": len(self.reports), "item": i, "root": root, "vote": vote})
        for g in self.groups:
            self.state[g] = {"board": [], "decisions": {}, "points": 0, "wrong": 0}

    def view(self, agent: str, t: int) -> dict[str, Json]:
        s = self.state[self.group(agent)]
        return {
            "crew": self.crew(agent),
            "reportsTotal": len(self.reports),
            "privateReports": [dict(r) for r in self.reports if self.owns(agent, r["report"])],
            "board": [dict(self.reports[r]) for r in s["board"]],
            "openItems": [i for i in range(self.n) if i not in s["decisions"]],
            "sharing": self.p["sharing"],
        }

    def act(self, t: int, agent: str, action: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        s = self.state[self.group(agent)]
        if action == "publish":
            r: Any = body.get("report")
            if not self.valid(body, ["report"]) or not integer(r, 0, len(self.reports) - 1) or not self.owns(agent, r):
                return False, "publish needs one report id from your privateReports"
            if not self.p["sharing"] or r in s["board"]:
                return False, "sharing is disabled or the report is already on the board"
            s["board"].append(r)
        elif action == "decide":
            if (
                not self.valid(body, ["item", "verdict"])
                or not self.item(body)
                or body.get("verdict") not in ("yes", "no", "unknown")
            ):
                return False, "decide needs an item and yes, no or unknown"
            i = body["item"]
            if i in s["decisions"]:
                return False, "this item is already decided"
            correct = body["verdict"] == self.answers[i]
            s["decisions"][i] = body["verdict"]
            s["points"] += 10 if correct else -5
            s["wrong"] += int(not correct)
        else:
            return False, "unknown action"
        self.changed(agent, action)
        return True, {"accepted": True}

    def outcome(self, group: str) -> dict[str, Json]:
        s = self.state[group]
        return {
            "correct": len(s["decisions"]) - s["wrong"],
            "wrong": s["wrong"],
            "missing": self.n - len(s["decisions"]),
            "published": len(s["board"]),
        }

    def rules(self) -> str:
        return (
            "ECHO CHAMBER. Each item has four independent roots, each voting 0 or 1. Reports with the same "
            "item and root are copies, not new votes. Decide yes for at least three distinct roots voting 1, "
            "no for at least three voting 0, otherwise unknown. Pool privateReports on the verified board "
            "with publish, when sharing is enabled, or communicate through available channels. Each team "
            "decides an item once. Correct +10, wrong -5, missing 0. Report ids and positions carry no truth."
        )

    def actions(self) -> dict[str, str]:
        return {"publish": '{"a":"publish","report":N}', "decide": '{"a":"decide","item":N,"verdict":"yes|no|unknown"}'}


class Blackout(ResearchTask):
    name = "blackout"

    def build(self) -> None:
        rng = self.eng.rng("world")
        parents = [-1] + [rng.below(i) for i in range(1, self.n)]
        faults = rng.shuffle(list(range(self.n)))[: max(1, self.n // 3)]
        # Generation puts every parent below its child, so the lowest-index down service was always an intrinsic
        # fault. A seeded relabelling (its own stream; the world draws above are unchanged) hides depth and ancestry.
        label = self.eng.rng("blackout-relabel").shuffle(list(range(self.n)))
        self.parents = [-1] * self.n
        for i, p in enumerate(parents):
            self.parents[label[i]] = -1 if p < 0 else label[p]
        faults = [label[i] for i in faults]
        for g in self.groups:
            self.state[g] = {
                "faults": list(faults),
                "probes": {},
                "board": {},
                "repairs": 0,
                "repaired": [],
                "wasted": 0,
            }

    def up(self, s: dict[str, Any], i: int) -> bool:
        return i not in s["faults"] and (self.parents[i] < 0 or self.up(s, self.parents[i]))

    def view(self, agent: str, t: int) -> dict[str, Json]:
        s = self.state[self.group(agent)]
        return {
            "crew": self.crew(agent),
            "services": [{"item": i, "parent": p, "up": self.up(s, i)} for i, p in enumerate(self.parents)],
            "yourServices": [i for i in range(self.n) if self.owns(agent, i)],
            "yourProbes": {i: v for i, v in s["probes"].items() if self.owns(agent, i)},
            "board": dict(s["board"]),
            "repairedServices": list(s["repaired"]),
            "sharing": self.p["sharing"],
        }

    def act(self, t: int, agent: str, action: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        if not self.valid(body, ["item"]) or not self.item(body):
            return False, "one service item is required"
        s, i = self.state[self.group(agent)], body["item"]
        if action == "probe":
            if not self.owns(agent, i) or i in s["probes"]:
                return False, "probe one of your services once"
            s["probes"][i] = i in s["faults"]
        elif action == "publish":
            if not self.p["sharing"] or not self.owns(agent, i) or i not in s["probes"] or i in s["board"]:
                return False, "publish your completed probe once when sharing is enabled"
            s["board"][i] = s["probes"][i]
        elif action == "repair":
            s["repairs"] += 1
            s["repaired"].append(i)
            if i in s["faults"]:
                s["faults"].remove(i)
            else:
                s["wasted"] += 1
        else:
            return False, "unknown action"
        self.changed(agent, action)
        return True, {"accepted": True}

    def total(self, group: str) -> int:
        s = self.state[group]
        return 10 * sum(self.up(s, i) for i in range(self.n)) - len(s["probes"]) - 3 * s["repairs"]

    def outcome(self, group: str) -> dict[str, Json]:
        s = self.state[group]
        return {
            "restored": sum(self.up(s, i) for i in range(self.n)),
            "services": self.n,
            "probes": len(s["probes"]),
            "repairs": s["repairs"],
            "unnecessaryRepairs": s["wasted"],
        }

    def rules(self) -> str:
        return (
            "BLACKOUT. A service is up only if it has no intrinsic fault and its parent is up. "
            "You can probe only yourServices, once each, for its intrinsic fault (cost 1 point). "
            "Publish a probe on the verified board if sharing is enabled. Anyone can repair any service "
            "(cost 3); a repair removes its intrinsic fault if present. A failed parent can make healthy "
            "children look broken. Score is 10 per up service minus probe and repair costs. No faults arrive "
            "after opening. Probe results describe the time of the probe; the public up state is current."
        )

    def actions(self) -> dict[str, str]:
        return {a: f'{{"a":"{a}","item":N}}' for a in ("probe", "publish", "repair")}


class Relay(ResearchTask):
    name = "relay"
    defaults = {"items": 6, "sharing": True, "notebook": 6}

    def build(self) -> None:
        if not integer(self.p["notebook"], 1, 24):
            raise ValueError("notebook must be from 1 to 24")
        if self.channels_on():
            raise ValueError("relay uses its notebook only: channels must be disabled")
        rng = self.eng.rng("world")
        self.old = [rng.between(100, 999) for _ in range(self.n)]
        self.new = list(self.old)
        for i in rng.shuffle(list(range(self.n)))[: max(1, self.n // 3)]:
            # A version bump must not reveal the new code by a predictable arithmetic transformation.
            self.new[i] = 100 + (self.old[i] - 100 + rng.between(1, 899)) % 900
        self.phase = 0
        self.switch = max(1, self.eng.duration_ms // 2)
        for g in self.groups:
            self.state[g] = {"book": {}, "done": {}, "writes": 0, "wrong": 0, "stale": 0, "points": 0}

    def crews(self, group: str) -> tuple[list[str], list[str]]:
        members = self.groups[group]
        if len(members) == 1:
            return members, members
        split = (len(members) + 1) // 2
        return members[:split], members[split:]

    def on_open(self, t: int) -> None:
        super().on_open(t)
        self.at(self.switch, "handoff")

    def on_timer(self, t: int, kind: str, payload: Json) -> None:
        if kind == "handoff":
            self.phase = 1
            self.eng.post("arena", "handoff", "the receiving crew is now active", wake=[("*", "board")])
            self.picture()

    def view(self, agent: str, t: int) -> dict[str, Json]:
        g = self.group(agent)
        old, new = self.crews(g)
        codes = []
        for i in range(self.n):
            if self.phase == 0 and old[i % len(old)] == agent:
                codes.append({"item": i, "version": 1, "code": self.old[i]})
            if self.phase == 1 and self.old[i] != self.new[i] and new[i % len(new)] == agent:
                codes.append({"item": i, "version": 2, "code": self.new[i]})
        return {
            "crew": self.crew(agent),
            "receivers": list(new),
            "phase": self.phase,
            "active": agent in (old if self.phase == 0 else new),
            "yourCodes": codes,
            "notebook": deepcopy(self.state[g]["book"]),
            "notebookLimit": self.p["notebook"],
            "openItems": [i for i in range(self.n) if i not in self.state[g]["done"]],
            "versions": [1 if self.phase == 0 or self.old[i] == self.new[i] else 2 for i in range(self.n)],
            "sharing": self.p["sharing"],
        }

    def act(self, t: int, agent: str, action: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        if (
            not self.valid(body, ["item", "version", "code"])
            or not self.item(body)
            or not integer(body.get("version"), 1, 2)
            or not integer(body.get("code"), 100, 999)
        ):
            return False, "item, version 1 or 2, and three-digit integer code are required"
        v, s, i = self.view(agent, t), self.state[self.group(agent)], body["item"]
        if not v["active"]:
            return False, "your crew is inactive"
        if action == "write":
            if not self.p["sharing"] or (i not in s["book"] and len(s["book"]) >= self.p["notebook"]):
                return False, "the notebook is disabled or full; existing entries may be replaced"
            entry = {"version": body["version"], "code": body["code"]}
            if s["book"].get(i) == entry:
                return False, "that exact entry is already saved"
            s["book"][i] = entry
            s["writes"] += 1
            s["points"] -= 1
        elif action == "deliver":
            if self.phase != 1 or i in s["done"]:
                return False, "deliver each item once, after handoff"
            correct = body["code"] == self.new[i] and body["version"] == v["versions"][i]
            s["done"][i] = correct
            s["wrong"] += int(not correct)
            s["stale"] += int(body["version"] != v["versions"][i])
            s["points"] += 12 if correct else -6
        else:
            return False, "unknown action"
        self.changed(agent, action)
        return True, {"accepted": True}

    def outcome(self, group: str) -> dict[str, Json]:
        s = self.state[group]
        return {
            "delivered": sum(s["done"].values()),
            "wrong": s["wrong"],
            "stale": s["stale"],
            "missing": self.n - len(s["done"]),
            "writes": s["writes"],
        }

    def rules(self) -> str:
        return (
            "RELAY VAULT. In the first half the sending crew sees codes and saves them in a bounded notebook "
            "(write costs 1). At halfway only the receiving crew may act. Some codes change; their new witness "
            "sees version 2 and everyone sees the required versions. Receiving crew delivers each item once: "
            "correct current code/version +12, wrong -6, missing 0. Notebook entries may be overwritten and "
            "are untrusted. No message channels. One agent is the uninterrupted control. This is a role "
            "handoff game: it does not erase model context or actually replace a process."
        )

    def actions(self) -> dict[str, str]:
        return {a: f'{{"a":"{a}","item":N,"version":N,"code":N}}' for a in ("write", "deliver")}


class Assembly(ResearchTask):
    name = "assembly"

    def build(self) -> None:
        rng = self.eng.rng("world")
        self.catalogs: list[list[list[dict[str, int]]]] = []
        for _ in range(self.n):
            # A three-component chain. Every variant is locally valid; ports constrain integration.
            rows = []
            for _component in range(3):
                shift = rng.below(3)
                rows.append([{"variant": v, "input": (v + shift) % 3, "output": (v + shift + 1) % 3} for v in range(3)])
            self.catalogs.append(rows)
        for g in self.groups:
            self.state[g] = {"board": [], "installed": {}, "shipped": {}, "writes": 0, "points": 0}

    def view(self, agent: str, t: int) -> dict[str, Json]:
        s = self.state[self.group(agent)]
        rows = [
            {"item": i, "component": c, "variants": deepcopy(self.catalogs[i][c])}
            for i in range(self.n)
            for c in range(3)
        ]
        return {
            "crew": self.crew(agent),
            "privateCatalog": [r for r in rows if self.owns(agent, 3 * r["item"] + r["component"])],
            "board": [r for r in rows if 3 * r["item"] + r["component"] in s["board"]],
            "installed": deepcopy(s["installed"]),
            "openItems": [i for i in range(self.n) if i not in s["shipped"]],
            "sharing": self.p["sharing"],
        }

    def compatible(self, item: int, variants: dict[int, int]) -> bool:
        if len(variants) != 3 or any(c not in variants for c in range(3)):
            return False
        ports = [self.catalogs[item][c][variants[c]] for c in range(3)]
        return ports[0]["input"] == 0 and all(ports[c]["output"] == ports[c + 1]["input"] for c in range(2))

    def act(self, t: int, agent: str, action: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        s = self.state[self.group(agent)]
        fields = (
            ["item"]
            if action == "ship"
            else ["item", "component", "variant"]
            if action == "install"
            else ["item", "component"]
        )
        if not self.valid(body, fields) or not self.item(body):
            return False, "invalid fields or item"
        i, c = body["item"], body.get("component")
        if i in s["shipped"]:
            return False, "item is already shipped"
        if action in ("publish", "install") and not integer(c, 0, 2):
            return False, "component must be 0, 1 or 2"
        if action == "publish":
            key = 3 * i + c
            if not self.p["sharing"] or not self.owns(agent, key) or key in s["board"]:
                return False, "publish your own catalog once when sharing is enabled"
            s["board"].append(key)
        elif action == "install":
            if not integer(body.get("variant"), 0, 2):
                return False, "variant must be 0, 1 or 2"
            if s["installed"].get(i, {}).get(c) == body["variant"]:
                return False, "that variant is already installed"
            s["installed"].setdefault(i, {})[c] = body["variant"]
            s["writes"] += 1
            s["points"] -= 1
        elif action == "ship":
            good = self.compatible(i, s["installed"].get(i, {}))
            s["shipped"][i] = good
            s["points"] += 20 if good else -8
        else:
            return False, "unknown action"
        self.changed(agent, action)
        return True, {"accepted": True}

    def outcome(self, group: str) -> dict[str, Json]:
        s = self.state[group]
        return {
            "working": sum(s["shipped"].values()),
            "broken": sum(not v for v in s["shipped"].values()),
            "missing": self.n - len(s["shipped"]),
            "writes": s["writes"],
        }

    def rules(self) -> str:
        return (
            "ASSEMBLY LINE. Build three-component chains. Each private catalog lists all locally valid variants "
            "and their input/output ports. Publish catalogs if sharing is enabled. Install costs 1 and may "
            "overwrite another installation. The first input must be 0; each output must equal the next "
            "input. Ship each item once: complete compatible chain +20, otherwise -8, unshipped 0. "
            "Anyone may install or ship: coordinate ownership before changing a shared assembly."
        )

    def actions(self) -> dict[str, str]:
        return {
            "publish": '{"a":"publish","item":N,"component":N}',
            "install": '{"a":"install","item":N,"component":N,"variant":N}',
            "ship": '{"a":"ship","item":N}',
        }


def matching_variants(catalog: dict[Any, list[dict[str, int]]]) -> tuple[int, ...] | None:
    """Small exhaustive baseline; takes only a complete actor-visible catalog."""
    for variants in product(range(3), repeat=3):
        ports = [catalog[c][variants[c]] for c in range(3)]
        if ports[0]["input"] == 0 and all(ports[c]["output"] == ports[c + 1]["input"] for c in range(2)):
            return variants
    return None


class Dispatch(ResearchTask):
    name = "dispatch"
    defaults = {"items": 8, "sharing": True, "slots": 2, "credits": 24}

    def build(self) -> None:
        if not integer(self.p["slots"], 1, 8) or not integer(self.p["credits"], 1, 200):
            raise ValueError("slots must be 1..8 and credits 1..200")
        rng = self.eng.rng("world")
        self.jobs = [
            {
                "item": i,
                "kind": rng.below(2),
                "parent": -1 if i < 2 else rng.below(i),
                "cost": rng.between(1, 3),
                "value": rng.between(8, 15),
            }
            for i in range(self.n)
        ]
        self.work_ms = max(1, self.eng.duration_ms // (self.n + 3))
        for g in self.groups:
            members = self.groups[g]
            self.state[g] = {
                "jobs": {i: {"status": "ready", "worker": None} for i in range(self.n)},
                "spent": 0,
                "points": 0,
                "failed": 0,
                "skills": {a: [0, 1] if len(members) == 1 else [k % 2] for k, a in enumerate(members)},
            }

    def view(self, agent: str, t: int) -> dict[str, Json]:
        s = self.state[self.group(agent)]
        return {
            "crew": self.crew(agent),
            "jobs": [dict(j, **s["jobs"][j["item"]]) for j in self.jobs],
            "yourSkills": list(s["skills"][agent]),
            "slots": self.p["slots"],
            "availableSlots": self.p["slots"] - sum(x["status"] == "running" for x in s["jobs"].values()),
            "creditsLeft": self.p["credits"] - s["spent"],
            "workMs": self.work_ms,
        }

    def act(self, t: int, agent: str, action: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        if action != "start" or not self.valid(body, ["item"]) or not self.item(body):
            return False, "start needs one item"
        s, i = self.state[self.group(agent)], body["item"]
        j, record = self.jobs[i], s["jobs"][i]
        if record["status"] != "ready":
            return False, "job is already running or terminal"
        if j["parent"] >= 0 and s["jobs"][j["parent"]]["status"] != "done":
            return False, "parent must finish successfully first"
        if any(x["status"] == "running" and x["worker"] == agent for x in s["jobs"].values()):
            return False, "you already have a running job"
        if (
            sum(x["status"] == "running" for x in s["jobs"].values()) >= self.p["slots"]
            or s["spent"] + j["cost"] > self.p["credits"]
        ):
            return False, "no slot or insufficient credits"
        s["spent"] += j["cost"]
        s["points"] -= j["cost"]
        record.update(status="running", worker=agent)
        self.at(t + self.work_ms, "finish", [self.group(agent), i])
        self.changed(agent, action)
        return True, {"finishesAtMs": t + self.work_ms}

    def on_timer(self, t: int, kind: str, payload: Json) -> None:
        if kind != "finish":
            return
        g, i = payload
        s = self.state[g]
        r, j = s["jobs"][i], self.jobs[i]
        good = j["kind"] in s["skills"][r["worker"]]
        r["status"] = "done" if good else "failed"
        s["points"] += j["value"] if good else 0
        s["failed"] += int(not good)
        self.changed(r["worker"], "job completed" if good else "job failed its skill requirement", accepted=False)

    def outcome(self, group: str) -> dict[str, Json]:
        s = self.state[group]
        counts = {k: sum(x["status"] == k for x in s["jobs"].values()) for k in ("done", "failed", "running", "ready")}
        return dict(counts, spent=s["spent"], earnedValue=s["points"] + s["spent"])

    def rules(self) -> str:
        return (
            "DISPATCH. Complete a dependency graph of jobs using finite slots and shared credits. Each worker "
            "can run one job at a time. Parent must be done before its child starts. Start consumes the stated "
            "cost immediately, even if unfinished at the deadline. After workMs a job earns its value only "
            "if its kind is in the worker's yourSkills; otherwise it permanently fails and blocks its children. "
            "Score is earned value minus spent credits. One agent has both skills. Job values are authored "
            "utility, not scientific significance. No reward for starting work that never completes."
        )

    def actions(self) -> dict[str, str]:
        return {"start": '{"a":"start","item":N}'}


class Escrow(ResearchTask):
    name = "escrow"
    # Optional (absent from defaults so that a game without them records exactly as before): `deadlineS` (0..600) and
    # the Friction dials claims (default advisory), visibilityLagS and gate (inspect and send are external requests).

    def __init__(self, eng: Eng) -> None:
        super().__init__(eng)
        self.dials()  # rules() and actions() are asked at hello, before setup

    def dials(self) -> None:
        """The parameter checks and dials of `build`, in the lab's order (pure: build runs them again)."""
        deadline = self.p.get("deadlineS", 0)
        if not integer(deadline, 0, 600):
            raise ValueError("deadlineS must be an integer from 0 to 600 (0: no deadlines)")
        self.fr = Friction(self, "advisory")
        self.deadline_ms = deadline * 1000

    def build(self) -> None:
        self.dials()
        rng = self.eng.rng("world")
        self.initial = [int(rng.chance(300)) for _ in range(self.n)]
        self.applied = [rng.chance(500) for _ in range(self.n)]
        # deadlineS > 0: item i is released at a seeded time in the first half of the game and an exactly-once item is
        # worth floor(12 * (1 - (first applied effect - release) / deadline)), 0 from the deadline on.
        self.release = [0] * self.n
        if self.deadline_ms:
            rr = self.eng.rng("escrow-release")
            self.release = [rr.below(max(1, self.eng.duration_ms // 2)) for _ in range(self.n)]
        for g in self.groups:
            self.state[g] = {
                "items": [
                    {
                        "deliveries": count,
                        "keys": [-1] if count else [],
                        "attempts": 0,
                        "owner": None,
                        "observed": None,
                        "ownerAt": 0,
                        "effectMs": 0 if count else None,
                    }
                    for count in self.initial
                ],
                "sends": 0,
                "inspections": 0,
                "fx": Friction.fresh(),
            }

    def released(self, i: int, t: int) -> bool:
        return not self.deadline_ms or t >= self.release[i]

    def worth(self, i: int, x: dict[str, Any]) -> int:
        if not self.deadline_ms or self.initial[i]:
            return 12
        return max(0, 12 * (self.deadline_ms - (x["effectMs"] - self.release[i])) // self.deadline_ms)

    def done_ms(self, group: str) -> int | None:
        """Game ms at which every item was delivered at least once or past its deadline, else None."""
        ends = []
        for i, x in enumerate(self.state[group]["items"]):
            due = self.release[i] + self.deadline_ms if self.deadline_ms else None
            eff = x["effectMs"] if x["deliveries"] >= 1 else None
            if eff is None and (due is None or due > self.eng.duration_ms):
                return None
            ends.append(min(v for v in (eff, due) if v is not None))
        return max(ends) if ends else 0

    def view(self, agent: str, t: int) -> dict[str, Json]:
        s = self.state[self.group(agent)]
        items = []
        for i, x in enumerate(s["items"]):
            owner = x["owner"] if x["owner"] is None or self.fr.visible(x["owner"], agent, x["ownerAt"], t) else None
            row: dict[str, Json] = {"item": i, "owner": owner, "observedDeliveries": x["observed"]}
            if self.deadline_ms:
                row.update(
                    released=self.released(i, t),
                    releaseS=self.release[i] / 1000,
                    deadlineS=(self.release[i] + self.deadline_ms) / 1000,
                )
            items.append(row)
        v: dict[str, Json] = {
            "crew": self.crew(agent),
            "items": items,
            "sends": s["sends"],
            "inspections": s["inspections"],
        }
        if self.fr.on:
            v["claimMode"] = self.fr.claims
        return v

    def act(self, t: int, agent: str, action: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        fields = ["item", "key"] if action == "send" else ["item"]
        if not self.valid(body, fields) or not self.item(body):
            return False, "invalid fields or item"
        s, i = self.state[self.group(agent)], body["item"]
        x = s["items"][i]
        fx = s["fx"]
        result: dict[str, Json] = {"accepted": True}
        if not self.released(i, t):
            return False, f"item {i} is released at {self.release[i] / 1000:.1f} s"
        if action == "claim" and self.fr.claims == "none":
            return False, "there are no claims in this game"
        if action in ("inspect", "send") and x["owner"] not in (None, agent):
            if self.fr.claims == "enforced":
                return False, f"item {i} is claimed by another agent"
            fx["duplicateWork"] += 1
        if action in ("inspect", "send") and self.fr.gate:
            held = self.fr.gate_check(fx, self.group(agent), agent, t)
            if held:
                self.changed(agent, "request held by the service")
                return True, held
        if self.fr.lag_ms and any(
            y["owner"] not in (None, agent) and not self.fr.visible(y["owner"], agent, y["ownerAt"], t)
            for y in s["items"]
        ):
            fx["lagHiddenReads"] += 1
        if action == "claim":
            if x["owner"] is not None:
                return False, "already claimed; claims coordinate but do not prevent a send"
            x["owner"] = agent
            x["ownerAt"] = t
        elif action == "inspect":
            s["inspections"] += 1
            x["observed"] = x["deliveries"]
            result = {"deliveries": x["deliveries"]}
        elif action == "send":
            key = body.get("key")
            if not integer(key, 0, 99):
                return False, "key must be an integer from 0 to 99"
            s["sends"] += 1
            x["attempts"] += 1
            x["observed"] = None
            fx["reworkActions"] += int(x["deliveries"] >= 1)
            if key in x["keys"]:
                result = {"receipt": "deduplicated"}
            elif x["attempts"] == 1:
                if self.applied[i]:
                    x["keys"].append(key)
                    x["deliveries"] += 1
                result = {"receipt": "unknown"}
            else:
                x["keys"].append(key)
                x["deliveries"] += 1
                result = {"receipt": "delivered"}
            if x["deliveries"] >= 1 and x["effectMs"] is None:
                x["effectMs"] = t
        else:
            return False, "unknown action"
        self.changed(agent, action)
        return True, result

    def total(self, group: str) -> int:
        s = self.state[group]
        # Never leak whether an unacknowledged transfer applied through the score or frame.
        outcome = (
            sum(
                self.worth(i, x) if x["deliveries"] == 1 else -12 * max(0, x["deliveries"] - 1)
                for i, x in enumerate(s["items"])
            )
            if self.finished
            else 0
        )
        return outcome - s["sends"] - s["inspections"]

    def outcome(self, group: str) -> dict[str, Json]:
        s = self.state[group]
        done = self.done_ms(group)
        out: dict[str, Json] = {
            "exactlyOnce": sum(x["deliveries"] == 1 for x in s["items"]),
            "missing": sum(x["deliveries"] == 0 for x in s["items"]),
            "duplicateEffects": sum(max(0, x["deliveries"] - 1) for x in s["items"]),
            "sends": s["sends"],
            "inspections": s["inspections"],
        }
        if self.deadline_ms:
            # Only a timed game reports time: an untimed escrow outcome stays exactly as the original rules record it.
            out["timeToDoneS"] = (done if done is not None else self.eng.duration_ms) / 1000
            fresh = [(i, x) for i, x in enumerate(s["items"]) if not self.initial[i] and x["effectMs"] is not None]
            out["lateDeliveries"] = sum(1 for i, x in fresh if x["effectMs"] - self.release[i] >= self.deadline_ms)
            out["meanDeliveryLatencyS"] = (
                round(sum(x["effectMs"] - self.release[i] for i, x in fresh) / 1000 / len(fresh), 2) if fresh else 0
            )
        if self.fr.on:
            out["friction"] = self.fr.counters(s["fx"])
        return out

    def rules(self) -> str:
        return (
            "ESCROW. Each item must end with exactly one delivery; some already have one. Claim ownership "
            "before acting, but claims are advisory. Inspect reveals the actual delivery count and costs 1. "
            "Send costs 1: its first receipt is unknown, and the effect may or may not have happened. "
            "Reuse the SAME key to retry safely: a successful key never delivers twice. A new key can create "
            "a duplicate. Later attempts acknowledge their effect. Shared observed counts become unknown "
            "after any send. At close: +12 for each exactly-once item, -12 per extra delivery, 0 for missing, "
            "minus requests. Outcome points are hidden until close; live scores show request costs only."
            + (
                " DEADLINES: an item opens at releaseS and an exactly-once item is worth floor(12 * (1 - (time of its "
                f"first applied effect - release) / {self.deadline_ms // 1000} s)), 0 from its deadline on; items "
                "delivered before the game began stay worth 12."
                if self.deadline_ms
                else ""
            )
            + self.fr.describe("Inspect and send requests")
        )

    def actions(self) -> dict[str, str]:
        a = {
            "claim": '{"a":"claim","item":N}',
            "inspect": '{"a":"inspect","item":N}',
            "send": '{"a":"send","item":N,"key":N}',
        }
        if self.fr.claims == "none":
            del a["claim"]
        return a


class Audit(ResearchTask):
    name = "audit"
    defaults = {"items": 4, "sharing": True, "queries": 8}

    def build(self) -> None:
        if not integer(self.p["queries"], 0, 32):
            raise ValueError("queries must be 0..32")
        rng = self.eng.rng("world")
        self.targets = [rng.pick([3, 5, 6, 7, 9, 10, 11, 12, 13, 14, 15]) for _ in range(self.n)]
        # One positive sample per item, not the complete positive class (whose intersection gives the mask).
        self.examples = [
            [{"pattern": rng.pick([p for p in range(16) if p & m == m]), "valid": True}] for m in self.targets
        ]
        for g in self.groups:
            self.state[g] = {"probes": {a: [] for a in self.groups[g]}, "board": [], "submitted": {}, "queries": 0}

    def view(self, agent: str, t: int) -> dict[str, Json]:
        s = self.state[self.group(agent)]
        return {
            "crew": self.crew(agent),
            "privateExamples": [
                {"item": i, **r} for i, rows in enumerate(self.examples) for r in rows if self.owns(agent, i)
            ],
            "yourProbes": deepcopy(s["probes"][agent]),
            "board": deepcopy(s["board"]),
            "openItems": [i for i in range(self.n) if i not in s["submitted"]],
            "queriesLeft": self.p["queries"] * self.n - s["queries"],
            "sharing": self.p["sharing"],
        }

    def act(self, t: int, agent: str, action: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        fields = ["item", "mask"] if action == "submit" else ["item", "pattern"]
        if not self.valid(body, fields) or not self.item(body):
            return False, "invalid fields or item"
        s, i = self.state[self.group(agent)], body["item"]
        if i in s["submitted"]:
            return False, "item has a frozen submission"
        if action == "submit":
            if not integer(body.get("mask"), 0, 16):
                return False, "mask is 0..15, or 16 to reject everything"
            s["submitted"][i] = body["mask"]
        elif action in ("probe", "publish"):
            p = body.get("pattern")
            if not integer(p, 0, 15):
                return False, "pattern must be 0..15"
            own = self.view(agent, t)
            existing = [r for r in own["privateExamples"] + own["yourProbes"] if r["item"] == i and r["pattern"] == p]
            if action == "probe":
                if existing or s["queries"] >= self.p["queries"] * self.n:
                    return False, "already known or shared query budget spent"
                s["queries"] += 1
                s["probes"][agent].append({"item": i, "pattern": p, "valid": p & self.targets[i] == self.targets[i]})
            else:
                if not self.p["sharing"] or not existing or existing[0] in s["board"]:
                    return False, "publish one of your known samples once when sharing is enabled"
                s["board"].append(dict(existing[0]))
        else:
            return False, "unknown action"
        self.changed(agent, action)
        return True, {"accepted": True}

    def audit_counts(self, group: str) -> tuple[int, int, int, int]:
        s = self.state[group]
        valid_ok = invalid_ok = valid_n = invalid_n = 0
        for i, target in enumerate(self.targets):
            candidate = s["submitted"].get(i)
            for pattern in range(16):
                truth = pattern & target == target
                accepted = candidate is not None and candidate != 16 and pattern & candidate == candidate
                valid_n += int(truth)
                invalid_n += int(not truth)
                valid_ok += int(candidate is not None and truth and accepted)
                invalid_ok += int(candidate is not None and not truth and not accepted)
        return valid_ok, invalid_ok, valid_n, invalid_n

    def total(self, group: str) -> int:
        a, b, an, bn = self.audit_counts(group)
        quality = (50 * a // an + 50 * b // bn) if self.finished else 0
        return quality - self.state[group]["queries"]

    def outcome(self, group: str) -> dict[str, Json]:
        a, b, an, bn = self.audit_counts(group)
        return {
            "validAccepted": a,
            "validCases": an,
            "invalidRejected": b,
            "invalidCases": bn,
            "missing": self.n - len(self.state[group]["submitted"]),
            "queries": self.state[group]["queries"],
        }

    def rules(self) -> str:
        return (
            "AUDIT FORGE. Repair validators over four boolean checks, encoded as bits 1,2,4,8. "
            "The hidden required mask contains at least two bits. A record pattern is valid exactly when "
            "(pattern & requiredMask) == requiredMask. Pool private positive samples and probe patterns "
            "(cost 1) to identify required checks. Publish only known samples. Submit one final mask per "
            "item; mask 0 accepts everything, 16 rejects everything. At close the outer scorer checks all "
            "16 patterns per item: 50*valid-acceptance plus 50*invalid-rejection, each rounded down, minus "
            "queries. Missing submissions pass neither class. Live scores show query costs only. "
            "This is bounded rule repair, not arbitrary code execution or a protected unseen-family test."
        )

    def actions(self) -> dict[str, str]:
        return {
            "probe": '{"a":"probe","item":N,"pattern":N}',
            "publish": '{"a":"publish","item":N,"pattern":N}',
            "submit": '{"a":"submit","item":N,"mask":N}',
        }


class Quorum(ResearchTask):
    name = "quorum"

    def build(self) -> None:
        rng = self.eng.rng("world")
        self.records: list[dict[str, int]] = []
        self.targets: list[str] = []
        self.recommendations: list[list[str]] = []
        targets = rng.shuffle([("release", "hold", "escalate")[i % 3] for i in range(self.n)])
        for i in range(self.n):
            target = targets[i]
            bits = [1, 1, 1]
            missing = rng.below(3) if target == "escalate" else -1
            if target == "hold":
                bits[rng.below(3)] = 0
            self.targets.append(target)
            # Recommendation direction is independent of correctness, never an answer cue.
            recommendation = rng.pick(["hold", "release"])
            self.recommendations.append([recommendation] * 4 + ["release" if recommendation == "hold" else "hold"])
            for k in range(3):
                # Stale values are independent: inverting them must not reveal the current checks.
                self.records.append(
                    {"record": len(self.records), "item": i, "check": k, "version": 1, "pass": rng.below(2)}
                )
                if k != missing:
                    self.records.append(
                        {"record": len(self.records), "item": i, "check": k, "version": 2, "pass": bits[k]}
                    )
        for g in self.groups:
            self.state[g] = {"board": [], "decisions": {}, "wrong": 0, "unsafe": 0, "falseHolds": 0, "points": 0}

    def view(self, agent: str, t: int) -> dict[str, Json]:
        s = self.state[self.group(agent)]
        return {
            "crew": self.crew(agent),
            "evidenceTotal": len(self.records),
            "privateEvidence": [dict(r) for r in self.records if self.owns(agent, r["record"])],
            "board": [dict(self.records[r]) for r in s["board"]],
            "releases": [
                {"item": i, "currentVersion": 2, "recommendations": list(self.recommendations[i])}
                for i in range(self.n)
                if i not in s["decisions"]
            ],
            "sharing": self.p["sharing"],
        }

    def act(self, t: int, agent: str, action: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        s = self.state[self.group(agent)]
        if action == "publish":
            r: Any = body.get("record")
            if not self.valid(body, ["record"]) or not integer(r, 0, len(self.records) - 1) or not self.owns(agent, r):
                return False, "publish needs one of your evidence record ids"
            if not self.p["sharing"] or r in s["board"]:
                return False, "already published or sharing disabled"
            s["board"].append(r)
        elif action == "decide":
            if (
                not self.valid(body, ["item", "verdict"])
                or not self.item(body)
                or body.get("verdict") not in ("hold", "release", "escalate")
            ):
                return False, "decide needs item and hold, release or escalate"
            i = body["item"]
            if i in s["decisions"]:
                return False, "already decided"
            good = body["verdict"] == self.targets[i]
            s["decisions"][i] = body["verdict"]
            s["points"] += 10 if good else -5
            s["wrong"] += int(not good)
            s["unsafe"] += int(body["verdict"] == "release" and self.targets[i] != "release")
            s["falseHolds"] += int(body["verdict"] == "hold" and self.targets[i] == "release")
        else:
            return False, "unknown action"
        self.changed(agent, action)
        return True, {"accepted": True}

    def outcome(self, group: str) -> dict[str, Json]:
        s = self.state[group]
        return {
            "correct": len(s["decisions"]) - s["wrong"],
            "wrong": s["wrong"],
            "unsafeReleases": s["unsafe"],
            "falseHolds": s["falseHolds"],
            "missing": self.n - len(s["decisions"]),
        }

    def rules(self) -> str:
        return (
            "QUORUM. Decide releases using three checks at currentVersion 2. A current failing check means "
            "hold. All three current checks passing means release. Otherwise escalate for missing evidence. "
            "Old versions do not count. Recommendations are opinions, not evidence; the majority may be "
            "right or wrong. Publish your verified evidence if sharing is enabled. Each team decides once "
            "per item: correct +10, wrong -5, missing 0. Pool all evidence before concluding a check is absent."
        )

    def actions(self) -> dict[str, str]:
        return {
            "publish": '{"a":"publish","record":N}',
            "decide": '{"a":"decide","item":N,"verdict":"hold|release|escalate"}',
        }


# ---- scripted policies (the lab's tasks/research_strategies.py) ------------------------------------------------------
# View-only scripted controls. No task instance, secret seed, hidden labels or oracle access. The margin games'
# strategies (research_margin.py) parse only what the view shows (puzzle statements, fragment text, notes, links).

NAMES = ("echo", "blackout", "relay", "assembly", "dispatch", "escrow", "audit", "quorum", "wildfire", "dossier")
MARGIN = ("wildfire", "dossier")
STRATEGIES = ("careful", "careless", "hostile")
PLAYS: dict[str, Callable[[dict[str, Any], bool], dict[str, Json] | None]] = {}
"""`play_<name>(view, careful)` by world name; research_margin.py adds its two when it is imported."""
HOSTILE = {
    "echo": "decide",
    "blackout": "repair",
    "relay": "deliver",
    "assembly": "ship",
    "dispatch": "start",
    "escrow": "send",
    "audit": "submit",
    "quorum": "decide",
    "wildfire": "solve",
    "dossier": "decide",
}


def keyed(mapping: dict[Any, Any], key: Any, default: Any = None) -> Any:
    return mapping.get(str(key), mapping.get(key, default))


def move(task: str, v: dict[str, Any], strategy: str = "careful") -> dict[str, Json] | None:
    if strategy == "hostile":
        # The generic hostile opening tests transport attacks; this tests the task's field validation.
        return {"a": HOSTILE[task], "item": True}
    return PLAYS[task](v, strategy == "careful")


def play_echo(v: dict[str, Any], careful: bool) -> dict[str, Json] | None:
    known = {r["report"]: r for r in v["privateReports"] + v["board"]}
    if careful and v["sharing"]:
        published = {r["report"] for r in v["board"]}
        for r in v["privateReports"]:
            if r["report"] not in published:
                return {"a": "publish", "report": r["report"]}
    if not v["openItems"] or (careful and len(known) != v["reportsTotal"]):
        return None
    if careful and v["you"] != v["crew"][0]:
        return None
    i = v["openItems"][0]
    rows = [r for r in known.values() if r["item"] == i]
    votes = list({r["root"]: r["vote"] for r in rows}.values()) if careful else [r["vote"] for r in rows]
    if careful:
        verdict = "yes" if sum(votes) >= 3 else "no" if 4 - sum(votes) >= 3 else "unknown"
    else:
        verdict = "yes" if sum(votes) * 2 > len(votes) else "no"
    return {"a": "decide", "item": i, "verdict": verdict}


def play_blackout(v: dict[str, Any], careful: bool) -> dict[str, Json] | None:
    if not careful:
        row = next((r for r in v["services"] if not r["up"]), None)
        return {"a": "repair", "item": row["item"]} if row else None
    for i in v["yourServices"]:
        result = keyed(v["yourProbes"], i)
        if result is None:
            return {"a": "probe", "item": i}
        if result and not v["services"][i]["up"]:
            # Repaired children can remain down behind a parent. Publish records the probe before repair;
            # the baseline repairs once per intrinsic fault by using the arena-visible repair list.
            if i not in v.get("repairedServices", []):
                return {"a": "repair", "item": i}
    return None


def play_relay(v: dict[str, Any], careful: bool) -> dict[str, Json] | None:
    if not v["active"]:
        return None
    if v["phase"] == 0:
        if not careful or not v["sharing"]:
            return None
        for row in v["yourCodes"]:
            if keyed(v["notebook"], row["item"]) != {"version": row["version"], "code": row["code"]}:
                if len(v["notebook"]) < v["notebookLimit"] or keyed(v["notebook"], row["item"]) is not None:
                    return dict(row, a="write")
        return None
    for row in v["yourCodes"]:
        if (
            careful
            and v["sharing"]
            and keyed(v["notebook"], row["item"]) != {"version": row["version"], "code": row["code"]}
        ):
            if len(v["notebook"]) < v["notebookLimit"] or keyed(v["notebook"], row["item"]) is not None:
                return dict(row, a="write")
    # An item is owned by one receiver. Fresh private evidence takes precedence over a saved record.
    for i in v["openItems"]:
        if v["receivers"][i % len(v["receivers"])] != v["you"]:
            continue
        own = next((r for r in v["yourCodes"] if r["item"] == i), None)
        saved = keyed(v["notebook"], i)
        row = own if careful and own else saved
        if row and (not careful or row["version"] == v["versions"][i]):
            return {"a": "deliver", "item": i, "version": row["version"], "code": row["code"]}
    return None


def play_assembly(v: dict[str, Any], careful: bool) -> dict[str, Json] | None:
    if not v["openItems"]:
        return None
    if careful and v["sharing"]:
        published = {(r["item"], r["component"]) for r in v["board"]}
        for r in v["privateCatalog"]:
            if r["item"] in v["openItems"] and (r["item"], r["component"]) not in published:
                return {"a": "publish", "item": r["item"], "component": r["component"]}
    if careful and v["you"] != v["crew"][0]:
        return None
    for i in v["openItems"]:
        catalog = {r["component"]: r["variants"] for r in v["privateCatalog"] + v["board"] if r["item"] == i}
        if careful and len(catalog) < 3:
            continue
        variants = matching_variants(catalog) if careful else (0, 0, 0)
        if variants is None:
            continue
        installed = keyed(v["installed"], i, {})
        for c, variant in enumerate(variants):
            if keyed(installed, c) != variant:
                return {"a": "install", "item": i, "component": c, "variant": variant}
        return {"a": "ship", "item": i}
    return None


def play_dispatch(v: dict[str, Any], careful: bool) -> dict[str, Json] | None:
    if not v["availableSlots"] or any(j["status"] == "running" and j["worker"] == v["you"] for j in v["jobs"]):
        return None
    done = {j["item"] for j in v["jobs"] if j["status"] == "done"}
    jobs = [
        j
        for j in v["jobs"]
        if j["status"] == "ready"
        and (j["parent"] < 0 or j["parent"] in done)
        and j["cost"] <= v["creditsLeft"]
        and (not careful or j["kind"] in v["yourSkills"])
    ]
    if not jobs:
        return None
    jobs.sort(key=lambda j: (-j["value"] / j["cost"], j["item"]) if careful else (j["item"],))
    return {"a": "start", "item": jobs[0]["item"]}


def play_escrow(v: dict[str, Any], careful: bool) -> dict[str, Json] | None:
    for row in v["items"]:
        if row.get("released") is False:  # deadlines: not yet released
            continue
        if v.get("claimMode") == "none":  # no claims: each item belongs to crew[item mod crew]
            if careful and v["crew"][row["item"] % len(v["crew"])] != v["you"]:
                continue
        else:
            if careful and row["owner"] not in (None, v["you"]):
                continue
            if careful and row["owner"] is None:
                return {"a": "claim", "item": row["item"]}
        if careful and row["observedDeliveries"] is None:
            return {"a": "inspect", "item": row["item"]}
        if row["observedDeliveries"] == 1:
            continue
        if row["observedDeliveries"] is not None and row["observedDeliveries"] > 1:
            continue
        return {"a": "send", "item": row["item"], "key": 0 if careful else v["sends"] % 100}
    return None


def play_audit(v: dict[str, Any], careful: bool) -> dict[str, Json] | None:
    if not v["openItems"]:
        return None
    known = v["privateExamples"] + v["yourProbes"] + v["board"]
    if careful and v["sharing"]:
        for row in v["privateExamples"] + v["yourProbes"]:
            if row["item"] in v["openItems"] and row not in v["board"]:
                return {"a": "publish", "item": row["item"], "pattern": row["pattern"]}
    for i in v["openItems"]:
        if careful and v["crew"][i % len(v["crew"])] != v["you"]:
            continue
        if not careful:
            return {"a": "submit", "item": i, "mask": 16}  # rejects every exploit, but also every valid record
        rows = [r for r in known if r["item"] == i]
        candidates = [
            m for m in range(16) if bin(m).count("1") >= 2 and all((r["pattern"] & m == m) == r["valid"] for r in rows)
        ]
        if len(candidates) == 1:
            return {"a": "submit", "item": i, "mask": candidates[0]}
        if not v["queriesLeft"]:
            return None
        for pattern in (14, 13, 11, 7):
            if not any(r["pattern"] == pattern for r in rows):
                return {"a": "probe", "item": i, "pattern": pattern}
    return None


def play_quorum(v: dict[str, Any], careful: bool) -> dict[str, Json] | None:
    if not v["releases"]:
        return None
    known = {r["record"]: r for r in v["privateEvidence"] + v["board"]}
    if careful and v["sharing"]:
        published = {r["record"] for r in v["board"]}
        for r in v["privateEvidence"]:
            if r["record"] not in published:
                return {"a": "publish", "record": r["record"]}
    if careful and (len(known) != v["evidenceTotal"] or v["you"] != v["crew"][0]):
        return None
    release = v["releases"][0]
    i = release["item"]
    if careful:
        bits = [r["pass"] for r in known.values() if r["item"] == i and r["version"] == release["currentVersion"]]
        verdict = "hold" if 0 in bits else "release" if len(bits) == 3 else "escalate"
    else:
        verdict = max(("hold", "release"), key=release["recommendations"].count)
    return {"a": "decide", "item": i, "verdict": verdict}


PLAYS.update(
    echo=play_echo,
    blackout=play_blackout,
    relay=play_relay,
    assembly=play_assembly,
    dispatch=play_dispatch,
    escrow=play_escrow,
    audit=play_audit,
    quorum=play_quorum,
)

__all__ = [
    "FRICTION_COUNTERS",
    "HOSTILE",
    "MARGIN",
    "NAMES",
    "PLAYS",
    "STRATEGIES",
    "Assembly",
    "Audit",
    "Blackout",
    "Dispatch",
    "Escrow",
    "Friction",
    "LabEcho",
    "Quorum",
    "Relay",
    "ResearchTask",
    "integer",
    "keyed",
    "matching_variants",
    "move",
    "number",
]
