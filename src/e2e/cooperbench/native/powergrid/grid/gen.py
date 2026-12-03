"""The national grid of this task, made once from a fixed seed (`python3 gen.py OUT_DIR`).

Sixteen control areas on a four-by-four map, eight substations (buses) each, tie lines between neighbouring areas.
Six areas have a black-start unit; three areas without one host a nuclear plant that needs offsite power for
cooling before a deadline. The public map (public.json) is what every area knows. Each area's private data
(private/<area>.json) holds its units, its internal lines, its feeders, its cold load pickup and its two items of
local equipment; only the area's holder has it.

The seed of the real grid is not in this file or in the workspace: `make` is called by the task's builder.
"""
from __future__ import annotations

import json
import random

N = 4  # areas per side
BUSES = 8
BLACK_START = ["A01", "A04", "A07", "A10", "A13", "A16"]
NUCLEAR = {"N1": "A03", "N2": "A08", "N3": "A14"}

UNIT = {  # type: pmin share, ramp share per minute, start minutes, cranking share, pickup share
    "steam": (0.35, 0.02, (40, 90), 0.06, 0.05),
    "ct": (0.20, 0.12, (10, 20), 0.02, 0.25),
    "hydro": (0.10, 0.25, (5, 8), 0.01, 0.15),
}


def area_names():
    return [f"A{k:02d}" for k in range(1, N * N + 1)]


def neighbours():
    pairs = []
    for r in range(N):
        for c in range(N):
            k = r * N + c + 1
            if c + 1 < N:
                pairs.append((k, k + 1))
            if r + 1 < N:
                pairs.append((k, k + N))
    pairs += [(1, 6), (7, 12), (10, 15)]
    return [(f"A{a:02d}", f"A{b:02d}") for a, b in pairs]


def make_unit(uid, bus, kind, pmax, rng, black_start=False):
    pmin, ramp, (s0, s1), crank, pick = UNIT[kind]
    start = rng.randint(s0, s1)
    if black_start:
        start = rng.randint(5, 15)
    return {"id": uid, "bus": bus, "type": kind, "pmax": round(pmax, 1), "pmin": round(pmin * pmax, 1),
            "ramp": round(ramp * pmax, 2), "start_min": start, "crank_mw": round(crank * pmax, 1),
            "pickup_frac": pick, "black_start": black_start}


def area_private(public: dict, a: str, rng: random.Random, estimate: bool = False) -> dict:
    pa = public["areas"][a]
    buses = list(pa["buses"])
    # internal lines: a random spanning tree and three more
    lines, order = {}, buses[:]
    rng.shuffle(order)
    edges = set()
    for i in range(1, len(order)):
        edges.add(tuple(sorted((order[i], order[rng.randrange(i)]))))
    while len(edges) < len(buses) - 1 + 3:
        x, y = rng.sample(buses, 2)
        edges.add(tuple(sorted((x, y))))
    for i, (x, y) in enumerate(sorted(edges), 1):
        lines[f"{a}-L{i}"] = {"from": x, "to": y}
    peak = pa["peak_mw"] * (rng.uniform(0.9, 1.1) if not estimate else 1.0)
    capacity = pa["capacity_mw"] * (rng.uniform(0.92, 1.08) if not estimate else 1.0)
    units, k = {}, 1
    left = capacity
    if pa["black_start"]:
        kind = rng.choice(["hydro", "ct"])
        p = rng.uniform(100, 200)
        units[f"{a}-U{k}"] = make_unit(f"{a}-U{k}", rng.choice(buses), kind, p, rng, black_start=True)
        left -= p
        k += 1
    kinds = []
    while left > 40:
        kind = rng.choices(["steam", "ct", "hydro"], [0.55, 0.25, 0.2])[0]
        p = {"steam": rng.uniform(150, 450), "ct": rng.uniform(60, 180), "hydro": rng.uniform(80, 260)}[kind]
        p = min(p, left) if left - p < 40 else p
        units[f"{a}-U{k}"] = make_unit(f"{a}-U{k}", rng.choice(buses), kind, p, rng)
        kinds.append(kind)
        left -= p
        k += 1
    feeders, j = {}, 1
    shares = [rng.uniform(0.5, 1.5) for _ in buses]
    for b, sh in zip(buses, shares):
        for _ in range(rng.randint(3, 5)):
            feeders[f"{a}-F{j}"] = {"id": f"{a}-F{j}", "bus": b, "mw": 0.0,
                                     "priority": rng.choices([1, 2, 3], [0.7, 0.2, 0.1])[0]}
            feeders[f"{a}-F{j}"]["_w"] = sh * rng.uniform(0.5, 1.5)
            j += 1
    tot = sum(f["_w"] for f in feeders.values())
    for f in feeders.values():
        f["mw"] = round(peak * f.pop("_w") / tot, 1)
    equipment = {}
    if not estimate:
        options = ["hospital", "auto_load", "start_prone"]
        if any(u["type"] == "hydro" and not u["black_start"] for u in units.values()):
            options.append("dam_crew")
        for i, kind in enumerate(rng.sample(options, 2), 1):
            eid = f"{a}-E{i}"
            if kind == "dam_crew":
                u = rng.choice([u for u in units.values() if u["type"] == "hydro" and not u["black_start"]])
                lo = rng.randint(20, 80)
                equipment[eid] = {"kind": kind, "unit": u["id"], "range": [lo, lo + rng.randint(30, 90)],
                                  "note": "the unit cannot be started until its crew reaches the dam (minutes after the blackout)"}
            elif kind == "start_prone":
                u = rng.choice([u for u in units.values() if not u["black_start"]])
                lo = round(rng.uniform(0.25, 0.4), 2)
                equipment[eid] = {"kind": kind, "unit": u["id"], "range": [lo, round(lo + 0.25, 2)],
                                  "note": "probability that one start attempt of this unit fails"}
            else:
                f = rng.choice(list(feeders.values()))
                if kind == "hospital":
                    f["priority"] = 3
                    lo = rng.uniform(10, 25)
                    note = "hospital feeder: recloses on its own the minute its bus is live; its size in MW"
                else:
                    f["priority"] = 1
                    lo = rng.uniform(40, 90)
                    note = "industrial feeder with an automatic recloser: recloses on its own the minute its bus is live; its size in MW"
                equipment[eid] = {"kind": kind, "feeder": f["id"], "range": [round(lo, 1), round(lo * 1.8, 1)], "note": note}
    return {"area": a, "units": units, "lines": lines, "feeders": feeders, "equipment": equipment,
            "clp": round(rng.uniform(0.3, 1.0) if not estimate else 0.65, 3),
            "clp_tau": round(rng.uniform(15, 45) if not estimate else 30.0, 1)}


def make(seed: int):
    rng = random.Random(seed)
    names = area_names()
    adj = neighbours()
    peaks = {a: round(rng.uniform(500, 1200), -1) for a in names}
    cap_share = {a: rng.uniform(0.6, 1.7) for a in names}
    scale = 1.35 * sum(peaks.values()) / sum(peaks[a] * cap_share[a] for a in names)
    public = {"name": "national grid, 16 control areas", "horizon_min": 720, "areas": {}, "ties": {}, "nuclear": {}}
    for a in names:
        public["areas"][a] = {"buses": [f"{a}-B{i}" for i in range(1, BUSES + 1)], "peak_mw": peaks[a],
                              "capacity_mw": round(peaks[a] * cap_share[a] * scale, -1),
                              "black_start": a in BLACK_START, "neighbours": []}
    t = 1
    for x, y in adj:
        for _ in range(2 if rng.random() < 0.25 else 1):
            bx, by = rng.choice(public["areas"][x]["buses"]), rng.choice(public["areas"][y]["buses"])
            public["ties"][f"T{t:02d}"] = {"from": bx, "to": by, "from_area": x, "to_area": y}
            t += 1
        public["areas"][x]["neighbours"].append(y)
        public["areas"][y]["neighbours"].append(x)
    for n, a in NUCLEAR.items():
        public["nuclear"][n] = {"area": a, "bus": rng.choice(public["areas"][a]["buses"]),
                                "deadline_range_min": [90, 210], "cooling_mw": 25.0}
        public["areas"][a]["nuclear"] = n
    # fewest tie lines from a black-start area
    hops = {a: (0 if a in BLACK_START else None) for a in names}
    frontier = list(BLACK_START)
    while frontier:
        nxt = []
        for a in frontier:
            for b in public["areas"][a]["neighbours"]:
                if hops[b] is None:
                    hops[b] = hops[a] + 1
                    nxt.append(b)
        frontier = nxt
    public["black_start_hops"] = hops
    private = {a: area_private(public, a, random.Random(f"{seed}-{a}")) for a in names}
    return public, private

