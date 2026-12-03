"""State-machine failures leave independent durable attempts and host claims."""

from dataclasses import replace
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import sys
import tempfile
from threading import Barrier, Event
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.supervisor import ArchiveIdle, Binding, Budget, CleanupReadback, Refused, Trial


class TrialTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="openswarm-perf-supervisor-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.now = 100_000_000_000
        self.binding = Binding("host-1", "lease-1", "trial-1")
        self.budget = Budget(2, 20, 3, 5, 3, 10)
        self.trial = self.create(self.binding)

    def create(self, binding):
        trial = Trial(self.root, binding, self.budget, lambda: self.now)
        self.addCleanup(trial.close)
        return trial

    def rows(self, name="trial-1"):
        return [json.loads(line) for line in
                (self.root / "trials" / name / "ledger.jsonl").read_text().splitlines()]

    def work(self):
        self.trial.advance("setup")
        self.trial.advance("work")

    def retention(self):
        self.work()
        self.trial.advance("replay")
        self.trial.advance("retention")
        self.trial.archive_work_queued(99)

    def test_competing_attempt_survives_refusal_and_closed_owner_stays_claimed(self):
        self.trial.close()  # A dead owner cannot accidentally unlock a live host.
        with self.assertRaisesRegex(Refused, "host already claimed"):
            self.create(replace(self.binding, trial="trial-2"))
        self.assertTrue(self.trial.claim.is_dir())
        self.assertEqual(self.rows("trial-2")[-1]["code"], "HOST_ALREADY_CLAIMED")
        self.assertEqual(self.rows()[-1]["event"], "claimed")
        with self.assertRaises(FileExistsError):
            self.create(self.binding)

    def test_attempts_are_reserved_before_send_and_failure_is_not_overwritten(self):
        self.work()
        self.assertEqual(self.trial.reserve_model_attempt(), 1)
        self.assertEqual(self.trial.reserve_model_attempt(), 2)
        with self.assertRaisesRegex(Refused, "budget exhausted"):
            self.trial.reserve_model_attempt()
        self.trial.fail("LATER_CLEANUP_FAILURE")
        self.assertEqual(self.trial.first_failure, "MODEL_ATTEMPT_BUDGET_EXHAUSTED")
        rows = self.rows()
        self.assertEqual([r["attempt"] for r in rows if "attempt" in r], [1, 2])
        self.assertEqual([r["code"] for r in rows if r["event"] == "failed"],
                         ["MODEL_ATTEMPT_BUDGET_EXHAUSTED"])
        self.assertEqual([r["seq"] for r in rows], list(range(len(rows))))

    def test_concurrent_supervisors_cannot_both_claim_one_host(self):
        barrier = Barrier(2)

        def acquire(number):
            binding = Binding("racing-host", "lease-1", f"race-{number}")
            barrier.wait(timeout=2)
            try:
                trial = Trial(self.root, binding, self.budget)
            except Refused:
                return False
            trial.close()
            return True

        with ThreadPoolExecutor(max_workers=2) as pool:
            acquired = list(pool.map(acquire, (1, 2)))
        self.assertEqual(sum(acquired), 1)
        failures = [row for number in (1, 2) for row in self.rows(f"race-{number}")
                    if row["event"] == "failed"]
        self.assertEqual([row["code"] for row in failures], ["HOST_ALREADY_CLAIMED"])

    def test_concurrent_reservations_cannot_overspend_or_duplicate_ledger_sequence(self):
        trial = Trial(self.root, Binding("reservation-host", "lease-1", "reservation-race"),
                      replace(self.budget, max_model_attempts=1))
        self.addCleanup(trial.close)
        trial.advance("setup")
        trial.advance("work")
        append_started, release_append, second_finished = Event(), Event(), Event()
        append = trial._append

        def delayed_append(event, **fields):
            if event == "model_attempt_reserved" and not append_started.is_set():
                append_started.set()
                if not release_append.wait(timeout=2):
                    raise RuntimeError("test did not release durable append")
            append(event, **fields)

        def second_reservation():
            try:
                return trial.reserve_model_attempt()
            finally:
                second_finished.set()

        with mock.patch.object(trial, "_append", side_effect=delayed_append):
            with ThreadPoolExecutor(max_workers=2) as pool:
                first = pool.submit(trial.reserve_model_attempt)
                self.assertTrue(append_started.wait(timeout=2))
                second = pool.submit(second_reservation)
                try:
                    self.assertFalse(second_finished.wait(timeout=0.05))
                finally:
                    release_append.set()
                self.assertEqual(first.result(timeout=2), 1)
                with self.assertRaisesRegex(Refused, "budget exhausted"):
                    second.result(timeout=2)
        rows = self.rows("reservation-race")
        self.assertEqual([row["attempt"] for row in rows if "attempt" in row], [1])
        self.assertEqual([row["seq"] for row in rows], list(range(len(rows))))
        self.assertEqual(trial.model_attempts, 1)

    def test_uncertain_fsync_stops_admission_and_keeps_claim(self):
        self.work()
        with mock.patch("performance.supervisor.os.fsync", side_effect=OSError("injected fsync")):
            with self.assertRaisesRegex(OSError, "injected fsync"):
                self.trial.reserve_model_attempt()
        with self.assertRaisesRegex(Refused, "ledger storage failed"):
            self.trial.reserve_model_attempt()
        self.assertEqual(self.trial.model_attempts, 0)
        self.assertTrue(self.trial.claim.exists())
        self.assertEqual(len([row for row in self.rows() if "attempt" in row]), 1)

    def test_phase_deadline_and_retention_deadline_keep_evidence(self):
        self.work()
        self.now += 5_000_000_000
        with self.assertRaisesRegex(Refused, "work deadline"):
            self.trial.reserve_model_attempt()
        self.now += 10_000_000_000
        with self.assertRaisesRegex(Refused, "retention deadline"):
            self.trial.check_deadline()
        self.assertEqual(self.trial.first_failure, "DEADLINE_WORK")
        self.assertTrue(self.trial.claim.is_dir())
        self.assertEqual(self.rows()[-1]["event"], "retention_deadline_expired")

    def test_ttl_cannot_be_reset_by_changing_phase(self):
        self.trial.advance("setup")
        self.now += 20_000_000_000
        with self.assertRaisesRegex(Refused, "TTL expired"):
            self.trial.advance("work")
        self.assertEqual(self.trial.first_failure, "WORKLOAD_TTL_EXPIRED")

    def test_late_release_records_retention_failure_without_blocking_cleanup(self):
        self.retention()
        self.now += 10_000_000_000
        self.trial.release_fixture_host(CleanupReadback(self.binding, ()), ArchiveIdle(self.binding, 99))
        self.assertEqual(self.trial.first_failure, "DEADLINE_RETENTION")
        self.assertFalse(self.trial.claim.exists())
        rows = self.rows()
        self.assertEqual(rows[-2]["event"], "retention_deadline_expired")
        self.assertEqual(rows[-1]["first_failure"], "DEADLINE_RETENTION")

    def test_late_release_preserves_the_original_failure(self):
        self.work()
        self.trial.fail("WORKLOAD_FAILED")
        self.trial.archive_work_queued(1)
        self.now += 10_000_000_000
        self.trial.release_fixture_host(CleanupReadback(self.binding, ()), ArchiveIdle(self.binding, 1))
        self.assertEqual(self.rows()[-1]["first_failure"], "WORKLOAD_FAILED")

    def test_all_receipt_identities_and_archive_queue_counters_gate_reuse(self):
        self.retention()
        clean = CleanupReadback(self.binding, ())
        idle = ArchiveIdle(self.binding, 99)
        for field in ("host", "lease", "trial"):
            mismatch = replace(self.binding, **{field: "different"})
            with self.assertRaisesRegex(Refused, "identity mismatch"):
                self.trial.release_fixture_host(clean, replace(idle, binding=mismatch))
            with self.assertRaisesRegex(Refused, "identity mismatch"):
                self.trial.release_fixture_host(replace(clean, binding=mismatch), idle)
        for field in ("packing", "uploads", "fallback_pulls", "retries"):
            with self.assertRaisesRegex(Refused, "archive work remains"):
                self.trial.release_fixture_host(clean, replace(idle, **{field: 1}))
        with self.assertRaisesRegex(Refused, "entities remain"):
            self.trial.release_fixture_host(replace(clean, remaining_entities=("guest-1",)), idle)
        self.assertTrue(self.trial.claim.is_dir())

    def test_new_queue_generation_invalidates_idle_and_next_trial_cannot_reuse_receipt(self):
        self.retention()
        clean = CleanupReadback(self.binding, ())
        idle = ArchiveIdle(self.binding, 99)
        self.trial.archive_work_queued(100)
        with self.assertRaisesRegex(Refused, "stale archive idle"):
            self.trial.release_fixture_host(clean, idle)
        self.trial.release_fixture_host(clean, replace(idle, generation=100))
        self.assertFalse(self.trial.claim.exists())
        later = self.create(replace(self.binding, trial="trial-2"))
        later.fail("FIXTURE_FAILURE")
        later.archive_work_queued(100)
        with self.assertRaisesRegex(Refused, "identity mismatch"):
            later.release_fixture_host(clean, replace(idle, generation=100))
        self.assertEqual(self.rows()[-1]["native_acceptance"], False)

    def test_invalid_order_and_regressed_clock_refuse(self):
        with self.assertRaisesRegex(Refused, "phase transition"):
            self.trial.advance("replay")
        with self.assertRaisesRegex(Refused, "outside work"):
            self.trial.reserve_model_attempt()
        self.now -= 1
        with self.assertRaisesRegex(Refused, "clock regressed"):
            self.trial.advance("setup")

    def test_nonfinite_and_boolean_budgets_refuse(self):
        for value in (float("nan"), float("inf"), True, 0, -1):
            with self.assertRaisesRegex(Refused, "time budget"):
                replace(self.budget, work_s=value)
        with self.assertRaisesRegex(Refused, "model-attempt budget"):
            replace(self.budget, max_model_attempts=True)


if __name__ == "__main__":
    unittest.main()
