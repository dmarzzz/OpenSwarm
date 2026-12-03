"""Exercise the real base teardown ordering without claiming a native VM proof."""
from dataclasses import replace
import os
from pathlib import Path
import threading
from types import SimpleNamespace

import pytest

from openswarm.sandbox import firecracker as fc
from openswarm.sandbox import timer_accounting as tc


@pytest.fixture
def owned(tmp_path, monkeypatch):
    artifact = fc.Artifact(Path("/fixture"), "a" * 64)
    provider = tc.TimerAccountingProvider(artifact, artifact)
    spec = fc.SandboxSpec("timer-order", artifact, artifact, 200001, 200001, 701)
    handle = fc.Bootstrap(spec, replace(provider.plan(spec), cgroup=tmp_path), 123, "1",
                          pidfd=os.open(os.devnull, os.O_RDONLY))
    for name, value in {"cgroup.kill": "0", "cgroup.procs": "", "cgroup.events": "populated 0\n"}.items():
        (tmp_path / name).write_text(value)
    provider._active[spec.vm_id] = handle
    task = tc.KernelTask(200, "2", "kvm-pit/1")
    provider._timer_owners[spec.vm_id] = tc.TimerOwnership(handle, task, tmp_path)
    calls = []

    def release(lease):
        assert calls[-1] == "timer-verified"
        assert provider.teardown_proof(handle) is None
        os.fstat(handle.pidfd)
        calls.append("network-release")
        return {"released": True}

    handle.network_owner = SimpleNamespace(release=release)
    handle.network_lease = object()
    monkeypatch.setattr(fc.signal, "pidfd_send_signal", lambda *args: calls.append("pidfd-kill"), raising=False)
    monkeypatch.setattr(fc, "_process_start_time", lambda _: "gone")
    monkeypatch.setattr(tc, "_same", lambda _: False)
    final = provider._verify_final_teardown

    def verified(value):
        assert value is handle and provider._active[spec.vm_id] is value
        assert provider.teardown_proof(value) is None and not provider._teardowns
        assert calls == ["pidfd-kill"]
        assert (tmp_path / "cgroup.kill").read_text() == "1"
        result = final(value)
        calls.append("timer-verified")
        return result

    monkeypatch.setattr(provider, "_verify_final_teardown", verified)
    yield provider, handle, calls
    if handle.pidfd is not None:
        os.close(handle.pidfd)


@pytest.mark.parametrize("emergency", [False, True])
def test_timer_hook_precedes_network_close_and_success_cache(owned, emergency):
    provider, handle, calls = owned
    fd = handle.pidfd
    result = provider.emergency_stop(handle) if emergency else provider.stop(handle)
    assert calls == ["pidfd-kill", "timer-verified", "network-release"]
    assert result["complete"] and result["kernel_timer"]["helper_gone"]
    assert provider.teardown_proof(handle) == result
    assert not provider._active and handle.network_owner is None and handle.pidfd is None
    with pytest.raises(OSError):
        os.fstat(fd)


@pytest.mark.parametrize("exception", [PermissionError, KeyboardInterrupt])
def test_hook_failure_retains_network_pidfd_handle_and_can_recover(owned, monkeypatch, exception):
    provider, handle, calls = owned

    def failure(_):
        raise exception("injected final readback")

    monkeypatch.setattr(tc, "_same", failure)
    with pytest.raises(exception):
        provider.emergency_stop(handle)
    assert calls == ["pidfd-kill"]
    assert handle.network_owner is not None and provider._active[handle.spec.vm_id] is handle
    os.fstat(handle.pidfd)
    assert not provider._teardowns and provider.teardown_proof(handle) is None
    assert not provider.timer_failure_evidence(handle)["complete"]
    calls.clear()
    monkeypatch.setattr(tc, "_same", lambda _: False)
    assert provider.emergency_stop(handle)["complete"]
    assert calls == ["pidfd-kill", "timer-verified", "network-release"]


def test_concurrent_observer_sees_no_success_or_network_release_during_hook(owned, monkeypatch):
    provider, handle, calls = owned
    entered, release = threading.Event(), threading.Event()
    original = tc._same

    def paused(task):
        entered.set()
        assert release.wait(2)
        return original(task)

    monkeypatch.setattr(tc, "_same", paused)
    results, errors = [], []

    def stop():
        try:
            results.append(provider.emergency_stop(handle))
        except BaseException as error:
            errors.append(error)

    worker = threading.Thread(target=stop)
    worker.start()
    try:
        assert entered.wait(2)
        assert provider.teardown_proof(handle) is None and not provider._teardowns
        assert calls == ["pidfd-kill"] and handle.network_owner is not None
        os.fstat(handle.pidfd)
    finally:
        release.set()
        worker.join(2)
    assert not worker.is_alive() and not errors and results[0]["complete"]


def test_missing_host_death_never_enters_final_hook_or_releases_network(owned, monkeypatch):
    provider, handle, calls = owned
    (handle.plan.cgroup / "cgroup.procs").write_text("123\n")
    (handle.plan.cgroup / "cgroup.events").write_text("populated 1\n")
    monkeypatch.setattr(fc, "_process_start_time", lambda _: handle.start_time)
    with pytest.raises(fc.SandboxError, match="still present"):
        provider.emergency_stop(handle, timeout_s=.01)
    assert calls == ["pidfd-kill"] and handle.network_owner is not None
    assert not provider._teardowns and provider.teardown_proof(handle) is None
    os.fstat(handle.pidfd)
