"""Wall-clock diagnostic arithmetic, including an opt-in retained native export."""
import hashlib
import json
import os
import subprocess
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from oswhost import timings  # noqa: E402


class TimingDiagnostics(unittest.TestCase):
    def setUp(self):
        self.owner = tempfile.TemporaryDirectory(prefix="osw-timing-diagnostic-")
        self.addCleanup(self.owner.cleanup)
        self.export = Path(self.owner.name)
        self.base = self.export / "tree/var/lib/openswarm/r1"
        (self.base / "evidence/timings").mkdir(parents=True)
        self.controller = self.base / "controller/evidence/r1/x/controller.json"
        self.controller.parent.mkdir(parents=True)
        self.guests = []

    def guest(self, handle, sent, reply, *, permit=None, ready=None, stages=None):
        registered = sent + 1
        running = reply - 1
        record = {"handle": handle, "role": "agent", "registered_ms": registered,
                  "permit_ms": registered + 1 if permit is None else permit,
                  "stages": stages if stages is not None else [["start.queue", registered + 2]],
                  "running_ms": running, "failure": None}
        (self.base / f"evidence/timings/start-{handle}.json").write_text(json.dumps(record))
        (self.base / f"evidence/timings/ready-{handle}.json").write_text(json.dumps({
            "handle": handle, "ready_ms": reply + 5 if ready is None else ready}))
        self.guests.append({"handle": handle, "role": "agent", "start_sent_ms": sent,
                            "start_replied_ms": reply})
        self.controller.write_text(json.dumps({"drive": {"guests": self.guests}}))

    def summary(self):
        return timings.from_export(self.export)

    def test_last_sent_start_is_not_last_reply_and_gap_is_not_serial(self):
        self.guest("slow", 1000, 6012)
        self.guest("fast", 2000, 5438)
        result = self.summary()
        self.assertEqual(result["first_sent_to_last_reply_ms"], 5012)
        self.assertEqual(result["first_sent_to_last_reply_s"], 5.0)
        self.assertEqual(result["serial_gap_status"], "overlap")
        self.assertNotIn("gap", result["stages"])
        self.assertIn("wall-clock diagnostic; not scored or caller E2E", timings.table(result))
        self.assertIn("5012 ms", timings.table(result))
        self.assertIn("serial gap unavailable: overlap", timings.table(result))

    def test_negative_stage_and_boot_are_null_with_raw_evidence(self):
        self.guest("negative", 1000, 1100, stages=[["start.queue", 1001]], ready=1098)
        self.guest("valid", 1200, 1300)
        rows = timings.per_guest(self.base)
        bad = next(r for r in rows if r["handle"] == "negative")
        for stage in ("start.queue", "boot-to-ready"):
            self.assertIsNone(bad["ms"][stage])
            self.assertEqual(bad["raw_ms"][stage], -1)
        result = timings.summary(rows)
        self.assertEqual(result["stages"]["start.queue"]["count"], 1)
        self.assertEqual(result["stages"]["start.queue"]["median"], 1)
        self.assertEqual(result["stages"]["start.queue"]["unavailable_count"], 1)
        self.assertFalse(result["stage_shares_complete"])
        self.assertTrue(all(s["share"] is None for s in result["stages"].values()))
        anomalies = [r for r in result["unavailable"] if r["reason"] == "negative-delta"]
        self.assertEqual({r["stage"] for r in anomalies}, {"start.queue", "boot-to-ready"})
        self.assertTrue(all(r["raw_ms"] == -1 for r in anomalies))
        self.assertIn("1 unavailable", timings.table(result))

    def test_all_invalid_stage_has_null_statistics_not_zero(self):
        self.guest("a", 1000, 1100, permit=999)
        result = self.summary()
        stage = result["stages"]["permit"]
        self.assertEqual(stage["count"], 0)
        self.assertEqual(stage["unavailable_count"], 1)
        self.assertTrue(all(stage[k] is None for k in ("median", "p90", "max", "share")))
        self.assertIn("n/a", timings.table(result))

    def test_negative_controller_pair_and_start_total_stay_unavailable(self):
        self.guest("a", 1000, 900)
        result = self.summary()
        self.assertNotIn("first_sent_to_last_reply_ms", result)
        self.assertEqual(result["start_ms"]["count"], 0)
        self.assertIsNone(result["start_ms"]["median"])
        anomaly = next(x for x in result["unavailable"] if x["stage"] == "controller-start")
        self.assertEqual(anomaly["raw_ms"], -100)
        self.assertFalse(result["stage_shares_complete"])

    def test_missing_ready_is_explicit_without_fabricating_zero(self):
        self.guest("a", 1000, 1100)
        (self.base / "evidence/timings/ready-a.json").unlink()
        result = self.summary()
        self.assertEqual(result["stages"]["boot-to-ready"]["count"], 0)
        self.assertIsNone(result["stages"]["boot-to-ready"]["median"])
        self.assertTrue(any(x["stage"] == "boot-to-ready" and x["reason"] == "missing-boundary"
                            for x in result["unavailable"]))
        self.assertFalse(result["stage_shares_complete"])

    def test_actual_cli_json_and_table_expose_diagnostic_scope(self):
        self.guest("slow", 1000, 6012)
        self.guest("fast", 2000, 5438)
        command = [sys.executable, "-I", "-B", str(Path(timings.__file__)), str(self.export)]
        result = subprocess.run([*command, "--json"], capture_output=True, timeout=5, check=True)
        parsed = json.loads(result.stdout)
        self.assertEqual(parsed["first_sent_to_last_reply_ms"], 5012)
        text = subprocess.run(command, capture_output=True, timeout=5, check=True).stdout.decode()
        self.assertIn("5012 ms", text)
        self.assertIn("wall-clock diagnostic; not scored or caller E2E", text)

    def test_missing_controller_reply_does_not_make_partial_envelope(self):
        self.guest("a", 1000, 1100)
        self.guest("b", 1200, 1300)
        del self.guests[1]["start_replied_ms"]
        self.controller.write_text(json.dumps({"drive": {"guests": self.guests}}))
        result = self.summary()
        self.assertNotIn("first_sent_to_last_reply_ms", result)
        self.assertNotIn("first_sent_to_last_reply_s", result)
        self.assertEqual(result["controller_pairs"], {"count": 1, "unavailable_count": 1})
        self.assertEqual(result["serial_gap_status"], "missing-controller-pairs")
        self.assertNotIn("gap", result["stages"])
        self.assertFalse(result["stage_shares_complete"])

    def test_missing_helper_record_keeps_controller_cohort_and_unavailable(self):
        self.guest("a", 1000, 1100)
        self.guest("b", 1200, 1300)
        (self.base / "evidence/timings/start-b.json").unlink()
        result = self.summary()
        self.assertEqual(result["agents"], 2)
        self.assertEqual(result["first_sent_to_last_reply_ms"], 300)
        self.assertEqual(result["start_ms"]["unavailable_count"], 1)
        self.assertFalse(result["stage_shares_complete"])
        self.assertTrue(any(x["handle"] == "b" for x in result["unavailable"]))

    def test_missing_stage_boundary_does_not_bridge_to_next_stage(self):
        self.guest("a", 1000, 1100, stages=[["start.queue", None], ["start.lock", 1020]])
        result = self.summary()
        for stage in ("start.queue", "start.lock"):
            self.assertEqual(result["stages"][stage]["count"], 0)
            self.assertIsNone(result["stages"][stage]["median"])
        self.assertFalse(result["stage_shares_complete"])

    def test_valid_serial_partition_preserves_values_and_shares(self):
        self.guest("a", 1000, 1100)
        self.guest("b", 1200, 1300)
        result = self.summary()
        self.assertEqual(result["first_sent_to_last_reply_ms"], 300)
        self.assertEqual(result["stages"]["gap"]["median"], 100)
        self.assertEqual(result["serial_gap_status"], "serial")
        self.assertTrue(result["stage_shares_complete"])
        self.assertEqual(result["unavailable"], [])
        self.assertAlmostEqual(sum(s["share"] for s in result["stages"].values()
                                   if s["share"] is not None), 1)

    def test_stage_p90_uses_ninth_of_ten_sorted_values(self):
        for value in range(1, 11):
            sent = 1000 + value * 200
            self.guest(str(value), sent, sent + 100, stages=[["start.queue", sent + 2 + value]])
        result = self.summary()
        self.assertEqual(result["stages"]["start.queue"]["count"], 10)
        self.assertEqual(result["stages"]["start.queue"]["p90"], 9)
        self.assertEqual(result["stages"]["start.queue"]["max"], 10)
        self.assertIn("nearest-rank", result["p90_method"])
        self.assertIn("p90: nearest-rank", timings.table(result))

    def test_serial_gap_p90_uses_ninth_of_ten_gaps(self):
        sent = 1000
        for index in range(11):
            self.guest(str(index), sent, sent + 100)
            sent += 100 + index + 1
        result = self.summary()
        self.assertEqual(result["serial_gap_status"], "serial")
        self.assertEqual(result["stages"]["gap"]["count"], 10)
        self.assertEqual(result["stages"]["gap"]["p90"], 9)
        self.assertEqual(result["stages"]["gap"]["max"], 10)

    def test_invalid_stage_sequences_retain_raw_evidence_and_no_provider_intervals(self):
        self.guest("a", 1000, 1100)
        path = self.base / "evidence/timings/start-a.json"
        record = json.loads(path.read_bytes())
        cases = [
            ([["start.queue", 1003], ["start.queue", 1010]], "duplicate-stage"),
            ([["start.future", 1010]], "unrecognized-stage"),
            ([["publish", 1010]], "unrecognized-stage"),
            ([["start.queue"]], "malformed-entry"),
            ([None], "malformed-entry"),
            ([[[], 1003]], "malformed-entry"),
            ([["start.queue", 1003, 1004]], "malformed-entry"),
            ({"start.queue": 1003}, "not-a-list"),
            (None, "not-a-list"),
        ]
        command = [sys.executable, "-I", "-B", str(Path(timings.__file__)), str(self.export), "--json"]
        for stages, problem in cases:
            with self.subTest(stages=stages):
                record["stages"] = stages
                path.write_text(json.dumps(record))
                result = self.summary()
                self.assertEqual(result["first_sent_to_last_reply_ms"], 100)
                self.assertFalse(result["stage_shares_complete"])
                self.assertTrue(all(s["share"] is None for s in result["stages"].values()))
                for name in (*timings.PROVIDER_STAGES, "publish"):
                    self.assertEqual(result["stages"][name]["count"], 0)
                    self.assertIsNone(result["stages"][name]["median"])
                invalid = next(x for x in result["unavailable"] if x["stage"] == "provider-stages")
                self.assertEqual(invalid["reason"], "invalid-stage-sequence")
                self.assertEqual(invalid["problem"], problem)
                self.assertEqual(invalid["raw_stages"], stages)
                parsed = json.loads(subprocess.run(command, capture_output=True, timeout=5, check=True).stdout)
                self.assertEqual(parsed, result)

    def test_historical_stage_order_keeps_valid_partition(self):
        self.guest("a", 1000, 1100,
                   stages=[["start.queue", 1003], ["start.lock", 1010], ["start.stage", 1020]])
        result = self.summary()
        self.assertTrue(result["stage_shares_complete"])
        self.assertEqual(result["unavailable"], [])
        self.assertEqual(result["stages"]["start.lock"]["median"], 7)
        self.assertEqual(result["stages"]["start.stage"]["median"], 10)

    def test_absent_export_and_empty_timings_have_no_invented_envelope(self):
        self.assertIsNone(timings.from_export(self.export / "absent"))
        result = self.summary()
        self.assertEqual(result["agents"], 0)
        self.assertEqual(result["stages"], {})
        self.assertNotIn("first_sent_to_last_reply_ms", result)
        self.assertIn("wall-clock diagnostic", timings.table(result))

    def test_historical_summary_is_rendered_without_revalidating_old_envelope(self):
        legacy = {"agents": 10, "failed": [], "stages": {}, "first_sent_to_last_reply_s": 4.4}
        self.assertIn("legacy reported envelope 4.4 s (not revalidated)", timings.table(legacy))
        self.assertNotIn("latest reply", timings.table(legacy))

    @unittest.skipUnless(os.environ.get("OPENSWARM_TIMING_EXPORT"), "retained native export not supplied")
    def test_retained_native10_export_is_read_only_and_reveals_one_negative(self):
        export = Path(os.environ["OPENSWARM_TIMING_EXPORT"])
        paths = [export / "manifest.json", export / "start-timings.json"]
        base = timings.run_dir(export)
        self.assertIsNotNone(base)
        paths += sorted((base / "evidence/timings").glob("*.json"))
        paths += sorted(base.glob("controller/evidence/*/*/controller.json"))
        before = {str(p): hashlib.sha256(p.read_bytes()).hexdigest() for p in paths}
        result = timings.from_export(export)
        self.assertEqual(result["agents"], 10)
        self.assertEqual(result["first_sent_to_last_reply_ms"], 5012)
        self.assertEqual(result["first_sent_to_last_reply_s"], 5.0)
        anomalies = [a for a in result["unavailable"] if a["reason"] == "negative-delta"]
        self.assertEqual([(a["handle"], a["stage"], a["raw_ms"]) for a in anomalies],
                         [("7ddec33a348e1d7fe47ae20fb15103e5", "start.queue", -1)])
        self.assertEqual(result["stages"]["start.queue"]["count"], 9)
        self.assertFalse(result["stage_shares_complete"])
        self.assertNotIn("gap", result["stages"])
        self.assertEqual(before, {str(p): hashlib.sha256(p.read_bytes()).hexdigest() for p in paths})
