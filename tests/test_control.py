"""Exercise real bounded subprocess I/O and the SSH control trust boundary."""

import asyncio
import copy
import json
from pathlib import Path
import sys

import pytest

from openswarm import __version__
from openswarm.control import MAX_REPLY, PROTOCOL, _exchange, ssh_command, validate_reply
from openswarm.worker import handle


REQUEST = {"protocol": PROTOCOL, "version": __version__, "operation": "doctor"}


def test_worker_doctor_round_trip_and_consistency():
    reply = json.loads(json.dumps(handle(json.dumps(REQUEST).encode())))
    result = validate_reply(reply)
    assert result["ready"] == all(item["ok"] for item in result["checks"])
    assert result["scope"] == "host-bootstrap-only"
    assert result["production_host"]["verified"] is False
    damaged = copy.deepcopy(reply)
    damaged["result"]["ready"] = not result["ready"]
    with pytest.raises(ValueError, match="inconsistent"):
        validate_reply(damaged)
    damaged = copy.deepcopy(reply)
    damaged["version"] = "0.0.0"
    with pytest.raises(ValueError, match="version"):
        validate_reply(damaged)


def test_legacy_doctor_remains_explicitly_unproven_for_production():
    reply = json.loads(json.dumps(handle(json.dumps(REQUEST).encode())))
    reply["result"].pop("production_host")
    result = validate_reply(reply)
    assert result["production_host"]["verified"] is False
    assert result["production_host"]["status"] == "blocked-or-unknown"
    assert result["production_host"]["kernel"] == "unknown"
    assert result["production_host"]["vulnerabilities"] == {}


@pytest.mark.parametrize("field,value", [
    ("verified", True), ("verified", 0), ("scope", "production-ready"),
    ("kernel", "x" * 257), ("architecture", "other"), ("unverified", []),
    ("blockers", ["x"] * 66), ("vulnerabilities", {"x": "y" * 513}),
    ("status", "verified"), ("extra", "not allowed"),
])
def test_doctor_refuses_false_or_unbounded_production_evidence(field, value):
    reply = json.loads(json.dumps(handle(json.dumps(REQUEST).encode())))
    reply["result"]["production_host"][field] = value
    with pytest.raises(ValueError):
        validate_reply(reply)


@pytest.mark.parametrize("payload", [
    {**REQUEST, "operation": "exec", "command": "anything"},
    {**REQUEST, "version": "0.0.0"}, {**REQUEST, "args": []}, [], True,
])
def test_worker_refuses_unknown_commands_and_fields(payload):
    with pytest.raises(ValueError):
        handle(json.dumps(payload).encode())


def test_worker_refuses_duplicate_and_oversized_json():
    with pytest.raises(ValueError):
        handle(b'{"operation":"doctor","operation":"exec"}')
    with pytest.raises(ValueError, match="4 KiB"):
        handle(b" " * 4097)


@pytest.mark.parametrize("host", ["-oProxyCommand=id", "host;id", "host\ncommand",
                                   "$(id)", "user@host/else", "a b"])
def test_ssh_rejects_option_and_shell_injection(host):
    with pytest.raises(ValueError):
        ssh_command(host)


def test_ssh_pins_host_trust_and_never_forwards_agent():
    command = ssh_command("root@192.0.2.1", identity=Path("key with spaces"))
    assert "StrictHostKeyChecking=yes" in command
    assert "ForwardAgent=no" in command
    assert "BatchMode=yes" in command
    assert command[-2] == "root@192.0.2.1"
    assert command[-1] == "/opt/openswarm/venv/bin/python -I -m openswarm.worker"
    with pytest.raises(ValueError):
        ssh_command("host", python="/usr/bin/python;id")
    with pytest.raises(ValueError):
        ssh_command("host", port=True)


async def test_real_worker_subprocess_reply():
    reply = await _exchange([sys.executable, "-m", "openswarm.worker"], REQUEST)
    assert validate_reply(reply)["scope"] == "host-bootstrap-only"


@pytest.mark.parametrize("stream,count", [("stdout", MAX_REPLY + 1), ("stderr", 16385)])
async def test_worker_flood_is_bounded_and_process_is_reaped(stream, count):
    script = f"import sys,time; sys.{stream}.write('x'*{count}); sys.{stream}.flush(); time.sleep(30)"
    with pytest.raises(ValueError, match="byte limit"):
        await asyncio.wait_for(_exchange([sys.executable, "-c", script], REQUEST), 3)


async def test_worker_timeout_never_returns_readiness():
    with pytest.raises(RuntimeError, match="timed out"):
        await _exchange([sys.executable, "-c", "import time; time.sleep(30)"], REQUEST, timeout=.05)


async def test_nonzero_worker_exit_refuses_valid_looking_json():
    with pytest.raises(RuntimeError, match="failed"):
        await _exchange([sys.executable, "-c", "print('{}'); raise SystemExit(1)"], REQUEST)
