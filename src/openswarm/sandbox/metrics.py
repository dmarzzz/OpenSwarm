"""Host-read VMM resource samples, never guest or model supplied measurements.

Cgroup memory includes descendants and charged page cache. VmRSS/VmHWM are
the kernel's asynchronous process estimates; shared pages can be counted in
multiple VMMs. Neither field measures unique fleet memory. Peak is lifetime,
not a resettable per-episode peak. No kernel counters are modified here.
"""
from __future__ import annotations

from dataclasses import asdict, dataclass
import os
from pathlib import Path
import re
import time

from .firecracker import Bootstrap, FirecrackerProvider, SandboxError


def _read_at(directory: int, name: str) -> str:
    fd = os.open(name, os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW, dir_fd=directory)
    try:
        data = os.read(fd, 16385)
        if len(data) > 16384:
            raise SandboxError("resource counter exceeds read bound")
        return data.decode("ascii").strip()
    finally:
        os.close(fd)


def _integer(value: str) -> int:
    if not re.fullmatch(r"[0-9]{1,20}", value):
        raise SandboxError("invalid nonnegative kernel counter")
    return int(value)


def _counters(value: str) -> dict[str, int]:
    result = {}
    for line in value.splitlines():
        fields = line.split()
        if len(fields) != 2 or fields[0] in result:
            raise SandboxError("invalid or duplicate kernel resource counter")
        result[fields[0]] = _integer(fields[1])
    return result


def _status_bytes(value: str, name: str) -> int:
    lines = [line.split(":", 1)[1].strip() for line in value.splitlines()
             if line.startswith(name + ":")]
    if len(lines) != 1 or not re.fullmatch(r"[0-9]{1,20}\s+kB", lines[0]):
        raise SandboxError("missing or invalid process memory counter: " + name)
    return _integer(lines[0].split()[0]) * 1024


@dataclass(frozen=True)
class ResourceSample:
    vm_id: str
    pid: int
    process_start_time: str
    cgroup_device: int
    cgroup_inode: int
    observed_start_ns: int
    observed_end_ns: int
    cpu_usage_usec: int
    cpu_user_usec: int
    cpu_system_usec: int
    cpu_throttled_usec: int
    memory_current_bytes: int
    memory_peak_bytes: int
    process_rss_bytes: int
    process_hwm_bytes: int
    pids_current: int

    def as_dict(self) -> dict:
        return asdict(self)


def sample_resources(provider: FirecrackerProvider, handle: Bootstrap) -> ResourceSample:
    """Read an owned live handle, verify identity before and after bounded reads.

    Raises on missing evidence, PID/cgroup replacement, or provider ownership
    loss. The caller must serialize lifecycle operations with sampling.
    """
    if provider._active.get(handle.spec.vm_id) is not handle:
        raise SandboxError("resource sample requires an owned live VM")
    provider._verify_host_process(handle)
    started = time.monotonic_ns()
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC | os.O_NOFOLLOW
    cgroup = os.open(handle.plan.cgroup, flags)
    try:
        group_info = os.fstat(cgroup)
        proc = os.open(Path(f"/proc/{handle.pid}"), flags)
        try:
            status = _read_at(proc, "status")
            cpu = _counters(_read_at(cgroup, "cpu.stat"))
            required = {"usage_usec", "user_usec", "system_usec", "throttled_usec"}
            if not required <= cpu.keys():
                raise SandboxError("required cgroup CPU counters missing")
            memory = _integer(_read_at(cgroup, "memory.current"))
            peak = _integer(_read_at(cgroup, "memory.peak"))
            pids = _integer(_read_at(cgroup, "pids.current"))
            # The proc directory FD is bound to one process. Recheck its start
            # time too; the provider separately checks the current numeric PID.
            observed_start = _read_at(proc, "stat").rsplit(")", 1)[1].split()[19]
            if observed_start != handle.start_time:
                raise SandboxError("VMM changed during resource sample")
            provider._verify_host_process(handle)
            current_info = handle.plan.cgroup.stat(follow_symlinks=False)
            if (current_info.st_dev, current_info.st_ino) != (group_info.st_dev, group_info.st_ino) \
                    or provider._active.get(handle.spec.vm_id) is not handle:
                raise SandboxError("cgroup or VM ownership changed during resource sample")
            return ResourceSample(handle.spec.vm_id, handle.pid, handle.start_time,
                group_info.st_dev, group_info.st_ino, started, time.monotonic_ns(),
                cpu["usage_usec"], cpu["user_usec"], cpu["system_usec"], cpu["throttled_usec"],
                memory, peak, _status_bytes(status, "VmRSS"), _status_bytes(status, "VmHWM"), pids)
        finally:
            os.close(proc)
    finally:
        os.close(cgroup)


def resource_delta(before: ResourceSample, after: ResourceSample) -> dict:
    """CPU consumption across two samples of the same verified VMM/cgroup."""
    identity = ("vm_id", "pid", "process_start_time", "cgroup_device", "cgroup_inode")
    if any(getattr(before, k) != getattr(after, k) for k in identity):
        raise SandboxError("cannot compare resources across VMM or cgroup identities")
    elapsed_ns = after.observed_start_ns - before.observed_start_ns
    if elapsed_ns <= 0 or before.observed_end_ns > after.observed_start_ns:
        raise SandboxError("resource samples overlap or are not ordered")
    deltas = {}
    for name in ("cpu_usage_usec", "cpu_user_usec", "cpu_system_usec", "cpu_throttled_usec"):
        delta = getattr(after, name) - getattr(before, name)
        if delta < 0:
            raise SandboxError("cgroup CPU counter regressed")
        deltas[name] = delta
    return {"elapsed_seconds": elapsed_ns / 1e9, **deltas,
            "cpu_cores_used": deltas["cpu_usage_usec"] * 1000 / elapsed_ns,
            "memory_current_bytes": after.memory_current_bytes,
            "memory_lifetime_peak_bytes": after.memory_peak_bytes,
            "process_rss_bytes": after.process_rss_bytes,
            "process_lifetime_hwm_bytes": after.process_hwm_bytes,
            "sample_read_seconds": (after.observed_end_ns - after.observed_start_ns) / 1e9}
