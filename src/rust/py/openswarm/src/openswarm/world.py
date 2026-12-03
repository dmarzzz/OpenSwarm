"""What a world is: a class with the lab's `Task` methods, and the engine handle it talks to (`self.eng`).

A world is pure game logic: no clock, no file, no socket. The engine hands it every accepted action and every due
timer with the game time in milliseconds; the world changes its state and asks the engine for **effects** (events,
timers, score events, frames) through `self.eng`, which records them. The world host (`openswarm.host`) returns the
recorded effects with the answer and the engine applies them in order (SPEC §4.3). Because time and order are inputs,
feeding the same inputs to a fresh world gives the same effects and scores.

`self.eng` offers:

    eng.agents, eng.teams, eng.team_of, eng.seed, eng.duration_ms, eng.config (agents, teams, params, seed, ...)
    eng.now                          the game time of the call, in milliseconds
    eng.rng(*name)                   a named deterministic random stream of the game's seed (det.Rng)
    eng.at(game_ms, kind, payload)   schedule a timer; on_timer(t, kind, payload) is called at exactly that time
    eng.post(actor, type, summary, data=None, wake=())   a task.post event (the feed's shape)
    eng.emit(actor, kind, data, wake=())                 any event whose kind starts with "task."
    eng.score_events(who=None)       a `score` event for the named agents (or every agent whose score changed)
    eng.frame(frame, actor='arena')  a picture of the game's state (grid, table, text or image below)

`wake` lists (agent id, '*' or a team id, topic) pairs; topics are the engine's (`TOPICS`).

A world may also keep a **state record** (`state()`, optionally `diff()`): the board, the job list, whatever a person
would want to see at any move. When the run records world state, the world server writes it to `world/state.jsonl`
(src/docs/reference/run-record.md): a snapshot after the open, every `state_every` accepted actions and at the close,
and a diff after every other accepted action when the world provides `diff()`. A diff is a JSON merge patch (RFC
7396, `merge_patch` below) from the state before the action to the state after it, so key the state by stable names
(rows by index, cells by "x,y") rather than by position in a list.
"""

from __future__ import annotations

import json
from collections.abc import Iterable, Mapping, Sequence
from typing import Any, ClassVar

from .det import Rng
from .params import builtin_schema, validate_schema_params

API_VERSION = 1

TOPICS = ("open", "closed", "messages", "mine", "board", "market", "sites", "occupancy", "team")
MAX_EFFECTS = 1000
MAX_DATA = 8 * 1024
MAX_FRAME = 32 * 1024
"""The engine's frame limit (compact JSON); it checks frames itself and drops what is over, as the lab does."""
MAX_PAYLOAD = 4 * 1024
MAX_VIEW = 64 * 1024
MAX_FINAL = 64 * 1024
MAX_STUB = 2 * 1024
RESERVED_KINDS = ("task.frame", "task.failed", "task.refused")
MAX_STATE = 256 * 1024
"""The largest state snapshot the protocol carries (compact JSON); the spec's `world.state_max_bytes` may lower it."""
MAX_DIFF = 64 * 1024
"""The largest diff an action's answer carries (compact JSON); a larger one is skipped and said so."""

Json = Any
"""A value JSON can carry: dict, list, str, int, float, bool or None."""
Wake = Sequence[str]
"""A (who, topic) pair: who is an agent id, '*' or a team id."""
Effect = dict[str, Any]


class WorldError(Exception):
    """A world asked for something the engine would refuse (a bad effect, an effect from a read-only call)."""


def size(value: Json) -> int:
    """The bytes of `value` as canonical JSON (what the engine measures)."""
    return len(json.dumps(value, separators=(",", ":"), sort_keys=True, allow_nan=False).encode())


def merge_patch(target: Json, patch: Json) -> Json:
    """`target` with the JSON merge patch `patch` applied (RFC 7396): an object patch sets each key, recursively, and
    removes a key whose value is None; any other patch replaces the target. Returns a new value."""
    if not isinstance(patch, dict):
        return patch
    out = dict(target) if isinstance(target, dict) else {}
    for k, v in patch.items():
        if v is None:
            out.pop(k, None)
        else:
            out[k] = merge_patch(out.get(k), v)
    return out


def state_digest(state: Json) -> str:
    """`sha256:<hex>` of the state as canonical JSON (sorted keys, no spaces), the digest `world/state.jsonl` carries
    and the replay check compares."""
    import hashlib

    text = json.dumps(state, separators=(",", ":"), sort_keys=True, allow_nan=False)
    return "sha256:" + hashlib.sha256(text.encode()).hexdigest()


def expand(config: Mapping[str, Any]) -> dict[str, Any]:
    """A config with its short forms written out: `"agents": 8` means agent-1 .. agent-8, `"teams": "2x4"` means 2
    teams of 4 in agent order, `"teams": "all"` one team of every agent (as the lab's engine does)."""
    c = dict(config)
    agents = c.get("agents")
    if isinstance(agents, int) and not isinstance(agents, bool):
        c["agents"] = [f"agent-{i}" for i in range(1, agents + 1)]
    c["agents"] = [str(a) for a in c.get("agents") or []]
    teams = c.get("teams")
    if teams == "all":
        c["teams"] = {"team-1": list(c["agents"])}
    elif isinstance(teams, str):
        k, n = (int(x) for x in teams.lower().split("x"))
        if k * n != len(c["agents"]):
            raise ValueError(f"teams {teams} do not cover {len(c['agents'])} agents")
        c["teams"] = {f"team-{t + 1}": c["agents"][t * n : (t + 1) * n] for t in range(k)}
    elif teams is None:
        c["teams"] = {}
    return c


class Eng:
    """What a world sees of the engine. Effects are recorded in `fx`, not applied; the host returns them."""

    def __init__(self, config: Mapping[str, Any], world_name: str) -> None:
        self.config: dict[str, Any] = expand(config)
        self.world_name = world_name
        self.agents: list[str] = list(self.config["agents"])
        self.agent_set = set(self.agents)
        self.teams: dict[str, list[str]] = {str(k): [str(a) for a in v] for k, v in self.config["teams"].items()}
        self.team_of: dict[str, str] = {a: t for t, m in self.teams.items() for a in m}
        self.seed: Json = self.config.get("seed", 0)
        self.duration_ms = int(float(self.config.get("durationS", 600)) * 1000)
        self.now = 0
        self.fx: list[Effect] = []
        self.read_only = False

    # --- what a world calls ------------------------------------------------------------------------------------------
    def rng(self, *name: object) -> Rng:
        """A named deterministic stream: `Rng(seed, world name, *name)`, as the lab's engine draws it."""
        return Rng(self.seed, self.world_name, *name)

    def at(self, game_ms: int, kind: str, payload: Json = None) -> None:
        game_ms = int(game_ms)
        kind = str(kind)
        if kind.startswith("_") or not kind:
            raise WorldError(f"a timer kind is a plain name that does not start with _: {kind[:40]!r}")
        if not 0 <= game_ms <= self.duration_ms + 60_000:
            raise WorldError("a timer is due between 0 and duration_ms + 60000")
        if size(payload) > MAX_PAYLOAD:
            raise WorldError(f"a timer payload is at most {MAX_PAYLOAD} bytes")
        self._effect({"at": {"t": game_ms, "kind": kind, "payload": payload}})

    def emit(self, actor: str, kind: str, data: Mapping[str, Json], wake: Iterable[Wake] = ()) -> None:
        kind = str(kind)
        if not kind.startswith("task.") or kind in RESERVED_KINDS:
            raise WorldError(
                'an event kind starts with "task." and is not {}: {!r}'.format("/".join(RESERVED_KINDS), kind[:40])
            )
        self._effect({"emit": {"actor": str(actor), "kind": kind, "data": self._data(data), "wake": self._wake(wake)}})

    def post(
        self, actor: str, type_: str, summary: str, data: Mapping[str, Json] | None = None, wake: Iterable[Wake] = ()
    ) -> None:
        """A `task.post` event: the engine writes `{type, move: summary, **data}` as its data."""
        self._effect(
            {
                "post": {
                    "actor": str(actor),
                    "type": str(type_),
                    "summary": str(summary),
                    "data": self._data(data or {}),
                    "wake": self._wake(wake),
                }
            }
        )

    def score_events(self, who: Iterable[str] | None = None) -> None:
        names = None if who is None else [str(a) for a in who]
        if names is not None and not all(a in self.agent_set for a in names):
            raise WorldError("score_events names agents of the game only")
        self._effect({"scoreEvents": {"who": names}})

    def frame(self, frame: Mapping[str, Json], actor: str = "arena") -> None:
        self._effect({"frame": {"actor": str(actor), "frame": dict(frame)}})

    # --- the host's side ---------------------------------------------------------------------------------------------
    def take(self) -> list[Effect]:
        """The effects recorded since the last take, oldest first."""
        fx, self.fx = self.fx, []
        return fx

    def _effect(self, item: Effect) -> None:
        if self.read_only:
            raise WorldError("hello, view, scores, final and stub may not schedule, emit or score")
        if len(self.fx) >= MAX_EFFECTS:
            raise WorldError(f"at most {MAX_EFFECTS} effects in one call")
        self.fx.append(item)

    def _data(self, data: Mapping[str, Json]) -> dict[str, Json]:
        d = dict(data)
        if size(d) > MAX_DATA:
            raise WorldError(f"event data is at most {MAX_DATA} bytes")
        return d

    def _wake(self, wake: Iterable[Wake]) -> list[list[str]]:
        out: list[list[str]] = []
        for w in wake:
            who, topic = (str(x) for x in w)
            if who != "*" and who not in self.agent_set and who not in self.teams:
                raise WorldError(f"a wake names an agent, '*' or a team: {who[:40]!r}")
            if topic not in TOPICS:
                raise WorldError("a wake topic is one of {}: {!r}".format(", ".join(TOPICS), topic[:40]))
            out.append([who, topic])
        if len(out) > 64:
            raise WorldError("at most 64 wakes on one event")
        return out


class World:
    """A world: subclass it, set `name`, implement the methods. `openswarm.worlds.commons` is the worked example."""

    name: ClassVar[str] = "world"
    unit: ClassVar[str] = "points"
    """What one score unit is called."""
    scale: ClassVar[int] = 1
    """Stored score units per displayed unit (scores are whole numbers; display = score / scale)."""
    defaults: ClassVar[dict[str, Json]] = {}
    """World parameters and their defaults; the spec's `world.params` overrides any of them."""
    parameter_schema: ClassVar[dict[str, Any] | None] = None
    """A verified api-2 bundle manifest, bound by the guest loader before construction."""
    budget: ClassVar[dict[str, float]] = {"actions": 30, "perSecond": 0.5, "burst": 3}
    """The default per-agent action budget; the spec's `world.budget` overrides it."""
    channels: ClassVar[dict[str, Json]] = {}
    """The default channels (`topology`, `public`, `messageBudget`, `maxChars`); the spec's `world.channels` overrides
    any of them. Empty: the engine's default (topology `none`, no messages)."""

    def __init__(self, eng: Eng) -> None:
        self.eng = eng
        requested = eng.config.get("params", {})
        schema = type(self).parameter_schema
        if schema is None and type(self).__module__.startswith("openswarm.worlds."):
            key = "lab-echo" if type(self).__name__ == "LabEcho" else self.name
            schema = builtin_schema(key)
        self.effective_params = (
            validate_schema_params(schema, requested, len(eng.agents)) if schema is not None else None
        )
        if schema is not None:
            for key, value in self.defaults.items():
                declared = schema["params"].get(key)
                if declared is None or declared["default"] != value:
                    raise ValueError(f"world.params.{key}: implementation default differs from typed manifest")
        # Do not copy display defaults into runtime overrides: optional friction settings
        # distinguish an absent key from an explicitly supplied default.
        self.p: dict[str, Json] = dict(self.defaults)
        self.p.update(requested or {})

    # --- the engine calls these --------------------------------------------------------------------------------------
    def setup(self) -> None:
        """Build the initial state and the whole schedule from self.eng.rng(). Called once, before the game opens."""

    def on_open(self, t: int) -> None:
        """The game has opened at game time t (always 0). Schedule timers with self.eng.at(t, kind, payload)."""

    def act(self, t: int, agent: str, action: str, body: dict[str, Json]) -> tuple[bool, dict[str, Json] | str]:
        """One action from one agent, already inside its budget and rate: (True, result dict) or (False, reason).
        `body` includes the action selector `"a"`, as on the Rust host. A refused action costs the agent nothing."""
        return False, "this world takes no actions"

    def on_timer(self, t: int, kind: str, payload: Json) -> None:
        """A timer scheduled with self.eng.at() is due."""

    def view(self, agent: str, t: int) -> dict[str, Json]:
        """What this agent may see now: a small JSON object. Never another agent's private state. No side effects."""
        return {}

    def scores(self) -> dict[str, int]:
        """{agent: whole number of score units} at this moment."""
        return {a: 0 for a in self.eng.agents}

    def settle(self, t: int) -> None:
        """Bring time-dependent scores up to game time t (called before scores are read)."""

    def close(self, t: int) -> None:
        """The game is closing at t: last settlement."""

    def final(self) -> dict[str, Json]:
        """World-specific figures for the report and the analyst (efficiency, counts), from state only."""
        return {}

    def rules(self) -> str:
        """The rules as the agent reads them: one paragraph."""
        return ""

    def actions(self) -> dict[str, str]:
        """{action name: one-line description with its fields}, shown to the agent."""
        return {}

    def state(self) -> dict[str, Json] | None:
        """The whole state of the game as this world wants it kept and shown (a board, a job list): a JSON object, or
        None when the world keeps no state record. Reads only, and changes nothing: the replay asks again at the same
        moves and compares digests (`state_digest`). Not an agent's view: it is for the record and the viewer."""
        return None

    def diff(self) -> dict[str, Json] | None:
        """The change the action just accepted made: a JSON merge patch (`merge_patch`) that turns the state before the
        action into the state after it; None or {} when nothing changed. Asked once after every accepted action while
        the run records state. Reads only. A world whose timers change its state either folds those changes into the
        next diff or leaves `diff` out, and then only snapshots are kept."""
        return None

    def stub_move(self, agent: str, view: dict[str, Json], policy: str) -> dict[str, Json] | None:
        """The action body a scripted agent with `policy` plays from `view` (the engine's whole view), or None to wait.
        Reads only: draw randomness from `self.stub_rng(agent, view)`, never from the world's own streams."""
        return None

    # --- helpers -----------------------------------------------------------------------------------------------------
    def channels_on(self) -> bool:
        """Whether agents may message: the world's default channels laid under the config's."""
        c = dict(self.channels)
        c.update(self.eng.config.get("channels") or {})
        return c.get("topology", "none") != "none" or bool(c.get("public"))

    def stub_rng(self, agent: str, view: Mapping[str, Json]) -> Rng:
        """The stub move's own stream: `Rng(seed, "stub", agent, cursor)` (SPEC §4.3)."""
        return Rng(self.eng.seed, "stub", agent, view.get("cursor", 0))


# ---- frames ----------------------------------------------------------------------------------------------------------


def rle(cells: Iterable[int]) -> list[int]:
    """[count, index, count, index, ...] for a list of palette indexes."""
    out: list[int] = []
    for c in cells:
        c = int(c)
        if out and out[-1] == c:
            out[-2] += 1
        else:
            out += [1, c]
    return out


def grid(
    id: str, w: int, h: int, palette: Sequence[str], cells: Iterable[int], title: str | None = None
) -> dict[str, Json]:
    cells = list(cells)
    if len(cells) != w * h:
        raise ValueError(f"a grid of {w}x{h} needs {w * h} cells, got {len(cells)}")
    return {
        "variant": "grid",
        "id": str(id),
        "title": title,
        "w": int(w),
        "h": int(h),
        "palette": list(palette),
        "rle": rle(cells),
    }


def table(id: str, columns: Sequence[str], rows: Iterable[Sequence[Json]], title: str | None = None) -> dict[str, Json]:
    return {
        "variant": "table",
        "id": str(id),
        "title": title,
        "columns": [str(c) for c in columns],
        "rows": [list(r) for r in rows],
    }


def text(id: str, body: str, title: str | None = None) -> dict[str, Json]:
    return {"variant": "text", "id": str(id), "title": title, "text": str(body)}


def image(
    id: str, sha256: str, type: str = "image/png", w: int | None = None, h: int | None = None, title: str | None = None
) -> dict[str, Json]:
    return {"variant": "image", "id": str(id), "title": title, "sha256": str(sha256), "type": type, "w": w, "h": h}
