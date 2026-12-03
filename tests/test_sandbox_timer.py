"""Discovery decisions are unit tests, never actual kernel lifetime evidence."""
from pathlib import Path
from types import SimpleNamespace

import pytest

from openswarm.sandbox.firecracker import SandboxError
from openswarm.sandbox.timer_primitives import KernelTask, PF_KTHREAD, _kernel_task, _unique_new
from openswarm.sandbox import timer_primitives


def test_only_exactly_one_new_kernel_identity_is_a_candidate():
    previous = KernelTask(10, "100", "kvm-pit/1")
    new = KernelTask(20, "200", "kvm-pit/1")
    assert _unique_new({previous}, {previous, new}) == new
    with pytest.raises(SandboxError, match="0 new"):
        _unique_new({previous}, {previous})
    with pytest.raises(SandboxError, match="2 new"):
        _unique_new(set(), {previous, new})


def test_pid_reuse_is_a_different_identity():
    previous = KernelTask(10, "100", "kvm-pit/1")
    replaced = KernelTask(10, "200", "kvm-pit/1")
    assert _unique_new({previous}, {replaced}) == replaced


@pytest.mark.parametrize("name,flags,expected", [
    ("kvm-pit/1", PF_KTHREAD, KernelTask(42, "12345", "kvm-pit/1")),
    ("kvm-pit/1", 0, None),
    ("other", PF_KTHREAD, None),
])
def test_userspace_name_spoofing_cannot_be_a_kernel_candidate(monkeypatch, name, flags, expected):
    fields = ["S"] + ["0"] * 21
    fields[6], fields[19] = str(flags), "12345"
    monkeypatch.setattr(Path, "read_text", lambda self: f"42 ({name}) " + " ".join(fields))
    assert _kernel_task(42) == expected


def test_discovery_refuses_limit_before_materializing_unbounded_proc_entries(monkeypatch):
    class Entries:
        seen = 0
        closed = False

        def __enter__(self):
            return self

        def __exit__(self, *_):
            self.closed = True

        def __iter__(self):
            while True:
                self.seen += 1
                assert self.seen <= 32769, "discovery consumed entries beyond its bound"
                yield SimpleNamespace(name=str(self.seen))

    entries = Entries()
    inspected = []
    monkeypatch.setattr(timer_primitives.os, "scandir", lambda _: entries)
    monkeypatch.setattr(timer_primitives, "_kernel_task", lambda pid: inspected.append(pid))
    with pytest.raises(SandboxError, match="process limit"):
        timer_primitives._snapshot()
    assert len(inspected) == 32768 and entries.seen == 32769 and entries.closed


def test_vm_descriptor_discovery_is_bounded_before_duplication(monkeypatch):
    class Entries:
        seen = 0
        closed = False

        def __enter__(self):
            return self

        def __exit__(self, *_):
            self.closed = True

        def __iter__(self):
            while True:
                self.seen += 1
                assert self.seen <= 4097
                yield SimpleNamespace(path="/fake/fd", name=str(self.seen))

    entries = Entries()
    monkeypatch.setattr(timer_primitives.os, "scandir", lambda _: entries)
    monkeypatch.setattr(timer_primitives.os, "readlink", lambda _: "/ordinary")
    monkeypatch.setattr(timer_primitives.ctypes, "CDLL", lambda *args, **kwargs: pytest.fail("duplication attempted"))
    provider = SimpleNamespace(_verify_host_process=lambda _: None)
    with pytest.raises(SandboxError, match="file limit"):
        timer_primitives._pin_vm_fd(provider, SimpleNamespace(pid=123, pidfd=42))
    assert entries.seen == 4097 and entries.closed
