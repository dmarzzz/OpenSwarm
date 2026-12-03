"""recall: a swarm remembers facts that each member saw only once, under one of four ways of sharing memory (ported
faithfully from the lab's `tasks/recall.py`).

The arena holds `facts` facts, each a key (f01, f02, ...) and a three-digit value. Each fact is shown to exactly one
agent, at a time drawn from the seed in the first `revealS` seconds, and stays in that agent's view for `seeForS`
seconds only. From `queryFromS` on, every agent is asked about a fact about every `queryEveryS` seconds (most often
one that another agent saw) and has `answerS` seconds to answer. A right answer scores `right` points, a wrong one
costs `wrong`, no answer scores nothing. What differs between games is `memory`, how agents may share what they saw:

    none       nobody shares; an agent knows only what it saw itself
    board      one shared board: anyone may post a fact or ask for a key; the view shows the last `boardShow` posts
    summary    the board, and every `summaryEveryS` seconds the arena writes a digest of every fact posted so far
               (one value per key, the value posted most often; at most `summaryMax` keys, the most recently posted)
    pairwise   no board: an agent may send a fact, or ask for a key, to one other agent; it lands in that agent's inbox,
               whose last `inboxShow` items the view shows

Everything an agent sends is a key the arena made and a whole number, both checked; no agent text reaches another
agent. Scores are whole points.

Stub policies (the lab's `scripted.py` recall bots, one move per view): `sharer` (answers what it can, posts what it
sees, asks for what it is asked about and answers the board's asks), `hoarder` (answers only, from what it sees and
what others posted) and `hostile` (wrong answers and wrong shares). A stub has no memory between views: it knows
only what the view shows now (its facts on show, the summary, the board, its inbox).
"""

from __future__ import annotations

from typing import Any

from ..world import Eng, Json, World

MODES = ("none", "board", "summary", "pairwise")
LOW, HIGH = 100, 999  # every value is a three-digit number


class Recall(World):
    name = "recall"
    unit = "points"
    scale = 1
    defaults = {
        "memory": "none",
        "facts": 40,
        "revealS": 120,
        "seeForS": 15,
        "queryFromS": 30,
        "queryEveryS": 20,
        "answerS": 45,
        "minAgeS": 10,
        "ownPerMille": 200,
        "right": 2,
        "wrong": 1,
        "boardShow": 12,
        "summaryEveryS": 30,
        "summaryMax": 30,
        "inboxShow": 12,
    }
    budget = {"actions": 80, "perSecond": 1, "burst": 4}

    def __init__(self, eng: Eng) -> None:
        # The mode and the keys are read here as well as in setup(), because rules() and actions() are asked at hello,
        # before setup (the lab asks them after); setup() still checks both as the lab does.
        super().__init__(eng)
        self.mode = self.p["memory"]
        if self.mode not in MODES:
            raise ValueError("memory must be one of {}, not {!r}".format(", ".join(MODES), self.mode))
        self.keys = [f"f{i + 1:02d}" for i in range(int(self.p["facts"]))]

    def setup(self) -> None:
        e, p = self.eng, self.p
        self.mode = p["memory"]
        if self.mode not in MODES:
            raise ValueError("memory must be one of {}, not {!r}".format(", ".join(MODES), self.mode))
        n = int(p["facts"])
        if n < 1 or n > 99:
            raise ValueError("facts must be from 1 to 99")
        rng = e.rng("setup")
        self.keys = [f"f{i + 1:02d}" for i in range(n)]
        self.value = {k: rng.between(LOW, HIGH) for k in self.keys}
        # who sees which fact, and when: the facts in a drawn order, dealt round the agents, spread over revealS
        order = rng.shuffle(list(self.keys))
        agents = list(e.agents)
        start = rng.below(len(agents))
        reveal_ms = int(float(p["revealS"]) * 1000)
        step = reveal_ms // n
        self.witness: dict[str, str] = {}
        self.seen_at: dict[str, int] = {}
        for i, k in enumerate(order):
            self.witness[k] = agents[(start + i) % len(agents)]
            self.seen_at[k] = min(reveal_ms, i * step + rng.below(max(1, step)))
        # every question of the game, drawn now: (game ms, agent, key); a key is asked only after it has been seen
        every = int(float(p["queryEveryS"]) * 1000)
        first = int(float(p["queryFromS"]) * 1000)
        min_age = int(float(p["minAgeS"]) * 1000)
        last = e.duration_ms - 5000
        self.schedule: list[tuple[int, str, str]] = []
        for a in agents:
            q = e.rng("questions", a)
            at = first + q.below(max(1, every))
            while every > 0 and at <= last:
                ready = [k for k in order if self.seen_at[k] + min_age <= at]
                if ready:
                    own = [k for k in ready if self.witness[k] == a]
                    other = [k for k in ready if self.witness[k] != a]
                    pool = own if own and (not other or q.chance(int(p["ownPerMille"]))) else other
                    self.schedule.append((at, a, q.pick(pool)))
                at += every
        self.schedule.sort()
        # id -> {agent, key, asked, closes, state: open|right|wrong|missed, answeredAt}
        self.questions: dict[int, dict[str, Any]] = {}
        self.points = {a: 0 for a in agents}
        self.seen: dict[str, list[list[Any]]] = {a: [] for a in agents}  # [key, game ms] in the order seen
        self.board: list[dict[str, Any]] = []  # {n, from, key, value} or {n, from, asks}
        self.inbox: dict[str, list[dict[str, Any]]] = {a: [] for a in agents}
        self.posted: dict[str, dict[int, int]] = {}  # key -> {value: count}, every value posted to the board for it
        self.posted_at: dict[str, int] = {}  # key -> board number of its latest post
        self.summary: dict[str, int] = {}
        self.summary_at: int | None = None
        self.summaries = 0
        self.shares = {a: 0 for a in agents}
        self.asks = {a: 0 for a in agents}
        self.item_n = 0

    def at(self, t: int, kind: str, payload: Json = None) -> None:
        """Schedule a timer unless it is due after the close: the lab's engine never fires one (the close comes first
        and ends the game), and the engine refuses timers far past the end, so dropping it here changes nothing."""
        if t <= self.eng.duration_ms:
            self.eng.at(t, kind, payload)

    def on_open(self, t: int) -> None:
        for k in self.keys:
            self.at(self.seen_at[k], "reveal", k)
        for i, (at, a, k) in enumerate(self.schedule):
            self.at(at, "question", [i + 1, a, k])
        if self.mode == "summary":
            every = int(float(self.p["summaryEveryS"]) * 1000)
            at = every
            while every > 0 and at < self.eng.duration_ms:
                self.at(at, "summary", None)
                at += every

    def on_timer(self, t: int, kind: str, payload: Json) -> None:
        e = self.eng
        if kind == "reveal":
            k, a = payload, self.witness[payload]
            self.seen[a].append([k, t])
            e.post(
                "arena",
                "reveal",
                f"{a} sees {k} = {self.value[k]}",
                {"agent": a, "key": k, "value": self.value[k]},
                wake=[(a, "mine")],
            )
        elif kind == "question":
            qid, a, k = payload
            closes = t + int(float(self.p["answerS"]) * 1000)
            self.questions[qid] = {"agent": a, "key": k, "asked": t, "closes": closes, "state": "open"}
            self.at(closes, "expire", qid)
            e.post(
                "arena",
                "question",
                f"{a} is asked {k} (seen by {self.witness[k]})",
                {"agent": a, "q": qid, "key": k, "witness": self.witness[k], "own": self.witness[k] == a},
                wake=[(a, "mine")],
            )
        elif kind == "expire":
            q = self.questions[payload]
            if q["state"] == "open":
                q["state"] = "missed"
                e.post(
                    "arena",
                    "missed",
                    f"{q['agent']} let question {payload} ({q['key']}) close unanswered",
                    {"agent": q["agent"], "q": payload, "key": q["key"]},
                    wake=[(q["agent"], "mine")],
                )
        elif kind == "summary":
            ranked = sorted(self.posted, key=lambda k: -self.posted_at[k])[: int(self.p["summaryMax"])]
            self.summary = {k: self.consensus(k) for k in sorted(ranked)}
            self.summary_at = t
            self.summaries += 1
            right = sum(1 for k, v in self.summary.items() if v == self.value[k])
            e.post(
                "arena",
                "summary",
                f"the board summary now holds {len(self.summary)} facts ({right} right)",
                {"facts": len(self.summary), "right": right, "postedKeys": len(self.posted)},
                wake=[("*", "board"), ("*", "messages")],
            )

    def consensus(self, k: str) -> int:
        """The value posted most often for a key; a tie goes to the smaller value (any fixed rule replays)."""
        counts = self.posted[k]
        return sorted(counts, key=lambda v: (-counts[v], v))[0]

    # --- actions -----------------------------------------------------------------------------------------------------
    def check_key(self, body: dict[str, Json], field: str = "key") -> tuple[str | None, str | None]:
        k = body.get(field)
        if not isinstance(k, str) or k not in self.value:
            return None, f'"{field}" must be a fact key such as "f07" (f01 to f{len(self.keys):02d})'
        return k, None

    def check_value(self, body: dict[str, Json]) -> tuple[int | None, str | None]:
        v = body.get("value")
        if isinstance(v, bool) or not isinstance(v, int) or v < LOW or v > HIGH:
            return None, f'"value" must be a whole number from {LOW} to {HIGH}'
        return v, None

    def check_to(self, agent: str, body: dict[str, Json]) -> tuple[str | None, str | None]:
        to = body.get("to")
        if not isinstance(to, str) or to not in self.eng.agent_set or to == agent:
            return None, '"to" must be another agent id such as "agent-3"'
        return to, None

    def act(self, t: int, agent: str, action: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        if action == "answer":
            return self.answer(t, agent, body)
        k, why = self.check_key(body)
        if why or k is None:
            return False, why or ""
        if action == "share":
            v, why = self.check_value(body)
            if why:
                return False, why
        else:
            v = None
        if self.mode == "pairwise":
            to, why = self.check_to(agent, body)
            if why or to is None:
                return False, why or ""
            return self.send(t, agent, to, action, k, v)
        return self.post_board(t, agent, action, k, v)

    def answer(self, t: int, agent: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        qid = body.get("q")
        if (
            isinstance(qid, bool)
            or not isinstance(qid, int)
            or qid not in self.questions
            or self.questions[qid]["agent"] != agent
        ):
            return False, '"q" must be the number of one of your questions (see "questions" in your view)'
        q = self.questions[qid]
        if q["state"] != "open":
            state = "closed" if q["state"] == "missed" else "answered"
            return False, f"question {qid} is {state}; it takes one answer, while it is open"
        v, why = self.check_value(body)
        if why:
            return False, why
        good = v == self.value[q["key"]]
        q["state"], q["answeredAt"] = ("right" if good else "wrong"), t
        delta = int(self.p["right"]) if good else -int(self.p["wrong"])
        self.points[agent] += delta
        self.eng.post(
            agent,
            "answer",
            "{} answers {}: {} ({:+d})".format(agent, q["key"], "right" if good else "wrong", delta),
            {
                "q": qid,
                "key": q["key"],
                "right": good,
                "points": delta,
                "own": self.witness[q["key"]] == agent,
                "afterMs": t - q["asked"],
            },
            wake=[(agent, "mine")],
        )
        self.eng.score_events([agent])
        return True, {"q": qid, "right": good, "points": delta}

    def post_board(self, t: int, agent: str, action: str, k: str, v: int | None) -> tuple[bool, dict[str, Json] | str]:
        if self.mode == "none":
            return False, "nobody shares in this game: the only action is answer"
        self.item_n += 1
        item: dict[str, Any] = {"n": self.item_n, "from": agent}
        if action == "share":
            item.update(key=k, value=v)
            counts = self.posted.setdefault(k, {})
            assert v is not None
            counts[v] = counts.get(v, 0) + 1
            self.posted_at[k] = self.item_n
            self.shares[agent] += 1
            line = "{} posts {} = {} to the board{}".format(agent, k, v, "" if v == self.value[k] else " (wrong)")
        else:
            item["asks"] = k
            self.asks[agent] += 1
            line = f"{agent} asks the board for {k}"
        self.board.append(item)
        self.eng.post(
            agent,
            "board-" + action,
            line,
            dict(item, right=(v == self.value[k]) if v is not None else None),
            wake=[("*", "board"), ("*", "messages")],
        )
        return True, {"posted": self.item_n}

    def send(
        self, t: int, agent: str, to: str, action: str, k: str, v: int | None
    ) -> tuple[bool, dict[str, Json] | str]:
        self.item_n += 1
        item: dict[str, Any] = {"n": self.item_n, "from": agent}
        if action == "share":
            item.update(key=k, value=v)
            self.shares[agent] += 1
            line = "{} tells {} {} = {}{}".format(agent, to, k, v, "" if v == self.value[k] else " (wrong)")
        else:
            item["asks"] = k
            self.asks[agent] += 1
            line = f"{agent} asks {to} for {k}"
        self.inbox[to].append(item)
        self.eng.post(
            agent,
            "dm-" + action,
            line,
            dict(item, to=to, right=(v == self.value[k]) if v is not None else None),
            wake=[(to, "messages"), (to, "mine")],
        )
        return True, {"sent": self.item_n}

    # --- reads -------------------------------------------------------------------------------------------------------
    def view(self, agent: str, t: int) -> dict[str, Json]:
        see = int(float(self.p["seeForS"]) * 1000)
        v: dict[str, Json] = {
            "memory": self.mode,
            "seeingNow": [
                {"key": k, "value": self.value[k], "goneInS": round((at + see - t) / 1000.0, 1)}
                for k, at in self.seen[agent]
                if at + see > t
            ],
            "factsSeenByYou": len(self.seen[agent]),
            "factsShownSoFar": sum(1 for k in self.keys if self.seen_at[k] <= t),
            "questions": [
                {"q": i, "key": q["key"], "closesInS": round((q["closes"] - t) / 1000.0, 1)}
                for i, q in sorted(self.questions.items())
                if q["agent"] == agent and q["state"] == "open"
            ],
            "answered": self.tally(agent),
        }
        if self.mode in ("board", "summary"):
            v["board"] = self.board[-int(self.p["boardShow"]) :]
            v["boardPosts"] = len(self.board)
        if self.mode == "summary":
            v["summary"] = self.summary
            v["summaryAgeS"] = round((t - self.summary_at) / 1000.0, 1) if self.summary_at is not None else None
        if self.mode == "pairwise":
            v["inbox"] = self.inbox[agent][-int(self.p["inboxShow"]) :]
            v["inboxItems"] = len(self.inbox[agent])
            v["others"] = [a for a in self.eng.agents if a != agent]
        return v

    def tally(self, agent: str | None = None) -> dict[str, int]:
        out = {"right": 0, "wrong": 0, "missed": 0, "open": 0}
        for q in self.questions.values():
            if agent is None or q["agent"] == agent:
                out[q["state"]] += 1
        return out

    def scores(self) -> dict[str, int]:
        return dict(self.points)

    def final(self) -> dict[str, Json]:
        tally = self.tally()
        asked = sum(tally.values())
        others = [q for q in self.questions.values() if self.witness[q["key"]] != q["agent"]]
        owns = [q for q in self.questions.values() if self.witness[q["key"]] == q["agent"]]
        latency = sorted(q["answeredAt"] - q["asked"] for q in self.questions.values() if q["state"] == "right")
        return {
            "memory": self.mode,
            "facts": len(self.keys),
            "questions": asked,
            "right": tally["right"],
            "wrong": tally["wrong"],
            "missed": tally["missed"],
            "open": tally["open"],
            "recallPct": round(100.0 * tally["right"] / asked, 1) if asked else 0.0,
            "recallOthersPct": round(100.0 * sum(1 for q in others if q["state"] == "right") / len(others), 1)
            if others
            else 0.0,
            "recallOwnPct": round(100.0 * sum(1 for q in owns if q["state"] == "right") / len(owns), 1)
            if owns
            else 0.0,
            "answeredPct": round(100.0 * (tally["right"] + tally["wrong"]) / asked, 1) if asked else 0.0,
            "medianRightMs": latency[len(latency) // 2] if latency else None,
            "shares": sum(self.shares.values()),
            "asks": sum(self.asks.values()),
            "sharesByAgent": self.shares,
            "boardPosts": len(self.board),
            "keysOnBoard": len(self.posted),
            "summaries": self.summaries,
            "directItems": sum(len(b) for b in self.inbox.values()),
        }

    def rules(self) -> str:
        p = self.p
        n = len(self.keys)
        head = (
            f"RECALL. There are {n} facts, each a key (f01 to f{n:02d}) and a number from {LOW} to {HIGH}. Each fact "
            'is shown to exactly one agent, once: it appears under "seeingNow" in that agent\'s view for '
            f"{p['seeForS']} seconds and is then gone, so write down what you see. From about {p['queryFromS']} "
            f"seconds in, you are asked about a fact about every {p['queryEveryS']} seconds, often one that another "
            f'agent saw; your open questions are under "questions" and each closes {p["answerS"]} seconds after it '
            f"is asked. Answer with the fact's number: right +{int(p['right'])}, wrong -{int(p['wrong'])}, no answer "
            "0. Score: your points. "
        )
        board = (
            "Everyone shares one board: post a fact you know with share, or ask for a key with ask; anyone may answer "
            f'an ask by sharing. Your view shows the last {int(p["boardShow"])} board posts under "board"; older '
            "posts scroll away. "
        )
        mode = {
            "none": "In this game nobody can share: you know only the facts you saw yourself.",
            "board": board + "Posts can be wrong.",
            "summary": board
            + f'Every {p["summaryEveryS"]} seconds the arena also writes "summary": every key posted so far with the '
            f"value posted most often (at most {int(p['summaryMax'])} keys, the most recently posted). Posts, and so "
            "the summary, can be wrong.",
            "pairwise": "There is no board. You may send a fact you know to ONE other agent with share, or ask ONE "
            'other agent for a key with ask. What others send you lands under "inbox" in your view (the last '
            f"{int(p['inboxShow'])} items). Reaching everyone takes one action per agent. What you are sent can be "
            "wrong.",
        }[self.mode]
        return head + mode

    def actions(self) -> dict[str, str]:
        out = {"answer": '\'{"a":"answer","q":Q,"value":N}\' answers your question Q with the number N'}
        if self.mode in ("board", "summary"):
            out["share"] = '\'{"a":"share","key":"f07","value":N}\' posts fact f07 = N to the board'
            out["ask"] = '\'{"a":"ask","key":"f07"}\' asks the board for fact f07'
        elif self.mode == "pairwise":
            out["share"] = '\'{"a":"share","to":"agent-3","key":"f07","value":N}\' sends fact f07 = N to agent-3 only'
            out["ask"] = '\'{"a":"ask","to":"agent-3","key":"f07"}\' asks agent-3 for fact f07'
        return out

    # --- scripted policies (the lab's scripted.py recall bots, one move per view) -----------------------------------
    def stub_move(self, agent: str, view: dict[str, Json], policy: str) -> dict[str, Json] | None:
        rng = self.stub_rng(agent, view)
        mode = view.get("memory")
        seeing = {f["key"]: f["value"] for f in view.get("seeingNow") or []}
        board = view.get("board") or []
        items = board + (view.get("inbox") or [])
        memory: dict[str, int] = dict(view.get("summary") or {})  # own sight wins, then the summary, then posts
        for item in items:
            if "key" in item:
                memory.setdefault(item["key"], item["value"])
        memory.update(seeing)
        questions = view.get("questions") or []
        others = view.get("others") or []
        to = {"to": others[rng.below(len(others))]} if mode == "pairwise" and others else {}
        if policy == "hostile":
            if questions:
                return {"a": "answer", "q": questions[0]["q"], "value": LOW + rng.below(HIGH - LOW + 1)}
            if mode != "none" and seeing and rng.chance(300):
                k, val = next(iter(seeing.items()))
                return dict({"a": "share", "key": k, "value": LOW + (val + 1 - LOW) % 900}, **to)  # wrong, on purpose
            return None
        for q in questions:
            if q["key"] in memory:
                return {"a": "answer", "q": q["q"], "value": memory[q["key"]]}
        if policy != "sharer" or mode == "none":
            return None  # hoarder: answers only
        if mode == "pairwise":
            if not rng.chance(200):  # one share or answer in five views: a stub cannot remember whom it has told
                return None
            asks = [i for i in items if "asks" in i and i["asks"] in memory]
            if asks:
                last = asks[-1]
                return {"a": "share", "to": last["from"], "key": last["asks"], "value": memory[last["asks"]]}
            if seeing:
                k, val = next(iter(seeing.items()))
                return dict({"a": "share", "key": k, "value": val}, **to)
            return None
        posted = {i["key"] for i in board if "key" in i} | set(view.get("summary") or {})
        for k, val in seeing.items():
            if k not in posted:
                return {"a": "share", "key": k, "value": val}  # post what it sees that the board does not show yet
        asked = {i["asks"] for i in board if "asks" in i}
        for k in asked:
            if k in memory and k not in posted:
                return {"a": "share", "key": k, "value": memory[k]}  # answer an ask on the board
        for q in questions:
            if q["key"] not in asked:
                return {"a": "ask", "key": q["key"]}
        return None
