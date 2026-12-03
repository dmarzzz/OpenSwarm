"""Unprivileged participant supervisor; root owns guest control and finalization."""
from __future__ import annotations

import asyncio
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import re
import signal
import sys
import traceback

from .adapter_runtime import participant_episode
from .evidence import RunEvidence
from .guest_executor import GuestExecutor
from .journal import encode
from .replay import _decode
from .runner import Policy, run_participant
from .runtime_broker import RUNNER_UID, RuntimeRemote
from .services import WorldRemote

PROTOCOL = "openswarm.runner-worker.v1"
CONTROL_WORKERS = 8


def validate_spec(spec):
    required = {"protocol", "world_socket", "world_uid", "broker_socket", "participants",
                "policy", "model", "evidence_dir", "open_world"}
    if type(spec) is not dict or not required <= set(spec) <= required | {"participant_adapter"} \
            or spec["protocol"] != PROTOCOL \
            or type(spec["open_world"]) is not bool or type(spec["policy"]) is not dict \
            or type(spec["participants"]) is not list or not 1 <= len(spec["participants"]) <= 1000:
        raise ValueError("invalid runner launch record")
    if type(spec["world_uid"]) is not int or spec["world_uid"] <= 0:
        raise ValueError("invalid world service UID")
    for name in ("world_socket", "broker_socket", "evidence_dir"):
        if type(spec[name]) is not str or not Path(spec[name]).is_absolute():
            raise ValueError("runner paths must be explicit absolute paths")
    if set(spec["policy"]) != {"max_episodes", "episode_seconds", "output_bytes"}:
        raise ValueError("runner policy must be fully specified")
    policy = Policy(**spec["policy"])
    agents = set()
    for part in spec["participants"]:
        if type(part) is not dict or set(part) != {"agent", "edge_address", "edge_port"} \
                or type(part["agent"]) is not str \
                or not re.fullmatch(r"[a-z0-9-]{1,40}/[a-z0-9-]{1,40}", part["agent"]) \
                or part["agent"] in agents:
            raise ValueError("invalid or duplicated runner participant")
        agents.add(part["agent"])
        participant_episode(spec.get("participant_adapter", "nanocodex"),
                          part["edge_address"], part["edge_port"], "validate launch",
                          model=spec["model"], timeout_seconds=policy.episode_seconds,
                          output_bytes=policy.output_bytes)
    return policy, frozenset(agents)


async def serve(spec):
    policy, agents = validate_spec(spec)
    if os.geteuid() != RUNNER_UID:
        raise PermissionError("participant worker requires its dedicated runner UID")
    world = WorldRemote(Path(spec["world_socket"]), server_uid=spec["world_uid"], agents=agents)
    if not (await world.health())["ok"]:
        raise RuntimeError("world service is not healthy")
    evidence = RunEvidence(Path(spec["evidence_dir"]))
    executors = {agent: GuestExecutor(RuntimeRemote(Path(spec["broker_socket"]), agent),
                                      evidence.retain_episode) for agent in agents}
    tasks = []
    stopped = asyncio.Event()
    loop = asyncio.get_running_loop()
    for signum in (signal.SIGTERM, signal.SIGINT):
        loop.add_signal_handler(signum, stopped.set)
    stopper = group = None
    try:
        ready = {"kind": "runner-service-ready", "uid": os.geteuid(), "pid": os.getpid(),
                 "protocol": PROTOCOL, "agents": sorted(agents)}
        evidence.event(ready)
        print(encode(ready).decode(), end="", flush=True)
        if spec["open_world"]:
            # The root-supplied flag is necessary but not sufficient: the world
            # independently enforces this UID's administrative capability.
            await world.open()
        for part in spec["participants"]:
            tasks.append(asyncio.create_task(run_participant(
                world, part["agent"], executors[part["agent"]], evidence.event,
                edge_address=part["edge_address"], edge_port=part["edge_port"],
                policy=policy, model=spec["model"],
                participant_adapter=spec.get("participant_adapter", "nanocodex"))))
        group = asyncio.gather(*tasks)
        stopper = asyncio.create_task(stopped.wait())
        done, _ = await asyncio.wait((group, stopper), return_when=asyncio.FIRST_COMPLETED)
        if stopper in done:
            raise RuntimeError("participant worker stopped before completion")
        results = await group
        terminal = {"kind": "runner-service-terminal", "ok": True, "uid": os.geteuid(),
                    "pid": os.getpid(), "participants": results}
        evidence.event(terminal)
        return terminal
    finally:
        for task in tasks:
            if not task.done():
                task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        if group is not None:
            await asyncio.gather(group, return_exceptions=True)
        if stopper is not None:
            stopper.cancel()
            await asyncio.gather(stopper, return_exceptions=True)
        # No world finish, accounting, score or VMM teardown occurs in this UID.
        # Parent stops us, then closes its root broker before finalizing the run.
        for signum in (signal.SIGTERM, signal.SIGINT):
            loop.remove_signal_handler(signum)
        evidence.close()


async def run_with_bounded_pool(spec):
    # The service has a 768 MiB address-space limit. On high-core Linux hosts,
    # asyncio's default 32 threads can exhaust it through stack/allocator
    # reservations even when resident memory is small. Queue bounded control
    # calls in eight workers; asyncio.run owns their final shutdown.
    asyncio.get_running_loop().set_default_executor(
        ThreadPoolExecutor(max_workers=CONTROL_WORKERS, thread_name_prefix="guest-control"))
    return await serve(spec)


def main():
    try:
        raw = sys.stdin.buffer.readline((1 << 20) + 1)
        if len(raw) > 1 << 20 or not raw.endswith(b"\n"):
            raise ValueError("incomplete or oversized runner launch record")
        result = asyncio.run(run_with_bounded_pool(_decode(raw)))
        print(encode(result).decode(), end="", flush=True)
        return 0
    except Exception as error:
        print(encode({"kind": "runner-service-terminal", "ok": False,
                      "uid": os.geteuid(), "pid": os.getpid(),
                      "error": type(error).__name__,
                      "failure_location": [{"file": Path(frame.filename).name,
                          "function": frame.name, "line": frame.lineno}
                          for frame in traceback.extract_tb(error.__traceback__)[-16:]]
                     }).decode(), end="", flush=True)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
