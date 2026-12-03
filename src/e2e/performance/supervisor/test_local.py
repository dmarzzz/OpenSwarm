"""Real local processes prove bounded execution, cancellation and quarantining."""

from dataclasses import asdict, replace
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.supervisor import ArchiveIdle, Binding, Budget, CleanupReadback, Refused, Trial
from performance.supervisor.local import LocalLimits, read_receipt, run_local


CHILD = Path(__file__).with_name("fixture_child.py")


@unittest.skipUnless(os.name == "posix", "requires POSIX sessions and pipes")
class LocalTests(unittest.TestCase):
    def setUp(self):
        evidence = os.environ.get("PERF_LOCAL_TEST_ROOT")
        if evidence:
            Path(evidence).mkdir(parents=True, exist_ok=True)
            self.root = Path(tempfile.mkdtemp(prefix=self._testMethodName + "-", dir=evidence)).resolve()
        else:
            self.temp = tempfile.TemporaryDirectory(prefix="openswarm-perf-local-")
            self.addCleanup(self.temp.cleanup)
            self.root = Path(self.temp.name)
        self.binding = Binding("local-host", "local-lease", "local-trial")
        self.budget = Budget(1, 8, 6, 6, 6, 5)
        self.limits = LocalLimits(stdout_bytes=2048, stderr_bytes=3072,
                                  term_grace_s=0.2, cleanup_s=2)

    def trial(self, budget=None):
        trial = Trial(self.root, self.binding, budget or self.budget)
        self.addCleanup(trial.close)
        trial.advance("setup")
        return trial

    def command(self, mode="ok"):
        return [sys.executable, str(CHILD), str(self.root / "pids"), "2", mode]

    def execute(self, trial, mode="ok"):
        return run_local(trial, self.command(mode), cwd=self.root,
                         trusted=True, limits=self.limits)

    def wait_for(self, condition, seconds=6):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            if condition():
                return
            time.sleep(0.01)
        self.fail("observable fixture condition missed its deadline")

    def full_tree(self):
        pids = self.root / "pids"
        return pids.exists() and len(pids.read_text().splitlines()) == 3

    def assert_tree_gone(self):
        self.assertTrue(self.full_tree(), "child and grandchild actually started")
        pids = [int(line.split()[1]) for line in (self.root / "pids").read_text().splitlines()]

        def all_gone():
            for pid in pids:
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    continue
                return False
            return True

        self.wait_for(all_gone)

    def test_normal_exit_retains_both_streams_and_never_releases_host(self):
        trial = self.trial()
        result = self.execute(trial)
        self.assertIsNone(result["failure"])
        self.assertEqual(result["command"]["returncode"], 0)
        self.assertTrue(result["command"]["exit_observed"])
        self.assertTrue(result["group_empty"])
        directory = trial.directory / "command-001"
        self.assertEqual((directory / "stdout.log").read_bytes(), b"fixture stdout\n")
        self.assertEqual((directory / "stderr.log").read_bytes(), b"fixture stderr\n")
        self.assertTrue(trial.claim.exists())
        rows = [json.loads(line) for line in (trial.directory / "ledger.jsonl").read_text().splitlines()]
        self.assertEqual(rows[-2]["event"], "local_command_reserved")
        self.assertEqual(rows[-1]["event"], "local_command_finished")
        self.assert_tree_gone()

    def test_failed_exit_and_later_deadline_keep_first_failure(self):
        trial = self.trial()
        result = self.execute(trial, "fail")
        self.assertEqual(result["command"]["returncode"], 7)
        self.assertEqual(trial.first_failure, "LOCAL_COMMAND_FAILED")
        trial.fail("LATER_FAILURE")
        self.assertEqual(trial.first_failure, "LOCAL_COMMAND_FAILED")
        self.assert_tree_gone()

    def test_phase_deadline_interrupts_blocked_tree(self):
        trial = self.trial(replace(self.budget, setup_s=1.5))
        start = time.monotonic()
        result = self.execute(trial, "blocked")
        self.assertLess(time.monotonic() - start, 5)
        self.assertEqual(trial.first_failure, "DEADLINE_SETUP")
        self.assertTrue(result["group_empty"])
        self.assert_tree_gone()

    def test_ttl_is_not_reset_for_local_phase(self):
        trial = self.trial(replace(self.budget, ttl_s=1.5))
        result = self.execute(trial, "blocked")
        self.assertEqual(result["failure"], "WORKLOAD_TTL_EXPIRED")
        self.assertTrue(result["group_empty"])
        self.assert_tree_gone()

    def test_both_stream_caps_cancel_without_unbounded_retention(self):
        trial = self.trial()
        result = self.execute(trial, "both")
        self.assertIn(result["failure"], ("LOCAL_STDOUT_LIMIT", "LOCAL_STDERR_LIMIT"))
        for stream in ("stdout", "stderr"):
            actual = (trial.directory / "command-001" / (stream + ".log")).stat().st_size
            self.assertEqual(actual, getattr(self.limits, stream + "_bytes"))
            self.assertTrue(result[stream + "_overflow"])
        self.assertTrue(result["group_empty"])
        self.assert_tree_gone()

    def test_parent_exception_cancels_tree_but_leaves_pending_claim(self):
        trial = self.trial()
        wait = subprocess.Popen.wait
        calls = 0

        def fail_first_wait(process, *args, **kwargs):
            nonlocal calls
            calls += 1
            if calls == 1:
                self.wait_for(self.full_tree)
                raise RuntimeError("injected supervisor failure")
            return wait(process, *args, **kwargs)

        with mock.patch("performance.supervisor.local.subprocess.Popen.wait", new=fail_first_wait):
            with self.assertRaisesRegex(RuntimeError, "injected supervisor"):
                self.execute(trial, "blocked")
        result = read_receipt(trial.directory / "command-001")
        self.assertEqual(result["failure"], "LOCAL_SUPERVISOR_LOST")
        self.assertTrue(result["group_empty"])
        self.assertEqual(trial.first_failure, "LOCAL_SUPERVISOR_FAILURE")
        trial.archive_work_queued(1)
        with self.assertRaisesRegex(Refused, "cleanup remains pending"):
            trial.release_fixture_host(CleanupReadback(self.binding, ()), ArchiveIdle(self.binding, 1))
        self.assert_tree_gone()

    def test_parent_sigkill_leaves_guardian_to_cancel_and_claim_to_recover(self):
        script = (
            "import sys; from pathlib import Path; sys.path.insert(0,sys.argv[1]); "
            "from performance.supervisor import Trial, Binding, Budget; "
            "from performance.supervisor.local import run_local, LocalLimits; "
            "root=Path(sys.argv[2]); "
            "t=Trial(root,Binding('local-host','local-lease','local-trial'),Budget(1,8,6,6,6,5)); "
            "t.advance('setup'); run_local(t,sys.argv[3:],cwd=root,trusted=True,"
            "limits=LocalLimits(cleanup_s=2))"
        )
        process = subprocess.Popen([sys.executable, "-c", script,
                                    str(Path(__file__).resolve().parents[2]), str(self.root),
                                    *self.command("blocked")])
        self.addCleanup(lambda: process.poll() is None and process.kill())
        self.wait_for(self.full_tree)
        process.kill()  # Direct child remains unreaped, so the identity is owned.
        self.assertEqual(process.wait(timeout=2), -signal.SIGKILL)
        directory = self.root / "trials/local-trial/command-001"
        self.wait_for(lambda: (directory / "result.json").exists())
        result = read_receipt(directory)
        self.assertEqual(result["failure"], "LOCAL_SUPERVISOR_LOST")
        self.assertTrue(result["group_empty"])
        self.assertEqual(len(list((self.root / "hosts").iterdir())), 1)
        self.assert_tree_gone()

    def test_leader_deadline_still_cancels_when_guardian_is_stopped(self):
        trial = self.trial(replace(self.budget, setup_s=1.5))
        wait = subprocess.Popen.wait
        stopped = False

        def pause_guardian(process, *args, **kwargs):
            nonlocal stopped
            if not stopped:
                stopped = True
                self.wait_for(self.full_tree)
                process.send_signal(signal.SIGSTOP)
                try:
                    self.assert_tree_gone()  # The guardian cannot make progress.
                finally:
                    process.send_signal(signal.SIGCONT)
            return wait(process, *args, **kwargs)

        with mock.patch("performance.supervisor.local.subprocess.Popen.wait", new=pause_guardian):
            result = self.execute(trial, "blocked")
        self.assertEqual(result["failure"], "DEADLINE_SETUP")
        self.assertTrue(result["group_empty"])

    def test_guardian_loss_is_cleaned_by_leader_but_has_no_valid_receipt(self):
        trial = self.trial()
        wait = subprocess.Popen.wait
        killed = False

        def kill_guardian(process, *args, **kwargs):
            nonlocal killed
            if not killed:
                killed = True
                self.wait_for(self.full_tree)
                process.kill()
            return wait(process, *args, **kwargs)

        with mock.patch("performance.supervisor.local.subprocess.Popen.wait", new=kill_guardian):
            with self.assertRaises(FileNotFoundError):
                self.execute(trial, "blocked")
        self.assert_tree_gone()
        self.assertTrue(trial.claim.exists())
        self.assertTrue(trial._local_pending)

    def test_durable_request_failure_never_launches_command(self):
        trial = self.trial()
        with mock.patch("performance.supervisor.local._write_private", side_effect=OSError("disk failure")):
            with self.assertRaisesRegex(OSError, "disk failure"):
                self.execute(trial)
        self.assertFalse((self.root / "pids").exists())
        self.assertEqual(trial.first_failure, "LOCAL_SUPERVISOR_FAILURE")
        self.assertTrue(trial.claim.exists())

    def test_pipe_preparation_failure_keeps_original_exception_and_failure(self):
        trial = self.trial()
        error = OSError("injected descriptor exhaustion")
        with mock.patch("performance.supervisor.local.os.pipe", side_effect=error):
            with self.assertRaises(OSError) as caught:
                self.execute(trial)
        self.assertIs(caught.exception, error)
        self.assertEqual(trial.first_failure, "LOCAL_SUPERVISOR_FAILURE")
        self.assertTrue(trial.claim.exists())
        self.assertFalse((self.root / "pids").exists())

    def test_directory_preparation_failure_keeps_original_exception_and_failure(self):
        trial = self.trial()
        error = OSError("injected directory failure")
        with mock.patch("performance.supervisor.local.Path.mkdir", side_effect=error):
            with self.assertRaises(OSError) as caught:
                self.execute(trial)
        self.assertIs(caught.exception, error)
        self.assertEqual(trial.first_failure, "LOCAL_SUPERVISOR_FAILURE")
        self.assertTrue(trial.claim.exists())
        self.assertFalse((self.root / "pids").exists())

    def test_gate_wait_crossing_deadline_refuses_real_exec(self):
        # Delay a ready gate inside select until five milliseconds past the real
        # shared deadline. A cached pre-select timestamp previously dispatched
        # touch here. All processes and pipes are real; only select is delayed.
        gate_read, gate_write = os.pipe()
        status_read, status_write = os.pipe()
        marker = self.root / "must-not-exist"
        request = {
            "argv": ["/usr/bin/touch", str(marker)], "cwd": str(self.root),
            "deadline_ns": time.clock_gettime_ns(time.CLOCK_MONOTONIC) + 1_000_000_000,
            "deadline_code": "DEADLINE_SETUP", "limits": {"term_grace_s": 0.1},
        }
        script = """
import json, sys, time
sys.path.insert(0, sys.argv[1])
from performance.supervisor import guardian
request=json.loads(sys.argv[2])
original=guardian.selectors.DefaultSelector
class DelayedGate:
    def __init__(self): self.inner=original()
    def register(self,*args): return self.inner.register(*args)
    def select(self, timeout):
        events=self.inner.select(timeout)
        if events:
            while guardian.host_ns() <= request['deadline_ns'] + 5_000_000:
                time.sleep(0.001)
        return events
guardian.selectors.DefaultSelector=DelayedGate
guardian.leader(request,int(sys.argv[3]),int(sys.argv[4]))
"""
        process = subprocess.Popen(
            [sys.executable, "-c", script, str(Path(__file__).resolve().parents[2]),
             json.dumps(request), str(gate_read), str(status_write)],
            pass_fds=(gate_read, status_write), start_new_session=True,
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        os.close(gate_read)
        os.close(status_write)
        try:
            os.write(gate_write, b"G")
            self.assertEqual(process.wait(timeout=4), -signal.SIGKILL)
            data = os.read(status_read, 4096)
            rows = [json.loads(line) for line in data.splitlines()]
            self.assertFalse(marker.exists(), "expired gate launched a real command")
            self.assertNotIn("command", [row["event"] for row in rows])
            self.assertIn({"event": "launch_refused", "code": "DEADLINE_SETUP"}, rows)
        finally:
            os.close(gate_write)
            os.close(status_read)
            if process.poll() is None:
                process.kill()
                process.wait(timeout=2)

    def test_missing_receipt_refuses_release_even_after_group_exits(self):
        trial = self.trial()
        with mock.patch("performance.supervisor.local.read_receipt", side_effect=Refused("missing receipt")):
            with self.assertRaisesRegex(Refused, "missing receipt"):
                self.execute(trial)
        trial.archive_work_queued(1)
        with self.assertRaisesRegex(Refused, "cleanup remains pending"):
            trial.release_fixture_host(CleanupReadback(self.binding, ()), ArchiveIdle(self.binding, 1))
        self.assert_tree_gone()

    def test_parent_loss_during_owner_save_withholds_launch_gate(self):
        directory = self.root / "command"
        directory.mkdir()
        marker = self.root / "must-not-exist"
        request = {
            "argv": ["/usr/bin/touch", str(marker)], "cwd": str(self.root),
            "deadline_ns": time.clock_gettime_ns(time.CLOCK_MONOTONIC) + 5_000_000_000,
            "deadline_code": "DEADLINE_SETUP", "limits": asdict(self.limits),
            "token": "a" * 32, "binding": asdict(self.binding), "supervisor_pid": os.getpid(),
        }
        (directory / "request.json").write_text(json.dumps(request))
        parent_read, parent_write = os.pipe()
        os.close(parent_write)  # Loss is already observable before guardian admission.
        script = """
import json, sys, time
from pathlib import Path
sys.path.insert(0, sys.argv[1])
from performance.supervisor import guardian
original=guardian.save
def delayed_save(path, value):
    if path.name == 'owner.json': time.sleep(1)  # Inject slow owner persistence.
    original(path,value)
guardian.save=delayed_save
directory=Path(sys.argv[2])
guardian.guardian(directory,int(sys.argv[3]),json.loads((directory/'request.json').read_text()))
"""
        process = subprocess.Popen(
            [sys.executable, "-c", script, str(Path(__file__).resolve().parents[2]),
             str(directory), str(parent_read)], pass_fds=(parent_read,),
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        os.close(parent_read)
        try:
            self.assertEqual(process.wait(timeout=5), 0)
            result = read_receipt(directory)
            self.assertEqual(result["failure"], "LOCAL_SUPERVISOR_LOST")
            self.assertIsNone(result["command"])
            self.assertTrue(result["dispatch_refused"])
            self.assertTrue(result["group_empty"])
            self.assertFalse(marker.exists())
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=2)

    def exercise_status_loss(self, after_command):
        # Keep the direct leader unreaped through every cleanup signal. Even a
        # regressed watchdog must not leave the test's real sleep child alive.
        gate_read, gate_write = os.pipe()
        status_read, status_write = os.pipe()
        marker = self.root / "target-pid"
        release = self.root / "exit-command"
        command = 'echo $$ > "$1"; exec /bin/sleep 10'
        if after_command:
            command = ('/bin/sleep 10 & echo $! > "$1"; '
                       'while [ ! -f "$2" ]; do /bin/sleep 0.01; done; exit 0')
        request = {
            "argv": ["/bin/sh", "-c", command, "fixture", str(marker), str(release)],
            "cwd": str(self.root),
            "deadline_ns": time.clock_gettime_ns(time.CLOCK_MONOTONIC) + 2_000_000_000,
            "deadline_code": "DEADLINE_SETUP", "limits": {"term_grace_s": 0.1},
        }
        script = """
import json,sys,time
from pathlib import Path
sys.path.insert(0,sys.argv[1])
from performance.supervisor import guardian
original=guardian.message
def message(fd, **value):
    # Exercise notification failure only after the target visibly starts.
    if value['event'] == 'command':
        until=time.monotonic()+1
        marker=Path(sys.argv[5])
        while (not marker.exists() or marker.stat().st_size == 0) and time.monotonic()<until:
            time.sleep(.001)
    original(fd,**value)
guardian.message=message
guardian.leader(json.loads(sys.argv[2]),int(sys.argv[3]),int(sys.argv[4]))
"""
        process = subprocess.Popen(
            [sys.executable, "-c", script, str(Path(__file__).resolve().parents[2]),
             json.dumps(request), str(gate_read), str(status_write), str(marker)],
            pass_fds=(gate_read, status_write), start_new_session=True,
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        os.close(gate_read)
        os.close(status_write)
        target_pid = None
        observed = {"notification": "exit" if after_command else "command", "leader_pid": process.pid}
        failure = None
        status_data = bytearray()

        def status_received():
            try:
                status_data.extend(os.read(status_read, 4096))
            except BlockingIOError:
                pass
            self.assertLessEqual(len(status_data), 4096)
            return b"\n" in status_data

        def leader_is_zombie():
            # Python 3.9 on macOS has no waitid(WNOWAIT). Query this one owned
            # PID without poll/wait: the unreaped child keeps its PGID pinned.
            result = subprocess.run(["/bin/ps", "-p", str(process.pid), "-o", "stat="],
                                    stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                    timeout=1, check=False)
            observed["leader_state_before_cleanup"] = result.stdout.decode().strip()
            return result.returncode == 0 and result.stdout.strip().startswith(b"Z")

        def absent(pid, group=False):
            try:
                (os.killpg if group else os.kill)(pid, 0)
            except ProcessLookupError:
                return True
            except PermissionError:
                return False  # Unknown now; bounded readback must retry.
            return False

        try:
            if not after_command:
                os.close(status_read)
                status_read = -1
            os.write(gate_write, b"G")
            if after_command:
                os.set_blocking(status_read, False)
                self.wait_for(status_received, 1.5)
                row = json.loads(status_data.splitlines()[0])
                self.assertEqual(row["event"], "command")
                observed["command_pid"] = row["pid"]
                os.close(status_read)
                status_read = -1
                release.touch()  # Command exit now attempts the broken status pipe.
            self.wait_for(lambda: marker.exists() and marker.stat().st_size > 0, 1.5)
            target_pid = int(marker.read_text())
            observed["target_pid"] = target_pid
            self.wait_for(leader_is_zombie, 3)
            self.wait_for(lambda: absent(target_pid), 1)
            observed["target_absent_before_test_cleanup"] = True
        except BaseException as error:
            failure = error
        finally:
            try:
                # Signal before reaping even when the test already failed. A
                # zombie-only group may deny signals on Darwin; readback below
                # remains mandatory and is the only absence proof.
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    pass
                returncode = process.wait(timeout=2)
                self.wait_for(lambda: absent(process.pid, group=True), 2)
                if target_pid is not None:
                    self.wait_for(lambda: absent(target_pid), 2)
                observed.update(leader_returncode=returncode, group_empty_after_cleanup=True,
                                original_failure=type(failure).__name__ if failure else None)
                (self.root / "status-loss.json").write_text(json.dumps(observed, sort_keys=True))
            except BaseException as cleanup_error:
                if failure is not None:
                    raise failure from cleanup_error
                raise
            finally:
                os.close(gate_write)
                if status_read >= 0:
                    os.close(status_read)
        if failure is not None:
            raise failure
        self.assertEqual(returncode, -signal.SIGKILL)

    def test_lost_command_notification_cannot_disable_watchdog(self):
        self.exercise_status_loss(after_command=False)

    def test_lost_exit_notification_cannot_disable_watchdog(self):
        self.exercise_status_loss(after_command=True)

    def test_ambiguous_cleanup_keeps_claim(self):
        trial = self.trial()
        real_read = read_receipt

        def ambiguous(directory):
            result = real_read(directory)
            result.update(group_empty=False, failure="LOCAL_CLEANUP_UNCONFIRMED")
            return result

        with mock.patch("performance.supervisor.local.read_receipt", side_effect=ambiguous):
            self.execute(trial)
        trial.archive_work_queued(1)
        with self.assertRaisesRegex(Refused, "cleanup remains pending"):
            trial.release_fixture_host(CleanupReadback(self.binding, ()), ArchiveIdle(self.binding, 1))
        self.assert_tree_gone()

    def test_untrusted_or_native_requests_refuse_before_admission(self):
        trial = self.trial()
        for kwargs in ({}, {"trusted": True, "containment_required": True},
                       {"trusted": True, "native_cleanup": True}):
            with self.assertRaisesRegex(Refused, "trusted local commands only"):
                run_local(trial, self.command(), cwd=self.root, **kwargs)
        self.assertFalse((trial.directory / "command-001").exists())

    def test_recovery_never_signals_persisted_pid_and_checks_owner(self):
        trial = self.trial()
        self.execute(trial)
        directory = trial.directory / "command-001"
        with mock.patch("os.kill", side_effect=AssertionError("recovery signalled PID")), \
                mock.patch("os.killpg", side_effect=AssertionError("recovery signalled group")):
            self.assertTrue(read_receipt(directory)["group_empty"])
        owner = json.loads((directory / "owner.json").read_text())
        owner["token"] = "0" * 32
        (directory / "owner.json").write_text(json.dumps(owner))
        with self.assertRaisesRegex(Refused, "owner mismatch"):
            read_receipt(directory)

    def test_incomplete_success_or_truncated_capture_is_not_a_receipt(self):
        trial = self.trial()
        self.execute(trial)
        directory = trial.directory / "command-001"
        original = (directory / "result.json").read_text()
        result = json.loads(original)
        del result["command"]
        (directory / "result.json").write_text(json.dumps(result))
        with self.assertRaisesRegex(Refused, "incomplete local success"):
            read_receipt(directory)
        (directory / "result.json").write_text(original)
        (directory / "stdout.log").write_bytes(b"")
        with self.assertRaisesRegex(Refused, "invalid local output"):
            read_receipt(directory)


if __name__ == "__main__":
    unittest.main()
