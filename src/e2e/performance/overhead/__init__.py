"""Alternating paired trial interface, reusable before native archive integration."""

from __future__ import annotations

from dataclasses import dataclass
import math
import re
from typing import Callable, TYPE_CHECKING

if TYPE_CHECKING:
    from performance.evaluate import FixtureScore


@dataclass(frozen=True)
class Arm:
    name: str
    work_sha256: str
    required_evidence: bool
    settings_sha256: str

    def __post_init__(self):
        if not re.fullmatch(r"[a-z][a-z0-9_-]{0,63}", self.name):
            raise ValueError("invalid arm name")
        if not all(re.fullmatch(r"[0-9a-f]{64}", value)
                   for value in (self.work_sha256, self.settings_sha256)):
            raise ValueError("invalid arm digest")


@dataclass(frozen=True)
class ScheduledTrial:
    pair: int
    position: int
    seed: int
    arm: Arm


@dataclass(frozen=True)
class PairResult:
    pair: int
    seed: int
    order: tuple[str, str]
    scores: tuple[FixtureScore, ...]
    candidate_effect_pct: float | None


def schedule(baseline: Arm, candidate: Arm, seeds: tuple[int, ...]) -> tuple[ScheduledTrial, ...]:
    """Same work and seed in each pair, AB then BA, no silent retries."""
    if baseline.name == candidate.name:
        raise ValueError("paired arms need distinct names")
    if baseline.work_sha256 != candidate.work_sha256:
        raise ValueError("paired work differs")
    if baseline.required_evidence is not True or candidate.required_evidence is not True:
        raise ValueError("required evidence cannot be disabled")
    if not seeds or len(seeds) > 100 or len(set(seeds)) != len(seeds):
        raise ValueError("pair seeds must be nonempty, distinct and bounded")
    if any(type(seed) is not int or seed < 0 for seed in seeds):
        raise ValueError("invalid pair seed")
    return tuple(ScheduledTrial(pair, position, seed, arm)
                 for pair, seed in enumerate(seeds)
                 for position, arm in enumerate((baseline, candidate) if pair % 2 == 0
                                                else (candidate, baseline)))


def run_pairs(baseline: Arm, candidate: Arm, seeds: tuple[int, ...],
              execute: Callable[[ScheduledTrial], FixtureScore]) -> tuple[PairResult, ...]:
    """Run serially; execute must retain each attempt before returning or raising.

    An ineligible arm stops the campaign with the failed pair visible. The result
    is descriptive fixture evidence, never a calibrated promotion decision. A
    callback exception propagates; the supervisor owns its durable failed attempt.
    """
    plan = schedule(baseline, candidate, seeds)
    results = []
    for offset in range(0, len(plan), 2):
        first, second = plan[offset:offset + 2]
        first_score = execute(first)
        if not first_score.eligible:
            results.append(PairResult(first.pair, first.seed, (first.arm.name, second.arm.name),
                                      (first_score,), None))
            break
        scores = (first_score, execute(second))
        by_name = {first.arm.name: scores[0], second.arm.name: scores[1]}
        base, change = by_name[baseline.name], by_name[candidate.name]
        effect = None
        if (base.eligible and change.eligible and base.scope == change.scope == "startup-fixture"
                and not base.native_acceptance and not change.native_acceptance
                and base.evaluator_sha256 == change.evaluator_sha256
                and type(base.startup_ns) is int and base.startup_ns > 0
                and type(change.startup_ns) is int and change.startup_ns >= 0):
            try:
                effect = 100 * (change.startup_ns - base.startup_ns) / base.startup_ns
            except OverflowError:
                effect = None
            if effect is not None and not math.isfinite(effect):
                effect = None
        results.append(PairResult(first.pair, first.seed, (first.arm.name, second.arm.name), scores, effect))
        if effect is None:
            break
    return tuple(results)
