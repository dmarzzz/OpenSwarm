"""The startup fixture scorer never accepts an asserted valid/native flag."""

import hashlib
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.evaluate import evaluate_startup_fixture


class EvaluatorTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="openswarm-perf-evaluate-")
        self.addCleanup(self.temp.cleanup)
        self.path = Path(self.temp.name) / "startup.json"
        self.document = {"scope": "startup-fixture", "clock": "supervisor-monotonic",
                         "launch_ns": 10, "ready": [
                             {"entity": "agent-1", "ready_ns": 25},
                             {"entity": "agent-2", "ready_ns": 42}]}

    def evaluate(self, data=None):
        self.path.write_bytes(data if data is not None else json.dumps(self.document).encode())
        return evaluate_startup_fixture(self.path, expected_entities=("agent-1", "agent-2"),
                                        pinned_sha256=hashlib.sha256(self.path.read_bytes()).hexdigest())

    def test_complete_cohort_computes_same_clock_max_but_never_native_acceptance(self):
        result = self.evaluate()
        self.assertTrue(result.eligible)
        self.assertEqual(result.startup_ns, 32)
        self.assertFalse(result.native_acceptance)
        self.assertEqual(result.scope, "startup-fixture")

    def test_missing_and_duplicate_entities_are_ineligible(self):
        self.document["ready"].pop()
        self.assertEqual(self.evaluate().reasons, ("incomplete Ready cohort",))
        self.document["ready"].append(self.document["ready"][0])
        self.assertEqual(self.evaluate().reasons, ("duplicate or invalid entity",))

    def test_unexpected_entity_and_cross_clock_data_are_ineligible(self):
        self.document["ready"][1]["entity"] = "agent-3"
        self.assertEqual(self.evaluate().reasons, ("Ready inventory mismatch",))
        self.document["clock"] = "guest-monotonic"
        self.assertEqual(self.evaluate().reasons, ("fixture scope or clock mismatch",))

    def test_self_asserted_valid_and_native_scope_are_not_a_verifier(self):
        self.document["valid"] = True
        self.assertEqual(self.evaluate().reasons, ("unexpected fixture fields",))
        del self.document["valid"]
        self.document["scope"] = "native"
        self.assertFalse(self.evaluate().eligible)

    def test_duplicate_json_keys_malformed_timestamps_and_missing_file_fail_closed(self):
        self.assertEqual(self.evaluate(b'{"scope":1,"scope":2}').reasons,
                         ("duplicate JSON field",))
        for value in (True, -1, float("nan")):
            self.document["ready"][1]["ready_ns"] = value
            self.assertEqual(self.evaluate().reasons, ("invalid Ready timestamp",))
        self.path.unlink()
        result = evaluate_startup_fixture(self.path, expected_entities=("agent-1",), pinned_sha256="")
        self.assertFalse(result.eligible)
        self.assertEqual(result.reasons, ("FileNotFoundError",))

    def test_pin_mismatch_and_oversize_reject_without_scoring(self):
        self.evaluate()
        result = evaluate_startup_fixture(self.path, expected_entities=("agent-1",), pinned_sha256="0" * 64)
        self.assertEqual(result.reasons, ("input digest mismatch",))
        result = self.evaluate(b" " * (1024 * 1024 + 1))
        self.assertEqual(result.reasons, ("fixture input exceeds bound",))

    def test_deep_bounded_json_is_ineligible_instead_of_crashing(self):
        result = self.evaluate(b"[" * 2000 + b"0" + b"]" * 2000)
        self.assertFalse(result.eligible)
        # Parser depth limits vary across Python versions. Both early recursion
        # refusal and successful parsing followed by schema refusal are safe.
        self.assertIn(result.reasons, (("RecursionError",), ("unexpected fixture fields",)))

    def test_timestamp_domain_refuses_oversized_integers_before_arithmetic(self):
        for value in (2**63, 10**400):
            self.document["launch_ns"] = value
            self.assertEqual(self.evaluate().reasons, ("invalid launch timestamp",))
            self.document["launch_ns"] = 0
            self.document["ready"][1]["ready_ns"] = value
            self.assertEqual(self.evaluate().reasons, ("invalid Ready timestamp",))
        self.document["ready"][1]["ready_ns"] = 2**63 - 1
        self.assertTrue(self.evaluate().eligible)


if __name__ == "__main__":
    unittest.main()
