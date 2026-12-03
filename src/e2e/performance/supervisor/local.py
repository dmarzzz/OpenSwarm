"""Bounded trusted local command adapter; never native cleanup or containment.

The guardian is independent of the calling supervisor. Interrupted recovery only
reads private receipts: numeric PIDs from disk are never used to send signals.
"""

from __future__ import annotations

from dataclasses import asdict, dataclass
import hashlib
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import uuid

from . import Refused, Trial, _sync_dir


@dataclass(frozen=True)
class LocalLimits:
    """Retention caps per stream and bounded cancellation/readback intervals."""

    stdout_bytes: int = 1024 * 1024
    stderr_bytes: int = 1024 * 1024
    term_grace_s: float = 0.2
    cleanup_s: float = 3.0

    def __post_init__(self):
        for value in (self.stdout_bytes, self.stderr_bytes):
            if type(value) is not int or not 1 <= value <= 16 * 1024 * 1024:
                raise Refused("invalid local output bound")
        for value, maximum in ((self.term_grace_s, 5), (self.cleanup_s, 10)):
            if (type(value) not in (int, float) or not math.isfinite(value)
                    or not 0.01 <= value <= maximum):
                raise Refused("invalid local cancellation bound")


def _write_private(path: Path, value: dict) -> None:
    data = json.dumps(value, sort_keys=True, allow_nan=False).encode()
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "wb") as output:
        output.write(data)
        output.flush()
        os.fsync(output.fileno())
    _sync_dir(path.parent)


def read_receipt(directory: Path) -> dict:
    """Read a bounded guardian receipt, never kill/recover by persisted PID.

    Missing, partial or mismatched records cannot clear the caller's quarantine.
    Even a complete local receipt does not establish native host cleanup.
    """
    def load(name):
        with (directory / name).open("rb") as source:
            data = source.read(32769)
        if len(data) > 32768:
            raise Refused("local receipt exceeds bound")
        try:
            value = json.loads(data)
        except (ValueError, RecursionError) as error:
            raise Refused("invalid local receipt") from error
        if not isinstance(value, dict):
            raise Refused("invalid local receipt")
        return value

    request, owner, result = (load(name) for name in ("request.json", "owner.json", "result.json"))
    if (any(value.get("token") != request.get("token") for value in (owner, result))
            or owner.get("binding") != request.get("binding")):
        raise Refused("local receipt owner mismatch")
    if (not isinstance(request.get("token"), str) or not re.fullmatch("[0-9a-f]{32}", request["token"])
            or result.get("scope") != "trusted_local_process_group"
            or result.get("native_cleanup") is not False
            or result.get("containment") is not False
            or type(result.get("group_empty")) is not bool
            or type(result.get("output_complete")) is not bool
            or type(result.get("leader_pid")) is not int or result["leader_pid"] <= 0
            or result.get("leader_pid") != owner.get("leader_pid")):
        raise Refused("invalid local cleanup receipt")
    failure, command = result.get("failure"), result.get("command")
    if "failure" not in result or (result["group_empty"]
                                   and type(result.get("leader_returncode")) is not int):
        raise Refused("incomplete local cleanup receipt")
    if failure is not None and (not isinstance(failure, str)
                               or not re.fullmatch(r"[A-Z][A-Z0-9_]{0,95}", failure)):
        raise Refused("invalid local failure receipt")
    if command is not None:
        if (not isinstance(command, dict) or type(command.get("pid")) is not int
                or command["pid"] <= 0 or type(command.get("exit_observed")) is not bool
                or (command["exit_observed"] and type(command.get("returncode")) is not int)
                or (not command["exit_observed"] and command.get("returncode") is not None)):
            raise Refused("invalid local command exit receipt")
    if failure is None and (command is None or not command["exit_observed"]
                            or command["returncode"] != 0 or not result["group_empty"]
                            or not result["output_complete"]):
        raise Refused("incomplete local success receipt")
    for stream in ("stdout", "stderr"):
        count = result.get(stream + "_bytes")
        cap = request.get("limits", {}).get(stream + "_bytes")
        if (type(count) is not int or type(cap) is not int or not 0 <= count <= cap
                or type(result.get(stream + "_overflow")) is not bool
                or (directory / (stream + ".log")).stat().st_size != count):
            raise Refused("invalid local output receipt")
    return result


def run_local(trial: Trial, argv: list[str], *, cwd: Path,
              trusted: bool = False, containment_required: bool = False,
              native_cleanup: bool = False, retention: bool = False,
              limits: LocalLimits = LocalLimits()) -> dict:
    """Run an explicitly trusted command in an owned group with retained output.

    Commands must keep descendants in the group. setsid/setpgid escape is outside
    this local adapter's contract. Callers requiring containment are refused.
    No shell, inherited credentials or automatic host release is involved.
    """
    if not trusted or containment_required or native_cleanup:
        raise Refused("trusted local commands only; containment/native cleanup unavailable")
    if (os.name != "posix" or not hasattr(os, "fork")
            or not hasattr(time, "CLOCK_MONOTONIC")):
        raise Refused("POSIX session and descriptor ownership required")
    if (not isinstance(argv, list) or not 1 <= len(argv) <= 128
            or any(not isinstance(arg, str) or "\0" in arg for arg in argv)
            or not argv[0] or not Path(argv[0]).is_absolute()
            or len(json.dumps(argv).encode()) > 8192):
        raise Refused("invalid bounded absolute command")
    if not cwd.is_dir():
        raise Refused("local command working directory missing")
    command_digest = hashlib.sha256(json.dumps(argv).encode()).hexdigest()
    number, deadline, deadline_code = trial.reserve_local_command(command_digest, retention=retention)
    directory = trial.directory / f"command-{number:03d}"
    guardian = None
    reader = writer = -1
    try:
        # Older macOS Python monotonic_ns has a process-local origin. Bridge the
        # remaining duration onto shared POSIX CLOCK_MONOTONIC, sampling host first
        # so the bridge cannot extend the deadline by its own evaluation time.
        host_now = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
        remaining = deadline - time.monotonic_ns()
        directory.mkdir(mode=0o700)
        request = {"token": uuid.uuid4().hex, "argv": argv, "cwd": str(cwd.resolve()),
                   "binding": asdict(trial.binding), "supervisor_pid": os.getpid(),
                   "deadline_ns": host_now + remaining, "deadline_code": deadline_code,
                   "deadline_clock": "POSIX_CLOCK_MONOTONIC",
                   "limits": asdict(limits)}
        reader, writer = os.pipe()
        _write_private(directory / "request.json", request)
        # The durable attempt and request precede launch. The guardian persists
        # its owner record before allowing its session leader to execute argv.
        guardian = subprocess.Popen(
            [sys.executable, "-I", str(Path(__file__).with_name("guardian.py")),
             "guardian", str(directory), str(reader)],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            close_fds=True, pass_fds=(reader,), start_new_session=True,
            env={"PATH": os.defpath, "LC_ALL": "C", "PYTHONDONTWRITEBYTECODE": "1"},
        )
        os.close(reader)
        reader = -1
        timeout = max(0, (deadline - time.monotonic_ns()) / 1e9) + limits.cleanup_s + 5
        guardian.wait(timeout=timeout)
        result = read_receipt(directory)
        if guardian.returncode != 0:
            raise Refused("guardian did not finish normally")
        failure = result.get("failure")
        if failure is not None and not isinstance(failure, str):
            raise Refused("invalid guardian failure")
        trial.finish_local_command(number, failure,
                                   result["group_empty"] and result["output_complete"])
        return result
    except BaseException:
        # Closing this writer is the cancellation signal. A blocked/failed
        # guardian also has a leader-side deadline; no stale numeric PID kill.
        if writer >= 0:
            os.close(writer)
            writer = -1
        if guardian is not None:
            try:
                guardian.wait(timeout=limits.cleanup_s + 1)
            except subprocess.TimeoutExpired:
                pass
        try:
            trial.fail("LOCAL_SUPERVISOR_FAILURE")
        except (OSError, Refused):
            pass  # An uncertain ledger never permits claim release.
        raise
    finally:
        if reader >= 0:
            os.close(reader)
        if writer >= 0:
            os.close(writer)
