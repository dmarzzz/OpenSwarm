"""A local driver for tests only: just enough of the engine to play a world in-process, with no Rust binary.

    eng = FakeEngine(Commons, {"agents": 4, "seed": 1, "durationS": 60})
    eng.open()
    eng.act(1000, "agent-1", {"a": "contribute", "amount": 10})
    eng.advance(15000)
    eng.scores(), eng.events, eng.view("agent-1", 16000)

    FakeEngine(Market, {"agents": 8, "seed": 7}).play("greedy")      # a scripted game on the stub moves

    with Program("market") as prog:                                     # the same, over a real world program
        FakeEngine(prog, {"agents": 8, "seed": 7}).play("greedy")

Every call goes through `openswarm.host.Host`, the same code the world program runs, so effects are recorded and
validated by the SDK. The Rust host adds independent protocol validation. What is NOT here: budgets, rates, channels
and `say`, waits, the input log, replay.
Times are game milliseconds (the game opens at 0).
"""

from __future__ import annotations

import heapq
import json
import subprocess
import sys
from collections.abc import Mapping, Sequence
from typing import IO, Any, Protocol

from .host import Host, load_world
from .world import API_VERSION, World, expand

ENGINE_KEYS = ("you", "world", "state", "cursor", "secondsLeft", "score", "rank", "of", "team", "stubMove")


class WorldCallError(Exception):
    """The world answered `ok: false`."""


class Handler(Protocol):
    def handle(self, req: Any) -> dict[str, Any]: ...


class Program:
    """A world program as a subprocess (`python -IB -m openswarm.host ...`), spoken to over its stdio, one request
    line and one answer line at a time. `target` is a built-in name (run as `--world NAME`, the guest's form) or the
    whole host argv (`["--bundle", DIR, "--entry", "m:C"]`). `transcript` keeps every (request, answer line) pair."""

    def __init__(self, target: str | Sequence[str], python: str = sys.executable) -> None:
        argv = ["--world", target] if isinstance(target, str) else list(target)
        self.proc = subprocess.Popen(
            [python, "-IB", "-m", "openswarm.host", *argv],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        self.transcript: list[tuple[str, str]] = []

    def _pipes(self) -> tuple[IO[str], IO[str]]:
        assert self.proc.stdin is not None and self.proc.stdout is not None
        return self.proc.stdin, self.proc.stdout

    def send_line(self, line: str) -> str:
        """Write one raw line, read one answer line."""
        stdin, stdout = self._pipes()
        stdin.write(line + "\n")
        stdin.flush()
        answer = stdout.readline()
        if not answer:
            raise WorldCallError(f"the world program exited (code {self.proc.poll()})")
        self.transcript.append((line, answer))
        return answer

    def handle(self, req: Any) -> dict[str, Any]:
        return json.loads(self.send_line(json.dumps(req, separators=(",", ":"))))

    def close(self) -> int:
        stdin, stdout = self._pipes()
        stdin.close()
        code = self.proc.wait(timeout=10)
        stdout.close()
        return code

    def __enter__(self) -> Program:
        return self

    def __exit__(self, *exc: object) -> None:
        if self.proc.poll() is None:
            self.close()


def ranks(scores: Mapping[str, int]) -> dict[str, int]:
    """{id: rank}, 1 is best; equal scores share a rank."""
    first: dict[int, int] = {}
    for i, v in enumerate(sorted(scores.values(), reverse=True)):
        first.setdefault(v, i + 1)
    return {a: first[v] for a, v in scores.items()}


class FakeEngine:
    def __init__(self, world: type[World] | str | Program, config: Mapping[str, Any], *, policies: Any = None) -> None:
        self.config = expand(config)
        self.host: Handler = (
            world if isinstance(world, Program) else Host(load_world(world) if isinstance(world, str) else world)
        )
        self.call_id = 0
        self.meta: dict[str, Any] = self.call("hello", api=API_VERSION, config=self.config)
        self.agents: list[str] = list(self.config["agents"])
        self.duration_ms = int(float(self.config.get("durationS", 600)) * 1000)
        self.policies = policies
        self.state = "waiting"
        self.now = 0
        self.seq = 0
        self.events: list[dict[str, Any]] = []
        self.refused: list[dict[str, Any]] = []
        self.timers: list[tuple[int, int, str, Any]] = []
        self.timer_n = 0
        self.last_scores: dict[str, tuple[int, int]] = {}
        self.last_diff: Any = None
        """The diff the last accepted action answered (the config needs a `state` object and the world `diff()`)."""
        self.call("setup", t=0)

    @property
    def world(self) -> World:
        """The world object itself, for tests that read its state (in-process only, not over a Program)."""
        if not isinstance(self.host, Host) or self.host.world is None:
            raise WorldCallError("the world runs in another process")
        return self.host.world

    # --- the protocol ------------------------------------------------------------------------------------------------
    def call(self, op: str, **args: Any) -> Any:
        self.call_id += 1
        ans = self.host.handle(dict(args, id=self.call_id, op=op))
        if not ans["ok"]:
            raise WorldCallError("{}: {}".format(op, ans["error"]))
        for fx in ans["effects"]:
            self._apply(fx)
        return ans["result"]

    def _apply(self, fx: dict[str, Any]) -> None:
        ((op, a),) = fx.items()
        if op == "emit":
            self._event(a["actor"], a["kind"], a["data"])
        elif op == "post":
            data = {"type": a["type"], "move": a["summary"]}
            data.update(a["data"])
            self._event(a["actor"], "task.post", data)
        elif op == "at":
            self._at(a["t"], a["kind"], a["payload"])
        elif op == "scoreEvents":
            self.score_events(a["who"])
        elif op == "frame":
            self._event(a["actor"], "task.frame", a["frame"])
        else:
            raise WorldCallError(f"unknown effect {op!r}")

    def _event(self, actor: str, kind: str, data: Any) -> None:
        self.events.append(
            {"n": len(self.events) + 1, "seq": self.seq, "t": self.now, "actor": actor, "kind": kind, "data": data}
        )

    def _at(self, t: int, kind: str, payload: Any) -> None:
        self.timer_n += 1
        heapq.heappush(self.timers, (int(t), self.timer_n, kind, payload))

    def score_events(self, who: list[str] | None = None) -> None:
        s = self.scores()
        rk = ranks(s)
        scale = self.meta["scale"]
        for a in who if who is not None else self.agents:
            if who is not None or self.last_scores.get(a) != (s[a], rk[a]):
                self.last_scores[a] = (s[a], rk[a])
                self._event(a, "score", {"value": s[a] / scale, "rank": rk[a], "units": s[a]})

    # --- inputs ------------------------------------------------------------------------------------------------------
    def open(self, t: int = 0) -> None:
        if self.state != "waiting":
            raise WorldCallError("the game is not waiting")
        self.seq += 1
        self.state = "open"
        self._at(self.duration_ms, "_close", None)
        self._event("arena", "task.post", {"type": "open", "move": "the game is open"})
        self.now = t
        self.call("open", t=t)

    def advance(self, t: int) -> None:
        """Fire every timer due at or before game time t, in due order, each at exactly its time."""
        while self.state == "open" and self.timers and self.timers[0][0] <= t:
            due, _, kind, payload = heapq.heappop(self.timers)
            self.now = max(self.now, due)
            if kind == "_close":
                self.close(due, "time")
            else:
                self.call("timer", t=due, kind=kind, payload=payload)
        if self.state == "open":
            self.now = max(self.now, t)

    def act(self, t: int, agent: str, body: Mapping[str, Any]) -> dict[str, Any]:
        """One action, as the engine checks it (minus budgets and rates). The agent's reply."""
        self.advance(t)
        why = None
        if self.state != "open":
            why = "the game is not open"
        elif agent not in self.agents:
            why = "unknown agent"
        elif not isinstance(body, Mapping) or len(body) > 8:
            why = "an action is a JSON object of at most 8 keys"
        elif not isinstance(body.get("a"), str) or body["a"] not in self.meta["actions"]:
            why = "unknown action {!r}".format(str(body.get("a"))[:24])
        if why is not None:
            self.refused.append({"t": t, "agent": agent, "body": dict(body), "reason": why})
            return {"ok": False, "error": why}
        self.seq += 1
        action = body["a"]
        r = self.call("act", t=self.now, agent=agent, action=action, body=dict(body))
        self.last_diff = r.get("diff")
        if not r["accepted"]:
            self.refused.append({"t": t, "agent": agent, "body": dict(body), "reason": r["out"]})
            self._event(agent, "task.refused", {"action": action, "why": r["out"]})
            return {"ok": False, "error": r["out"]}
        return dict(r["out"] or {}, ok=True)

    def close(self, t: int, why: str = "closed") -> None:
        if self.state != "open":
            return
        self.seq += 1
        self.now = max(self.now, t)
        self.call("settle", t=self.now)
        self.call("close", t=self.now)
        self.state = "closed"
        self.score_events()
        self._event("arena", "task.post", {"type": "closed", "move": "the game is closed", "why": why})

    # --- reads -------------------------------------------------------------------------------------------------------
    def scores(self) -> dict[str, int]:
        return self.call("scores")

    def world_state(self, max_bytes: int = 256 * 1024) -> Any:
        """The `state` op's answer: None, `{"state": ...}` or `{"skipped": ..., "bytes": n}`."""
        return self.call("state", max=max_bytes)

    def final(self) -> dict[str, Any]:
        s = self.scores()
        return {
            "world": self.meta["name"],
            "state": self.state,
            "scores": s,
            "ranks": ranks(s),
            "world_final": self.call("final"),
        }

    def policy(self, agent: str) -> str:
        p = self.policies
        if isinstance(p, str):
            return p
        if isinstance(p, Mapping):
            return str(p.get(agent, "greedy"))
        return "greedy"

    def view(self, agent: str, t: int | None = None) -> dict[str, Any]:
        """The engine's part of the view merged with the world's (the world never overwrites an engine key)."""
        t = self.now if t is None else t
        s = self.scores()
        rk = ranks(s)
        v: dict[str, Any] = {"you": agent, "world": self.meta["name"], "state": self.state, "cursor": len(self.events)}
        if self.state == "waiting":
            return v
        v.update(
            secondsLeft=round(max(0, self.duration_ms - t) / 1000, 1),
            score=s[agent] / self.meta["scale"],
            rank=rk[agent],
            of=len(self.agents),
        )
        own = self.call("view", t=t, agent=agent)
        v.update({k: x for k, x in own.items() if k not in ENGINE_KEYS})
        if self.state == "open" and self.meta["stub"]:
            v["stubMove"] = self.call("stub", t=t, agent=agent, view=v, policy=self.policy(agent))
        return v

    # --- a whole scripted game ---------------------------------------------------------------------------------------
    def play(self, policies: Any = None, step_ms: int = 500, max_steps: int = 100000) -> dict[str, Any]:
        """Open, then every `step_ms` of game time each agent in turn plays its stub move; close at the duration.
        `policies` is one policy for everyone or {agent: policy}. Returns `final()`."""
        if policies is not None:
            self.policies = policies
        if self.state == "waiting":
            self.open(0)
        t, steps = 0, 0
        while self.state == "open" and steps < max_steps:
            steps += 1
            t += step_ms
            self.advance(t)
            for agent in self.agents:
                if self.state != "open":
                    break
                move = self.view(agent, t).get("stubMove")
                if isinstance(move, dict):
                    self.act(t, agent, move)
        self.close(t, "the scripted game ended")
        return self.final()
