"""OpenSwarm's CLI. Command output is machine-readable JSON."""

from __future__ import annotations

import argparse
import asyncio
import json
import sys
import uuid
from pathlib import Path

from . import __version__


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Shared worlds for independently sandboxed agents")
    parser.add_argument("--version", action="version", version=__version__)
    sub = parser.add_subparsers(dest="command", required=True)
    demo = sub.add_parser("demo", help="trusted scripted HTTP rehearsal, no isolation or model spend")
    demo.add_argument("--agents", type=int, default=3)
    demo.add_argument("--seconds", type=float, default=2)
    demo.add_argument("--seed", default="openswarm")
    demo.add_argument("--output", type=Path)
    replay = sub.add_parser("replay", help="verify every event and the full final state")
    replay.add_argument("run_dir", type=Path)
    record_parser = sub.add_parser("record", help="copy a live host journal and verify terminal replay")
    record_parser.add_argument("source", type=Path)
    record_parser.add_argument("destination", type=Path)
    record_parser.add_argument("--timeout", type=float, default=3600)
    sub.add_parser("worlds", help="list built-in deterministic worlds")
    pack_parser = sub.add_parser("world-pack", help="package flat Python world sources without executing them")
    pack_parser.add_argument("directory", type=Path)
    pack_parser.add_argument("--name", required=True)
    pack_parser.add_argument("--entry", required=True, help="module:Class")
    pack_parser.add_argument("--output", type=Path, required=True)
    doctor_parser = sub.add_parser("doctor", help="inspect local or SSH worker prerequisites")
    doctor_parser.add_argument("--host", help="existing SSH host or [user@]hostname")
    doctor_parser.add_argument("--identity", type=Path, help="SSH identity file")
    doctor_parser.add_argument("--port", type=int, default=22, help="SSH port")
    doctor_parser.add_argument("--python", default="/opt/openswarm/venv/bin/python",
                               help="absolute Python executable on the worker")
    for operation in ("run", "run-status"):
        command = sub.add_parser(operation, help="run confined agents with a local mock model" if operation == "run"
                                 else "inspect an existing worker run without resubmitting it")
        command.add_argument("--host", required=True)
        command.add_argument("--identity", type=Path)
        command.add_argument("--port", type=int, default=22)
        command.add_argument("--python", default="/opt/openswarm/venv/bin/python")
        if operation == "run":
            command.add_argument("--agents", type=int, default=3)
            command.add_argument("--seconds", type=int, default=120)
            command.add_argument("--output", type=Path)
            command.add_argument("--models", choices=["mock"], default="mock")
            command.add_argument("--world", choices=["market", "bundle"], default="market",
                                 help="built-in market or the worker's configured guest world bundle")
        else:
            command.add_argument("job_id")
    args = parser.parse_args(argv)
    try:
        match args.command:
            case "demo":
                from .demo import run_demo
                output = args.output or Path(".runs") / str(uuid.uuid4())
                result = asyncio.run(run_demo(output, agents=args.agents, seconds=args.seconds,
                                              seed=args.seed))
            case "replay":
                from .replay import check
                result = check(args.run_dir)
            case "record":
                from .recorder import record
                result = record(args.source, args.destination, timeout=args.timeout)
            case "worlds":
                from .worlds import TASKS
                result = {"ok": True, "worlds": sorted(TASKS)}
            case "world-pack":
                import os
                from .guestworld.bundle import pack, validate
                raw = pack(args.directory, {"name": args.name, "entry": args.entry, "api": 1})
                proof = validate(raw)
                with args.output.open("xb") as stream:
                    stream.write(raw)
                    stream.flush()
                    os.fsync(stream.fileno())
                result = {"ok": True, "path": str(args.output.absolute()), "sha256": proof["sha256"],
                          "bytes": proof["bytes"], "manifest": proof["manifest"]}
            case "run":
                from .control import remote_mock_run
                output = args.output or Path(".runs") / ("remote-" + uuid.uuid4().hex)
                result = asyncio.run(remote_mock_run(args.host, output, agents=args.agents, seconds=args.seconds, world=args.world,
                    identity=args.identity, port=args.port, python=args.python))
            case "run-status":
                from .control import remote_status
                result = asyncio.run(remote_status(args.host, args.job_id, identity=args.identity,
                                                    port=args.port, python=args.python))
            case "doctor":
                if args.host:
                    from .control import remote_doctor
                    result = asyncio.run(remote_doctor(args.host, identity=args.identity,
                                                       port=args.port, python=args.python))
                else:
                    if args.identity is not None or args.port != 22 or args.python != "/opt/openswarm/venv/bin/python":
                        raise ValueError("SSH options require --host")
                    from .sandbox import doctor
                    report = doctor()
                    result = {"ok": report.ready, **report.as_dict()}
        print(json.dumps(result, sort_keys=True, allow_nan=False))
        return 0 if result.get("ok", False) else 1
    except (ValueError, OSError, RuntimeError) as exc:
        print(json.dumps({"ok": False, "error": str(exc)}), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
