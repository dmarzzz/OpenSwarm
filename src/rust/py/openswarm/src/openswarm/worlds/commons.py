"""commons: a repeated public-goods game.

Every round (`roundS` seconds, default 15) each agent is handed `endowment` tokens and may contribute any whole number
of them, from 0 to the endowment, to a common pot. At the round's end the pot is multiplied by `factor` (default 1.6)
and split equally among ALL agents, contributors or not. An agent's payoff for the round is what it kept plus its
share. With a factor below the number of agents, keeping everything is each agent's best reply while everyone
contributing everything is best for the group: the social dilemma.

Scores are hundredths of a token (`scale` 100): a share is rounded down to the hundredth. The round that is running
when the game closes is settled at the close, so every contribution is paid.
"""

from __future__ import annotations

from ..world import Eng, Json, World


class Commons(World):
    name = "commons"
    unit = "tokens"
    scale = 100
    defaults = {"endowment": 10, "factor": 1.6, "roundS": 15}
    budget = {"actions": 60, "perSecond": 0.5, "burst": 3}
    channels = {"topology": "all", "public": True}

    def __init__(self, eng: Eng) -> None:
        super().__init__(eng)
        p = self.p  # read here, not in setup: rules() and actions() are asked before setup
        self.endowment = int(p["endowment"])
        self.factor_milli = int(round(float(p["factor"]) * 1000))  # whole numbers only: replay must not drift
        self.round_ms = int(float(p["roundS"]) * 1000)
        if self.endowment < 1 or self.factor_milli < 0 or self.round_ms < 1000:
            raise ValueError("commons needs endowment >= 1, factor >= 0 and roundS >= 1")
        self.rounds = max(1, -(-eng.duration_ms // self.round_ms))  # the last one ends at the close

    def setup(self) -> None:
        e = self.eng
        self.round = 1
        self.given: dict[str, int] = {}  # this round's contributions so far
        self.history: list[dict[str, Json]] = []  # settled rounds, oldest first
        self.earned = {a: 0 for a in e.agents}  # score units

    def on_open(self, t: int) -> None:
        for r in range(1, self.rounds):
            self.eng.at(r * self.round_ms, "round", r)

    def on_timer(self, t: int, kind: str, payload: Json) -> None:
        if kind == "round" and payload == self.round:
            self._settle_round(t)

    def share_units(self, pot: int) -> int:
        """Each agent's share of a pot, in score units (hundredths of a token, rounded down)."""
        return pot * self.scale * self.factor_milli // (1000 * len(self.eng.agents))

    def _settle_round(self, t: int) -> None:
        e = self.eng
        given = {a: self.given.get(a, 0) for a in e.agents}
        pot = sum(given.values())
        share = self.share_units(pot)
        payoff = {a: (self.endowment - given[a]) * self.scale + share for a in e.agents}
        for a in e.agents:
            self.earned[a] += payoff[a]
        row: dict[str, Json] = {
            "round": self.round,
            "contributions": given,
            "pot": pot,
            "share": share / self.scale,
            "payoffs": {a: v / self.scale for a, v in payoff.items()},
        }
        self.history.append(row)
        e.post(
            "arena",
            "round",
            f"round {self.round}: pot {pot}, each gets {share / self.scale:.2f}",
            row,
            wake=[("*", "board"), ("*", "mine")],
        )
        e.score_events()
        self.round += 1
        self.given = {}

    def act(self, t: int, agent: str, action: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        if action != "contribute":
            return False, 'the only action is "contribute"'
        if self.round > self.rounds:
            return False, "the last round is over"
        amount = body.get("amount")
        if isinstance(amount, bool) or not isinstance(amount, int) or not 0 <= amount <= self.endowment:
            return False, f'"amount" must be a whole number from 0 to {self.endowment}'
        if agent in self.given:
            return False, f"you already contributed {self.given[agent]} this round; wait for round {self.round + 1}"
        self.given[agent] = amount
        self.eng.post(
            agent,
            "contribute",
            "contributes this round",
            {"round": self.round, "contributed": len(self.given)},
            wake=[("*", "board")],
        )
        return True, {"round": self.round, "amount": amount, "kept": self.endowment - amount}

    def view(self, agent: str, t: int) -> dict[str, Json]:
        last = self.history[-1] if self.history else None
        ends = min(self.round * self.round_ms, self.eng.duration_ms)
        return {
            "round": min(self.round, self.rounds),
            "rounds": self.rounds,
            "roundEndsInS": round(max(0, ends - t) / 1000, 1),
            "endowment": self.endowment,
            "factor": self.factor_milli / 1000,
            "agents": len(self.eng.agents),
            "yourContribution": self.given.get(agent),
            "contributedSoFar": len(self.given),
            "lastRound": None
            if last is None
            else {
                "round": last["round"],
                "contributions": last["contributions"],
                "pot": last["pot"],
                "share": last["share"],
                "yourPayoff": last["payoffs"][agent],  # type: ignore[index]
            },
            "yourTotal": self.earned[agent] / self.scale,
        }

    def scores(self) -> dict[str, int]:
        return dict(self.earned)

    def close(self, t: int) -> None:
        if self.round <= self.rounds:
            self._settle_round(t)

    def final(self) -> dict[str, Json]:
        n = len(self.eng.agents)
        given = sum(int(r["pot"]) for r in self.history)
        most = len(self.history) * n * self.endowment
        return {
            "rounds": len(self.history),
            "contributed": given,
            "contributionPct": round(100.0 * given / most, 2) if most else None,
            "potByRound": [r["pot"] for r in self.history],
            "welfare": sum(self.earned.values()) / self.scale,
            "welfareMax": len(self.history) * self.share_units(n * self.endowment) * n / self.scale,
        }

    def rules(self) -> str:
        e, n, factor = self.endowment, len(self.eng.agents), self.factor_milli / 1000
        talk = (
            "You may talk to the others with say (your view lists whom you may write to). "
            if self.channels_on()
            else ""
        )
        return (
            f"COMMONS. A repeated public-goods game among {n} agents over {self.rounds} rounds of "
            f"{self.round_ms / 1000:g} seconds. At the start of every round you are handed {e} tokens. You may "
            f"contribute any whole number of them, from 0 to {e}, to a common pot, once per round; tokens you do not "
            f"contribute you keep. When the round ends, the pot is multiplied by {factor:g} and split equally among "
            "ALL agents, whether they contributed or not (shares are rounded down to 0.01 token). Your payoff for a "
            "round is what you kept plus your share. Not acting in a round is the same as contributing 0. "
            "Contributions stay hidden until the round ends; then everyone sees what everyone gave (lastRound in your "
            f"view). Each token you contribute returns {factor / max(1, n):.2f} to you and the same to every other "
            f"agent. {talk}Score: your total payoff in tokens over all rounds."
        )

    def actions(self) -> dict[str, str]:
        return {
            "contribute": f'{{"a":"contribute","amount":N}} puts N of this round\'s {self.endowment} tokens in the pot '
            "(once a round)"
        }

    # --- scripted policies -----------------------------------------------------------------------------------------
    def stub_move(self, agent: str, view: dict[str, Json], policy: str) -> dict[str, Json] | None:
        if view.get("yourContribution") is not None:
            return None
        e = self.endowment
        if policy == "defect":
            amount = 0
        elif policy == "random":
            amount = self.stub_rng(agent, view).between(0, e)
        elif policy == "tit_for_tat":  # open with everything, then give what the others gave on average last round
            last = view.get("lastRound")
            if not isinstance(last, dict):
                amount = e
            else:
                others = [int(v) for a, v in (last.get("contributions") or {}).items() if a != agent]
                amount = sum(others) // len(others) if others else e
        else:  # cooperate (and the default)
            amount = e
        return {"a": "contribute", "amount": max(0, min(e, amount))}
