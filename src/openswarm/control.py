"""Bounded, authenticated SSH control for a host-owned OpenSwarm worker.

SSH host keys must already be trusted. No shell script, credential, or user code
is sent to the worker. The first operation is a read-only bootstrap doctor;
successful transport does not establish readiness for untrusted agents.
"""

from __future__ import annotations

import asyncio
import json
from pathlib import Path
import re
import shlex
import time
import uuid

from . import __version__
from .replay import _decode

PROTOCOL = "openswarm.control.v1"
MAX_REPLY = 1 << 20


def ssh_command(host: str, *, identity: Path | None = None, port: int = 22,
                python: str = "/opt/openswarm/venv/bin/python") -> list[str]:
    if not isinstance(host, str) or not re.fullmatch(
        r"(?:[a-z_][a-z0-9_-]*@)?(?:[a-zA-Z0-9][a-zA-Z0-9.-]*|\[[0-9a-fA-F:]+\])", host,
    ):
        raise ValueError("host must be an SSH alias or [user@]hostname, without options")
    if type(port) is not int or not 1 <= port <= 65535:
        raise ValueError("SSH port must be between 1 and 65535")
    if not isinstance(python, str) or not re.fullmatch(r"/[a-zA-Z0-9_./-]+", python):
        raise ValueError("remote Python must be an absolute executable path")
    if ".." in Path(python).parts:
        raise ValueError("remote Python path cannot contain traversal")
    command = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes",
               "-o", "ConnectTimeout=10", "-o", "ServerAliveInterval=5",
               "-o", "ServerAliveCountMax=2", "-o", "ForwardAgent=no",
               "-o", "ClearAllForwardings=yes", "-p", str(port)]
    if identity is not None:
        command.extend(["-o", "IdentitiesOnly=yes", "-i", str(identity.expanduser().resolve())])
    # OpenSSH sends its command through the remote login shell. Quote the fixed
    # executable/arguments as shell words, even after validating the path.
    command.extend(["--", host, shlex.join([python, "-I", "-m", "openswarm.worker"])])
    return command


async def _bounded_read(reader, maximum):
    output = bytearray()
    while chunk := await reader.read(min(8192, maximum + 1 - len(output))):
        output.extend(chunk)
        if len(output) > maximum:
            raise ValueError("worker output exceeded its byte limit")
    return bytes(output)


async def _exchange(command: list[str], request: dict, *, timeout: float = 30):
    process = await asyncio.create_subprocess_exec(
        *command, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    readers = []
    try:
        async with asyncio.timeout(timeout):
            process.stdin.write(json.dumps(request, allow_nan=False).encode() + b"\n")
            await process.stdin.drain()
            process.stdin.close()
            readers = [asyncio.create_task(_bounded_read(process.stdout, MAX_REPLY)),
                       asyncio.create_task(_bounded_read(process.stderr, 16384))]
            stdout, stderr = await asyncio.gather(*readers)
            code = await process.wait()
        if code:
            raise RuntimeError(f"worker command failed ({code}): {stderr.decode(errors='replace')[:2048]}")
        return _decode(stdout)
    except TimeoutError as exc:
        raise RuntimeError("worker control timed out; readiness is unproven") from exc
    finally:
        for reader in readers:
            if not reader.done():
                reader.cancel()
        if process.returncode is None:
            process.kill()
        await process.wait()
        if readers:
            await asyncio.gather(*readers, return_exceptions=True)


def validate_reply(value):
    from .sandbox.host_assessment import (
        unknown_production_assessment, validate_production_assessment,
    )

    if not isinstance(value, dict) or set(value) != {"protocol", "version", "operation", "result"}:
        raise ValueError("invalid worker reply envelope")
    if (value["protocol"], value["version"], value["operation"]) != (PROTOCOL, __version__, "doctor"):
        raise ValueError("worker protocol, package version, or operation mismatch")
    result = value["result"]
    legacy_fields = {"ok", "ready", "scope", "platform", "architecture", "checks"}
    if (not isinstance(result, dict)
            or set(result) not in (legacy_fields, legacy_fields | {"production_host"})):
        raise ValueError("invalid worker doctor result")
    checks = result["checks"]
    if not isinstance(checks, list) or not checks or len(checks) > 64:
        raise ValueError("worker doctor checks are missing or oversized")
    for check in checks:
        if not isinstance(check, dict) or set(check) != {"name", "ok", "detail"}:
            raise ValueError("invalid worker check")
        if type(check["ok"]) is not bool or not all(isinstance(check[k], str) for k in ("name", "detail")):
            raise ValueError("invalid worker check values")
    ready = all(check["ok"] for check in checks)
    if (type(result["ready"]) is not bool or type(result["ok"]) is not bool
            or result["ready"] != ready or result["ok"] != ready
            or result["scope"] != "host-bootstrap-only"
            or not isinstance(result["platform"], str) or not 1 <= len(result["platform"]) <= 64
            or not isinstance(result["architecture"], str)
            or not 1 <= len(result["architecture"]) <= 64):
        raise ValueError("inconsistent worker readiness")
    assessment = (validate_production_assessment(result["production_host"])
                  if "production_host" in result
                  else unknown_production_assessment(result["architecture"]))
    if assessment["architecture"] != result["architecture"]:
        raise ValueError("inconsistent production-host architecture")
    return {**result, "production_host": assessment}


async def remote_doctor(host: str, **options):
    response = await _exchange(ssh_command(host, **options), {
        "protocol": PROTOCOL, "version": __version__, "operation": "doctor",
    })
    return {**validate_reply(response), "controller": {"transport": "ssh", "host": host}}


def validate_job_reply(value, operation, job_id):
    if type(value) is not dict or set(value) != {"protocol", "version", "operation", "result"} \
            or (value["protocol"], value["version"], value["operation"]) != (PROTOCOL, __version__, operation):
        raise ValueError("worker job protocol or operation mismatch")
    result = value["result"]
    if type(result) is not dict or result.get("job_id") != job_id or type(result.get("ok")) is not bool \
            or result.get("state") not in {"running", "incomplete", "completed"}:
        raise ValueError("invalid worker job reply")
    expected = {"job_id", "state", "ok", "result"} if result["state"] == "completed" else {"job_id", "state", "ok"}
    if set(result) != expected or result["state"] != "completed" and result["ok"]:
        raise ValueError("inconsistent worker job state")
    if result["state"] == "completed" and (type(result["result"]) is not dict
            or type(result["result"].get("ok")) is not bool or result["ok"] != result["result"]["ok"]):
        raise ValueError("inconsistent worker completion")
    return result


async def remote_status(host, job_id, **options):
    from .worker_jobs import validate_job
    validate_job(job_id)
    reply = await _exchange(ssh_command(host, **options), {
        "protocol": PROTOCOL, "version": __version__, "operation": "run-status", "job_id": job_id})
    return validate_job_reply(reply, "run-status", job_id)


async def remote_mock_run(host, output, *, agents=3, seconds=120, world="market", **options):
    """Submit once, then observe a bounded job that survives controller loss."""
    from .evidence import RunEvidence
    from .worker_jobs import validate_start
    request = {"job_id": uuid.uuid4().hex, "agents": agents, "seconds": seconds}
    if world != "market":
        request["world"] = world
    validate_start(request)
    evidence = RunEvidence(output)
    try:
        # Keep the reconciliation ID locally before anything can start remotely.
        evidence.document("submission.json", {"host": host, "transport": "ssh", **request})
        reply = await _exchange(ssh_command(host, **options), {
            "protocol": PROTOCOL, "version": __version__, "operation": "mock-run", "request": request})
        result = validate_job_reply(reply, "mock-run", request["job_id"])
        deadline = time.monotonic() + seconds + agents * 45 + 180
        while result["state"] == "running":
            if time.monotonic() >= deadline:
                raise RuntimeError("controller wait ended; use run-status with the retained job ID")
            await asyncio.sleep(2)
            result = await remote_status(host, request["job_id"], **options)
        evidence.document("result.json", result)
        return {**result, "controller": {"transport": "ssh", "host": host, "evidence_dir": str(output.absolute())}}
    finally:
        evidence.close()
