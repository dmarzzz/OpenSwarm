"""Durable, bounded mock runs submitted over the authenticated SSH control plane."""
from __future__ import annotations

import asyncio
import fcntl
import os
from pathlib import Path
import re
import select
import signal
import subprocess
import sys

from .evidence import RunEvidence
from .journal import encode
from .replay import _decode
from .sandbox.firecracker import _process_start_time, _trusted_path

PROFILE = Path("/etc/openswarm/worker.json")


def read_document(path, maximum=1 << 20):
    _trusted_path(path)
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(fd, "rb") as stream:
        raw = stream.read(maximum + 1)
    if len(raw) > maximum:
        raise ValueError("worker document exceeds its bound")
    return _decode(raw)


def profile():
    value = read_document(PROFILE, 4096)
    required = {"schema", "manifest", "operator", "output_parent", "jobs"}
    if type(value) is not dict or set(value) not in (required, required | {"world_bundle", "world_manifest"}) \
            or value["schema"] != "openswarm.worker-profile.v1":
        raise ValueError("invalid worker profile")
    for name in set(value) - {"schema"}:
        if type(value[name]) is not str:
            raise ValueError("invalid worker profile path")
        _trusted_path(Path(value[name]), directory=name in {"output_parent", "jobs"})
    return value


def validate_job(job_id):
    if not isinstance(job_id, str) or not re.fullmatch(r"[0-9a-f]{32}", job_id):
        raise ValueError("invalid worker job ID")
    return job_id


def validate_start(request):
    fields = {"job_id", "agents", "seconds"}
    if type(request) is not dict or set(request) not in (fields, fields | {"world"}):
        raise ValueError("invalid mock run fields")
    if request.get("world", "market") not in ("market", "bundle"):
        raise ValueError("unknown configured world")
    validate_job(request["job_id"])
    if type(request["agents"]) is not int or not 1 <= request["agents"] <= 50 \
            or type(request["seconds"]) is not int or not 30 <= request["seconds"] <= 900:
        raise ValueError("invalid mock run bounds")
    if request.get("world") == "bundle" and request["seconds"] > 780:
        raise ValueError("guest world needs a bounded replay and cleanup margin")


def status(job_id, config=None):
    validate_job(job_id)
    config = config or profile()
    directory = Path(config["jobs"]) / job_id
    request = read_document(directory / "request.json", 4096)
    if request["job_id"] != job_id:
        raise ValueError("worker job identity differs")
    completed = directory / "evidence" / "result.json"
    if completed.exists():
        result = read_document(completed)
        return {"job_id": job_id, "state": "completed", "ok": result.get("ok") is True, "result": result}
    try:
        process = read_document(directory / "process.json", 4096)
        alive = _process_start_time(process["pid"]) == process["start_time"]
    except (FileNotFoundError, OSError, RuntimeError):
        alive = False
    return {"job_id": job_id, "state": "running" if alive else "incomplete", "ok": False}


def start(request):
    validate_start(request)
    if os.geteuid() != 0 or sys.platform != "linux":
        raise RuntimeError("worker mock runs require Linux root")
    config = profile()
    if request.get("world") == "bundle" and not {"world_bundle", "world_manifest"} <= config.keys():
        raise ValueError("worker has no configured guest world bundle")
    directory = Path(config["jobs"]) / request["job_id"]
    try:
        directory.mkdir(mode=0o700)
    except FileExistsError:
        if read_document(directory / "request.json", 4096) != request:
            raise ValueError("job ID already belongs to another request")
        return status(request["job_id"], config)
    # The exclusive request is an idempotency record, never an automatic retry.
    with (directory / "request.json").open("xb") as stream:
        os.fchmod(stream.fileno(), 0o600)
        stream.write(encode(request))
        stream.flush()
        os.fsync(stream.fileno())
    out = os.open(directory / "stdout.log", os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    err = os.open(directory / "stderr.log", os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    child = None
    gate_attempted = False
    try:
        child = subprocess.Popen([sys.executable, "-I", "-m", "openswarm.worker_jobs", request["job_id"]],
            stdin=subprocess.PIPE, stdout=out, stderr=err, start_new_session=True,
            cwd=directory, env={"PATH": "/usr/sbin:/usr/bin:/sbin:/bin", "LANG": "C.UTF-8",
                                "PYTHONDONTWRITEBYTECODE": "1"})
        with (directory / "process.json").open("xb") as stream:
            os.fchmod(stream.fileno(), 0o600)
            stream.write(encode({"pid": child.pid, "start_time": _process_start_time(child.pid)}))
            stream.flush()
            os.fsync(stream.fileno())
        for path in (directory, directory.parent):
            fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)
        # The child cannot touch runtime resources until its identity and the
        # reconciliation directory are durable. A lost parent closes the pipe.
        # After attempting this one-byte handoff, preserve durable ownership even
        # if the reply is lost: a blind kill could interrupt active VM cleanup.
        gate_attempted = True
        child.stdin.write(b"\x01")
        child.stdin.flush()
        child.stdin.close()
    except BaseException:
        if child is not None and not gate_attempted:
            child.kill()
            child.wait(timeout=5)
        raise
    finally:
        if child is not None and child.stdin is not None:
            child.stdin.close()
        os.close(out)
        os.close(err)
    return status(request["job_id"], config)


def main():
    if not select.select([sys.stdin.buffer], [], [], 10)[0] or os.read(sys.stdin.fileno(), 1) != b"\x01":
        raise RuntimeError("worker ownership handoff was not completed")
    config = profile()
    job_id = validate_job(sys.argv[1])
    directory = Path(config["jobs"]) / job_id
    request = read_document(directory / "request.json", 4096)
    validate_start(request)
    evidence = RunEvidence(directory / "evidence")
    fd = os.open("/run/openswarm-onebox.lock", os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        from .onebox import run
        loop = asyncio.new_event_loop()
        asyncio.set_event_loop(loop)
        world = ({"world_bundle_path": Path(config["world_bundle"]),
                  "world_manifest_path": Path(config["world_manifest"])}
                 if request.get("world") == "bundle" else {})
        task = loop.create_task(run(Path(config["manifest"]), Path(config["operator"]),
                                    Path(config["output_parent"]), count=request["agents"], seconds=request["seconds"],
                                    **world))
        for signum in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            loop.add_signal_handler(signum, task.cancel)
        try:
            result = loop.run_until_complete(task)
        finally:
            loop.run_until_complete(loop.shutdown_asyncgens())
            loop.run_until_complete(loop.shutdown_default_executor())
            loop.close()
    except Exception as error:
        result = {"ok": False, "error": type(error).__name__, "run_evidence": "incomplete"}
        from .capacity import CapacityError
        if isinstance(error, CapacityError):
            result["capacity"] = error.proof
    finally:
        os.close(fd)
    evidence.document("result.json", result)
    evidence.close()
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
