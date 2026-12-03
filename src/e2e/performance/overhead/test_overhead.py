"""Paired comparisons preserve order, work and failed attempts."""

from dataclasses import replace
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.evaluate import FixtureScore
from performance.overhead import Arm, run_pairs, schedule


class PairTests(unittest.TestCase):
    def setUp(self):
        self.baseline = Arm("baseline", "1" * 64, True, "2" * 64)
        self.candidate = Arm("candidate", "1" * 64, True, "3" * 64)

    def score(self, value=100):
        return FixtureScore(True, value, (), "4" * 64, "5" * 64)

    def test_alternates_ab_ba_and_keeps_seed_fixed_within_each_pair(self):
        plan = schedule(self.baseline, self.candidate, (17, 23, 44))
        self.assertEqual([item.arm.name for item in plan],
                         ["baseline", "candidate", "candidate", "baseline", "baseline", "candidate"])
        self.assertEqual([item.seed for item in plan], [17, 17, 23, 23, 44, 44])
        results = run_pairs(self.baseline, self.candidate, (17, 23, 44),
                            lambda item: self.score(100 if item.arm.name == "baseline" else 110))
        self.assertEqual([result.candidate_effect_pct for result in results], [10.0, 10.0, 10.0])

    def test_requires_same_work_and_required_evidence_in_both_arms(self):
        for candidate in (replace(self.candidate, work_sha256="0" * 64),
                          replace(self.candidate, required_evidence=False)):
            with self.assertRaises(ValueError):
                schedule(self.baseline, candidate, (1,))
        with self.assertRaisesRegex(ValueError, "distinct"):
            schedule(self.baseline, self.candidate, (1, 1))

    def test_ineligible_first_attempt_remains_visible_and_stops_new_work(self):
        invoked = []

        def execute(item):
            invoked.append(item)
            return replace(self.score(), eligible=False, startup_ns=None, reasons=("missing evidence",))

        results = run_pairs(self.baseline, self.candidate, (1, 2), execute)
        self.assertEqual(len(invoked), 1)
        self.assertEqual(len(results), 1)
        self.assertEqual(results[0].scores[0].reasons, ("missing evidence",))
        self.assertIsNone(results[0].candidate_effect_pct)

    def test_zero_baseline_or_changed_evaluator_cannot_make_a_gain(self):
        result = run_pairs(self.baseline, self.candidate, (1, 2), lambda _: self.score(0))
        self.assertIsNone(result[0].candidate_effect_pct)
        self.assertEqual(len(result), 1)
        result = run_pairs(self.baseline, self.candidate, (1,), lambda item:
                           replace(self.score(), evaluator_sha256=item.arm.settings_sha256))
        self.assertIsNone(result[0].candidate_effect_pct)

    def test_callback_error_stops_without_retry(self):
        invoked = []

        def execute(item):
            invoked.append(item)
            raise RuntimeError("fixture interrupted")

        with self.assertRaisesRegex(RuntimeError, "fixture interrupted"):
            run_pairs(self.baseline, self.candidate, (1, 2), execute)
        self.assertEqual(len(invoked), 1)

    def test_overflowing_adapter_score_cannot_crash_comparison(self):
        results = run_pairs(self.baseline, self.candidate, (1, 2), lambda item:
                            self.score(1 if item.arm.name == "baseline" else 10**400))
        self.assertEqual(len(results), 1)
        self.assertIsNone(results[0].candidate_effect_pct)


if __name__ == "__main__":
    unittest.main()
