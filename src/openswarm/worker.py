"""One bounded control request on authenticated SSH stdin; no public listener."""

from __future__ import annotations

import json
import sys

from . import __version__
from .control import PROTOCOL
from .replay import _decode
from .sandbox import doctor


def handle(raw: bytes):
    if len(raw) > 4096:
        raise ValueError("worker request exceeds 4 KiB")
    request = _decode(raw)
    if not isinstance(request, dict) or request.get("protocol") != PROTOCOL or request.get("version") != __version__:
        raise ValueError("unknown worker protocol, version, operation, or fields")
    operation = request.get("operation")
    if operation == "doctor" and set(request) == {"protocol", "version", "operation"}:
        report = doctor()
        result = {"ok": report.ready, **report.as_dict()}
    elif operation == "mock-run" and set(request) == {"protocol", "version", "operation", "request"}:
        from .worker_jobs import start
        result = start(request["request"])
    elif operation == "run-status" and set(request) == {"protocol", "version", "operation", "job_id"}:
        from .worker_jobs import status
        result = status(request["job_id"])
    else:
        raise ValueError("unknown worker protocol, version, operation, or fields")
    return {"protocol": PROTOCOL, "version": __version__, "operation": operation, "result": result}


def main():
    try:
        reply = handle(sys.stdin.buffer.read(4097))
        print(json.dumps(reply, allow_nan=False, sort_keys=True))
        return 0
    except (ValueError, OSError, RuntimeError) as exc:
        print(str(exc), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
