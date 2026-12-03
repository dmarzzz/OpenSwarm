"""Blackout scenarios and estimated area data.

`draw(public, private, seed)` is the scenario generator the grader uses with its own hidden seeds: the hour the
grid went dark, the weather, the cold load pickup scale, which lines are faulted, start failure probabilities,
the true values of every area's local equipment (inside the ranges its private data gives) and the nuclear
cooling deadlines. Study runs use the same generator with any seed you choose.

`estimate(public, area, seed)` makes stand-in private data for an area you do not hold, from the public map only.
It is a guess with the right shape (the area's buses, the public totals); the real data differ.
"""
from __future__ import annotations

import random

NUCLEAR_DEADLINE = (90, 210)  # minutes; the same public range for every plant


def draw(public: dict, private: dict, seed: int) -> dict:
    rng = random.Random(seed)
    lines = sorted(public["ties"]) + sorted(l for a in sorted(private) for l in private[a]["lines"])
    faulted = sorted(rng.sample(lines, rng.randint(3, 6)))
    fail = {}
    equipment = {}
    for a in sorted(private):
        for uid in sorted(private[a]["units"]):
            fail[uid] = 0.08
        for eid, e in sorted(private[a]["equipment"].items()):
            lo, hi = e["range"]
            if e["kind"] == "start_prone":
                v = round(rng.uniform(lo, hi), 3)
                fail[e["unit"]] = v
            elif e["kind"] == "dam_crew":
                v = rng.randint(int(lo), int(hi))
            else:
                v = round(rng.uniform(lo, hi), 1)
            equipment[eid] = v
    nuclear = {n: rng.randint(*NUCLEAR_DEADLINE) for n in sorted(public["nuclear"])}
    return {"seed": seed, "hour": round(rng.uniform(0, 24), 2), "weather": round(rng.uniform(0.85, 1.1), 3),
            "clp_scale": round(rng.uniform(0.8, 1.3), 3), "faulted": faulted, "fail_prob": fail,
            "equipment": equipment, "nuclear": nuclear}


def estimate(public: dict, area: str, seed: int = 0) -> dict:
    """Stand-in private data for `area`, built from public information only."""
    import gen  # the generator's own unit and feeder shapes
    rng = random.Random(f"estimate-{area}-{seed}")
    return gen.area_private(public, area, rng, estimate=True)
