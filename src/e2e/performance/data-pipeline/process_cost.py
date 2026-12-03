"""Bounded Linux process accounting for trusted component experiments.

An owned child is left unreaped after exit while /proc/PID/io is read. Its PID
cannot be reused during that interval. wait4 then supplies CPU/RSS and reaps it.
Counters include waited-for descendants, protocol reads and executable startup;
rchar counts read-like syscalls, not mmap page touches or physical storage I/O.
No native latency qualification follows from this experimental helper.
The isolated Linux runner needs permission to inspect terminal /proc counters
(root on the calibrated Ubuntu guest); no host security policy is changed.
"""

import os
from pathlib import Path
import signal
import subprocess
import sys
import time

IO_FIELDS = frozenset(
    ("rchar", "wchar", "syscr", "syscw", "read_bytes", "write_bytes", "cancelled_write_bytes")
)
ENV = {"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "PYTHONDONTWRITEBYTECODE": "1"}


def parse_io(raw):
    """Refuse missing, duplicate, unknown or nonintegral kernel counters."""
    if not isinstance(raw, bytes) or len(raw) > 4096:
        raise ValueError("process I/O record type or bound")
    result = {}
    for line in raw.decode("ascii").splitlines():
        key, value = line.split(":", 1)
        value = value.strip()
        if key not in IO_FIELDS or key in result or not value.isdecimal():
            raise ValueError("process I/O counter shape")
        result[key] = int(value)
    if result.keys() != IO_FIELDS:
        raise ValueError("incomplete process I/O counters")
    return result


def measure(argv, *, stdout, stderr, stdin=subprocess.DEVNULL, timeout=90):
    """Run one trusted command, retain terminal counters, and stop its owned group.

    Output must be caller-owned files or inherited protocol descriptors, not
    PIPEs requiring parent drainage. This is not a general untrusted-job runner.
    Every exit path reaps the direct child and signals only its fresh group.
    The measured command must itself join any descendants before exit; surviving
    group members are stopped but cannot be treated as measured descendants.
    """
    if sys.platform != "linux" or not hasattr(os, "WNOWAIT"):
        raise RuntimeError("Linux waitid and /proc accounting required")
    if not 0 < timeout <= 120 or subprocess.PIPE in (stdin, stdout, stderr):
        raise ValueError("deadline or output drainage contract")
    child = None
    reaped = False
    interrupted = False
    timed_out = False
    previous = {}

    def stop(_sig, _frame):
        nonlocal interrupted
        interrupted = True

    start = time.monotonic_ns()
    deadline = time.monotonic() + timeout
    try:
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            previous[sig] = signal.signal(sig, stop)
        child = subprocess.Popen(
            argv, stdin=stdin, stdout=stdout, stderr=stderr, env=ENV, start_new_session=True
        )
        while True:
            ended = os.waitid(os.P_PID, child.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
            if interrupted or time.monotonic() >= deadline:
                timed_out = not interrupted
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                os.waitid(os.P_PID, child.pid, os.WEXITED | os.WNOWAIT)
                break
            if ended is not None:
                break
            time.sleep(0.01)
        elapsed = time.monotonic_ns() - start
        with Path(f"/proc/{child.pid}/io").open("rb") as stream:
            counters = parse_io(stream.read(4097))
        # Keep the leader unreaped until after the final group signal. Reaping
        # first would permit PID/group-ID reuse before cleanup.
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        _, status, usage = os.wait4(child.pid, 0)
        reaped = True
        child.returncode = os.waitstatus_to_exitcode(status)
        return {
            "pid": child.pid,
            "returncode": child.returncode,
            "timed_out": timed_out,
            "interrupted": interrupted,
            "wall_ns": elapsed,
            "user_s": usage.ru_utime,
            "system_s": usage.ru_stime,
            "peak_rss_kib": usage.ru_maxrss,
            "io": counters,
            "io_scope": "process and waited-for descendants; read-like syscalls include protocol",
        }
    finally:
        try:
            if child is not None and not reaped:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                _, status, _ = os.wait4(child.pid, 0)
                child.returncode = os.waitstatus_to_exitcode(status)
        finally:
            for sig, handler in previous.items():
                signal.signal(sig, handler)
