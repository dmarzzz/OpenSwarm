"""Fault injection contracts only; native kernel evidence is separate."""
from contextlib import contextmanager
from dataclasses import replace
import asyncio
import errno
from pathlib import Path
import threading
from types import SimpleNamespace

import pytest

from openswarm.sandbox.firecracker import Artifact, Bootstrap, FirecrackerProvider, SandboxError, SandboxSpec
from openswarm.sandbox import timer_accounting as tc


@pytest.fixture
def harness(monkeypatch):
    events = []
    state = SimpleNamespace(alive=True, group="0::/\n", helper_count=1, fail=None,
                            descriptor_open=False, lock_entered=False, kwargs=None)
    provider = tc.TimerAccountingProvider(
        Artifact(Path("/opt/firecracker"), tc.REVIEWED_FIRECRACKER),
        Artifact(Path("/opt/jailer"), tc.REVIEWED_JAILER))
    spec = SandboxSpec("timer-test", Artifact(Path("/opt/kernel"), tc.REVIEWED_GUEST_KERNEL),
                       Artifact(Path("/opt/rootfs"), "a"*64), uid=200001, gid=200001, guest_cid=701)
    handle = Bootstrap(spec, provider.plan(spec), 100, "123")
    task = tc.KernelTask(200, "456", "kvm-pit/1")

    @contextmanager
    def creation_lock():
        events.append("lock-enter")
        state.lock_entered = True
        try:
            yield
        finally:
            state.lock_entered = False
            events.append("lock-exit")

    def boot(self, actual_spec, timeout_s, **kwargs):
        assert actual_spec is spec and state.lock_entered
        state.kwargs = kwargs
        self._active[spec.vm_id] = handle
        events.append("boot")
        return handle

    def pin(self, value):
        assert value is handle
        events.append("pin")
        if state.fail == "duplicate":
            raise PermissionError(errno.EPERM, "duplication denied")
        state.descriptor_open = True
        return 1234

    def snapshot():
        if "boot" not in events or not state.alive:
            return set()
        return {task, tc.KernelTask(201, "457", "kvm-pit/1")} if state.helper_count == 2 else ({task} if state.helper_count else set())

    def place(actual_task, value):
        assert state.descriptor_open and value is handle and actual_task is task
        events.append("place")
        if state.fail == "place":
            raise OSError("cgroup write denied")
        state.group = "0::/openswarm/timer-test\n"
        if state.fail == "cancel-after-place":
            raise KeyboardInterrupt("injected launch cancellation")

    def close(fd):
        assert fd == 1234 and state.descriptor_open
        state.descriptor_open = False
        events.append("close")
        if state.fail == "close":
            raise OSError(errno.EINTR, "late Linux close error")
        if state.fail == "readback-after-close":
            state.group = "0::/\n"

    def teardown(self, value, *, timeout_s, emergency):
        assert value is handle and not state.descriptor_open
        events.append("emergency" if emergency else "stop")
        state.alive = state.fail == "helper-remains"
        final = self._verify_final_teardown(value)
        self._active.pop(spec.vm_id)
        result = {"vmm_gone": True, "cgroup_empty": True, "guest_cohort_proof": False, **final}
        self._teardowns[spec.vm_id] = (handle, result)
        return result

    monkeypatch.setattr(tc.platform, "release", lambda: tc.REVIEWED_HOST_KERNEL)
    monkeypatch.setattr(tc, "_creation_lock", creation_lock)
    monkeypatch.setattr(tc, "_pin_vm_fd", pin)
    monkeypatch.setattr(tc, "_snapshot", snapshot)
    monkeypatch.setattr(tc, "_place_helper", place)
    monkeypatch.setattr(tc, "_helper_group", lambda actual: state.group)
    monkeypatch.setattr(tc, "_same", lambda actual: state.alive)
    monkeypatch.setattr(tc.os, "close", close)
    monkeypatch.setattr(FirecrackerProvider, "bootstrap", boot)
    monkeypatch.setattr(FirecrackerProvider, "_verify_host_process", lambda *a, **k: None)
    monkeypatch.setattr(FirecrackerProvider, "_teardown", teardown)
    return provider, spec, handle, task, state, events


def test_pin_closed_before_publication_and_before_teardown(harness):
    provider, spec, handle, _, state, events = harness
    assert provider.bootstrap(spec) is handle
    assert events == ["lock-enter", "boot", "pin", "place", "close", "lock-exit"]
    assert not state.descriptor_open
    assert provider.timer_evidence(handle)["placement_pin_closed_before_publication"] is True
    result = provider.emergency_stop(handle)
    assert result["kernel_timer"]["helper_gone"] is True
    assert provider.teardown_proof(handle) == result


def test_restore_uses_same_pinned_ownership_path(harness):
    provider, spec, handle, _, state, _ = harness
    snapshot = object()
    assert provider.bootstrap(spec, _restore=snapshot) is handle
    assert state.kwargs == {"_restore": snapshot}
    assert provider.timer_evidence(handle)["pid"] == 200


@pytest.mark.parametrize("failure,exception", [
    ("duplicate", PermissionError), ("place", OSError),
    ("cancel-after-place", KeyboardInterrupt), ("close", OSError),
])
def test_failure_or_cancellation_closes_before_kill_and_never_publishes(harness, failure, exception):
    provider, spec, _, _, state, events = harness
    state.fail = failure
    with pytest.raises(exception) as caught:
        provider.bootstrap(spec)
    assert events[-2:] == ["emergency", "lock-exit"]
    assert not state.descriptor_open and not provider._timer_owners and not provider._timer_pending
    assert not provider._active
    assert events.count("close") == (0 if failure == "duplicate" else 1)
    assert caught.value.sandbox_cleanup["kernel_timer"]["helper_gone"] is True
    assert caught.value.sandbox_cleanup["complete"] is True


@pytest.mark.parametrize("count", [0, 2])
def test_ambiguous_or_missing_helper_never_gets_moved(harness, count):
    provider, spec, _, _, state, events = harness
    state.helper_count = count
    with pytest.raises(SandboxError, match="ambiguous"):
        provider.bootstrap(spec)
    assert "place" not in events and events.index("close") < events.index("emergency")


def test_live_membership_drift_blocks_every_admission_check(harness):
    provider, spec, handle, _, state, _ = harness
    provider.bootstrap(spec)
    state.group = "0::/\n"
    with pytest.raises(SandboxError, match="identity or cgroup"):
        provider._verify_host_process(handle)
    with pytest.raises(SandboxError, match="identity or cgroup"):
        provider.timer_evidence(handle)
    # Drift must not prevent the independently owned VMM kill.
    assert provider.emergency_stop(handle)["vmm_gone"]


def test_copied_handle_is_not_timer_ownership(harness):
    provider, spec, handle, _, _, _ = harness
    provider.bootstrap(spec)
    copied = replace(handle)
    with pytest.raises(SandboxError, match="exact handle"):
        provider._verify_host_process(copied)
    with pytest.raises(SandboxError, match="unknown"):
        provider.emergency_stop(copied)
    assert provider._active[spec.vm_id] is handle


def test_emergency_does_not_acquire_creation_or_guest_locks(harness, monkeypatch):
    provider, spec, handle, _, _, events = harness
    provider.bootstrap(spec)
    lock = threading.Lock()
    lock.acquire()
    handle.runtime = SimpleNamespace(_lock=lock)
    monkeypatch.setattr(tc, "_creation_lock", lambda: pytest.fail("emergency entered creation lock"))
    result = []
    worker = threading.Thread(target=lambda: result.append(provider.emergency_stop(handle)))
    worker.start()
    worker.join(timeout=1)
    lock.release()
    assert not worker.is_alive() and result[0]["kernel_timer"]["helper_gone"]
    assert events[-1] == "emergency"


def test_surviving_helper_preserves_failure_but_not_complete_proof(harness):
    provider, spec, handle, _, state, _ = harness
    provider.bootstrap(spec)
    state.fail = "helper-remains"
    with pytest.raises(SandboxError, match="still present"):
        provider.emergency_stop(handle)
    assert spec.vm_id not in provider._teardowns
    evidence = provider.timer_failure_evidence(handle)
    assert evidence["complete"] is False and evidence["host_teardown"]["vmm_gone"] is True
    evidence["complete"] = True
    assert provider.timer_failure_evidence(handle)["complete"] is False
    assert provider.teardown_proof(handle) is None


@pytest.mark.parametrize("exception", [PermissionError, OSError, KeyboardInterrupt])
def test_timer_readback_error_never_publishes_base_teardown(harness, monkeypatch, exception):
    from openswarm.onebox import retained_teardown

    provider, spec, handle, _, _, _ = harness
    provider.bootstrap(spec)

    def failed_readback(task):
        raise exception("injected timer readback failure")

    monkeypatch.setattr(tc, "_same", failed_readback)
    with pytest.raises(exception):
        provider.emergency_stop(handle)
    assert provider._active[spec.vm_id] is handle
    assert spec.vm_id not in provider._teardowns
    assert retained_teardown(provider, handle) is None
    evidence = provider.timer_failure_evidence(handle)
    assert evidence["host_teardown"]["vmm_gone"] is True
    assert evidence["helper_gone"] is None and evidence["complete"] is False
    assert evidence["verification_error"] == exception.__name__


def test_concurrent_observer_cannot_see_vmm_only_success(harness, monkeypatch):
    from openswarm.onebox import retained_teardown

    provider, spec, handle, _, _, _ = harness
    provider.bootstrap(spec)
    entered, release = threading.Event(), threading.Event()
    original = FirecrackerProvider._teardown

    def pause_after_base_publication(self, *args, **kwargs):
        result = original(self, *args, **kwargs)
        entered.set()
        assert release.wait(2)
        return result

    monkeypatch.setattr(FirecrackerProvider, "_teardown", pause_after_base_publication)
    result = []
    worker = threading.Thread(target=lambda: result.append(provider.emergency_stop(handle)))
    worker.start()
    try:
        assert entered.wait(2)
        assert spec.vm_id in provider._teardowns  # Base receipt really is visible internally.
        assert retained_teardown(provider, handle) is None
        assert not provider._timer_teardowns
    finally:
        release.set()
        worker.join(timeout=2)
    assert not worker.is_alive()
    assert result[0]["kernel_timer"]["helper_gone"] is True
    assert provider.teardown_proof(handle) == result[0]


def test_unreviewed_kernel_refused_before_creation(harness, monkeypatch):
    provider, spec, _, _, _, events = harness
    monkeypatch.setattr(tc.platform, "release", lambda: "unreviewed")
    with pytest.raises(SandboxError, match="reviewed"):
        provider.bootstrap(spec)
    assert events == []


def test_final_readback_failure_never_publishes_or_recloses_pin(harness):
    provider, spec, _, _, state, events = harness
    state.fail = "readback-after-close"
    with pytest.raises(SandboxError, match="identity or cgroup"):
        provider.bootstrap(spec)
    assert events.count("close") == 1
    assert events[-2:] == ["emergency", "lock-exit"]
    assert not provider._timer_owners and not provider._active


def test_foreign_thread_cannot_kill_provisional_handle(harness, monkeypatch):
    provider, spec, handle, _, _, _ = harness
    original_pin = tc._pin_vm_fd
    errors = []

    def pin(self, value):
        def foreign_stop():
            try:
                provider.emergency_stop(handle)
            except SandboxError as error:
                errors.append(str(error))

        worker = threading.Thread(target=foreign_stop)
        worker.start()
        worker.join(timeout=1)
        assert not worker.is_alive()
        return original_pin(self, value)

    monkeypatch.setattr(tc, "_pin_vm_fd", pin)
    assert provider.bootstrap(spec) is handle
    assert errors == ["unknown or unpublished timer teardown handle"]
    assert provider.emergency_stop(handle)["kernel_timer"]["helper_gone"]


def test_failed_unpublished_cleanup_preserves_shared_fence_retention_marker(harness, monkeypatch):
    provider, spec, handle, _, state, events = harness
    state.fail = "place"

    def failed_cleanup(*args, **kwargs):
        assert not state.descriptor_open
        raise SandboxError("injected host death readback failure")

    monkeypatch.setattr(FirecrackerProvider, "_teardown", failed_cleanup)
    with pytest.raises(OSError, match="cgroup write denied") as caught:
        provider.bootstrap(spec)
    assert any(note.startswith("Cleanup not fully proven:") for note in caught.value.__notes__)
    assert provider._active[spec.vm_id] is handle
    assert not provider._timer_owners and events.count("close") == 1


@pytest.mark.parametrize("failure", ["survivor", "readback-error", "ambiguous-survivor"])
async def test_unpublished_timer_uncertainty_retains_fence_marker_and_incomplete_evidence(
        harness, monkeypatch, failure):
    from openswarm.onebox import acquire, retained_teardown

    provider, spec, handle, task, state, events = harness
    state.fail = "place"
    foreign = tc.KernelTask(201, "457", "kvm-pit/1")
    original_snapshot = tc._snapshot

    def snapshot():
        if "emergency" in events:
            if failure == "readback-error":
                raise PermissionError("injected post-cleanup timer discovery failure")
            return {foreign} if failure == "ambiguous-survivor" else {task}
        return original_snapshot()

    if failure == "ambiguous-survivor":
        state.helper_count = 2
    monkeypatch.setattr(tc, "_snapshot", snapshot)
    if failure == "survivor":
        monkeypatch.setattr(tc, "_same", lambda _: True)
    with pytest.raises((OSError, SandboxError)) as caught:
        await acquire(asyncio.to_thread(provider.bootstrap, spec),
                      lambda _: pytest.fail("failed launch must not publish a handle"))
    # The actual runner acquisition wrapper must preserve this exact marker
    # consumed by onebox's failed-acquire branch to keep guests_dead false.
    assert any("Cleanup not fully proven" in note
               for note in getattr(caught.value, "__notes__", []))
    evidence = caught.value.sandbox_cleanup
    assert evidence["complete"] is False
    assert evidence["host_teardown"]["vmm_gone"] is True
    assert provider.timer_failure_evidence(handle) == evidence
    assert retained_teardown(provider, handle) is None
    assert provider._active[spec.vm_id] is handle and not state.descriptor_open
    if failure == "ambiguous-survivor":
        assert "place" not in events
        assert evidence["identified_helper"] is None
        assert evidence["new_helpers_remaining"] == [tc.asdict(foreign)]
    elif failure == "survivor":
        assert evidence["helper_gone"] is False
    else:
        assert evidence["helper_gone"] is True
        assert "new_helpers_remaining" not in evidence
        assert evidence["verification_error"] == "PermissionError"


def test_base_bootstrap_exception_cleanup_also_gets_timer_readback(harness, monkeypatch):
    provider, spec, handle, task, state, events = harness

    def failed_bootstrap(self, actual_spec, timeout_s, **kwargs):
        self._active[spec.vm_id] = handle
        events.append("boot")
        error = SandboxError("base bootstrap failed after creating PIT")
        try:
            error.sandbox_cleanup = self.stop(handle)
        except BaseException as cleanup_error:
            error.add_note("Cleanup not fully proven; operator recovery required: " + str(cleanup_error))
        raise error

    monkeypatch.setattr(FirecrackerProvider, "bootstrap", failed_bootstrap)
    monkeypatch.setattr(tc, "_snapshot", lambda: {task} if "boot" in events else set())
    with pytest.raises(SandboxError, match="base bootstrap failed") as caught:
        provider.bootstrap(spec)
    assert any("Cleanup not fully proven" in note for note in caught.value.__notes__)
    assert caught.value.sandbox_cleanup["complete"] is False
    assert provider.timer_failure_evidence(handle)["new_helpers_remaining"] == [tc.asdict(task)]
    assert "pin" not in events and not state.descriptor_open


def test_unpublished_host_cleanup_failure_keeps_exact_handle_recoverable(harness, monkeypatch):
    provider, spec, handle, _, state, _ = harness
    state.fail = "place"
    teardown = FirecrackerProvider._teardown
    with monkeypatch.context() as fault:
        def failed_cleanup(*args, **kwargs):
            raise SandboxError("injected host readback failure before timer hook")
        fault.setattr(FirecrackerProvider, "_teardown", failed_cleanup)
        with pytest.raises(OSError) as caught:
            provider.bootstrap(spec)
        assert caught.value.sandbox_cleanup["host_teardown"] is None
        assert provider.timer_failure_evidence(handle)["verification_error"] == "HostCleanupIncomplete"
        baseline = provider._timer_baselines[spec.vm_id]
        with pytest.raises(SandboxError, match="already owned"):
            provider.bootstrap(spec)
        assert provider._timer_baselines[spec.vm_id] is baseline
    assert FirecrackerProvider._teardown is teardown
    state.fail = None
    assert provider.emergency_stop(handle)["complete"]
    assert provider.teardown_proof(handle)["kernel_timer"]["helper_gone"]


@pytest.mark.parametrize("readback_error", [False, True])
def test_failure_before_handle_retains_ambiguous_helper_evidence_and_marker(harness, monkeypatch, readback_error):
    provider, spec, _, task, _, events = harness

    def failed_bootstrap(*args, **kwargs):
        events.append("boot")
        raise SandboxError("jailer failed before owned handle")

    def snapshot():
        if "boot" not in events:
            return set()
        if readback_error:
            raise PermissionError("injected discovery readback failure")
        return {task}

    monkeypatch.setattr(FirecrackerProvider, "bootstrap", failed_bootstrap)
    monkeypatch.setattr(tc, "_snapshot", snapshot)
    with pytest.raises(SandboxError, match="jailer failed") as caught:
        provider.bootstrap(spec)
    assert any("Cleanup not fully proven" in note for note in caught.value.__notes__)
    evidence = provider.launch_failure_evidence(spec.vm_id)
    assert evidence == caught.value.sandbox_cleanup and not evidence["complete"]
    assert evidence["host_teardown"] is None and evidence["identified_helper"] is None
    assert "place" not in events and not provider._active
    if not readback_error:
        assert evidence["new_helpers_remaining"] == [tc.asdict(task)]
    evidence["complete"] = True
    assert not provider.launch_failure_evidence(spec.vm_id)["complete"]
    with pytest.raises(SandboxError, match="already owned"):
        provider.bootstrap(spec)


@pytest.mark.parametrize("ingredient", ["firecracker", "jailer", "kernel"])
def test_unreviewed_binary_refused_before_creation(harness, ingredient):
    provider, spec, _, _, _, events = harness
    foreign = Artifact(Path("/foreign"), "f" * 64)
    if ingredient == "kernel":
        spec = replace(spec, kernel=foreign)
    else:
        setattr(provider, ingredient, foreign)
    with pytest.raises(SandboxError, match="reviewed"):
        provider.bootstrap(spec)
    assert events == []
