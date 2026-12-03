"""Finite Echo workload inputs for the external harness, independent of A14 records.

This module performs no deployment, model access or native acceptance. The profile
digest identifies canonical workload inputs; it is not an archive manifest digest.
"""

from dataclasses import asdict, dataclass, fields
import hashlib
import json
from pathlib import Path
import re


DEFAULT_PROFILE = Path(__file__).with_name("baseline.json")
MAX_PROFILE_BYTES = 65_536
SCHEMA = "openswarm.performance-workload/1"


class ProfileError(ValueError):
    """An unsupported or internally inconsistent workload was supplied."""


@dataclass(frozen=True)
class Profile:
    schema: str
    profile_id: str
    agents: int
    episodes: int
    decisions_per_episode: int
    actions_per_decision: int
    broadcasts_per_episode: int
    direct_messages_per_episode: int
    views_per_episode: int
    waits_per_episode: int
    max_attempts_per_episode: int
    max_attempts_per_agent: int
    max_attempts_total: int
    max_inflight_per_agent: int
    active_work_deadline_s: int
    inbox_capacity: int
    max_output_tokens: int

    def __post_init__(self) -> None:
        if self.schema != SCHEMA:
            raise ProfileError("unsupported workload schema")
        if not isinstance(self.profile_id, str) or not re.fullmatch(
            r"[a-z][a-z0-9-]{0,63}", self.profile_id
        ):
            raise ProfileError("profile_id must be 1 to 64 lowercase letters, digits or hyphens")
        limits = {
            "agents": (2, 100),
            "episodes": (1, 3),
            "decisions_per_episode": (1, 10),
            "actions_per_decision": (10, 10),
            "broadcasts_per_episode": (2, 2),
            "direct_messages_per_episode": (2, 2),
            "views_per_episode": (1, 10),
            "waits_per_episode": (1, 10),
            "max_attempts_per_episode": (1, 12),
            "max_attempts_per_agent": (1, 36),
            "max_attempts_total": (1, 3600),
            "max_inflight_per_agent": (1, 1),
            "active_work_deadline_s": (1, 600),
            "inbox_capacity": (1, 1024),
            "max_output_tokens": (1, 128),
        }
        for name, (minimum, maximum) in limits.items():
            value = getattr(self, name)
            # bool is an int subclass, but never a valid count or limit.
            if type(value) is not int or not minimum <= value <= maximum:
                raise ProfileError(f"{name} must be an integer in [{minimum}, {maximum}]")
        required_per_agent = self.episodes * self.decisions_per_episode
        if self.max_attempts_per_episode < self.decisions_per_episode:
            raise ProfileError("per-episode attempt cap cannot complete the required decisions")
        if self.max_attempts_per_agent < required_per_agent:
            raise ProfileError("per-agent attempt cap cannot complete the required decisions")
        if self.max_attempts_total < self.agents * required_per_agent:
            raise ProfileError("total attempt cap cannot complete the required decisions")
        if self.max_attempts_total > self.agents * self.max_attempts_per_agent:
            raise ProfileError("total attempt cap exceeds the sum of per-agent caps")
        if self.max_attempts_per_agent < self.episodes * self.max_attempts_per_episode:
            raise ProfileError("per-agent attempt cap cannot cover the per-episode allocations")
        if self.inbox_capacity < self.expected_counts()["deliveries_per_agent"]:
            raise ProfileError("inbox capacity cannot retain every intended delivery")
        if self.views_per_episode != self.decisions_per_episode:
            raise ProfileError("each decision requires one view")
        if self.waits_per_episode != self.decisions_per_episode:
            raise ProfileError("each decision requires one parked wait")

    @classmethod
    def from_dict(cls, value: dict) -> "Profile":
        """Reject unknown/missing fields instead of silently changing workload inputs."""
        if not isinstance(value, dict):
            raise ProfileError("workload profile must be an object")
        names = {field.name for field in fields(cls)}
        if value.keys() != names:
            raise ProfileError("workload profile fields must match schema exactly")
        return cls(**value)

    def expected_counts(self) -> dict[str, int]:
        return expected_counts(self)

    def canonical_bytes(self) -> bytes:
        """Stable UTF-8 bytes; file whitespace does not change workload identity."""
        return json.dumps(asdict(self), sort_keys=True, separators=(",", ":")).encode()

    def digest(self) -> str:
        return "sha256:" + hashlib.sha256(self.canonical_bytes()).hexdigest()


def expected_counts(profile: Profile) -> dict[str, int]:
    """Count successful logical work, excluding setup, polling, reads and retries."""
    episodes = profile.agents * profile.episodes
    decisions = episodes * profile.decisions_per_episode
    broadcasts = episodes * profile.broadcasts_per_episode
    direct = episodes * profile.direct_messages_per_episode
    actions = decisions * profile.actions_per_decision
    views = episodes * profile.views_per_episode
    waits = episodes * profile.waits_per_episode
    deliveries = broadcasts * (profile.agents - 1) + direct
    return {
        "episodes": episodes,
        "decisions": decisions,
        "actions": actions,
        "broadcasts": broadcasts,
        "direct_messages": direct,
        "messages": broadcasts + direct,
        "deliveries": deliveries,
        "deliveries_per_agent": deliveries // profile.agents,
        "views": views,
        "waits": waits,
        "nominal_requests": decisions + actions + broadcasts + direct + views + waits,
    }


def message_recipients(profile: Profile, sender: int, kind: str, ordinal: int) -> tuple[int, ...]:
    """Return one-based recipient identities for one message in any episode.

    Public broadcasts exclude the sender. Direct message 1 reaches the successor;
    message 2 reaches the predecessor. With two agents these are two distinct
    messages to the same peer, not one deduplicated message.
    """
    if type(sender) is not int or not 1 <= sender <= profile.agents:
        raise ProfileError("sender outside admitted agent cohort")
    if type(ordinal) is not int or ordinal not in (1, 2):
        raise ProfileError("message ordinal must be 1 or 2")
    if kind == "broadcast":
        return tuple(agent for agent in range(1, profile.agents + 1) if agent != sender)
    if kind == "direct":
        offset = 1 if ordinal == 1 else -1
        return ((sender - 1 + offset) % profile.agents + 1,)
    raise ProfileError("message kind must be broadcast or direct")


def _unique_keys(pairs: list[tuple[str, object]]) -> dict:
    result = {}
    for key, value in pairs:
        if key in result:
            raise ProfileError("duplicate profile key")
        result[key] = value
    return result


def load_profile(path: Path = DEFAULT_PROFILE) -> Profile:
    """Read a bounded strict JSON profile; never accept duplicate keys or NaN."""
    with Path(path).open("rb") as source:
        data = source.read(MAX_PROFILE_BYTES + 1)
    if len(data) > MAX_PROFILE_BYTES:
        raise ProfileError("profile exceeds 65536 bytes")
    try:
        value = json.loads(data, object_pairs_hook=_unique_keys)
    except (UnicodeDecodeError, json.JSONDecodeError, RecursionError) as error:
        raise ProfileError("invalid workload JSON") from error
    return Profile.from_dict(value)


if __name__ == "__main__":
    import argparse

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile", type=Path, nargs="?", default=DEFAULT_PROFILE)
    args = parser.parse_args()
    try:
        profile = load_profile(args.profile)
    except (ProfileError, OSError) as error:
        parser.exit(2, f"invalid profile: {error}\n")
    print(json.dumps({"profile_digest": profile.digest(), "expected": profile.expected_counts()},
                     indent=2, sort_keys=True))
