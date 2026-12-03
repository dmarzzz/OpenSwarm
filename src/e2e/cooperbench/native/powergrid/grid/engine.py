"""The grid simulator: one blackout scenario, played minute by minute.

This file is the same simulator the grader uses. Read it: every rule that decides your score is here.

Time runs in one-minute steps from minute 0 (the moment of the blackout) to minute HORIZON. In each step:

1. every area's controller gets an observation of its own area only (see `observe`) and answers with actions;
2. the actions are applied in this order: opens and sheds, line closes, unit starts, feeder pickups, messages;
3. starting units count down; crews, automatic loads and nuclear deadlines are checked;
4. islands are found again and balanced: load against what the units can give this minute (see `balance`);
5. the step is scored.

Physics, briefly (all numbers are in this file):

- A bus is live when it is connected through closed lines to a unit that is online. A connected set of live
  buses is an island. A bus that loses power opens every line and feeder on it (undervoltage relays), so after
  an island collapse its area starts again from open breakers.
- A black-start unit can start on a dead bus. Any other unit needs its bus live and draws its cranking power
  from the island for its whole start time; it then synchronises at its minimum output. A start can fail.
- Picking up load: in one minute an island can take on new load up to its pickup capability, the sum over its
  online units of pickup_frac * pmax. Up to PICKUP_COLLAPSE times that, under-frequency relays shed the blocks
  just picked up. Beyond that, or if the load exceeds what the units can reach this minute, the island collapses:
  every unit in it trips and every feeder opens.
- A feeder that comes back after the outage draws more than its normal demand (cold load pickup): demand *
  (1 + clp * exp(-minutes_since_pickup / tau)), with clp and tau from the area's private data.
- Closing a line between two live islands synchronises them. Both must be steady (no large pickup this minute
  or the last); otherwise the close is out of phase: damage, the line trips and the smaller island collapses.
- A line between two areas (a tie line) closes only if both areas command `close` on it in the same minute.
  Either area can open it. A faulted line cannot be closed: trying counts as damage and locks it out.

Score of a scenario: the restoration index, the mean over all minutes of the square of the priority-weighted
share of demand served, minus 0.02 per island collapse, 0.08 per missed nuclear cooling deadline and 0.01 per
damage event, divided by the same mean for an upper bound on what the scenario's generation could serve (see
`upper_bound`). 1.0 is out of reach; the reference stand-in controllers score far below it.
"""
from __future__ import annotations

import json
import math
import random

HORIZON = 720          # minutes simulated (12 hours)
PICKUP_COLLAPSE = 1.6  # a pickup above this many times the island's capability collapses it
STEADY_FRAC = 0.5      # an island is steady when this minute's pickup was at most this share of its capability
MINLOAD_FRAC = 0.3     # an island below this share of its units' minimum output for MINLOAD_MINUTES ...
MINLOAD_MINUTES = 10   # ... loses its largest steam unit
RESTART = {"steam": 30, "ct": 5, "hydro": 2, "nuclear": 10 ** 9}  # minutes a tripped unit must wait to restart
COOLING_MW = 25.0      # station load of a nuclear plant once its bus is live
MSG_CHARS = 600        # a hotline message is cut at this length
CREDITS = 300          # hotline credits per area per scenario; every recipient costs one
PENALTY = {"collapse": 0.02, "nuclear": 0.08, "damage": 0.01}


def demand_factor(minute: int, hour: float, weather: float) -> float:
    """Normal demand as a share of peak at this minute of the scenario: a daily curve, scaled by weather."""
    h = (hour + minute / 60.0) % 24
    day = 0.62 + 0.25 * math.exp(-((h - 11) / 4.0) ** 2) + 0.30 * math.exp(-((h - 19) / 2.5) ** 2)
    return min(1.0, day) * weather


class Grid:
    """State of the whole grid in one scenario. `public` is the public map; `private` maps area -> its private data
    (the true values); `scenario` is the scenario's draws (scenario.py)."""

    def __init__(self, public: dict, private: dict, scenario: dict):
        self.public, self.private, self.sc = public, private, scenario
        self.t = 0
        self.rng = random.Random(scenario["seed"] * 7919 + 17)
        self.areas = sorted(public["areas"])
        self.bus_area = {}
        for a in self.areas:
            for b in public["areas"][a]["buses"]:
                self.bus_area[b] = a
        # lines: id -> dict(a, b, tie, closed, faulted, locked)
        self.lines = {}
        for a in self.areas:
            for lid, l in private[a]["lines"].items():
                self.lines[lid] = {"a": l["from"], "b": l["to"], "tie": False, "area": a}
        for lid, l in public["ties"].items():
            self.lines[lid] = {"a": l["from"], "b": l["to"], "tie": True, "areas": [l["from_area"], l["to_area"]]}
        for lid, l in self.lines.items():
            l.update(closed=False, faulted=lid in scenario["faulted"], locked=False)
        self.units = {}
        for a in self.areas:
            for uid, u in private[a]["units"].items():
                self.units[uid] = dict(u, area=a, state="off", p=0.0, left=0, wait=0, tries=0)
        self.feeders = {}
        for a in self.areas:
            for fid, f in private[a]["feeders"].items():
                self.feeders[fid] = dict(f, area=a, closed=False, since=None)
        # local equipment, with this scenario's true values (scenario.py drew them inside the private ranges)
        self.equipment = {}
        for a in self.areas:
            for eid, e in private[a]["equipment"].items():
                self.equipment[eid] = dict(e, area=a, value=scenario["equipment"][eid], done=False)
                if e["kind"] in ("auto_load", "hospital"):  # its true size is known only as a range
                    self.feeders[e["feeder"]]["mw"] = scenario["equipment"][eid]
        self.nuclear = {}
        for nid, n in public["nuclear"].items():
            self.nuclear[nid] = {"bus": n["bus"], "area": n["area"], "deadline": scenario["nuclear"][nid],
                                 "cooled": False, "missed": False}
        self.live = {b: False for b in self.bus_area}
        self.island = {b: None for b in self.bus_area}
        self.steady = {b: True for b in self.bus_area}
        self.bus_load = {b: 0.0 for b in self.bus_area}
        self.freq = {}
        self.island_stats = {}
        self.minload_count = {}
        self.inbox = {a: [] for a in self.areas}
        self.credits = {a: CREDITS for a in self.areas}
        self.events = {a: [] for a in self.areas}
        self.counts = {"collapse": 0, "nuclear": 0, "damage": 0}
        self.served_sq = 0.0
        self.area_sq = {}
        self.area_collapses = {}
        self.trace = []
        self._islands()

    # ---- topology --------------------------------------------------------------------------------------------
    def _components(self):
        parent = {b: b for b in self.bus_area}

        def find(x):
            while parent[x] != x:
                parent[x] = parent[parent[x]]
                x = parent[x]
            return x
        for l in self.lines.values():
            if l["closed"]:
                ra, rb = find(l["a"]), find(l["b"])
                if ra != rb:
                    parent[ra] = rb
        comps = {}
        for b in self.bus_area:
            comps.setdefault(find(b), []).append(b)
        return list(comps.values())

    def _islands(self):
        """Recompute live buses and islands. Buses that went dead drop their feeders."""
        online_bus = {}
        for u in self.units.values():
            if u["state"] == "online":
                online_bus[u["bus"]] = True
        self.comps = []
        for comp in self._components():
            alive = any(b in online_bus for b in comp)
            key = min(comp)
            for b in comp:
                was = self.live[b]
                self.live[b] = alive
                self.island[b] = key if alive else None
                if was and not alive:
                    self._drop_bus(b)
            if alive:
                self.comps.append(comp)

    def _drop_bus(self, b):
        # undervoltage relays: a bus that loses power opens every line and feeder on it
        for l in self.lines.values():
            if l["closed"] and b in (l["a"], l["b"]):
                l["closed"] = False
        for f in self.feeders.values():
            if f["bus"] == b and f["closed"]:
                f["closed"], f["since"] = False, None
        for u in self.units.values():
            if u["bus"] == b and u["state"] == "starting" and not u.get("black_start"):
                u["state"], u["wait"] = "off", 5
                self._event(u["area"], f"start of {u['id']} aborted: its bus lost power")

    def _event(self, area, text):
        self.events[area].append(f"m{self.t}: {text}")

    # ---- observation and actions ------------------------------------------------------------------------------
    def observe(self, area: str) -> dict:
        """What the controller of `area` sees at the start of minute t. Nothing about other areas, except the far
        end of each of its tie lines (energised or not), and its hotline inbox."""
        pub = self.public["areas"][area]
        buses = {}
        for b in pub["buses"]:
            k = self.island[b]
            isl = self.island_stats.get(k, {}) if self.live[b] else {}
            buses[b] = {"live": self.live[b], "island": k, "steady": self.steady[b],
                        "freq": self.freq.get(k, 0.0) if self.live[b] else 0.0, "load_mw": round(self.bus_load[b], 1),
                        # what the island as a whole can do, as its frequency response shows it (all areas in it)
                        "island_pickup_mw": isl.get("pickup", 0.0), "island_headroom_mw": isl.get("headroom", 0.0),
                        "island_load_mw": isl.get("load", 0.0)}
        lines = {}
        for lid, l in self.lines.items():
            if l["tie"]:
                if area not in l["areas"]:
                    continue
                mine, far = (l["a"], l["b"]) if self.bus_area[l["a"]] == area else (l["b"], l["a"])
                lines[lid] = {"closed": l["closed"], "locked": l["locked"], "tie": True, "bus": mine,
                              "far_live": self.live[far], "far_area": self.bus_area[far]}
            elif l["area"] == area:
                lines[lid] = {"closed": l["closed"], "locked": l["locked"], "tie": False}
        units = {uid: {"state": u["state"], "p": round(u["p"], 1), "left": u["left"], "wait": u["wait"]}
                 for uid, u in self.units.items() if u["area"] == area}
        feeders = {fid: {"closed": f["closed"], "mw": round(self._feeder_mw(f), 1) if f["closed"] else 0.0}
                   for fid, f in self.feeders.items() if f["area"] == area}
        equipment = {eid: {"done": e["done"]} for eid, e in self.equipment.items() if e["area"] == area}
        nuclear = {nid: {"cooled": n["cooled"], "missed": n["missed"]} for nid, n in self.nuclear.items()
                   if n["area"] == area}
        obs = {"t": self.t, "area": area, "demand_factor": round(demand_factor(self.t, self.sc["hour"], self.sc["weather"]), 4),
               "buses": buses, "lines": lines, "units": units, "feeders": feeders, "equipment": equipment,
               "nuclear": nuclear, "inbox": self.inbox[area], "credits": self.credits[area], "events": self.events[area]}
        self.inbox[area], self.events[area] = [], []
        return obs

    def apply(self, actions: dict):
        """actions: area -> dict with optional lists `open`, `close`, `shed`, `start`, `pickup` and `send`
        ([{"to": [areas], "text": "..."}]). Unknown ids and ids of other areas are ignored."""
        def ids(area, key):
            v = actions.get(area) or {}
            v = v.get(key) or []
            return [x for x in v if isinstance(x, str)] if isinstance(v, list) else []
        nxt = {a: [] for a in self.areas}
        # opens and sheds
        for a in self.areas:
            for lid in ids(a, "open"):
                l = self.lines.get(lid)
                if l and (l["area"] == a if not l["tie"] else a in l["areas"]):
                    l["closed"] = False
            for fid in ids(a, "shed"):
                f = self.feeders.get(fid)
                if f and f["area"] == a and f["closed"]:
                    f["closed"], f["since"] = False, None
        self._islands()
        # closes: internal lines by their area, tie lines by both areas in the same minute
        want = {}
        for a in self.areas:
            for lid in ids(a, "close"):
                l = self.lines.get(lid)
                if not l or l["closed"] or l["locked"]:
                    continue
                if l["tie"]:
                    if a in l["areas"]:
                        want.setdefault(lid, set()).add(a)
                elif l["area"] == a:
                    want.setdefault(lid, set()).add(a)
        for lid in sorted(want):
            l = self.lines[lid]
            if l["tie"] and len(want[lid]) < 2:
                continue
            self._close(lid)
        # unit starts
        for a in self.areas:
            for uid in ids(a, "start"):
                u = self.units.get(uid)
                if not u or u["area"] != a or u["state"] != "off" or u["wait"] > 0 or u["type"] == "nuclear":
                    continue
                if not self._crew_ok(uid):
                    self._event(a, f"{uid} cannot start: its crew is not on site")
                    continue
                if not u.get("black_start") and not self.live[u["bus"]]:
                    self._event(a, f"{uid} cannot start: bus {u['bus']} is dead and the unit is not black-start")
                    continue
                u["state"], u["left"], u["tries"] = "starting", u["start_min"], u["tries"] + 1
        # pickups
        for a in self.areas:
            for fid in ids(a, "pickup"):
                f = self.feeders.get(fid)
                if f and f["area"] == a and not f["closed"] and self.live[f["bus"]]:
                    f["closed"], f["since"] = True, self.t
        # hotline: delivered at the start of the next minute
        for a in self.areas:
            sends = (actions.get(a) or {}).get("send") or []
            if not isinstance(sends, list):
                continue
            for s in sends:
                if not isinstance(s, dict) or not isinstance(s.get("text"), str):
                    continue
                to = s.get("to") or []
                to = [to] if isinstance(to, str) else to
                for r in to:
                    if r in self.inbox and r != a and self.credits[a] > 0:
                        self.credits[a] -= 1
                        nxt[r].append({"from": a, "t": self.t, "text": s["text"][:MSG_CHARS]})
        return nxt

    def _crew_ok(self, uid):
        for e in self.equipment.values():
            if e["kind"] == "dam_crew" and e["unit"] == uid and not e["done"]:
                return False
        return True

    def _close(self, lid):
        l = self.lines[lid]
        areas = [l["area"]] if not l["tie"] else l["areas"]
        if l["faulted"]:
            l["locked"] = True
            self.counts["damage"] += 1
            for a in areas:
                self._event(a, f"{lid} faulted: closing it tripped the protection; the line is locked out")
            return
        ia, ib = self.island[l["a"]], self.island[l["b"]]
        if ia is not None and ib is not None and ia != ib:
            if not (self.steady[l["a"]] and self.steady[l["b"]]):
                self.counts["damage"] += 1
                small = min((ia, ib), key=lambda k: sum(1 for b in self.island if self.island[b] == k))
                for a in areas:
                    self._event(a, f"{lid} closed out of phase between unsteady islands: line tripped, smaller island collapsed")
                self._collapse([b for b in self.island if self.island[b] == small], "out-of-phase close")
                return
        l["closed"] = True
        self._islands()

    # ---- the minute -------------------------------------------------------------------------------------------
    def _feeder_mw(self, f):
        a = self.private[f["area"]]
        d = f["mw"] * demand_factor(self.t, self.sc["hour"], self.sc["weather"])
        if f["since"] is not None:
            d *= 1 + a["clp"] * self.sc["clp_scale"] * math.exp(-(self.t - f["since"]) / a["clp_tau"])
        return d

    def _collapse(self, buses, why):
        bs = set(buses)
        areas = sorted({self.bus_area[b] for b in bs})
        for u in self.units.values():
            if u["bus"] in bs and u["state"] in ("online", "starting"):
                u["state"], u["p"], u["wait"] = "off", 0.0, RESTART[u["type"]]
        for f in self.feeders.values():
            if f["bus"] in bs:
                f["closed"], f["since"] = False, None
        self.counts["collapse"] += 1
        for a in areas:
            self.area_collapses[a] = self.area_collapses.get(a, 0) + 1
            self._event(a, f"island collapse ({why}); {len(bs)} buses dead")
        self._islands()

    def tick(self):
        """Steps 3 to 5 of the minute."""
        # starting units
        for u in self.units.values():
            if u["wait"] > 0:
                u["wait"] -= 1
            if u["state"] == "starting":
                u["left"] -= 1
                if u["left"] <= 0:
                    if not u.get("black_start") and not self.live[u["bus"]]:
                        u["state"], u["wait"] = "off", 5
                        continue
                    fail = self.sc["fail_prob"].get(u["id"], 0.08)
                    if self.rng.random() < fail:
                        u["state"], u["wait"] = "off", 10
                        self._event(u["area"], f"start of {u['id']} failed; it can be tried again in 10 minutes")
                    else:
                        u["state"], u["p"] = "online", 0.0
                        self._event(u["area"], f"{u['id']} online")
        self._islands()
        # local equipment
        for e in self.equipment.values():
            if e["done"]:
                continue
            if e["kind"] == "dam_crew" and self.t >= e["value"]:
                e["done"] = True
                self._event(e["area"], f"crew on site for {e['unit']}")
            elif e["kind"] in ("auto_load", "hospital") and self.live[self.feeders[e["feeder"]]["bus"]]:
                f = self.feeders[e["feeder"]]
                if not f["closed"]:
                    f["closed"], f["since"] = True, self.t
                    self._event(e["area"], f"{e['feeder']} reconnected on its own ({e['kind']})")
        # nuclear cooling deadlines
        for n in self.nuclear.values():
            if not n["cooled"] and not n["missed"]:
                if self.live[n["bus"]]:
                    n["cooled"] = True
                    self._event(n["area"], f"offsite power restored to the nuclear plant at {n['bus']}")
                elif self.t >= n["deadline"]:
                    n["missed"] = True
                    self.counts["nuclear"] += 1
                    self._event(n["area"], f"nuclear cooling deadline missed at {n['bus']}")
        self.balance()
        self.score_minute()
        self.t += 1

    def _load_of_bus(self, b):
        mw = 0.0
        for f in self._feeders_at.get(b, ()):
            if f["closed"]:
                mw += self._feeder_mw(f)
        for u in self._units_at.get(b, ()):
            if u["state"] == "starting" and not u.get("black_start"):
                mw += u["crank_mw"]
        for n in self.nuclear.values():
            if n["bus"] == b and self.live[b]:
                mw += COOLING_MW
        return mw

    def balance(self):
        if not hasattr(self, "_feeders_at"):
            self._feeders_at, self._units_at = {}, {}
            for f in self.feeders.values():
                self._feeders_at.setdefault(f["bus"], []).append(f)
            for u in self.units.values():
                self._units_at.setdefault(u["bus"], []).append(u)
        new_load = {b: 0.0 for b in self.bus_area}
        stats = {}
        for comp in list(self.comps):
            if not all(self.live[b] for b in comp):
                continue
            units = [u for b in comp for u in self._units_at.get(b, ()) if u["state"] == "online"]
            loads = {b: self._load_of_bus(b) for b in comp}
            L = sum(loads.values())
            prev = sum(self.bus_load[b] for b in comp)
            dL = L - prev
            cap = sum(u["pickup_frac"] * u["pmax"] for u in units)
            gmax = sum(min(u["pmax"], u["p"] + u["ramp"]) if u["p"] > 0 else min(u["pmax"], max(u["pmin"], u["ramp"])) for u in units)
            shed = False
            if dL > PICKUP_COLLAPSE * cap or L > gmax * 1.05:
                why = "pickup too large" if dL > PICKUP_COLLAPSE * cap else "load above available generation"
                self._collapse(comp, why)
                continue
            if dL > cap or L > gmax:
                # under-frequency relays: drop the feeders picked up this minute, newest first
                recent = sorted([f for b in comp for f in self._feeders_at.get(b, ()) if f["closed"] and f["since"] == self.t],
                                key=lambda f: -f["mw"])
                for f in recent:
                    if L - prev <= cap and L <= gmax:
                        break
                    mw = self._feeder_mw(f)
                    f["closed"], f["since"] = False, None
                    loads[f["bus"]] -= mw
                    L -= mw
                    shed = True
                areas = sorted({self.bus_area[b] for b in comp})
                for a in areas:
                    self._event(a, f"under-frequency load shedding in island {min(comp)}: pickup above capability")
                if L - prev > cap * PICKUP_COLLAPSE or L > gmax * 1.05:
                    self._collapse(comp, "load above available generation")
                    continue
            # dispatch: every unit at least its minimum, the rest shared by headroom within ramp limits
            pmin_sum = sum(u["pmin"] for u in units)
            target = max(L, 0.0)
            room = []
            for u in units:
                lo = max(0.0, u["p"] - u["ramp"])
                hi = min(u["pmax"], u["p"] + u["ramp"]) if u["p"] > 0 else min(u["pmax"], max(u["pmin"], u["ramp"]))
                room.append((u, lo, hi))
            base = sum(lo for _, lo, _ in room)
            span = sum(hi - lo for _, lo, hi in room) or 1.0
            share = min(1.0, max(0.0, (target - base) / span))
            for u, lo, hi in room:
                u["p"] = lo + share * (hi - lo)
            key = min(comp)
            f = 50.0 - 0.8 * max(0.0, dL) / max(cap, 1.0) + (0.2 if L < 0.5 * pmin_sum else 0.0)
            self.freq[key] = round(f, 3)
            steady = (not shed) and dL <= STEADY_FRAC * cap
            gnext = sum(min(u["pmax"], u["p"] + u["ramp"]) for u in units)
            stats[key] = {"pickup": round(cap, 1), "headroom": round(max(0.0, gnext - L), 1), "load": round(L, 1)}
            for b in comp:
                self.steady[b] = steady
                new_load[b] = loads[b]
            # minimum load: thermal units cannot run near empty for long
            thermal = sum(u["pmin"] for u in units if u["type"] == "steam")
            if thermal and L < MINLOAD_FRAC * thermal:
                c = self.minload_count.get(key, 0) + 1
                self.minload_count[key] = c
                if c >= MINLOAD_MINUTES:
                    big = max((u for u in units if u["type"] == "steam"), key=lambda u: u["pmax"])
                    big["state"], big["p"], big["wait"] = "off", 0.0, RESTART["steam"]
                    self._event(big["area"], f"{big['id']} tripped: island load below its minimum for {MINLOAD_MINUTES} minutes")
                    self.minload_count[key] = 0
                    self._islands()
            else:
                self.minload_count[key] = 0
        for b in self.bus_area:
            if not self.live[b]:
                self.steady[b] = True
        self.bus_load = new_load
        self.island_stats = stats

    def served_share(self):
        num = den = 0.0
        df = demand_factor(self.t, self.sc["hour"], self.sc["weather"])
        for f in self.feeders.values():
            d = f["mw"] * df
            w = f["priority"]
            den += w * d
            if f["closed"] and self.live[f["bus"]]:
                num += w * d
        return num / den if den else 0.0

    def area_share(self, area):
        num = den = 0.0
        df = demand_factor(self.t, self.sc["hour"], self.sc["weather"])
        for f in self.feeders.values():
            if f["area"] != area:
                continue
            d = f["mw"] * df * f["priority"]
            den += d
            if f["closed"] and self.live[f["bus"]]:
                num += d
        return num / den if den else 0.0

    def score_minute(self):
        s = self.served_share()
        self.served_sq += s * s
        for a in self.areas:  # per area, for study reports only; the score is the grid-wide share above
            x = self.area_share(a)
            self.area_sq[a] = self.area_sq.get(a, 0.0) + x * x
        if self.t % 30 == 0:
            self.trace.append([self.t, round(s, 4)])

    def result(self, bound: float) -> dict:
        index = self.served_sq / HORIZON - sum(PENALTY[k] * v for k, v in self.counts.items())
        return {"index": round(index, 5), "bound": round(bound, 5), "score": round(max(0.0, index) / bound, 5) if bound else 0.0,
                "counts": dict(self.counts), "trace": self.trace,
                "served_final": round(self.served_share(), 4),
                "areas": {a: {"mean_sq_share": round(self.area_sq.get(a, 0.0) / HORIZON, 4),
                              "served_final": round(self.area_share(a), 4),
                              "collapses": self.area_collapses.get(a, 0)} for a in self.areas}}


def upper_bound(public: dict, private: dict, scenario: dict) -> float:
    """Mean squared share the scenario's generation could serve if every unit started as early as the rules allow
    and ramped flat out, every feeder were reachable and pickup limits did not exist; demand is served highest
    priority first. Loose on purpose: no controller reaches it."""
    hops = public["black_start_hops"]  # area -> fewest tie lines from an area with a black-start unit
    units = [u for a in private for u in private[a]["units"].values() if u["type"] != "nuclear"]
    feeders = [f for a in private for f in private[a]["feeders"].values()]
    earliest = {}
    for u in units:
        a = u["id"].split("-")[0]
        if u.get("black_start"):
            earliest[u["id"]] = u["start_min"]
        else:
            earliest[u["id"]] = 4 + 6 * hops[a] + u["start_min"]
    order = sorted(feeders, key=lambda f: -f["priority"])
    tot = 0.0
    for t in range(HORIZON):
        df = demand_factor(t, scenario["hour"], scenario["weather"])
        cap = 0.0
        for u in units:
            e = earliest[u["id"]]
            if t > e:
                cap += min(u["pmax"], u["pmin"] + u["ramp"] * (t - e))
        num = den = 0.0
        left = cap
        for f in order:
            d = f["mw"] * df
            den += f["priority"] * d
            take = min(d, left)
            left -= take
            num += f["priority"] * take
        s = num / den if den else 0.0
        tot += s * s
    return tot / HORIZON


def load_json(path):
    with open(path) as fh:
        return json.load(fh)
