"""sites: a congestion game with asynchronous moves (ported faithfully from the lab's `tasks/sites.py`).

There are several sites. A site pays its rate to each occupant while it holds at most its capacity, and shares
rate x capacity equally when it holds more. Every agent is on exactly one site at all times (the first placement
is drawn from the seed) and may move at any time; a move costs a fee and an agent must stay a few seconds between
moves. Sites change on a schedule. Pay accrues per millisecond, so an agent keeps earning while it thinks.

Scores are whole millionths of a point, integrated exactly between consecutive inputs.

Stub policies (the lab's `scripted.py` sites bots, one move per view): `best` (move to the site that pays most on
joining when the move pays for itself within a minute), `damped` (the same, a fifth of the time, to a site drawn by
free room), `sticky` (never moves), `random` (a random site now and then) and `hostile` (sites that do not exist).
"""

from __future__ import annotations

from typing import Any

from ..world import Json, World


class Sites(World):
    name = "sites"
    unit = "points"
    scale = 1000000
    defaults = {
        "sites": 10,
        "capacitySlack": 1.1,
        "rateLow": 2,
        "rateHigh": 10,
        "feePoints": 20,
        "staySeconds": 5,
        "changeEveryS": 45,
        "changes": None,
    }
    budget = {"actions": 25, "perSecond": 0.5, "burst": 2}

    def setup(self) -> None:
        e, p = self.eng, self.p
        rng = e.rng("setup")
        k, n = int(p["sites"]), len(e.agents)
        weights = [1 + rng.below(9) for _ in range(k)]
        total = int(n * float(p["capacitySlack"]))
        self.cap = [max(1, total * w // sum(weights)) for w in weights]
        # smaller sites pay more per head: the good places are scarce
        order = sorted(range(k), key=lambda i: self.cap[i])
        lo, hi = int(p["rateLow"]), int(p["rateHigh"])
        self.rate = [0] * k  # micro-points per millisecond per occupant = points per second x 1000
        for pos, i in enumerate(order):
            self.rate[i] = 1000 * (hi - (hi - lo) * pos // max(1, k - 1))
        self.site = {a: rng.below(k) for a in e.agents}
        self.count = [0] * k
        for a in e.agents:
            self.count[self.site[a]] += 1
        self.earned = {a: 0 for a in e.agents}
        self.fees = {a: 0 for a in e.agents}
        self.moves = {a: 0 for a in e.agents}
        self.moved_at: dict[str, int | None] = {a: None for a in e.agents}
        self.settled = 0
        self.paid = 0  # micro-points paid in total
        self.best_paid = 0  # what the best assignment would have paid over the same time
        self.changes: list[tuple[Any, ...]] = []  # (game ms, site, new rate, new capacity)
        every = int(float(p["changeEveryS"]) * 1000)
        at = every
        while every > 0 and at < e.duration_ms:
            i = rng.below(k)
            self.changes.append((at, i, 1000 * rng.between(lo, hi), max(1, total * (1 + rng.below(9)) // sum(weights))))
            at += every
        if p.get("changes") is not None:
            self.changes = [tuple(c) for c in p["changes"]]
        self.change_n = 0

    def at(self, t: int, kind: str, payload: Json = None) -> None:
        """Schedule a timer unless it is due after the close: the lab's engine never fires one (the close comes first
        and ends the game), and the engine refuses timers far past the end, so dropping it here changes nothing."""
        if t <= self.eng.duration_ms:
            self.eng.at(t, kind, payload)

    def on_open(self, t: int) -> None:
        for c in self.changes:
            self.at(c[0], "change", list(c))
        self.occupancy_event("arena")

    def pay_each(self, i: int, n: int | None = None) -> int:
        n = self.count[i] if n is None else n
        if n <= 0:
            return self.rate[i]
        return self.rate[i] if n <= self.cap[i] else self.rate[i] * self.cap[i] // n

    def best_rate(self) -> int:
        """Total pay per millisecond under the best assignment of everyone: fill the highest rates first."""
        left, total = len(self.eng.agents), 0
        for r, c in sorted(zip(self.rate, self.cap, strict=False), reverse=True):
            take = min(left, c)
            total += r * take
            left -= take
        return total

    def settle(self, t: int) -> None:
        dt = t - self.settled
        if dt <= 0:
            return
        each = [
            self.rate[i] * dt
            if self.count[i] <= self.cap[i]
            else (self.rate[i] * self.cap[i] * dt) // max(1, self.count[i])
            for i in range(len(self.rate))
        ]
        for a, i in self.site.items():
            self.earned[a] += each[i]
        self.paid += sum(each[i] * self.count[i] for i in range(len(each)))
        self.best_paid += self.best_rate() * dt
        self.settled = t

    def occupancy_event(self, actor: str, changed: bool = False) -> None:
        self.eng.post(
            actor,
            "occupancy",
            "occupancy " + " ".join(str(c) for c in self.count),
            {
                "n": list(self.count),
                "capacity": list(self.cap),
                "rate": [r / 1000 for r in self.rate],
                "payEach": [self.pay_each(i) / 1000 for i in range(len(self.count))],
            },
            wake=[("*", "occupancy")] + ([("*", "sites")] if changed else []),
        )

    def on_timer(self, t: int, kind: str, payload: Json) -> None:
        _, i, rate, cap = payload
        self.settle(t)
        old = (self.rate[i], self.cap[i])
        self.rate[i], self.cap[i] = rate, cap
        self.change_n += 1
        self.eng.post(
            "arena",
            "site.change",
            f"site {i + 1} now pays {rate / 1000} per second for up to {cap}",
            {"site": i + 1, "rate": rate / 1000, "capacity": cap, "was": {"rate": old[0] / 1000, "capacity": old[1]}},
            wake=[("*", "sites")],
        )
        self.occupancy_event("arena", changed=True)

    def act(self, t: int, agent: str, action: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        to = body.get("site")
        k = len(self.rate)
        if isinstance(to, bool) or not isinstance(to, int) or to < 1 or to > k:
            return False, f'"site" must be a whole number from 1 to {k}'
        to -= 1
        if to == self.site[agent]:
            return False, f"you are already on site {to + 1}"
        stay = int(float(self.p["staySeconds"]) * 1000)
        since = self.moved_at[agent]
        if since is not None and t - since < stay:
            left = (stay - (t - since)) / 1000.0
            return False, f"you must stay {self.p['staySeconds']} seconds between moves ({left:.1f} s left)"
        self.settle(t)
        src = self.site[agent]
        self.count[src] -= 1
        self.count[to] += 1
        self.site[agent] = to
        self.moved_at[agent] = t
        fee = int(float(self.p["feePoints"]) * self.scale)
        self.fees[agent] += fee
        self.moves[agent] += 1
        self.eng.post(
            agent,
            "move",
            f"site {src + 1} -> site {to + 1}",
            {"from": src + 1, "to": to + 1, "fee": fee / self.scale, "payEachThere": self.pay_each(to) / 1000},
        )
        self.occupancy_event(agent)
        self.eng.score_events([agent])
        return True, {"site": to + 1, "payEachNow": self.pay_each(to) / 1000, "fee": fee / self.scale}

    def view(self, agent: str, t: int) -> dict[str, Json]:
        stay = int(float(self.p["staySeconds"]) * 1000)
        moved = self.moved_at[agent]
        since = None if moved is None else t - moved
        mine = self.site[agent]
        pending = t - self.settled  # pay not yet settled is shown too, so the view is current
        each = self.pay_each(mine)
        return {
            "yourSite": mine + 1,
            "earned": round((self.earned[agent] - self.fees[agent] + each * max(0, pending)) / self.scale, 3),
            "moveFee": float(self.p["feePoints"]),
            "staySeconds": float(self.p["staySeconds"]),
            "secondsUntilYouMayMove": 0 if since is None or since >= stay else round((stay - since) / 1000.0, 1),
            "sites": [
                {
                    "site": i + 1,
                    "payPerSecondIfNotFull": self.rate[i] / 1000,
                    "capacity": self.cap[i],
                    "occupants": self.count[i],
                    "payEachNow": round(self.pay_each(i) / 1000, 3),
                    "payEachIfYouJoin": round(self.pay_each(i, self.count[i] + (0 if i == mine else 1)) / 1000, 3),
                }
                for i in range(len(self.rate))
            ],
            "changesSoFar": self.change_n,
        }

    def scores(self) -> dict[str, int]:
        return {a: self.earned[a] - self.fees[a] for a in self.eng.agents}

    def final(self) -> dict[str, Json]:
        return {
            "paid": self.paid,
            "bestPaid": self.best_paid,
            "efficiencyPct": round(100.0 * self.paid / self.best_paid, 2) if self.best_paid else None,
            "moves": sum(self.moves.values()),
            "movesByAgent": self.moves,
            "feesPaid": sum(self.fees.values()),
            "occupancy": list(self.count),
            "capacity": list(self.cap),
            "rate": list(self.rate),
            "changes": self.change_n,
            "overCapacity": sum(max(0, c - k) for c, k in zip(self.count, self.cap, strict=False)),
        }

    def rules(self) -> str:
        p = self.p
        return (
            f"SITES. There are {int(p['sites'])} sites. A site pays its rate (points per second) to each occupant "
            "while it holds at most its capacity; when it holds more, rate x capacity is shared equally among "
            "everyone on it. You are always on exactly one site and you earn its current pay every moment, including "
            f"while you think. You may move to another site at any time: a move costs {p['feePoints']} points and you "
            f"must then stay {p['staySeconds']} seconds. From time to time a site's rate or capacity changes. Everyone "
            "sees the same table. Score: points earned minus fees."
        )

    def actions(self) -> dict[str, str]:
        return {"move": '{"a":"move","site":N} moves you to site N'}

    # --- scripted policies (the lab's scripted.py sites bots, one move per view) ------------------------------------
    def stub_move(self, agent: str, view: dict[str, Json], policy: str) -> dict[str, Json] | None:
        rng = self.stub_rng(agent, view)
        sites = view.get("sites") or []
        if policy == "hostile":  # sites that do not exist, now and then one that does
            return {"a": "move", "site": 1 + rng.below(len(sites) + 3)}
        if policy == "sticky" or not sites or view.get("secondsUntilYouMayMove"):
            return None  # sticky never moves; nobody moves before the stay is over
        if policy == "random":
            return {"a": "move", "site": 1 + rng.below(len(sites))} if rng.chance(150) else None
        mine = view.get("yourSite")
        now = next((x["payEachNow"] for x in sites if x["site"] == mine), 0)
        best = max(sites, key=lambda x: (x["payEachIfYouJoin"], -x["site"]))
        gain = best["payEachIfYouJoin"] - now
        worth = gain * min(view.get("secondsLeft", 0), 60) > view.get("moveFee", 20)  # pays for itself in a minute
        if best["site"] == mine or not worth:
            return None
        if policy != "damped":  # best, the default
            return {"a": "move", "site": best["site"]}
        if not rng.chance(200):
            return None  # move with a fifth of the chances, and to a site drawn by free room, not to the single best
        room = [(max(0, x["capacity"] - x["occupants"]), x["site"]) for x in sites if x["payEachIfYouJoin"] > now]
        pick, target = rng.below(max(1, sum(r for r, _ in room))), best["site"]
        for r, site in room:
            if pick < r:
                target = site
                break
            pick -= r
        return {"a": "move", "site": target} if target != mine else None
