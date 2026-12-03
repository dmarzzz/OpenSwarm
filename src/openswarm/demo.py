"""No-spend concurrent HTTP rehearsal. All agents are trusted built-in scripts."""

from __future__ import annotations

import asyncio
import math
import platform
import time
from pathlib import Path

from aiohttp import ClientResponseError

from . import __version__
from .client import WorldClient
from .edge import Edge, Identity
from .journal import Journal
from .mcp import MCPWorld
from .sequencer import Sequencer, validate_config


def percentile(values: list[float], q: float):
    if not values:
        return None
    ordered = sorted(values)
    return round(ordered[max(0, math.ceil(q * len(ordered)) - 1)], 3)


async def run_demo(root: Path, *, agents: int = 3, seconds: float = 2, seed="openswarm"):
    if not 2 <= agents <= 1000:
        raise ValueError("market rehearsal requires between 2 and 1000 agents")
    config = validate_config({
        "task": "market", "seed": seed,
        "agents": [f"local/agent-{i + 1}" for i in range(agents)],
        "durationS": seconds, "standingsEveryS": 10,
        "budget": {"actions": 1000, "perSecond": 10, "burst": 5},
    })
    journal = Journal(root, config, {
        "schema": "openswarm.run.v1", "version": __version__, "runtime": "rehearsal",
        "isolation": "none", "reason": "trusted built-in scripted agents; no model or guest code",
        "modelCalls": 0, "python": platform.python_version(), "platform": platform.platform(),
        "identity": "ephemeral loopback-only rehearsal tokens",
    })
    seq = Sequencer(config, journal)
    identity = Identity({}, rehearsal_agents=config["agents"])
    edge = Edge(seq, identity)
    MCPWorld(seq, identity).mount(edge)
    latencies: list[float] = []
    counters = {"accepted": 0, "refused": 0}
    started = time.perf_counter()
    cpu_started = time.process_time()

    async def tick():
        while seq.engine.state == "open":
            await seq.tick()
            await asyncio.sleep(0.025)

    async def bot(token):
        async with WorldClient(edge.url, rehearsal_token=token) as client:
            while True:
                view = await client.view()
                if view["state"] == "closed":
                    return
                units = view.get("yourValues", view.get("yourCosts", []))
                if units:
                    before = time.perf_counter()
                    try:
                        result = await client.act({"a": "order", "price": units[0]})
                    except ClientResponseError as exc:
                        if exc.status == 409 and seq.engine.state == "closed":
                            return
                        raise
                    latencies.append((time.perf_counter() - before) * 1000)
                    counters["accepted" if result["ok"] else "refused"] += 1
                # Pace the scripted decision loop independently per agent. It is
                # intentionally not a model or a benchmark of model behavior.
                await asyncio.sleep(0.2)

    try:
        await edge.start()
        await seq.open()
        async with asyncio.TaskGroup() as group:
            group.create_task(tick())
            for token in identity.tokens:
                group.create_task(bot(token))
        await seq.finish("rehearsal completed")
        wall = time.perf_counter() - started
        metrics = {
            "schema": "openswarm.rehearsal.v1", "runtime": "rehearsal", "agents": agents,
            "wallSeconds": round(wall, 4), "cpuSeconds": round(time.process_time() - cpu_started, 4),
            "actionLatencyMs": {"p50": percentile(latencies, .5), "p95": percentile(latencies, .95)},
            "actionsPerSecond": round(len(latencies) / wall, 2), **counters,
            "modelCalls": 0, "sandboxVerified": False,
        }
        journal.write_once("metrics.json", metrics)
    finally:
        if hasattr(edge, "runner"):
            await edge.stop()
        journal.close()
    from .replay import check
    result = check(root)
    return {"ok": result["ok"], "runDir": str(root.resolve()), "replay": {
        key: result.get(key) for key in ("ok", "inputs", "events", "eventMismatches", "finalMismatch", "error")
    }, "metrics": metrics, "scores": result.get("scores")}
