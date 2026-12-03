#!/usr/bin/env python3
"""Run the local paired harness journey. No cloud, model calls or native proof."""

from __future__ import annotations

import argparse
from dataclasses import asdict
import hashlib
import json
import os
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.evaluate import evaluate_startup_fixture
from performance.overhead import Arm, run_pairs
from performance.supervisor import ArchiveIdle, Binding, Budget, CleanupReadback, Refused, Trial


def write_new(path, value):
    data = (json.dumps(value, sort_keys=True, indent=2, allow_nan=False) + "\n").encode()
    with path.open("xb") as stream:
        stream.write(data)
        stream.flush()
        os.fsync(stream.fileno())
    return hashlib.sha256(data).hexdigest()


def journey(out: Path, agents: int) -> dict:
    if not 2 <= agents <= 100:
        raise ValueError("fixture agents must be between 2 and 100")
    out.mkdir(parents=True, mode=0o700)  # Refuse existing output, including failed attempts.
    budget = Budget(2, 60, 10, 10, 10, 30)
    failed_binding = Binding("fixture-host", "fixture-lease", "failed-attempt")
    failed = Trial(out, failed_binding, budget)
    try:
        failed.advance("setup")
        failed.advance("work")
        failed.reserve_model_attempt()
        failed.reserve_model_attempt()
        try:
            failed.reserve_model_attempt()
        except Refused:
            if failed.first_failure != "MODEL_ATTEMPT_BUDGET_EXHAUSTED":
                raise
        else:
            raise AssertionError("budget did not refuse excess work")
        failed.archive_work_queued(1)
        failed.release_fixture_host(CleanupReadback(failed_binding, ()), ArchiveIdle(failed_binding, 1))
    finally:
        failed.close()

    entities = tuple(f"agent-{number}" for number in range(1, agents + 1))
    work_hash = hashlib.sha256(json.dumps(entities).encode()).hexdigest()
    baseline = Arm("baseline", work_hash, True, hashlib.sha256(b"fixture-baseline").hexdigest())
    observed = Arm("observed", work_hash, True, hashlib.sha256(b"fixture-observed").hexdigest())

    def execute(scheduled):
        binding = Binding("fixture-host", "fixture-lease",
                          f"pair-{scheduled.pair}-{scheduled.position}-{scheduled.arm.name}")
        trial = Trial(out, binding, budget)
        try:
            trial.advance("setup")
            trial.advance("work")
            trial.reserve_model_attempt()
            # Synthetic clock values test scorer arithmetic, not this machine's
            # startup speed or observation overhead. Each arm has identical work.
            delta = 1_000 if scheduled.arm.name == "observed" else 0
            document = {"scope": "startup-fixture", "clock": "supervisor-monotonic",
                        "launch_ns": 10_000, "ready": [
                            {"entity": entity, "ready_ns": 20_000 + index * 100 + delta}
                            for index, entity in enumerate(entities)]}
            path = trial.directory / "startup-fixture.json"
            digest = write_new(path, document)
            score = evaluate_startup_fixture(path, expected_entities=entities, pinned_sha256=digest)
            if not score.eligible:
                trial.fail("FIXTURE_EVALUATION_FAILED")
            else:
                trial.advance("replay")
                trial.advance("retention")
            write_new(trial.directory / "score.json", asdict(score))
            trial.archive_work_queued(1)
            trial.release_fixture_host(CleanupReadback(binding, ()), ArchiveIdle(binding, 1))
            return score
        except BaseException:
            if trial.phase != "released":
                try:
                    trial.fail("FIXTURE_INTERRUPTED")
                except (OSError, Refused):
                    pass  # The original failure wins; the persistent claim remains.
            raise
        finally:
            trial.close()

    results = run_pairs(baseline, observed, (17, 23), execute)
    report = {"scope": "local-harness-fixture", "native_acceptance": False,
              "fixture_checks_passed": len(results) == 2 and all(
                  item.candidate_effect_pct is not None for item in results),
              "agents": agents, "retained_failed_attempts": ["failed-attempt"],
              "pairs": [asdict(item) for item in results],
              "not_tested": ["native cleanup", "archive retention/fencing", "real workload",
                             "model calls", "replay", "performance improvement"]}
    write_new(out / "fixture-report.json", report)
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", required=True, type=Path, help="new evidence directory")
    parser.add_argument("--agents", type=int, default=100)
    args = parser.parse_args()
    report = journey(args.out.resolve(), args.agents)
    print(json.dumps({"fixture_checks_passed": report["fixture_checks_passed"],
                      "scope": report["scope"], "native_acceptance": False,
                      "retained_attempts": 5, "report": str(args.out / "fixture-report.json")}))
    return 0 if report["fixture_checks_passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
