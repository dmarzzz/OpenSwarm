"""Private POSIX guardian/leader executable for the trusted local adapter.

The leader stays unreaped until the guardian finishes signalling its group. Its
PID therefore cannot be recycled into an unrelated group during cancellation.
The leader also watches guardian loss/deadline, including while guardian file I/O
is blocked. This is cooperative process-group ownership, not escape containment.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import selectors
import signal
import subprocess
import sys
import time


def host_ns() -> int:
    return time.clock_gettime_ns(time.CLOCK_MONOTONIC)


def save(path: Path, value: dict) -> None:
    temporary = path.with_suffix(".pending")
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w") as output:
        json.dump(value, output, sort_keys=True, allow_nan=False)
        output.flush()
        os.fsync(output.fileno())
    os.rename(temporary, path)
    fd = os.open(path.parent, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def message(fd: int, **value) -> None:
    os.write(fd, (json.dumps(value) + "\n").encode())


def leader(request: dict, control: int, status: int) -> None:
    # Keep this session leader alive to pin the group's numeric identity. A
    # caught (rather than ignored) disposition resets to default in exec'd argv.
    signal.signal(signal.SIGTERM, lambda *_: None)
    selector = selectors.DefaultSelector()
    selector.register(control, selectors.EVENT_READ)
    process = None
    ended = False
    kill_at = None
    guardian_lost = False

    def report(**value):
        nonlocal guardian_lost
        try:
            message(status, **value)
        except OSError:
            # A status reader can disappear after granting exec. Reporting must
            # never end the watchdog while its process group is still running.
            guardian_lost = True

    while True:
        events = selector.select(0.02)
        data = os.read(control, 1) if events else None
        # select/read can cross the deadline. No pre-wait timestamp may admit
        # work when the launch gate finally arrives.
        now = host_ns()
        expired = now >= request["deadline_ns"]
        if data == b"G" and process is None and not expired and kill_at is None:
            # Check again at dispatch, after gate handling, on the shared clock.
            if host_ns() >= request["deadline_ns"]:
                expired = True
            else:
                try:
                    process = subprocess.Popen(request["argv"], cwd=request["cwd"],
                                               stdin=subprocess.DEVNULL, close_fds=True)
                except OSError:
                    report(event="launch_failed")
                    ended = True
                else:
                    report(event="command", pid=process.pid)
        if data == b"G" and expired and process is None:
            report(event="launch_refused", code=request["deadline_code"])
        if process is not None and not ended:
            code = process.poll()
            if code is not None:
                report(event="exit", pid=process.pid, returncode=code)
                ended = True
        if (data == b"" or expired or guardian_lost) and kill_at is None:
            # The guardian owns persistence; this small watchdog never writes
            # files. It remains effective if that process is stuck in disk I/O.
            reason = request["deadline_code"] if expired else "GUARDIAN_LOST"
            report(event="watchdog", code=reason)
            os.killpg(os.getpgrp(), signal.SIGTERM)
            kill_at = now + int(request["limits"]["term_grace_s"] * 1e9)
        if kill_at is not None and now >= kill_at:
            os.killpg(os.getpgrp(), signal.SIGKILL)


def group_exists(pgid: int) -> bool:
    try:
        os.killpg(pgid, 0)
    except ProcessLookupError:
        return False
    return True  # PermissionError propagates as unknown cleanup, never absence.


def guardian(directory: Path, parent: int, request: dict) -> None:
    control_read, control_write = os.pipe()
    status_read, status_write = os.pipe()
    outputs = {}
    process = None
    selector = selectors.DefaultSelector()
    result = {"token": request["token"], "scope": "trusted_local_process_group",
              "native_cleanup": False, "containment": False, "group_empty": False,
              "failure": None, "signals": [], "command": None, "leader_pid": None,
              "leader_returncode": None, "stdout_bytes": 0, "stderr_bytes": 0,
              "stdout_overflow": False, "stderr_overflow": False, "output_complete": False,
              "guardian_error": None, "signal_denied": False, "dispatch_refused": False}
    status_buffer = b""
    cancel_at = None
    killed = False
    drain_until = None
    command_finished = False

    def fail(code):
        if result["failure"] is None:
            result["failure"] = code

    def signal_owned(signum):
        try:
            os.killpg(process.pid, signum)
        except ProcessLookupError:
            # The leader watchdog may already have ended every group member.
            # Its unreaped PID still pins identity; absence is not a send error.
            return
        except PermissionError:
            # Darwin can return EPERM for a group containing only the unreaped
            # zombie leader. Do not equate it with absence: stop relying on
            # signals and require leader wait + independent empty-group readback.
            result["signal_denied"] = True
            return
        result["signals"].append(signal.Signals(signum).name)

    def cancel():
        nonlocal cancel_at
        if cancel_at is None:
            signal_owned(signal.SIGTERM)
            cancel_at = host_ns()

    try:
        for stream in ("stdout", "stderr"):
            fd = os.open(directory / (stream + ".log"), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            outputs[stream] = os.fdopen(fd, "wb", buffering=0)
        process = subprocess.Popen(
            [sys.executable, "-I", str(Path(__file__).resolve()), "leader", str(directory),
             str(control_read), str(status_write)],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            close_fds=True, pass_fds=(control_read, status_write), start_new_session=True,
        )
        result["leader_pid"] = process.pid
        os.close(control_read)
        control_read = -1
        os.close(status_write)
        status_write = -1
        save(directory / "owner.json", {
            "token": request["token"], "binding": request["binding"],
            "supervisor_pid": request["supervisor_pid"], "guardian_pid": os.getpid(),
            "leader_pid": process.pid, "pgid": process.pid,
            "identity": "unreaped direct child; recovery never signals persisted PIDs",
        })
        for fd, kind in ((parent, "parent"), (status_read, "status"),
                         (process.stdout.fileno(), "stdout"), (process.stderr.fileno(), "stderr")):
            os.set_blocking(fd, False)
            selector.register(fd, selectors.EVENT_READ, kind)
        # Owner fsync may have blocked while the supervisor disappeared or the
        # deadline expired. Withhold dispatch when either is already observable.
        # A later parent loss is cancellation; this is not an atomic lease fence.
        try:
            parent_data = os.read(parent, 1)
        except BlockingIOError:
            parent_data = None
        if parent_data is not None:
            fail("LOCAL_SUPERVISOR_LOST" if not parent_data else "LOCAL_SUPERVISOR_PROTOCOL")
        if host_ns() >= request["deadline_ns"]:
            fail(request["deadline_code"])
        if result["failure"] is None:
            os.write(control_write, b"G")
        else:
            result["dispatch_refused"] = True
        while True:
            now = host_ns()
            if now >= request["deadline_ns"]:
                fail(request["deadline_code"])
            if not killed and (result["failure"] or command_finished):
                cancel()
            if not killed and cancel_at is not None and now - cancel_at >= int(request["limits"]["term_grace_s"] * 1e9):
                signal_owned(signal.SIGKILL)
                killed = True
                drain_until = time.monotonic() + request["limits"]["cleanup_s"]
            if killed:
                streams = [key.data for key in selector.get_map().values()
                           if key.data in ("stdout", "stderr", "status")]
                if not streams:
                    result["output_complete"] = True
                    break
                if time.monotonic() >= drain_until:
                    fail("LOCAL_OUTPUT_DRAIN_INCOMPLETE")
                    break
            for key, _ in selector.select(0.02):
                try:
                    data = os.read(key.fd, 65536)
                except BlockingIOError:
                    continue
                kind = key.data
                if not data:
                    selector.unregister(key.fd)
                    if kind == "parent":
                        fail("LOCAL_SUPERVISOR_LOST")
                    elif kind == "status" and not command_finished:
                        fail("LOCAL_LEADER_LOST")
                    continue
                if kind in outputs:
                    cap = request["limits"][kind + "_bytes"]
                    remaining = cap - result[kind + "_bytes"]
                    kept = data[:remaining]
                    if kept:
                        if outputs[kind].write(kept) != len(kept):
                            raise OSError("short output write")
                        result[kind + "_bytes"] += len(kept)
                    if len(data) > remaining:
                        result[kind + "_overflow"] = True
                        fail("LOCAL_" + kind.upper() + "_LIMIT")
                elif kind == "status":
                    status_buffer += data
                    if len(status_buffer) > 4096:
                        raise ValueError("leader status exceeds bound")
                    while b"\n" in status_buffer:
                        line, status_buffer = status_buffer.split(b"\n", 1)
                        row = json.loads(line)
                        if row["event"] == "command":
                            result["command"] = {"pid": row["pid"], "returncode": None,
                                                 "exit_observed": False}
                        elif row["event"] == "exit":
                            result["command"].update(returncode=row["returncode"], exit_observed=True)
                            command_finished = True
                            if row["returncode"] != 0:
                                fail("LOCAL_COMMAND_FAILED")
                        elif row["event"] == "launch_failed":
                            fail("LOCAL_COMMAND_LAUNCH_FAILED")
                            command_finished = True
                        elif row["event"] == "launch_refused":
                            fail(row["code"])
                            result["dispatch_refused"] = True
                            command_finished = True
                        elif row["event"] == "watchdog":
                            fail(row["code"])
        # No further signals are sent after reaping the leader: PID/PGID reuse
        # cannot target an unrelated process. Unknown/late survivors quarantine.
        result["leader_returncode"] = process.wait(timeout=request["limits"]["cleanup_s"])
        until = time.monotonic() + request["limits"]["cleanup_s"]
        while group_exists(process.pid) and time.monotonic() < until:
            time.sleep(0.02)
        result["group_empty"] = not group_exists(process.pid)
        if not result["group_empty"]:
            fail("LOCAL_CLEANUP_UNCONFIRMED")
    except BaseException as error:
        fail("LOCAL_GUARDIAN_FAILURE")
        result["guardian_error"] = type(error).__name__
        # The unreaped child still pins the group. Best effort cancellation is
        # not a cleanup receipt. The caller retains its pending state and claim.
        if process is not None and result["leader_returncode"] is None:
            try:
                signal_owned(signal.SIGKILL)
                result["leader_returncode"] = process.wait(timeout=1)
            except (OSError, subprocess.TimeoutExpired):
                pass
    finally:
        for fd in (control_read, control_write, status_read, status_write):
            if fd >= 0:
                os.close(fd)
        selector.close()
        for output in outputs.values():
            output.flush()
            os.fsync(output.fileno())
            output.close()
        save(directory / "result.json", result)


if __name__ == "__main__":
    directory = Path(sys.argv[2])
    request = json.loads((directory / "request.json").read_text())
    if sys.argv[1] == "leader":
        leader(request, int(sys.argv[3]), int(sys.argv[4]))
    else:
        guardian(directory, int(sys.argv[3]), request)
