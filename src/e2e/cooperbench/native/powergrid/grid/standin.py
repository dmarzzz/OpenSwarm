"""The stand-in controller: a bottom-up restoration of one area, used by study.py for areas you do not hold.

It restores only inside its own area and never commands a tie line: in study runs, study.py closes a tie line
between a stand-in and its neighbour whenever the neighbour asks (a cooperative stand-in), and between two
stand-ins whenever exactly one end is live. It knows nothing about local equipment (stand-ins run on estimated
data, which has none). Teammates' real controllers do whatever they were written to do.

It is also a working example of the controller interface (see README.md).
"""
from __future__ import annotations


class Controller:
    def __init__(self, area: str, public: dict, private: dict):
        self.area, self.public, self.p = area, public, private
        nuke = public["areas"][area].get("nuclear")
        self.nuke = public["nuclear"][nuke]["bus"] if nuke else None

    def step(self, obs: dict) -> dict:
        act = {"start": [], "close": [], "pickup": []}
        P, df = self.p, obs["demand_factor"]
        k = 1 + P["clp"] * 1.3  # cold load pickup: a feeder that comes back draws more than its demand at first
        units = P["units"]
        live = {b for b, s in obs["buses"].items() if s["live"]}
        online = [u for uid, u in units.items() if obs["units"][uid]["state"] == "online"]
        own = sum(u["pickup_frac"] * u["pmax"] for u in online)
        # the island's pickup capability and headroom (all areas in it)
        cap = max((obs["buses"][b]["island_pickup_mw"] for b in live), default=0.0)
        head = max((obs["buses"][b]["island_headroom_mw"] for b in live), default=0.0)
        # this area's share of what the island can take this minute: other areas in the island pick up too
        share = max(own / cap, 0.2) if cap else 0.0
        budget = min(0.4 * cap, 0.6 * head) * share
        for uid, u in units.items():
            s = obs["units"][uid]
            if s["state"] == "off" and s["wait"] == 0 and u["black_start"] and u["bus"] not in live:
                act["start"].append(uid)
        starting = [uid for uid in units if obs["units"][uid]["state"] == "starting"]
        if len(starting) < 2:  # crank the unit with the most output per MW of cranking power first
            for uid, u in sorted(units.items(), key=lambda kv: -kv[1]["pmax"] / max(kv[1]["crank_mw"], 1)):
                s = obs["units"][uid]
                if s["state"] == "off" and s["wait"] == 0 and not u["black_start"] and u["bus"] in live \
                        and u["crank_mw"] <= budget:
                    act["start"].append(uid)
                    budget -= u["crank_mw"]
                    break
        # energise up to two internal lines a minute from steady live buses: the nuclear plant's bus first, then
        # buses with units
        def rank(lid):
            l = P["lines"][lid]
            far = l["to"] if l["from"] in live else l["from"]
            return (far != self.nuke, not any(u["bus"] == far for u in units.values()), lid)
        n = 0
        for lid in sorted(P["lines"], key=rank):
            st, l = obs["lines"][lid], P["lines"][lid]
            if st["closed"] or st["locked"] or (l["from"] in live) == (l["to"] in live):
                continue
            src = l["from"] if l["from"] in live else l["to"]
            if obs["buses"][src]["steady"] and n < 2:
                act["close"].append(lid)
                n += 1
        # pick up feeders, highest priority first, within the budget
        for fid, f in sorted(P["feeders"].items(), key=lambda kv: (-kv[1]["priority"], kv[1]["mw"])):
            st = obs["feeders"][fid]
            if st["closed"] or f["bus"] not in live or not obs["buses"][f["bus"]]["steady"]:
                continue
            mw = f["mw"] * df * k
            if mw <= budget:
                act["pickup"].append(fid)
                budget -= mw
        return act
