"""echo: the smallest world. `ping {"x": int}` scores one point and is echoed back.

It mirrors the engine's native Rust EchoWorld, so the same game can be played through the world program and natively
and the two compared (benchmarks, protocol tests). Keep the two identical: one `task.ping` event per accepted ping,
woken on (agent, "mine"), no timers. The state record is the native one's too: `{"counts", "ticks"}`, a ping's diff
setting the pinger's count (this world has no timers, so `ticks` stays 0).
"""

from __future__ import annotations

from ..world import Json, World

X_MAX = 2**53 - 1  # an integer every JSON reader carries exactly


class Echo(World):
    name = "echo"
    unit = "pings"
    scale = 1
    defaults = {}
    budget = {"actions": 1000000, "perSecond": 1000, "burst": 1000}

    def setup(self) -> None:
        self.pings = {a: 0 for a in self.eng.agents}
        self.last: dict[str, int] = {}
        self.pinged: str | None = None

    def act(self, t: int, agent: str, action: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        if action != "ping":
            return False, 'the only action is "ping"'
        x = body.get("x")
        if isinstance(x, bool) or not isinstance(x, int) or abs(x) > X_MAX:
            return False, '"x" must be a whole number'
        self.pings[agent] += 1
        self.last[agent] = x
        self.pinged = agent
        self.eng.emit(agent, "task.ping", {"x": x, "pings": self.pings[agent]}, wake=[(agent, "mine")])
        return True, {"x": x, "pings": self.pings[agent]}

    def view(self, agent: str, t: int) -> dict[str, Json]:
        return {"pings": self.pings[agent], "lastX": self.last.get(agent)}

    def state(self) -> dict[str, Json]:
        return {"counts": dict(self.pings), "ticks": 0}

    def diff(self) -> dict[str, Json] | None:
        agent, self.pinged = self.pinged, None
        return {"counts": {agent: self.pings[agent]}, "ticks": 0} if agent else None

    def scores(self) -> dict[str, int]:
        return dict(self.pings)

    def final(self) -> dict[str, Json]:
        return {"pings": sum(self.pings.values())}

    def rules(self) -> str:
        return 'ECHO. Send {"a":"ping","x":N} with any whole number N; it is echoed back. Score: one point per ping.'

    def actions(self) -> dict[str, str]:
        return {"ping": '{"a":"ping","x":N} echoes N back and scores one point'}

    def stub_move(self, agent: str, view: dict[str, Json], policy: str) -> dict[str, Json] | None:
        return {"a": "ping", "x": int(view.get("cursor") or 0)}
