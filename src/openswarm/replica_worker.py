"""Independent read-only replica process, launched under an assigned service UID."""
from __future__ import annotations

import asyncio
import os
from pathlib import Path
import sys
import time

from .journal import encode
from .replay import _decode
from .replication import DurableReplica, PROTOCOL
from .services import WorldRemote


async def run(spec):
    if type(spec) is not dict or set(spec) != {
        "protocol", "socket", "source_uid", "replica_dir", "world", "restore", "follow", "max_seconds"
    } or spec["protocol"] != PROTOCOL or type(spec["restore"]) is not bool \
            or type(spec["follow"]) is not bool or type(spec["max_seconds"]) not in {float, int} \
            or not 0 < spec["max_seconds"] <= 3600:
        raise ValueError("invalid replica launch record")
    root = Path(spec["replica_dir"])
    if not root.is_absolute():
        raise ValueError("replica evidence path must be absolute")
    remote = WorldRemote(Path(spec["socket"]), server_uid=spec["source_uid"], agents=[])
    with DurableReplica(root, spec["world"], restore=spec["restore"]) as replica:
        print(encode({"kind": "replica-ready", "protocol": PROTOCOL,
                      "uid": os.geteuid(), "pid": os.getpid()}).decode(), end="", flush=True)
        last = None
        async with asyncio.timeout(spec["max_seconds"]):
            while True:
                checkpoint = await replica.sync(remote)
                head = checkpoint["head"]
                if head != last:
                    print(encode({"kind": "replica-checkpoint", "uid": os.geteuid(),
                                  "source_id": head["source_id"], "inputs": head["inputs"],
                                  "events": head["events"],
                                  "state": checkpoint["materialized"]["state"]}).decode(), end="", flush=True)
                    last = head
                if not spec["follow"] or checkpoint["materialized"]["state"] == "closed":
                    return {"kind": "replica-terminal", "ok": True, "uid": os.geteuid(),
                            "pid": os.getpid(), "recovery": "verified-prefix-replay",
                            "inputs": head["inputs"]["count"], "events": head["events"]["count"],
                            "state": checkpoint["materialized"]["state"]}
                await asyncio.sleep(.1)


def main():
    started = time.monotonic()
    try:
        raw = sys.stdin.buffer.readline((1 << 20) + 1)
        if len(raw) > 1 << 20 or not raw.endswith(b"\n"):
            raise ValueError("incomplete or oversized replica launch record")
        result = asyncio.run(run(_decode(raw.decode())))
        print(encode(result).decode(), end="", flush=True)
        return 0
    except (ValueError, OSError, RuntimeError, TimeoutError) as error:
        print(encode({"kind": "replica-terminal", "ok": False, "error": type(error).__name__,
                      "elapsed": round(time.monotonic() - started, 3)}).decode(), end="", flush=True)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
