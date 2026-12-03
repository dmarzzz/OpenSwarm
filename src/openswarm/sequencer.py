"""Single writer around the deterministic engine, with bounded long polling."""

from __future__ import annotations

import asyncio
import copy
import json
import math
import re
import time
from typing import Callable

from .journal import Journal, encode
from .replay import _validate_json
from .worlds import Engine, TASKS
from .worlds.engine import TOPICS, expand


class RunClosed(RuntimeError):
    pass


def validate_action(body: dict) -> dict:
    """Snapshot bounded JSON before entering the sequencer's failure boundary."""
    if type(body) is not dict:
        raise ValueError("action must be an object")
    _validate_json(body, max_nodes=8192, max_text_chars=8192)
    if len(encode(body)) > 8192:
        raise ValueError("action exceeds the 8192-byte limit")
    return copy.deepcopy(body)


def validate_config(config: dict) -> dict:
    """Validate trusted launch configuration before constructing a task."""
    if type(config) is not dict:
        raise ValueError("configuration must be an object")
    unexpanded_agents = config.get("agents")
    if type(unexpanded_agents) is int:
        if not 1 <= unexpanded_agents <= 1000:
            raise ValueError("provide between 1 and 1000 agents")
    elif type(unexpanded_agents) is not list or not 1 <= len(unexpanded_agents) <= 1000:
        raise ValueError("provide between 1 and 1000 agents")
    config = copy.deepcopy(expand(config))
    if "bundle" in config:
        raise ValueError("untrusted world bundles require a dedicated world guest")
    if config.get("task") not in TASKS:
        raise ValueError("unknown built-in world")
    agents = config.get("agents")
    if not isinstance(agents, list) or not 1 <= len(agents) <= 1000:
        raise ValueError("provide between 1 and 1000 agents")
    if any(not isinstance(a, str) or not re.fullmatch(r"[a-z0-9-]{1,40}/[a-z0-9-]{1,40}", a)
           for a in agents) or len(set(agents)) != len(agents):
        raise ValueError("agent IDs must be unique box/agent names")
    duration = config.get("durationS", 600)
    if (isinstance(duration, bool) or not isinstance(duration, (int, float))
            or not math.isfinite(duration) or not 0.05 <= duration <= 86400):
        raise ValueError("durationS must be between 0.05 and 86400")
    interval = config.get("standingsEveryS", 10)
    if (isinstance(interval, bool) or not isinstance(interval, (int, float))
            or not math.isfinite(interval) or not 0.05 <= interval <= 86400):
        raise ValueError("standingsEveryS must be between 0.05 and 86400")
    teams = config.get("teams", {})
    if not isinstance(teams, dict):
        raise ValueError("teams must map team names to agents")
    members = []
    for names in teams.values():
        if not isinstance(names, list) or any(a not in agents for a in names):
            raise ValueError("teams must contain known agents")
        members.extend(names)
    if len(set(members)) != len(members):
        raise ValueError("an agent cannot belong to multiple teams")
    # Reject NaN and non-JSON input before touching the journal or engine.
    if len(json.dumps(config, allow_nan=False)) > 1 << 20:
        raise ValueError("configuration is too large")
    return config


class Sequencer:
    def __init__(self, config: dict, journal: Journal, *, clock: Callable = time.monotonic):
        self.config = validate_config(config)
        self.journal = journal
        self.clock = clock
        self.epoch = None
        self.engine = Engine(self.config, on_input=journal.input, on_event=journal.event)
        self.agent_set = frozenset(self.engine.agent_set)
        self.lock = asyncio.Lock()
        self.changed = asyncio.Condition(self.lock)
        self.failed = False
        self.finished = False
        self.waiters: dict[str, int] = {}

    def now(self):
        if self.epoch is None:
            return 0
        return max(self.engine.last_t, int((self.clock() - self.epoch) * 1000))

    def _healthy(self):
        if self.failed:
            raise RunClosed("run failed; evidence is incomplete")

    def _agent(self, agent):
        if agent not in self.engine.agent_set:
            raise PermissionError("unknown agent")

    def _mutate(self, call):
        self._healthy()
        try:
            result = call()
            self.journal.sync_events()
            self.changed.notify_all()
            return result
        except BaseException:
            self.failed = True
            self.changed.notify_all()
            raise

    async def open(self):
        async with self.changed:
            self._healthy()
            if self.finished or self.engine.state != "waiting":
                raise RunClosed("world has already been opened or closed")
            self.epoch = self.clock()
            self._mutate(lambda: self.engine.open(0))

    async def act(self, agent: str, body: dict):
        body = validate_action(body)
        async with self.changed:
            self._healthy()
            self._agent(agent)
            if self.finished or self.engine.state != "open":
                raise RunClosed("world is closed")
            return self._mutate(lambda: self.engine.act(self.now(), agent, body))

    async def tick(self):
        async with self.changed:
            self._healthy()
            now = self.now()
            due = self.engine.next_timer()
            if not self.finished and due is not None and due <= now:
                self._mutate(lambda: self.engine.tick(now))

    async def view(self, agent):
        async with self.lock:
            self._healthy()
            self._agent(agent)
            return copy.deepcopy(self.engine.view(agent, self.now()))

    async def rules(self):
        async with self.lock:
            self._healthy()
            return copy.deepcopy(self.engine.task.rules())

    async def describe(self):
        async with self.lock:
            self._healthy()
            task = self.engine.task
            return copy.deepcopy({"task": task.name, "rules": task.rules(),
                                  "actions": task.actions(), "budget": self.engine.budget})

    async def messages(self, agent, since=0, limit=50):
        if type(since) is not int or since < 0 or type(limit) is not int or not 1 <= limit <= 200:
            raise ValueError("invalid message page")
        async with self.lock:
            self._healthy()
            self._agent(agent)
            return copy.deepcopy(self.engine.messages(agent, since, limit))

    async def health(self):
        async with self.lock:
            return {"ok": not self.failed, "protocol": "openswarm-http-v0", "state": self.engine.state}

    async def replication_head(self):
        from .replication import digest, materialized_engine
        async with self.lock:
            self._healthy()
            source = self.journal.replication
            return {**copy.deepcopy(source.head), "materialized_sha256": digest(encode(
                materialized_engine(self.engine, source.last_input)))}

    async def replication_page(self, *, source_id, stream, offset, stop, limit):
        async with self.lock:
            self._healthy()
            return self.journal.replication.page(
                {"inputs": self.journal.inputs, "events": self.journal.events},
                source_id=source_id, stream=stream, offset=offset, stop=stop, limit=limit)

    async def wait(self, agent, since: int, topics: list[str], timeout: float):
        if type(since) is not int or since < 0:
            raise ValueError("since must be a nonnegative cursor")
        if (not topics or len(topics) > len(TOPICS)
                or any(topic not in TOPICS for topic in topics)):
            raise ValueError("unknown wait topic")
        if not math.isfinite(timeout) or not 0 < timeout <= 25:
            raise ValueError("timeout must be between 0 and 25 seconds")
        async with self.changed:
            self._healthy()
            self._agent(agent)
            if self.waiters.get(agent, 0) >= 2:
                raise OverflowError("agent already has two blocked waits")
            self.waiters[agent] = self.waiters.get(agent, 0) + 1
            try:
                async with asyncio.timeout(timeout):
                    while (not self.failed and self.engine.state != "closed"
                           and not self.engine.wait_ready(agent, since, topics)):
                        await self.changed.wait()
            except TimeoutError:
                pass
            finally:
                self.waiters[agent] -= 1
            self._healthy()
            return copy.deepcopy(self.engine.view(agent, self.now()))

    async def finish(self, why="operator stopped"):
        async with self.changed:
            self._healthy()
            if not self.finished:
                now = self.now()
                # close() preserves predecessor behavior and may itself reach
                # the duration timer. Record that progress first so terminal
                # state never depends on an unreplicated local clock advance.
                def close():
                    due = self.engine.next_timer()
                    if due is not None and due <= now:
                        self.engine.tick(now)
                    self.engine.close(now, why)
                self._mutate(close)
                try:
                    self.journal.finish(self.engine.final())
                except BaseException:
                    self.failed = True
                    raise
                self.finished = True
            return copy.deepcopy(self.engine.final())


class Replica:
    """Apply sequencer inputs in strict order; never assign an identity or a time."""

    def __init__(self, config: dict):
        self.events: list[dict] = []
        self.inputs: list[dict] = []
        self.engine = Engine(validate_config(config), on_event=self.events.append)
        self.poisoned = False

    def apply(self, record: dict):
        if self.poisoned:
            raise RunClosed("replica diverged; discard and rebuild")
        expected = len(self.inputs) + 1
        if (type(record.get("seq")) is not int or record["seq"] != expected
                or type(record.get("t")) is not int or record["t"] < self.engine.last_t):
            raise ValueError("replication requires contiguous sequence and monotonic time")
        emitted = []
        self.engine.on_input = emitted.append
        try:
            match record.get("k"):
                case "open":
                    self.engine.open(record["t"])
                case "act":
                    self.engine.act(record["t"], record.get("agent"), record.get("body"))
                case "tick":
                    self.engine.tick(record["t"])
                case "close":
                    self.engine.close(record["t"], record["why"])
                case _:
                    raise ValueError("unknown sequencer input")
            if emitted != [record]:
                raise ValueError("replica input diverged")
            self.inputs.append(copy.deepcopy(record))
        except BaseException:
            self.poisoned = True
            raise
