import asyncio
import threading
from types import SimpleNamespace

import pytest

from openswarm.agents import nanocodex_episode
from openswarm.guest_executor import GuestExecutor


class Runtime:
    def __init__(self):
        self.log = []
        self.provider = SimpleNamespace(emergency_stop=lambda _: self.log.append("vmm-stop"))
        self.handle = object()

    def start_episode(self, *_args, **_kwargs):
        self.log.append("start")
        return SimpleNamespace(episode_id="root-id")

    def poll_episode(self, episode):
        self.log.append("poll")
        return {"state": "exited"}

    def finish_episode(self, episode):
        self.log.append("finish")
        return {"cohort_empty": True, "outcome": {"state": "exited", "exit_code": 0},
                "output_truncated": False, "stdout": b'\xff@@MAH fake proof', "stderr": b''}

    def stop(self):
        self.log.append("stop")
        return {"cohort_empty": True}


async def test_trusted_control_bytes_are_retained_before_return():
    runtime, retained = Runtime(), []
    executor = GuestExecutor(runtime, retained.append)
    result = await executor(nanocodex_episode("172.30.0.1", 8000, "prompt"))
    assert result.stdout == b'\xff@@MAH fake proof'
    assert retained == [result]
    assert runtime.log == ["start", "poll", "finish"]


async def test_cancellation_waits_for_late_start_before_stopping():
    class Delayed(Runtime):
        def start_episode(self, *_args, **_kwargs):
            entered.set()
            assert release.wait(2)
            self.log.append("start-finished")
            return SimpleNamespace(episode_id="late-start")
    entered, release = threading.Event(), threading.Event()
    runtime = Delayed()
    executor = GuestExecutor(runtime, lambda _: pytest.fail("cancelled output must not complete"))
    task = asyncio.create_task(executor(nanocodex_episode("172.30.0.1", 8000, "prompt")))
    try:
        async with asyncio.timeout(1):
            while not entered.is_set():
                await asyncio.sleep(.005)
        task.cancel()
        await asyncio.sleep(.02)
        task.cancel()  # Repeated cancellation cannot interrupt the drain.
        assert "stop" not in runtime.log
        release.set()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert runtime.log == ["start-finished", "stop"]
        assert executor.failed
        with pytest.raises(RuntimeError, match="failed"):
            await executor(nanocodex_episode("172.30.0.1", 8000, "prompt"))
    finally:
        release.set()
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)


async def test_broken_guest_control_also_kills_vmm():
    class Broken(Runtime):
        def poll_episode(self, episode):
            raise RuntimeError("control lost")
        def stop(self):
            self.log.append("stop-failed")
            raise RuntimeError("control still lost")
    runtime = Broken()
    with pytest.raises(RuntimeError, match="control lost") as caught:
        await GuestExecutor(runtime, lambda _: None)(nanocodex_episode("172.30.0.1", 8000, "prompt"))
    assert runtime.log == ["start", "stop-failed", "vmm-stop"]
    assert "cleanup failed" in caught.value.__notes__[0]


async def test_recording_failure_prevents_next_episode():
    runtime = Runtime()
    def full(_):
        raise OSError("evidence full")
    executor = GuestExecutor(runtime, full)
    with pytest.raises(OSError, match="evidence full"):
        await executor(nanocodex_episode("172.30.0.1", 8000, "prompt"))
    assert executor.failed and runtime.log[-1] == "stop"
