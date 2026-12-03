"""A world process started under its assigned Unix UID by the supervisor.

Read one bounded launch record on stdin. The supervisor must prepare trusted
directories and UID mappings; no user creation, privilege change or network
provisioning happens here. A signal stops the service without certifying an
unfinished journal. The administrative RPC must finish the world first.
"""
from __future__ import annotations

import asyncio
import os
from pathlib import Path
import signal
import sys

from .journal import Journal, encode
from .replay import _decode
from .sequencer import Sequencer, validate_config
from .services import Access, PROTOCOL, WorldService


async def serve(spec):
    required = {"protocol", "socket", "run_dir", "world", "access", "metadata"}
    if type(spec) is not dict or not required <= set(spec) or set(spec) - required - {"record_gid"} \
            or spec["protocol"] != PROTOCOL or type(spec["metadata"]) is not dict:
        raise ValueError("invalid world service launch record")
    config = validate_config(spec["world"])
    access = {}
    if type(spec["access"]) is not list:
        raise ValueError("world service access must be a list")
    for item in spec["access"]:
        required_access = {"uid", "agents", "administrative"}
        if type(item) is not dict or not required_access <= set(item) \
                or set(item) - required_access - {"replication"} \
                or type(item["uid"]) is not int or item["uid"] < 0 or item["uid"] in access \
                or type(item["agents"]) is not list or any(type(agent) is not str for agent in item["agents"]) \
                or type(item["administrative"]) is not bool or type(item.get("replication", False)) is not bool:
            raise ValueError("invalid service UID access record")
        access[item["uid"]] = Access(frozenset(item["agents"]), item["administrative"],
                                   item.get("replication", False))
    path, root = Path(spec["socket"]), Path(spec["run_dir"])
    if not root.is_absolute():
        raise ValueError("world journal must have an absolute path")
    metadata = {**spec["metadata"], "worldService": {"uid": os.geteuid(), "pid": os.getpid(),
                                                 "protocol": PROTOCOL}}
    journal = Journal(root, config, metadata, read_gid=spec.get("record_gid"))
    seq = Sequencer(config, journal)
    service = WorldService(seq, path, access)
    stopped = asyncio.Event()
    loop = asyncio.get_running_loop()
    for signum in (signal.SIGTERM, signal.SIGINT):
        loop.add_signal_handler(signum, stopped.set)
    ticker = None
    try:
        await service.start()
        print(encode({"kind": "world-service-ready", "uid": os.geteuid(), "pid": os.getpid(),
                      "protocol": PROTOCOL}).decode(), end="", flush=True)
        async def tick():
            while not stopped.is_set():
                await seq.tick()
                await asyncio.sleep(.025)
        ticker = asyncio.create_task(tick())
        stopper = asyncio.create_task(stopped.wait())
        try:
            done, _ = await asyncio.wait([ticker, stopper], return_when=asyncio.FIRST_COMPLETED)
            if ticker in done:
                await ticker
        finally:
            stopper.cancel()
            await asyncio.gather(stopper, return_exceptions=True)
        return {"kind": "world-service-terminal", "ok": seq.finished and not seq.failed,
                "uid": os.geteuid(), "pid": os.getpid(), "worldClosed": seq.finished}
    finally:
        if ticker is not None:
            ticker.cancel()
            await asyncio.gather(ticker, return_exceptions=True)
        await service.close()
        journal.close()
        for signum in (signal.SIGTERM, signal.SIGINT):
            loop.remove_signal_handler(signum)


def main():
    try:
        raw = sys.stdin.buffer.readline((1 << 20) + 1)
        if len(raw) > 1 << 20 or not raw.endswith(b"\n"):
            raise ValueError("incomplete or oversized world service launch record")
        result = asyncio.run(serve(_decode(raw.decode())))
        print(encode(result).decode(), end="", flush=True)
        return 0 if result["ok"] else 1
    except (ValueError, OSError, RuntimeError) as error:
        print(encode({"kind": "world-service-terminal", "ok": False,
                      "error": type(error).__name__}).decode(), end="", flush=True)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
