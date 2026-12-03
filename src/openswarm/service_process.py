"""Bounded local service supervision with fixed UID roles and private launch pipes."""
from __future__ import annotations

import asyncio
import ctypes
import os
from pathlib import Path
import resource
import signal
import sys
import time

from .guest_executor import _rpc
from .capacity import SERVICE_LEAF_MEMORY_BYTES
from .journal import encode
from .replay import _decode
from .sandbox.firecracker import _process_start_time
from .service_cgroup import ServiceCgroup

UIDS = {"world": 65010, "edge": 65011, "recorder": 65013, "scorer": 65014, "runner": 65015}
STATUS = ("Uid", "Gid", "Groups", "CapInh", "CapPrm", "CapEff", "CapAmb", "NoNewPrivs", "Seccomp")
NOFILE = {"world": 512, "edge": 4096, "recorder": 256, "scorer": 256, "runner": 256}


def process_limits(role):
    # Edge: <=1024 admitted inbound connections, at most one world socket per
    # active request, <=128 pooled model sockets, and accept/control headroom.
    # World: <=256 admitted clients plus listener, journal and control files.
    return {"RLIMIT_CORE": 0, "RLIMIT_NOFILE": NOFILE[role], "RLIMIT_NPROC": 128,
            "RLIMIT_AS": SERVICE_LEAF_MEMORY_BYTES}


def recording_terminal(role, result):
    """Bind recorder/scorer results to the process that produced the envelope."""
    if role not in {'recorder', 'scorer'}:
        raise ValueError('unknown recording role')
    return {**result, 'kind': role + '-terminal', 'uid': os.geteuid(), 'pid': os.getpid()}


def read_limits(pid, role):
    values = {}
    for name, expected in process_limits(role).items():
        soft, hard = resource.prlimit(pid, getattr(resource, name))
        if (soft, hard) != (expected, expected):
            raise RuntimeError("service resource limit readback differs")
        values[name] = {"soft": soft, "hard": hard}
    return values


def read_status(pid, uid, groups):
    values = {key: value.strip() for line in Path(f"/proc/{pid}/status").read_text().splitlines()
              if ":" in line for key, value in [line.split(":", 1)] if key in STATUS}
    if any([int(n) for n in values[key].split()] != [uid] * 4 for key in ("Uid", "Gid")):
        raise RuntimeError("service identity readback differs")
    if sorted(map(int, values["Groups"].split())) != sorted(groups) or values["NoNewPrivs"] != "1":
        raise RuntimeError("service groups or privilege boundary differs")
    if any(int(values[key], 16) for key in ("CapInh", "CapPrm", "CapEff", "CapAmb")):
        raise RuntimeError("service retained active capabilities")
    return values


class ServiceProcess:
    def __init__(self, role, process, evidence, cohort, pidfd):
        self.role, self.process, self.evidence = role, process, evidence
        self.cohort, self.pidfd = cohort, pidfd
        self.queue = asyncio.Queue()
        self.stderr = bytearray()
        self.closed = False
        self.close_attempts = 0
        self.tasks = [asyncio.create_task(self._stdout()), asyncio.create_task(self._stderr())]

    @classmethod
    async def start(cls, role, directory, spec, evidence, *, recorder_group=False, retain=None,
                    worker_kind=None):
        if role not in UIDS or os.geteuid() != 0 or sys.platform != "linux":
            raise RuntimeError("service launch requires Linux root and a fixed service role")
        groups = [UIDS["recorder"]] if recorder_group and role == "world" else []
        if worker_kind is not None and (worker_kind != 'guest-world' or role not in {'world', 'recorder', 'scorer'}):
            raise ValueError('unknown fixed service worker kind')
        if worker_kind == 'guest-world':
            if recorder_group:
                raise ValueError('guest-world roles use their fixed recording read group')
            groups = [UIDS['scorer']] if role == 'recorder' else []
        arguments = [] if worker_kind is None else [worker_kind]
        raw = encode(spec)
        if len(raw) > 1 << 20:
            raise ValueError("service launch record exceeds its bound")
        uid = UIDS[role]
        cohort = ServiceCgroup.create(role)
        try:
            process = await asyncio.create_subprocess_exec(
                sys.executable, "-m", "openswarm.service_process", role, *arguments,
                user=uid, group=uid, extra_groups=groups, cwd=directory, start_new_session=True,
                stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
                env={"PATH": "/usr/bin:/bin", "PYTHONPATH": str(Path(__file__).resolve().parents[1]),
                     "PYTHONDONTWRITEBYTECODE": "1", "LANG": "C.UTF-8"}, limit=1 << 20)
        except BaseException:
            cohort.remove()
            raise
        child = cls(role, process, evidence, cohort, None)
        if retain is not None:
            retain(child)
        try:
            start_time = _process_start_time(process.pid)
            child.pidfd = os.pidfd_open(process.pid)
            if process.returncode is not None or _process_start_time(process.pid) != start_time:
                raise RuntimeError('service leader changed before pidfd association')
            ready = await child.line()
            if ready != {"kind": "service-process-ready", "role": role, "pid": process.pid}:
                raise RuntimeError("unexpected service startup record")
            status = read_status(process.pid, uid, groups)
            limits = read_limits(process.pid, role)
            if process.returncode is not None or _process_start_time(process.pid) != start_time:
                raise RuntimeError('service leader exited before cgroup attachment')
            cgroup = cohort.attach(process.pid)
            if process.returncode is not None or _process_start_time(process.pid) != start_time:
                raise RuntimeError('service leader changed during cgroup attachment')
            evidence.event({"kind": "service-start", "role": role, "pid": process.pid,
                            "status": status, "limits": limits, "cgroup": cgroup})
            process.stdin.write(raw)
            await process.stdin.drain()
            process.stdin.close()
            await process.stdin.wait_closed()
            return child
        except BaseException as error:
            try:
                await child.close()
            except Exception as cleanup_error:
                error.add_note('Service startup cleanup unverified: ' + type(cleanup_error).__name__)
            raise

    async def _stdout(self):
        size = 0
        try:
            while raw := await self.process.stdout.readline():
                size += len(raw)
                if size > 1 << 20 or not raw.endswith(b"\n"):
                    raise RuntimeError("service output exceeds its framing bound")
                await self.queue.put(_decode(raw))
        except Exception as error:
            await self.queue.put(error)
            self.signal(signal.SIGKILL)
        finally:
            await self.queue.put(None)

    async def _stderr(self):
        while raw := await self.process.stderr.read(8192):
            if len(self.stderr) + len(raw) > 65536:
                self.signal(signal.SIGKILL)
                raise RuntimeError("service diagnostic output exceeds its bound")
            self.stderr.extend(raw)

    async def line(self, timeout=30):
        value = await asyncio.wait_for(self.queue.get(), timeout)
        if isinstance(value, Exception):
            raise value
        if value is None or type(value) is not dict:
            raise RuntimeError("service closed or corrupted its evidence channel")
        return value

    def signal(self, signum=signal.SIGTERM):
        # Never signal a numeric process group: the leader may already be dead
        # and its PID reused. This descriptor denotes only the original leader.
        if self.pidfd is not None:
            try:
                signal.pidfd_send_signal(self.pidfd, signum)
            except ProcessLookupError:
                pass

    async def _leader_exit(self, timeout):
        # asyncio Process.wait can itself wait for pipe EOF after leader death.
        # Poll its already-reaped returncode before draining inherited pipes.
        deadline = time.monotonic() + timeout
        while self.process.returncode is None:
            if time.monotonic() >= deadline:
                raise TimeoutError('service leader did not exit')
            await asyncio.sleep(.02)

    async def _readers(self):
        try:
            return await asyncio.wait_for(asyncio.gather(*self.tasks, return_exceptions=True), 3)
        except TimeoutError:
            for task in self.tasks:
                task.cancel()
            await asyncio.gather(*self.tasks, return_exceptions=True)
            raise RuntimeError('service evidence pipes did not close after cohort kill') from None

    async def finish(self, timeout=30):
        await self._leader_exit(timeout)
        proof = await _rpc(self.cohort.kill)
        code = await asyncio.wait_for(self.process.wait(), 5)
        readers = await self._readers()
        trailing = []
        while not self.queue.empty():
            trailing.append(self.queue.get_nowait())
        if (code != 0 or trailing != [None] or not proof['empty_before_kill']
                or any(isinstance(value, BaseException) for value in readers)):
            raise RuntimeError("service did not terminate cleanly")
        return code

    async def close(self):
        if self.closed:
            return
        self.close_attempts += 1
        errors = []
        proof = None
        if self.process.stdin is not None:
            # A startup failure before pidfd/cgroup attachment leaves only the
            # trusted wrapper blocked on this pipe. EOF refuses its admission.
            self.process.stdin.close()
        try:
            self.signal()
            await self._leader_exit(10)
        except TimeoutError:
            pass
        except Exception as error:
            errors.append(error)
        # Kill the owned cohort even after a clean leader exit. Descendants may
        # have inherited streams or changed process/session IDs.
        try:
            proof = await _rpc(self.cohort.kill)
        except Exception as error:
            errors.append(error)
            self.signal(signal.SIGKILL)
        try:
            await asyncio.wait_for(self.process.wait(), 5)
        except Exception as error:
            errors.append(error)
        try:
            results = await self._readers()
            errors.extend(value for value in results if isinstance(value, BaseException))
        except Exception as error:
            errors.append(error)
        if proof is not None and self.process.returncode is not None:
            try:
                self.cohort.remove()
                self.closed = True
                if self.pidfd is not None:
                    os.close(self.pidfd)
                    self.pidfd = None
            except Exception as error:
                errors.append(error)
        self.evidence.blob(f"service-{self.role}-{self.process.pid}-{self.close_attempts}.stderr", bytes(self.stderr))
        self.evidence.event({"kind": "service-stop", "role": self.role, "pid": self.process.pid,
                             "exit_code": self.process.returncode,
                             "cgroup": proof, "cgroup_removed": self.cohort.removed,
                             "reader_errors": [type(error).__name__ for error in errors]})
        if errors:
            raise RuntimeError('service cleanup was not fully proven') from errors[0]


def main():
    role = sys.argv[1]
    if role not in UIDS or os.geteuid() != UIDS[role]:
        raise RuntimeError("service must start under its assigned UID")
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(38, 1, 0, 0, 0) != 0:
        raise OSError(ctypes.get_errno(), "cannot disable privilege gain")
    for name, maximum in process_limits(role).items():
        resource.setrlimit(getattr(resource, name), (maximum, maximum))
    print(encode({"kind": "service-process-ready", "role": role, "pid": os.getpid()}).decode(), end="", flush=True)
    # Parent attaches and verifies our fresh cgroup before sending any bytes.
    # Block even worker imports until that admission and secret handoff occurs.
    if not sys.stdin.buffer.peek(1):
        raise RuntimeError('service launch pipe closed before admission')
    if len(sys.argv) == 3:
        if sys.argv[2] != 'guest-world' or role not in {'world', 'recorder', 'scorer'}:
            raise ValueError('unknown fixed service worker kind')
        from .guestworld.host_worker import main as guest_world_worker
        return guest_world_worker(role)
    if len(sys.argv) != 2:
        raise ValueError('invalid service dispatch arguments')
    if role == "world":
        from .service_worker import main as worker
        return worker()
    if role == "edge":
        from .edge_worker import main as worker
        return worker()
    if role == "runner":
        from .runner_worker import main as worker
        return worker()
    try:
        raw = sys.stdin.buffer.readline((1 << 20) + 1)
        if len(raw) > 1 << 20 or not raw.endswith(b"\n"):
            raise ValueError("invalid service instruction")
        spec = _decode(raw)
        if role == "recorder":
            from .recorder import record
            result = record(Path(spec["source"]), Path(spec["destination"]), timeout=spec["timeout"])
        else:
            from .recorder import verify_acknowledgement
            from .replay import check
            verify_acknowledgement(Path(spec["source"]))
            result = check(Path(spec["source"]))
        print(encode(recording_terminal(role, result)).decode(), end="", flush=True)
        return 0 if result["ok"] else 1
    except Exception as error:
        print(encode(recording_terminal(role, {"ok": False, "error": type(error).__name__})).decode(), end="", flush=True)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
