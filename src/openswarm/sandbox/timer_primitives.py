"""Bounded Linux/x86 PIT identity and short-lived KVM lifetime primitives.

These helpers do not admit work or own a VM beyond their explicit call scope.
Only the strict provider combines them with reviewed kernel/VMM eligibility.
"""
from __future__ import annotations

from contextlib import contextmanager
import ctypes
from dataclasses import dataclass
import fcntl
import os
from pathlib import Path
import platform
import stat
import time

from .firecracker import SandboxError


PF_KTHREAD = 0x00200000
VM_FD_LINK = "anon_inode:kvm-vm"


@dataclass(frozen=True)
class KernelTask:
    pid: int
    start_time: str
    name: str


def _kernel_task(pid: int) -> KernelTask | None:
    raw = Path(f"/proc/{pid}/stat").read_text()
    end = raw.rfind(")")
    fields = raw[end + 2:].split()
    name = raw[raw.find("(") + 1:end]
    if not int(fields[6]) & PF_KTHREAD or not name.startswith("kvm-pit/"):
        return None
    return KernelTask(pid, fields[19], name)


def _snapshot() -> set[KernelTask]:
    result = set()
    # Scandir is incremental. Path.iterdir/listdir may allocate every entry
    # before a post-hoc cardinality check, defeating this discovery bound.
    with os.scandir("/proc") as entries:
        for index, entry in enumerate(entries):
            if index >= 32768:
                raise SandboxError("bounded timer discovery exceeded process limit")
            if not entry.name.isdigit():
                continue
            try:
                task = _kernel_task(int(entry.name))
            except (FileNotFoundError, ProcessLookupError):
                continue
            if task is not None:
                result.add(task)
    return result


def _unique_new(before: set[KernelTask], after: set[KernelTask]) -> KernelTask:
    candidates = after - before
    if len(candidates) != 1:
        raise SandboxError(f"ambiguous PIT ownership: {len(candidates)} new kernel tasks")
    return candidates.pop()


@contextmanager
def _creation_lock():
    if platform.system() != "Linux" or platform.machine() != "x86_64" or os.geteuid() != 0:
        raise SandboxError("timer lifetime proof requires root on Linux x86_64")
    parent = Path("/run")
    parent_stat = parent.lstat()
    if not stat.S_ISDIR(parent_stat.st_mode) or parent_stat.st_uid != 0 or parent_stat.st_mode & 0o022:
        raise SandboxError("untrusted timer lock parent")
    fd = os.open(parent / "openswarm-kvm-pit.lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or stat.S_IMODE(info.st_mode) != 0o600:
            raise SandboxError("untrusted timer lock inode")
        deadline = time.monotonic() + 10
        while True:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if time.monotonic() >= deadline:
                    raise SandboxError("timer creation lock timeout") from None
                time.sleep(.02)
        yield
    finally:
        os.close(fd)


def _pin_vm_fd(provider, handle) -> int:
    provider._verify_host_process(handle)
    descriptors = []
    with os.scandir(f"/proc/{handle.pid}/fd") as entries:
        for index, entry in enumerate(entries):
            if index >= 4096:
                raise SandboxError("bounded VM descriptor discovery exceeded file limit")
            try:
                if os.readlink(entry.path) == VM_FD_LINK:
                    descriptors.append(int(entry.name))
            except FileNotFoundError:
                continue
    if len(descriptors) != 1 or handle.pidfd is None:
        raise SandboxError("owned process has ambiguous KVM VM file descriptors")
    # Linux x86_64 __NR_pidfd_getfd=438. This diagnostic rejects other ABIs.
    libc = ctypes.CDLL(None, use_errno=True)
    libc.syscall.restype = ctypes.c_long
    fd = libc.syscall(ctypes.c_long(438), ctypes.c_int(handle.pidfd),
                      ctypes.c_int(descriptors[0]), ctypes.c_uint(0))
    if fd < 0:
        raise OSError(ctypes.get_errno(), "pidfd_getfd owned KVM VM file")
    try:
        if os.readlink(f"/proc/self/fd/{fd}") != VM_FD_LINK:
            raise SandboxError("duplicated descriptor is not a KVM VM file")
        provider._verify_host_process(handle)
        return fd
    except BaseException:
        os.close(fd)
        raise


def _same(task: KernelTask) -> bool:
    try:
        return _kernel_task(task.pid) == task
    except (FileNotFoundError, ProcessLookupError):
        return False
