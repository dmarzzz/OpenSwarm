"""Async episode execution using only the privileged guest runtime protocol."""
from __future__ import annotations

import asyncio
import time

from .runner import EpisodeResult, Policy


async def _drain(task):
    """Wait until an already-dispatched bounded control operation really ends."""
    while not task.done():
        try:
            await asyncio.shield(task)
        except asyncio.CancelledError:
            continue
    return task.result()


async def _rpc(function, *args, **kwargs):
    task = asyncio.create_task(asyncio.to_thread(function, *args, **kwargs))
    try:
        return await asyncio.shield(task)
    except asyncio.CancelledError as cancellation:
        # Cancelling to_thread doesn't stop its thread. A late START after STOP
        # would resurrect a cohort, so cleanup cannot begin until this call ends.
        try:
            await _drain(task)
        except Exception as error:
            cancellation.add_note(f"dispatched control also failed: {type(error).__name__}")
        raise


class GuestExecutor:
    def __init__(self, runtime, retain, *, poll_interval=.05):
        if not 0 < poll_interval <= 1:
            raise ValueError("invalid guest poll interval")
        self.runtime, self.retain, self.poll_interval = runtime, retain, poll_interval
        self.busy = False
        self.failed = False

    async def _cleanup(self):
        try:
            await _rpc(self.runtime.stop)
        except Exception:
            # A broken control channel cannot prove guest cohort death. The
            # provider must still kill the VMM; this run stays failed regardless.
            await _rpc(self.runtime.provider.emergency_stop, self.runtime.handle)
            raise

    async def __call__(self, recipe):
        if self.busy or self.failed:
            raise RuntimeError("guest executor is already active or failed")
        self.busy = True
        started = time.monotonic()
        try:
            episode = await _rpc(self.runtime.start_episode, recipe.argv, dict(recipe.environment),
                                 deadline_s=recipe.timeout_seconds, output_limit_bytes=recipe.output_bytes)
            while True:
                state = await _rpc(self.runtime.poll_episode, episode)
                if state["state"] != "running":
                    break
                if time.monotonic() - started > recipe.timeout_seconds + 10:
                    raise RuntimeError("guest init did not enforce the episode deadline")
                await asyncio.sleep(self.poll_interval)
            value = await _rpc(self.runtime.finish_episode, episode)
            outcome = value["outcome"]
            result = EpisodeResult(
                episode.episode_id, value["cohort_empty"],
                outcome["exit_code"] if outcome["state"] == "exited" else None,
                outcome["state"] == "deadline", value["output_truncated"] or outcome["state"] == "output-limit",
                int((time.monotonic() - started) * 1000), value["stdout"], value["stderr"],
            )
            result.verify(Policy(episode_seconds=recipe.timeout_seconds, output_bytes=recipe.output_bytes))
            # Synchronous durable retention happens before the runner may record
            # this episode as completed or launch another one in the same guest.
            self.retain(result)
            return result
        except BaseException as error:
            self.failed = True
            cleanup = asyncio.create_task(self._cleanup())
            try:
                await _drain(cleanup)
            except Exception as cleanup_error:
                error.add_note(f"guest cleanup failed: {type(cleanup_error).__name__}")
            raise
        finally:
            self.busy = False
