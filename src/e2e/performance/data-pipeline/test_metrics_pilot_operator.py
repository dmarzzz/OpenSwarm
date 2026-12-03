"""Operator control-flow tests; mocked services do not prove native cleanup."""

import importlib.util
import io
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import Mock, patch

spec = importlib.util.spec_from_file_location(
    "pilot_operator", Path(__file__).with_name("metrics_pilot_operator.py")
)
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


class Operator(unittest.TestCase):
    def make(self, root):
        pilot = object.__new__(m.Pilot)
        pilot.out = root
        pilot.base = root
        pilot.run = "metricstrace-p1-off"
        pilot.mode = "off"
        pilot.plan = {"source": "fixture"}
        pilot.env = os.environ.copy()
        pilot.entry = ["fixture-host"]
        return pilot

    def test_fixed_alternation(self):
        rows = m.allocation()
        self.assertEqual(len({r["run"] for r in rows}), 24)
        for i in range(12):
            pair = rows[2 * i : 2 * i + 2]
            self.assertEqual([r["pair"] for r in pair], [i + 1] * 2)
            self.assertEqual(
                [r["mode"] for r in pair], ["off", "on"] if i % 2 == 0 else ["on", "off"]
            )

    def test_admission_failure_still_recovers_closes_and_finishes(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            pilot.gates = Mock(side_effect=RuntimeError("lease elapsed"))
            pilot.command = Mock(
                side_effect=[RuntimeError("recover failed"), RuntimeError("export failed"), None]
            )
            pilot.finish = Mock()
            with self.assertRaisesRegex(RuntimeError, "experiment failed"):
                pilot.execute()
            self.assertEqual(
                [call.args[0] for call in pilot.command.call_args_list],
                ["recover", "export", "close"],
            )
            pilot.finish.assert_called_once()
            result = m.read(pilot.out / "failure.json")
            self.assertEqual(result["original"], "lease elapsed")
            self.assertEqual(
                [e["operation"] for e in result["cleanup_errors"]], ["recover", "export"]
            )

    def prepared(self, pilot, finished_at):
        root = pilot.base / "native-host-runs" / pilot.run
        (root / "receipts").mkdir(parents=True)
        m.save(root / "receipts/08-egress.json", {"finished_at": finished_at})
        m.save(root / "config.json", {"rid": "fixture-rid"})
        pilot.host = "root@192.0.2.1"
        pilot.gates = Mock()
        pilot.command = Mock()
        pilot.finish = Mock()

    def connected(self, pilot, at):
        m.save(
            pilot.out / "viewer-connected.json",
            {
                "connected": True,
                "browser_verified": True,
                "run": pilot.run,
                "rid": "fixture-rid",
                "host": pilot.host,
                "at": at,
            },
        )

    def test_wait_executes_after_receipt_and_rechecks_admission(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            self.prepared(pilot, 1000)

            def acknowledge(_):
                pilot.command.assert_not_called()
                self.connected(pilot, 1000)

            with (
                patch.object(m.time, "time", return_value=1000),
                patch.object(m.time, "sleep", side_effect=acknowledge),
            ):
                pilot.execute(wait_for_browser=True)
            self.assertEqual(pilot.gates.call_count, 2)
            self.assertEqual(
                [c.args[0] for c in pilot.command.call_args_list],
                ["run", "export", "close", "audit"],
            )

    def test_conduct_prepares_arms_and_launches_before_browser_then_reaps_before_audit(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            self.prepared(pilot, 1000)
            self.connected(pilot, 1000)
            events = []
            viewer = Mock()
            viewer.poll.return_value = None
            pilot.setup = Mock(side_effect=lambda: events.append("setup"))
            pilot.arm = Mock(side_effect=lambda: events.append("arm"))
            pilot.launch_viewer = Mock(side_effect=lambda: events.append("view") or viewer)
            pilot.command = Mock(side_effect=lambda action, *_: events.append(action))
            pilot.finish = Mock(side_effect=lambda: events.append("finish"))
            pilot.reap_viewer = Mock(side_effect=lambda child: events.append("reap"))
            with patch.object(m.time, "time", return_value=1000):
                pilot.execute(wait_for_browser=True, prepare_and_view=True)
            self.assertEqual(
                events,
                ["setup", "arm", "view", "run", "export", "close", "finish", "reap", "audit"],
            )
            pilot.reap_viewer.assert_called_once_with(viewer)

    def test_conduct_preparation_failures_preserve_first_error_and_cleanup(self):
        for stage in ("setup", "arm", "launch_viewer"):
            with self.subTest(stage=stage), tempfile.TemporaryDirectory() as tmp:
                pilot = self.make(Path(tmp))
                pilot.setup, pilot.arm, pilot.launch_viewer = Mock(), Mock(), Mock()
                getattr(pilot, stage).side_effect = RuntimeError("first " + stage)
                pilot.command = Mock()
                pilot.finish = Mock()
                with self.assertRaisesRegex(RuntimeError, "experiment failed"):
                    pilot.execute(wait_for_browser=True, prepare_and_view=True)
                self.assertEqual(m.read(pilot.out / "failure.json")["original"], "first " + stage)
                self.assertEqual(
                    [c.args[0] for c in pilot.command.call_args_list],
                    ["recover", "export", "close"],
                )
                pilot.finish.assert_called_once()

    def test_viewer_exit_before_browser_receipt_never_runs_and_is_reaped(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            self.prepared(pilot, 1000)
            viewer = Mock()
            viewer.poll.return_value = 2
            pilot.setup, pilot.arm = Mock(), Mock()
            pilot.launch_viewer = Mock(return_value=viewer)
            pilot.reap_viewer = Mock(side_effect=RuntimeError("child failed"))
            with patch.object(m.time, "time", return_value=1000):
                with self.assertRaisesRegex(RuntimeError, "experiment failed"):
                    pilot.execute(wait_for_browser=True, prepare_and_view=True)
            result = m.read(pilot.out / "failure.json")
            self.assertEqual(result["original"], "viewer exited before browser connection")
            self.assertEqual(
                result["cleanup_errors"], [{"operation": "reap_viewer", "error": "child failed"}]
            )
            self.assertNotIn("run", [c.args[0] for c in pilot.command.call_args_list])
            pilot.finish.assert_called_once()
            pilot.reap_viewer.assert_called_once_with(viewer)

    def test_conduct_browser_timeout_reaps_viewer_without_starting_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            self.prepared(pilot, 880.1)
            viewer = Mock()
            viewer.poll.return_value = None
            pilot.setup, pilot.arm = Mock(), Mock()
            pilot.launch_viewer = Mock(return_value=viewer)
            pilot.reap_viewer = Mock()
            with (
                patch.object(m.time, "time", return_value=1000),
                patch.object(m.time, "monotonic", side_effect=[10, 10, 10.2]),
                patch.object(m.time, "sleep"),
            ):
                with self.assertRaisesRegex(RuntimeError, "experiment failed"):
                    pilot.execute(wait_for_browser=True, prepare_and_view=True)
            self.assertEqual(
                m.read(pilot.out / "failure.json")["original"], "browser connection deadline"
            )
            self.assertNotIn("run", [c.args[0] for c in pilot.command.call_args_list])
            pilot.finish.assert_called_once()
            pilot.reap_viewer.assert_called_once_with(viewer)

    def test_interruption_during_setup_keeps_failure_and_cleanup(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            pilot.setup = Mock(side_effect=KeyboardInterrupt())
            pilot.command, pilot.finish = Mock(), Mock()
            with self.assertRaisesRegex(RuntimeError, "experiment failed"):
                pilot.execute(wait_for_browser=True, prepare_and_view=True)
            self.assertEqual(m.read(pilot.out / "failure.json")["original"], "KeyboardInterrupt")
            self.assertEqual(
                [c.args[0] for c in pilot.command.call_args_list], ["recover", "export", "close"]
            )
            pilot.finish.assert_called_once()

    def test_duplicate_execution_cannot_recover_or_close_first_owner(self):
        for marker in (
            "execute-admission.json",
            "run.intent.json",
            "failure.json",
            "accepted.json",
        ):
            with self.subTest(marker=marker), tempfile.TemporaryDirectory() as tmp:
                pilot = self.make(Path(tmp))
                m.save(pilot.out / marker, {"original": True})
                pilot.command, pilot.finish, pilot.setup = Mock(), Mock(), Mock()
                expected = FileExistsError if marker == "execute-admission.json" else RuntimeError
                message = (
                    "File exists"
                    if marker == "execute-admission.json"
                    else "^execution already attempted$"
                )
                with self.assertRaisesRegex(expected, message):
                    pilot.execute(wait_for_browser=True, prepare_and_view=True)
                pilot.setup.assert_not_called()
                pilot.command.assert_not_called()
                pilot.finish.assert_not_called()
                self.assertEqual(m.read(pilot.out / marker), {"original": True})

    def test_termination_signal_enters_cleanup_and_restores_prior_handlers(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            before = {
                number: signal.getsignal(number) for number in (signal.SIGTERM, signal.SIGINT)
            }
            pilot.setup = Mock(side_effect=lambda: signal.raise_signal(signal.SIGTERM))
            pilot.command, pilot.finish = Mock(), Mock()
            with m.cleanup_signals():
                with self.assertRaisesRegex(RuntimeError, "experiment failed"):
                    pilot.execute(wait_for_browser=True, prepare_and_view=True)
                self.assertEqual(signal.getsignal(signal.SIGTERM), signal.SIG_IGN)
                self.assertEqual(signal.getsignal(signal.SIGINT), signal.SIG_IGN)
            self.assertEqual(
                m.read(pilot.out / "failure.json")["original"], "operator interrupted by SIGTERM"
            )
            self.assertEqual({number: signal.getsignal(number) for number in before}, before)
            self.assertEqual(
                [c.args[0] for c in pilot.command.call_args_list], ["recover", "export", "close"]
            )
            pilot.finish.assert_called_once()

    def test_reap_viewer_stops_only_owned_live_child_and_never_qualifies_forced_stop(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            ready = pilot.out / "ready"
            child = subprocess.Popen(
                [
                    sys.executable,
                    "-IB",
                    "-c",
                    f"import time;from pathlib import Path;Path({str(ready)!r}).touch();time.sleep(30)",
                ],
                start_new_session=True,
            )
            unrelated = subprocess.Popen(
                [sys.executable, "-IB", "-c", "import time;time.sleep(30)"], start_new_session=True
            )
            try:
                deadline = time.monotonic() + 5
                while not ready.exists() and child.poll() is None:
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.01)
                self.assertTrue(ready.exists())
                with self.assertRaisesRegex(RuntimeError, "viewer child did not finish cleanly"):
                    pilot.reap_viewer(child)
                self.assertIsNotNone(child.poll())
                self.assertTrue(m.read(pilot.out / "viewer-child.json")["forced_stop"])
                with self.assertRaises(ProcessLookupError):
                    os.kill(child.pid, 0)
                self.assertIsNone(unrelated.poll())
            finally:
                if child.poll() is None:
                    os.killpg(child.pid, signal.SIGKILL)
                child.wait(timeout=5)
                unrelated.terminate()
                unrelated.wait(timeout=5)

    def test_reap_viewer_accepts_clean_exit_without_signal(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            with subprocess.Popen(
                [sys.executable, "-IB", "-c", "pass"], start_new_session=True
            ) as child:
                self.assertEqual(child.wait(timeout=5), 0)
                with patch.object(m.os, "killpg") as signal_group:
                    pilot.reap_viewer(child)
                signal_group.assert_not_called()
            self.assertEqual(
                m.read(pilot.out / "viewer-child.json"), {"code": 0, "forced_stop": False}
            )

    def test_missing_browser_times_out_and_cleans_up_even_after_clock_rollback(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            self.prepared(pilot, 880.1)
            with (
                patch.object(m.time, "time", side_effect=[1000, 900]),
                patch.object(m.time, "monotonic", side_effect=[10, 10, 10.2]),
                patch.object(m.time, "sleep"),
            ):
                with self.assertRaisesRegex(RuntimeError, "experiment failed"):
                    pilot.execute(wait_for_browser=True)
            self.assertEqual(
                m.read(pilot.out / "failure.json")["original"], "browser connection deadline"
            )
            self.assertEqual(
                [c.args[0] for c in pilot.command.call_args_list],
                ["recover", "export", "close"],
            )
            pilot.finish.assert_called_once()

    def test_late_receipt_does_not_bypass_preparation_guard(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            self.prepared(pilot, 1000)

            def acknowledge(_):
                self.connected(pilot, 1121)

            with (
                patch.object(m.time, "time", side_effect=[1000, 1121]),
                patch.object(m.time, "sleep", side_effect=acknowledge),
            ):
                with self.assertRaisesRegex(RuntimeError, "experiment failed"):
                    pilot.execute(wait_for_browser=True)
            self.assertEqual(
                m.read(pilot.out / "failure.json")["original"],
                "prepared run aged past execution guard",
            )
            self.assertNotIn("run", [c.args[0] for c in pilot.command.call_args_list])
            pilot.finish.assert_called_once()

    def test_source_change_during_browser_wait_prevents_execution(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            self.prepared(pilot, 1000)
            pilot.gates.side_effect = [None, RuntimeError("source changed")]
            with (
                patch.object(m.time, "time", return_value=1000),
                patch.object(m.time, "sleep", side_effect=lambda _: self.connected(pilot, 1000)),
            ):
                with self.assertRaisesRegex(RuntimeError, "experiment failed"):
                    pilot.execute(wait_for_browser=True)
            self.assertEqual(m.read(pilot.out / "failure.json")["original"], "source changed")
            self.assertNotIn("run", [c.args[0] for c in pilot.command.call_args_list])

    def test_receipt_after_monotonic_deadline_cannot_use_rolled_back_wall_clock(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            self.prepared(pilot, 880.1)
            with (
                patch.object(m.time, "time", side_effect=[1000, 900]),
                patch.object(m.time, "monotonic", side_effect=[10, 10, 10.2]),
                patch.object(m.time, "sleep", side_effect=lambda _: self.connected(pilot, 900)),
            ):
                with self.assertRaisesRegex(RuntimeError, "experiment failed"):
                    pilot.execute(wait_for_browser=True)
            self.assertEqual(
                m.read(pilot.out / "failure.json")["original"], "browser connection deadline"
            )
            self.assertNotIn("run", [c.args[0] for c in pilot.command.call_args_list])

    def test_admission_recheck_must_finish_before_monotonic_deadline(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            self.prepared(pilot, 880.1)
            self.connected(pilot, 1000)
            with (
                patch.object(m.time, "time", return_value=1000),
                patch.object(m.time, "monotonic", side_effect=[10, 10, 10.2]),
            ):
                with self.assertRaisesRegex(RuntimeError, "experiment failed"):
                    pilot.execute(wait_for_browser=True)
            self.assertEqual(pilot.gates.call_count, 2)
            self.assertEqual(
                m.read(pilot.out / "failure.json")["original"], "browser connection deadline"
            )
            self.assertNotIn("run", [c.args[0] for c in pilot.command.call_args_list])

    def test_browser_publishes_complete_receipt_without_overwriting_evidence(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            self.prepared(pilot, 1000)
            pilot.plan.update(host="192.0.2.1", port=8837)
            observation = pilot.out / "observed.txt"
            observation.write_text(f"STARTING {pilot.run} 192.0.2.1")
            where = {"kind": "ssh", "name": pilot.run, "ip": "192.0.2.1"}
            runs = [{"name": pilot.run, "agents": 10, "sandbox": "firecracker"}]
            save = m.save

            def inspected_save(path, value):
                save(path, value)
                if path.name == "viewer-connected.pending.json":
                    self.assertFalse((pilot.out / "viewer-connected.json").exists())
                    self.assertEqual(m.read(path)["rid"], "fixture-rid")

            with (
                patch.object(
                    m.urllib.request,
                    "urlopen",
                    side_effect=[
                        io.BytesIO(json.dumps(where).encode()),
                        io.BytesIO(json.dumps(runs).encode()),
                    ],
                ),
                patch.object(m, "save", side_effect=inspected_save),
            ):
                pilot.browser(observation, "11")
            published = (pilot.out / "viewer-connected.json").read_bytes()
            self.assertTrue(m.read(pilot.out / "viewer-connected.json")["browser_verified"])
            self.assertFalse((pilot.out / "viewer-connected.pending.json").exists())
            with patch.object(
                m.urllib.request,
                "urlopen",
                side_effect=[
                    io.BytesIO(json.dumps(where).encode()),
                    io.BytesIO(json.dumps(runs).encode()),
                ],
            ):
                with self.assertRaises(FileExistsError):
                    pilot.browser(observation, "11")
            self.assertEqual((pilot.out / "viewer-connected.json").read_bytes(), published)

    def test_bad_mirror_does_not_skip_viewer_or_remote_stop(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            pilot.settle_mirror = Mock(side_effect=RuntimeError("bad mirror"))
            pilot.stop_viewer = Mock(side_effect=RuntimeError("bad viewer"))
            pilot.remote = Mock(
                side_effect=[
                    {"finished": False},
                    {"files": {}, "sha256": {}, "complete": True, "errors": []},
                ]
            )
            with self.assertRaisesRegex(RuntimeError, "finish failed"):
                pilot.finish()
            pilot.stop_viewer.assert_called_once()
            self.assertEqual(
                [c.args[0] for c in pilot.remote.call_args_list], ["finish", "readback"]
            )
            result = m.read(pilot.out / "finish.receipt.json")
            self.assertFalse(result["ok"])
            self.assertEqual(
                [e["operation"] for e in result["errors"]], ["mirror", "stop_viewer", "finish"]
            )

    def test_reused_viewer_pid_never_signalled(self):
        with tempfile.TemporaryDirectory() as tmp:
            pilot = self.make(Path(tmp))
            m.save(pilot.out / "viewer-launch.json", {"pid": 12345, "started": "original"})
            with (
                patch.object(m, "identity", return_value="other"),
                patch.object(m.os, "kill") as kill,
            ):
                with self.assertRaisesRegex(RuntimeError, "PID reused"):
                    pilot.stop_viewer()
                kill.assert_not_called()

    def test_inventory_refuses_symlink(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "file").write_text("record")
            self.assertEqual(m.inventory(root)[0]["bytes"], 6)
            (root / "link").symlink_to(root / "file")
            with self.assertRaisesRegex(RuntimeError, "mirror type"):
                m.inventory(root)

    def test_command_timeout_reaps_owned_process_group_and_retains_failure(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pilot = self.make(root)
            pidfile = root / "pid.json"
            # The shell-free child writes its own identity before waiting. The
            # operator must terminate its session on timeout and preserve failure.
            code = (
                "import os,json,time;from pathlib import Path;"
                f"Path({str(pidfile)!r}).write_text(json.dumps(os.getpid()));time.sleep(30)"
            )
            try:
                with self.assertRaisesRegex(RuntimeError, "probe failed"):
                    pilot.command("probe", [sys.executable, "-IB", "-c", code], 0.5)
                pid = json.loads(pidfile.read_text())
                with self.assertRaises(ProcessLookupError):
                    os.kill(pid, 0)
                receipt = m.read(root / "probe.receipt.json")
                self.assertEqual(receipt["error"], "TimeoutExpired")
                self.assertIsNone(receipt["code"])
            finally:
                if pidfile.exists():
                    try:
                        os.killpg(json.loads(pidfile.read_text()), signal.SIGKILL)
                    except ProcessLookupError:
                        pass


if __name__ == "__main__":
    unittest.main()
