"""Regression checks for concurrent envelopes and paired evidence interpretation."""
import copy
import unittest

from analyze import EvidenceError, compare_rows, startup_row, startup_summary


def trial(pair, arm, order, primary):
    return {
        "schema": "openswarm.image-verification-ab.trial.v1", "status": "extracted",
        "validation": {"workload": {}}, "run_id": f"run-{order}",
        "pair": pair, "arm": arm, "order": order, "clock": "same-host-wall-clock",
        "pins": {"spec": "same-spec", "start_parallel": 8, "artifacts": {
            key: "same-" + key for key in ("kernel", "guest-image", "world-image", "firecracker",
                                          "jailer", "ip", "nanocodex", "witness")}},
        "manifest_sha256": "fixture-pin",
        "startup": {"first_start_to_last_retained_ready_ms": primary},
        "world_open_to_close_ms": 1, "invocation_ms": 1, "workflow_phases": [], "model_calls": 300,
    }


class AnalysisTests(unittest.TestCase):
    def test_concurrent_envelope_uses_latest_reply_not_last_sent_agent(self):
        rows = [{"role": "agent", "sent_ms": 100 + i, "replied_ms": 200 + i,
                 "ready_ms": 300 + i, "usable_stage_ms": {}} for i in range(10)]
        rows[0]["replied_ms"] = 500
        rows[0]["ready_ms"] = 600
        summary = startup_summary(rows)
        self.assertEqual(summary["first_start_to_last_reply_ms"], 400)
        self.assertEqual(summary["first_start_to_last_retained_ready_ms"], 500)

    def test_negative_stage_is_retained_and_excluded(self):
        guest = {"handle": "h", "participant": "local/agent-1", "role": "agent",
                 "start_sent_ms": 1, "start_replied_ms": 8}
        start = {"handle": "h", "failure": None, "registered_ms": 2,
                 "permit_ms": 3, "stages": [["start.queue", 2]], "running_ms": 7}
        row = startup_row(guest, start, {"handle": "h", "ready_ms": 9})
        self.assertEqual(row["raw_stage_ms"]["start.queue"], -1)
        self.assertIsNone(row["usable_stage_ms"]["start.queue"])

    def test_paired_saving_preserves_regression(self):
        rows = [trial(1, "A", 1, 6000), trial(1, "B", 2, 2000),
                trial(2, "B", 3, 3000), trial(2, "A", 4, 6500),
                trial(3, "A", 5, 7000), trial(3, "B", 6, 8000)]
        comparison = compare_rows(rows)
        self.assertEqual([r["saved_ms"] for r in comparison["pairs"]], [4000, 3500, -1000])
        self.assertEqual(comparison["median_paired_saving_ms"], 3500)
        for mutation, code in (("image", "image_or_runtime_mismatch"),
                               ("missing", "unverified_trial"),
                               ("order", "allocation_mismatch"),
                               ("duplicate", "duplicate_run")):
            damaged = copy.deepcopy(rows)
            if mutation == "image":
                damaged[1]["pins"]["artifacts"]["guest-image"] = "rebuilt-image"
            elif mutation == "missing":
                damaged[1]["validation"] = None
            elif mutation == "order":
                damaged[1]["order"] = 3
            else:
                damaged[1]["run_id"] = damaged[0]["run_id"]
            with self.subTest(mutation=mutation), self.assertRaisesRegex(EvidenceError, "^" + code + "$"):
                compare_rows(damaged)


if __name__ == "__main__":
    unittest.main()
