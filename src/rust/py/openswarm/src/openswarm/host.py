"""The world host: runs one world as a world program speaking SPEC §4.3 on stdin/stdout.

    python3.12 -IB -m openswarm.host --world market              a built-in world (openswarm.worlds.BUILTIN)
    python3.12 -IB -m openswarm.host --bundle DIR --entry M:C    a custom world from a verified bundle directory
    python -m openswarm.host market                              legacy: the built-in, positional
    python -m openswarm.host path/to/file.py:MyWorld             legacy, development only: a World subclass in a file

The first two are what the world guest execs (`src/rust/guest/swarm-init/src/world.rs`, `src/docs/RUST_WORLD_GUESTS.md`
§3a/§3e): `--bundle DIR` is the guest's verified copy of the registered drive (`/run/bundle`), `DIR/bundle.json` the
canonical document, and `--entry` must equal the document's `manifest.entry` byte for byte (`openswarm.bundle`). The
legacy positional forms stay for the record crate's `dev` resolution and the parity tests. Any other argv exits 2 with
one line on stderr and nothing on stdout.

One request per line in, one answer per line out, flushed each time. Nothing else is ever written to stdout: the
world's own prints go to stderr, and so do logs. An exception in world code answers `{"ok": false, "error": ...}` with
a short message (no traceback) and the host keeps serving; the engine decides what a failed call means.

The SDK's identity in a world image (`sdk_sha256`, §3f): the wheel `openswarm-<version>-py3-none-any.whl` built from
`py/openswarm` with the locked `hatchling==1.28.0` backend and `SOURCE_DATE_EPOCH=315532800` (every zip entry is
dated 1980-01-01 00:00; the version is the static `project.version`, never read from git or a clock), hashed as one
file: `sdk_sha256 = sha256(wheel bytes)`. The image build writes that hex to `/etc/openswarm/sdk.sha256`
(root-owned); the guest reads it back into `Fact::World.sdk_sha256` and the recipe pins it. Two builds of the same
commit give the same bytes; a different epoch gives a different wheel, so the build script must set it.
"""

from __future__ import annotations

import importlib.util
import json
import os
import sys
from collections.abc import Callable
from pathlib import Path
from typing import IO, Any

from . import bundle as _bundle
from .world import (
    API_VERSION,
    MAX_DIFF,
    MAX_FINAL,
    MAX_STATE,
    MAX_STUB,
    MAX_VIEW,
    Eng,
    Json,
    World,
    WorldError,
    size,
)
from .worlds import BUILTIN

MAX_LINE = 1024 * 1024
READ_ONLY = ("hello", "view", "scores", "final", "stub", "state")
ANSWER_ROOM = 128
"""Bytes of an answer line around its result: a state of MAX_STATE minus this still fits the engine's 256 KiB line."""


def load_world(target: str) -> type[World]:
    """A built-in name (`market`) or `path/to/file.py:ClassName`."""
    if target in BUILTIN:
        return BUILTIN[target]
    path, sep, cls_name = target.rpartition(":")
    if not sep or not path.endswith(".py") or not cls_name:
        raise ValueError(
            "a world is a built-in name ({}) or path/to/file.py:ClassName".format(", ".join(sorted(BUILTIN)))
        )
    path = os.path.abspath(path)
    spec = importlib.util.spec_from_file_location(f"openswarm_user_world_{abs(hash(path))}", path)
    if spec is None or spec.loader is None:
        raise ValueError(f"cannot load {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    cls = getattr(module, cls_name, None)
    if not (isinstance(cls, type) and issubclass(cls, World)):
        raise ValueError(f"{cls_name} is not a World subclass in {path}")
    sidecar = Path(path).with_name("manifest.json")
    if sidecar.exists():
        with sidecar.open("rb") as stream:
            manifest = _bundle.strict_loads(stream.read((64 << 10) + 1), max_bytes=64 << 10)
        _bundle.validate_manifest(manifest)
        if manifest.get("api") != 2 or manifest.get("entry") != f"{Path(path).stem}:{cls_name}":
            raise ValueError("world manifest must be api 2 and name the selected entry")
        cls.parameter_schema = manifest
    return cls


def plain(value: Json) -> Json:
    """The value as JSON carries it (tuples become lists); a value JSON cannot carry (NaN, a set) fails the call."""
    return json.loads(json.dumps(value, allow_nan=False))


def _int(req: dict[str, Any], key: str) -> int:
    v = req.get(key, 0)
    if isinstance(v, bool) or not isinstance(v, int):
        raise ValueError(f"{key!r} must be a whole number")
    return v


def _str(req: dict[str, Any], key: str) -> str:
    v = req.get(key)
    if not isinstance(v, str):
        raise ValueError(f"{key!r} must be a string")
    return v


class Host:
    """One world behind the protocol. `handle(request)` returns the answer object; it never raises."""

    def __init__(self, world_cls: type[World]) -> None:
        self.world_cls = world_cls
        self.eng: Eng | None = None
        self.world: World | None = None
        self.diffs = False
        """Whether accepted actions answer the world's diff: the run records state and the world has `diff()`."""
        self.ops: dict[str, Callable[[dict[str, Any]], Json]] = {
            "hello": self._hello,
            "setup": lambda r: self._w().setup(),
            "open": lambda r: self._w().on_open(self._eng().now),
            "act": self._act,
            "timer": lambda r: self._w().on_timer(self._eng().now, _str(r, "kind"), r.get("payload")),
            "view": self._view,
            "scores": self._scores,
            "settle": lambda r: self._w().settle(self._eng().now),
            "close": lambda r: self._w().close(self._eng().now),
            "final": self._final,
            "stub": self._stub,
            "state": self._state,
        }

    def handle(self, req: Json) -> dict[str, Json]:
        rid = req.get("id") if isinstance(req, dict) else None
        if not isinstance(req, dict):
            return {"id": None, "ok": False, "error": "a request is a JSON object"}
        op = req.get("op")
        fn = self.ops.get(op) if isinstance(op, str) else None
        if fn is None:
            return {"id": rid, "ok": False, "error": f"unknown op {str(op)[:40]!r}"}
        eng = self.eng
        try:
            if eng is not None:
                eng.take()
                if "t" in req:
                    eng.now = _int(req, "t")
                eng.read_only = op in READ_ONLY
            result = plain(fn(req))
            effects = plain(self.eng.take()) if self.eng is not None else []
            return {"id": rid, "ok": True, "result": result, "effects": effects}
        except Exception as exc:  # noqa: BLE001  the world's error goes back to the engine, which decides
            if self.eng is not None:
                self.eng.take()
            return {"id": rid, "ok": False, "error": (f"{type(exc).__name__}: {exc}")[:600]}
        finally:
            if self.eng is not None:
                self.eng.read_only = False

    # --- ops ---------------------------------------------------------------------------------------------------------
    def _eng(self) -> Eng:
        if self.eng is None:
            raise WorldError("hello first")
        return self.eng

    def _w(self) -> World:
        if self.world is None:
            raise WorldError("hello first")
        return self.world

    def _hello(self, req: dict[str, Any]) -> Json:
        if self.world is not None:
            raise WorldError("hello was already said")
        if req.get("api") != API_VERSION:
            raise WorldError(f"this host speaks world API {API_VERSION}, not {req.get('api')!r}")
        config = req.get("config")
        if not isinstance(config, dict):
            raise ValueError("'config' must be an object")
        cls = self.world_cls
        eng = Eng(config, cls.name)
        eng.read_only = True
        world = cls(eng)
        self.eng, self.world = eng, world
        self.diffs = isinstance(config.get("state"), dict) and type(world).diff is not World.diff
        try:
            return {
                "name": cls.name,
                "unit": cls.unit,
                "scale": cls.scale,
                "defaults": cls.defaults,
                "budget": cls.budget,
                "channels": cls.channels,
                "params": world.p,
                "rules": str(world.rules()),
                "actions": world.actions(),
                "stub": type(world).stub_move is not World.stub_move,
            }
        except Exception:
            self.eng, self.world = None, None
            raise

    def _agent(self, req: dict[str, Any]) -> str:
        agent = _str(req, "agent")
        if agent not in self._eng().agent_set:
            raise ValueError(f"unknown agent {agent[:40]!r}")
        return agent

    def _act(self, req: dict[str, Any]) -> Json:
        body = req.get("body") or {}
        if not isinstance(body, dict):
            raise ValueError("'body' must be an object")
        ok, out = self._w().act(self._eng().now, self._agent(req), _str(req, "action"), body)
        answer = {"accepted": bool(ok), "out": out}
        if ok and self.diffs:
            answer.update(self._diff())
        return answer

    def _diff(self) -> dict[str, Json]:
        """The accepted action's diff for the state record, read with effects refused like any read."""
        eng = self._eng()
        eng.read_only = True
        try:
            d = self._w().diff()
        except Exception as exc:  # noqa: BLE001  the game never depends on its record: say so and go on
            return {"diffSkipped": f"world error: {type(exc).__name__}"}
        finally:
            eng.read_only = False
        if d is None:
            d = {}
        if not isinstance(d, dict):
            return {"diffSkipped": "not an object"}
        if size(d) > MAX_DIFF:
            return {"diffSkipped": "too-large"}
        return {"diff": d}

    def _state(self, req: dict[str, Any]) -> Json:
        """`{"state": {...}}`, `{"skipped": "too-large", "bytes": n}` past `max` (and past what a line carries), or None
        when the world keeps no state record."""
        limit = req.get("max", MAX_STATE)
        if isinstance(limit, bool) or not isinstance(limit, int) or limit < 0:
            raise ValueError("'max' must be a whole number")
        world = self._w()
        # looked up on the class: a world that keeps its own data in `self.state` (the lab's research
        # worlds do) has no state record rather than a failing call
        method = getattr(type(world), "state", World.state)
        if not callable(method) or method is World.state:
            return None
        s = method(world)
        if s is None:
            return None
        if not isinstance(s, dict):
            raise WorldError("state must answer an object or None")
        n = size(s)
        if n > min(limit, MAX_STATE - ANSWER_ROOM):
            return {"skipped": "too-large", "bytes": n}
        return {"state": s}

    def _view(self, req: dict[str, Any]) -> Json:
        v = self._w().view(self._agent(req), self._eng().now)
        if not isinstance(v, dict) or size(v) > MAX_VIEW:
            raise WorldError(f"view must answer an object of at most {MAX_VIEW} bytes")
        return v

    def _scores(self, req: dict[str, Any]) -> Json:
        s = self._w().scores()
        if not all(isinstance(v, int) and not isinstance(v, bool) for v in s.values()):
            raise WorldError("scores must be {agent: whole number}")
        return s

    def _final(self, req: dict[str, Any]) -> Json:
        f = self._w().final()
        if not isinstance(f, dict) or size(f) > MAX_FINAL:
            raise WorldError(f"final must answer an object of at most {MAX_FINAL} bytes")
        return f

    def _stub(self, req: dict[str, Any]) -> Json:
        view = req.get("view") or {}
        if not isinstance(view, dict):
            raise ValueError("'view' must be an object")
        policy = req.get("policy") or "greedy"
        if not isinstance(policy, str):
            raise ValueError("'policy' must be a string")
        move = self._w().stub_move(self._agent(req), view, policy)
        if move is not None and (not isinstance(move, dict) or size(move) > MAX_STUB):
            raise WorldError(f"stub_move answers an object of at most {MAX_STUB} bytes, or None")
        return move


def _no_constant(name: str) -> Json:
    raise ValueError(f"{name} is not JSON")


def serve(world_cls: type[World], stdin: IO[str], stdout: IO[str]) -> int:
    """Answer requests from `stdin` until it ends. Returns the exit code."""
    host = Host(world_cls)

    def say(obj: dict[str, Json]) -> None:
        stdout.write(json.dumps(obj, separators=(",", ":"), allow_nan=False) + "\n")
        stdout.flush()

    while True:
        line = stdin.readline(MAX_LINE + 1)
        if not line:
            return 0
        if len(line) > MAX_LINE and not line.endswith("\n"):
            while line and not line.endswith("\n"):  # drop the rest of the oversized line
                line = stdin.readline(MAX_LINE + 1)
            say({"id": None, "ok": False, "error": f"a request is at most {MAX_LINE} bytes"})
            continue
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line, parse_constant=_no_constant)
        except ValueError:
            say({"id": None, "ok": False, "error": "not JSON"})
            continue
        say(host.handle(req))


USAGE = (
    "usage: python -m openswarm.host --world NAME | --bundle DIR --entry MODULE:CLASS"
    " | <built-in world | path/to/file.py:ClassName>"
)


def resolve(argv: list[str]) -> type[World]:
    """The world class the argv names (see the module docstring); ValueError for any other argv shape."""
    if len(argv) == 1 and not argv[0].startswith("-"):
        return load_world(argv[0])
    if len(argv) == 2 and argv[0] == "--world":
        name = argv[1]
        if name not in BUILTIN:
            raise ValueError("--world takes a built-in name ({})".format(", ".join(sorted(BUILTIN))))
        return BUILTIN[name]
    if len(argv) == 4 and {argv[0], argv[2]} == {"--bundle", "--entry"} and argv[0] != argv[2]:
        opts = {argv[0]: argv[1], argv[2]: argv[3]}
        return _bundle.load_world(opts["--bundle"], opts["--entry"])
    raise ValueError(USAGE)


def main(argv: list[str] | None = None) -> int:
    argv = sys.argv[1:] if argv is None else argv
    out = sys.stdout
    sys.stdout = sys.stderr  # the world's prints must never reach the protocol stream
    try:
        world_cls = resolve(argv)
    except Exception as exc:  # noqa: BLE001
        print(f"openswarm.host: {type(exc).__name__}: {exc}", file=sys.stderr)
        return 2
    return serve(world_cls, sys.stdin, out)


if __name__ == "__main__":
    sys.exit(main())
