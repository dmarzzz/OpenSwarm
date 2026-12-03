"""Fixture regression checks; these do not prove native isolation."""
import importlib.util
import json
import os
import pathlib
import subprocess
import tempfile
import unittest
from unittest.mock import MagicMock, patch

spec = importlib.util.spec_from_file_location("diagnostic_driver", pathlib.Path(__file__).with_name("run.py"))
driver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(driver)


class BarrierTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.stage = pathlib.Path(self.temp.name)
        self.receipts = self.stage / "receipts"
        self.receipts.mkdir()
        self.barrier = driver.CohortBarrier(self.stage, {"evidence_dir": str(self.stage)}, {"run": "diag50-test", "config_digest": "abc", "count": 50})
        self.reader = patch.object(driver, "sealed_json", lambda path: json.loads(path.read_bytes()))
        self.reader.start()
        self.addCleanup(self.reader.stop)
        self.sequence = 0

    def append(self, handle, state, fact=None, startup=None):
        row = {"sequence": self.sequence, "run": "diag50-test", "config": "abc", "protocol": "openswarm.lifecycle.receipt.v1", "status": {"handle": handle, "role": "agent", "state": state, "failure": None}, "fact": fact, "startup": startup}
        (self.receipts / f"event-{self.sequence:012}.json").write_text(json.dumps(row))
        self.sequence += 1

    def test_registered_and_starting_wait_without_releasing(self):
        self.append("one", "registered")
        self.append("one", "starting")
        self.assertIsNone(self.barrier.advance())
        self.assertFalse((self.stage / "barrier-release.json").exists())

    def test_missing_fiftieth_never_releases(self):
        for i in range(49):
            self.append(str(i), "registered")
            self.append(str(i), "running", {"k": "ready"}, {})
        with patch.object(driver.subprocess, "run") as typed:
            self.assertIsNone(self.barrier.advance())
            typed.assert_not_called()
        self.assertFalse((self.stage / "barrier-release.json").exists())

    def test_all_fifty_still_require_typed_verification(self):
        for i in range(50):
            self.append(str(i), "registered")
            self.append(str(i), "running", {"k": "ready"}, {})
        refused = subprocess.CompletedProcess([], 1, "", "incomplete evidence")
        with patch.object(driver.subprocess, "run", return_value=refused):
            with self.assertRaisesRegex(RuntimeError, "typed live receipts refused"):
                self.barrier.advance()
        self.assertFalse((self.stage / "barrier-release.json").exists())

    def test_failed_probe_never_releases(self):
        self.append("one", "running", {"k": "probe", "ok": False})
        with self.assertRaisesRegex(RuntimeError, "probe failed"):
            self.barrier.advance()
        self.assertFalse((self.stage / "barrier-release.json").exists())

    def test_stopping_guest_never_releases(self):
        self.append("one", "stopping")
        with self.assertRaisesRegex(RuntimeError, "guest failed"):
            self.barrier.advance()
        self.assertFalse((self.stage / "barrier-release.json").exists())


class CohortReservationTests(unittest.TestCase):
    def config(self):
        return {"recipes": [{"settings": {"episode_timeout_s": "600"}} for _ in range(50)], "limits": {"concurrent_starts": 1}, "admission": {"totals": {"cpu": {"num": 65, "den": 2}}}}

    def test_two_cpu_helper_requires_matching_total(self):
        config = self.config()
        self.assertEqual(driver.service_caps(config)["helper"], (200000, 512 << 20, 256, 8192))
        config["admission"]["totals"]["cpu"] = {"num": 31, "den": 1}
        with self.assertRaisesRegex(RuntimeError, "reservation differs"):
            driver.service_caps(config)

    def test_parallel_start_or_short_episode_refused(self):
        config = self.config()
        config["limits"]["concurrent_starts"] = 8
        with self.assertRaisesRegex(RuntimeError, "reservation differs"):
            driver.service_caps(config)
        config = self.config()
        config["recipes"][0]["settings"]["episode_timeout_s"] = "480"
        with self.assertRaisesRegex(RuntimeError, "reservation differs"):
            driver.service_caps(config)


class RootIdentityTests(unittest.TestCase):
    def test_file_anchor_is_checked_separately_from_owned_root_directory(self):
        with tempfile.TemporaryDirectory() as temp:
            base=pathlib.Path(temp);jail=base/'jail';jail.mkdir();(jail/'vm.json').write_text('{}')
            proc=base/'proc';proc.mkdir();(proc/'root').symlink_to(jail,target_is_directory=True)
            anchor=(jail/'vm.json').stat();startup={'root_device':anchor.st_dev,'root_inode':anchor.st_ino}
            self.assertNotEqual(jail.stat().st_ino,anchor.st_ino)
            driver.verify_root_identity(proc,jail,startup)
            with self.assertRaisesRegex(RuntimeError,'root/anchor identity differs'):
                driver.verify_root_identity(proc,jail,{'root_device':jail.stat().st_dev,'root_inode':jail.stat().st_ino})
            # Even the correct anchor file in another directory must not satisfy root identity.
            other=base/'other';other.mkdir();os.link(jail/'vm.json',other/'vm.json')
            (proc/'root').unlink();(proc/'root').symlink_to(other,target_is_directory=True)
            with self.assertRaisesRegex(RuntimeError,'root/anchor identity differs'):
                driver.verify_root_identity(proc,jail,startup)

class FaultTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.stage = pathlib.Path(self.temp.name)
        self.manifest = {"run": "diag3-fault", "config_digest": "abc", "count": 3, "fault_one": True}
        self.barrier = driver.CohortBarrier(self.stage, {}, self.manifest)
        self.barrier.last = {"one": {"recipe": "p1"}, "two": {"recipe": "p2"}, "three": {"recipe": "p3"}}
        self.observed = [{"handle": "one", "pid": 111, "pid_start_time": 42, "startup_digest": "startup"}]
        (self.stage / "envelope.json").write_text(json.dumps({"public_recipes": [{"participant": "agent-1", "recipe": "p1"}, {}, {}]}))
        self.reader = patch.object(driver, "sealed_json", lambda path: json.loads(path.read_bytes()))
        self.reader.start()
        self.addCleanup(self.reader.stop)

    def test_fault_only_signals_registered_pinned_fd_after_durable_intent(self):
        cohort = MagicMock()
        cohort.poll.return_value = []
        target = MagicMock()
        target.poll.return_value = [(91, 1)]
        def send(fd, sig, info, flags):
            self.assertEqual((fd, sig, info, flags), (91, driver.signal.SIGKILL, None, 0))
            self.assertTrue((self.stage / "fault-intent.json").exists())
            self.assertFalse((self.stage / "fault-receipt.json").exists())
        with patch.object(driver.signal, "pidfd_send_signal", side_effect=send, create=True) as signal_call, patch.object(driver.select, "poll", return_value=target):
            sha = self.barrier.inject_fault({91: "one", 92: "two", 93: "three"}, self.observed, cohort, "snap")
        self.assertEqual(len(sha), 64)
        signal_call.assert_called_once()
        cohort.unregister.assert_called_once_with(91)
        self.assertEqual(json.loads((self.stage / "fault-receipt.json").read_text())["remaining_live_count"], 2)

    def test_dead_cohort_refuses_fault_and_healthy_loss_refuses_receipt(self):
        cohort = MagicMock()
        cohort.poll.return_value = [(92, 1)]
        with patch.object(driver.signal, "pidfd_send_signal", create=True) as signal_call:
            with self.assertRaisesRegex(RuntimeError, "not live"):
                self.barrier.inject_fault({91: "one"}, self.observed, cohort, "snap")
            signal_call.assert_not_called()
        cohort.poll.side_effect = [[], [], [(92, 1)]]
        target = MagicMock(); target.poll.return_value = [(91, 1)]
        with patch.object(driver.signal, "pidfd_send_signal", create=True), patch.object(driver.select, "poll", return_value=target):
            with self.assertRaisesRegex(RuntimeError, "healthy cohort guest exited"):
                self.barrier.inject_fault({91: "one", 92: "two", 93: "three"}, self.observed, cohort, "snap")
        self.assertFalse((self.stage / "fault-receipt.json").exists())

    def test_exact_one_failed_journal_and_service_budget(self):
        (self.stage / "client").mkdir()
        rows = [{"kind": "guest_outcome", "participant": f"agent-{i}", "ok": i != 1} for i in range(1, 4)]
        rows.append({"kind": "final", "complete": False, "failures": ["guest evidence incomplete"]})
        path = self.stage / "client/journey.jsonl"
        path.write_text("".join(json.dumps(row)+"\n" for row in rows))
        self.assertEqual(driver.verify_fault_journal(self.stage)["healthy_completed"], 2)
        rows[1]["ok"] = False
        path.write_text("".join(json.dumps(row)+"\n" for row in rows))
        with self.assertRaisesRegex(RuntimeError, "unexpected failure set"):
            driver.verify_fault_journal(self.stage)
        config = {"recipes": [{"settings": {"episode_timeout_s": "120"}} for _ in range(3)], "limits": {"concurrent_starts": 1}, "admission": {"totals": {"cpu": {"num": 9, "den": 1}}}}
        self.assertEqual(driver.service_caps(config, True)["helper"][0], 200000)
        self.assertEqual(driver.expected_actions(self.manifest), [0, 3, 3])
        config["limits"]["concurrent_starts"] = 3
        with self.assertRaisesRegex(RuntimeError, "reservation differs"):
            driver.service_caps(config, True)

if __name__ == "__main__":
    unittest.main()
