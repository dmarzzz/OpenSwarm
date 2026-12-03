"""Host-owned wake-on-change policy; guest execution is injected explicitly.

The executor must run the recipe in an admitted guest and return trusted root
init evidence after killing the episode's entire cohort. Agent stdout is data,
never proof of completion or a source of scores.
"""

from __future__ import annotations

from dataclasses import dataclass
import hashlib
from typing import Awaitable, Callable

from .adapter_runtime import participant_episode
from .agents import Episode, world_prompt
from .sequencer import RunClosed


@dataclass(frozen=True)
class Policy:
    max_episodes: int = 12
    episode_seconds: int = 60
    output_bytes: int = 1 << 20

    def __post_init__(self):
        for name, minimum, maximum in (("max_episodes", 1, 100), ("episode_seconds", 1, 900),
                                       ("output_bytes", 1024, 1 << 20)):
            value = getattr(self, name)
            if type(value) is not int or not minimum <= value <= maximum:
                raise ValueError(f"{name} must be between {minimum} and {maximum}")


@dataclass(frozen=True)
class EpisodeResult:
    """Construct from validated privileged-init facts, never guest output."""
    episode_id: str
    cohort_empty: bool
    exit_code: int | None
    timed_out: bool
    output_limited: bool
    duration_ms: int
    stdout: bytes = b""
    stderr: bytes = b""

    def verify(self, policy: Policy):
        if (not self.episode_id or len(self.episode_id) > 128 or self.cohort_empty is not True
                or type(self.timed_out) is not bool or type(self.output_limited) is not bool
                or type(self.duration_ms) is not int or self.duration_ms < 0
                or (self.exit_code is not None and type(self.exit_code) is not int)
                or not isinstance(self.stdout, bytes) or not isinstance(self.stderr, bytes)
                or len(self.stdout) + len(self.stderr) > policy.output_bytes):
            raise RuntimeError("episode completion or cohort teardown is unproven")


async def run_participant(world, agent: str, execute: Callable[[Episode], Awaitable[EpisodeResult]],
                          emit: Callable[[dict], None], *, edge_address: str, edge_port: int,
                          policy: Policy = Policy(), model: str = "gpt-6-luna",
                          participant_adapter: str = "nanocodex"):
    """Run bounded episodes, parking between them without invoking a model.

    ``world`` is a host-authorized sequencer interface: rules(), view(agent),
    wait(agent, since, topics, timeout). ``emit`` must durably record each event
    before returning. ``execute`` owns cancellation-safe guest cohort cleanup
    and durably retains its bounded output before returning these hash inputs.
    The enclosing orchestrator owns final VM/network teardown and accounting.
    """
    completed = 0
    reason = None
    try:
        rules = await world.rules()
        view = await world.view(agent)
        while view["state"] == "waiting":
            emit({"kind": "runner.wait", "agent": agent, "cursor": view["cursor"], "phase": "opening"})
            view = await world.wait(agent, view["cursor"], ["open", "closed"], 25)
        while view["state"] == "open" and completed < policy.max_episodes:
            recipe = participant_episode(participant_adapter, edge_address, edge_port, world_prompt(rules, view), model=model,
                                       timeout_seconds=policy.episode_seconds,
                                       output_bytes=policy.output_bytes)
            number = completed + 1
            emit({"kind": "runner.episode-start", "agent": agent, "episode": number,
                  "cursor": view["cursor"], "adapter": recipe.adapter,
                  "adapter_version": recipe.adapter_version})
            result = await execute(recipe)
            result.verify(policy)
            emit({"kind": "runner.episode-end", "agent": agent, "episode": number,
                  "root_episode_id": result.episode_id, "cohort_empty": True,
                  "exit_code": result.exit_code, "timed_out": result.timed_out,
                  "output_limited": result.output_limited, "duration_ms": result.duration_ms,
                  "stdout": {"bytes": len(result.stdout), "sha256": hashlib.sha256(result.stdout).hexdigest()},
                  "stderr": {"bytes": len(result.stderr), "sha256": hashlib.sha256(result.stderr).hexdigest()}})
            completed += 1
            if result.exit_code != 0 or result.timed_out or result.output_limited:
                raise RuntimeError("agent episode failed or exceeded its resource bounds")
            view = await world.view(agent)
            if view["state"] != "open" or completed >= policy.max_episodes:
                break
            cursor = view["cursor"]
            emit({"kind": "runner.wait", "agent": agent, "cursor": cursor, "phase": "change"})
            # A wait timeout is not a world change and cannot cause model spend.
            while view["state"] == "open" and view["cursor"] <= cursor:
                view = await world.wait(agent, cursor, ["mine", "board", "messages", "closed"], 25)
        if view["state"] == "closed":
            reason = "world-closed"
        elif completed == policy.max_episodes:
            reason = "episodes-exhausted"
        else:
            raise RunClosed("unexpected world state")
        emit({"kind": "runner.terminal", "agent": agent, "ok": True,
              "episodes": completed, "reason": reason})
        return {"ok": True, "agent": agent, "episodes": completed, "reason": reason}
    except BaseException as error:
        # No stdout field is parsed or promoted into the trusted event stream.
        # Preserve the original failure if recording the failed terminal also fails.
        try:
            emit({"kind": "runner.terminal", "agent": agent, "ok": False,
                  "episodes": completed, "reason": type(error).__name__})
        except BaseException as recording_error:
            error.add_note(f"terminal recording also failed: {type(recording_error).__name__}")
        raise
