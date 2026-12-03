"""Ownership regressions for the root adapter; no fake-isolation claims."""
import asyncio
from types import SimpleNamespace
import threading

import pytest

from openswarm.guestworld.session import WorldSession


def session(tmp_path, provider, count=1):
    value = WorldSession(provider, {}, None, b"{}", {}, tmp_path / "world",
                         {"recorder": tmp_path}, None, None)
    value.handles = [SimpleNamespace(spec=SimpleNamespace(vm_id=f"world-{n}")) for n in range(count)]
    value.receipt["guests"] = [{"vm_id": h.spec.vm_id} for h in value.handles]
    return value


async def wait_thread_event(event):
    async with asyncio.timeout(2):
        while not event.is_set():
            await asyncio.sleep(.001)


async def test_cancelled_activation_drains_late_start_before_any_teardown(tmp_path):
    entered, release = threading.Event(), threading.Event()
    calls, active = [], set()

    class Transport:
        def __init__(self, number):
            self.number = number

        def start(self, bundle, *, deadline_s):
            calls.append(("start", self.number))
            entered.set()
            assert release.wait(3)
            active.add(self.number)
            return {"admitted": True}

        async def close(self):
            calls.append(("close", self.number))
            active.discard(self.number)
            return {"cohort_empty": True}

    def stop(handle):
        calls.append(("stop", handle.spec.vm_id))
        assert not active
        return {"vmm_gone": True, "cgroup_empty": True}

    provider = SimpleNamespace(teardown_proof=lambda _: None, stop=stop,
        runtime_control=lambda _: SimpleNamespace(wipe_scratch=lambda: {"wiped": True}))
    subject = session(tmp_path, provider, 2)
    subject.transports = [Transport(0), Transport(1)]
    activation = asyncio.create_task(subject.activate(deadline_s=120))
    try:
        await wait_thread_event(entered)
        activation.cancel()
        await asyncio.sleep(0)
        activation.cancel()
        await asyncio.sleep(0)
        assert not activation.done() and calls == [("start", 0)]
        release.set()
        with pytest.raises(asyncio.CancelledError):
            await activation
        assert active == {0} and calls == [("start", 0)]
        receipt = await subject.close()
        assert receipt["host_death_proven"] and receipt["errors"] == []
        assert not active
        assert calls == [("start", 0), ("close", 0), ("stop", "world-0"),
                         ("close", 1), ("stop", "world-1")]
    finally:
        release.set()
        await asyncio.gather(activation, return_exceptions=True)
        await subject.close()


async def test_repeated_cancellation_cannot_skip_broker_drain_or_duplicate_death(tmp_path):
    entered, release = asyncio.Event(), asyncio.Event()
    calls = []

    async def broker_close():
        calls.append("broker-enter")
        entered.set()
        await release.wait()
        calls.append("broker-drained")

    def stop(handle):
        calls.append("vmm-stop")
        return {"vmm_gone": True, "cgroup_empty": True}

    provider = SimpleNamespace(teardown_proof=lambda _: None, stop=stop,
        runtime_control=lambda _: SimpleNamespace(stop=lambda: {"cohort_empty": True},
                                                  wipe_scratch=lambda: {"wiped": True}))
    subject = session(tmp_path, provider)
    subject.broker = SimpleNamespace(close=broker_close, summary=lambda: {"drained": True})
    closing = asyncio.create_task(subject.close())
    try:
        await entered.wait()
        closing.cancel()
        await asyncio.sleep(0)
        closing.cancel()
        await asyncio.sleep(0)
        assert not closing.done() and calls == ["broker-enter"]
        release.set()
        result = await closing
        assert result["host_death_proven"] and result["errors"] == []
        assert calls == ["broker-enter", "broker-drained", "vmm-stop"]
        assert await subject.close() is result
        assert calls.count("vmm-stop") == 1
    finally:
        release.set()
        await asyncio.gather(closing, return_exceptions=True)
        await subject.close()


@pytest.mark.parametrize("emergency_fails", [False, True])
async def test_graceful_failure_never_becomes_success_and_unknown_death_keeps_fence_gate(tmp_path, emergency_fails):
    attempts = []

    def graceful(handle):
        attempts.append("graceful")
        raise RuntimeError("guest control proof missing")

    def emergency(handle):
        attempts.append("emergency")
        if emergency_fails:
            raise RuntimeError("host death still unknown")
        return {"vm_id": handle.spec.vm_id, "vmm_gone": True, "cgroup_empty": True,
                "guest_cohort_proof": False}

    provider = SimpleNamespace(teardown_proof=lambda _: None, stop=graceful, emergency_stop=emergency,
        runtime_control=lambda _: SimpleNamespace(stop=lambda: {"cohort_empty": True},
                                                  wipe_scratch=lambda: {"wiped": True}))
    subject = session(tmp_path, provider)
    result = await subject.close()
    assert attempts == ["graceful", "emergency"]
    assert result["host_death_proven"] is (not emergency_fails)
    assert bool(result["errors"])
    assert ("teardown" in result["guests"][0]) is (not emergency_fails)
