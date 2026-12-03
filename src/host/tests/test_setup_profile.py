"""Setup timing contracts with injected clocks and transports; no host or cloud."""
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from oswhost.core import Refusal, Run, read_json, run_step  # noqa: E402
from oswhost.remote import Result  # noqa: E402
from oswhost.setup_profile import LIMIT, ProfiledRemote, SetupProfile, exported  # noqa: E402
from oswhost import workflow  # noqa: E402
from test_host import Harness, REAL_SPEC  # noqa: E402


@mock.patch.dict(os.environ, {"OPENSWARM_SETUP_PROFILE": "1"})
class SetupTimings(unittest.TestCase):
    def test_named_intervals_are_separate_and_never_capture_payloads(self):
        clock = iter((10, 20, 50, 60))
        profile = SetupProfile(lambda: next(clock))
        transport = mock.Mock(profile_transport="ssh")
        transport.run.return_value = Result(0, b"secret-output", b"\n".join((
            b"OSW_SETUP_V1 register.hash-artifacts 15 ok",
            b"OSW_SETUP_V1 secret-token 3 ok", b"secret-error",
            b"OSW_SETUP_V1 register.plan -1 ok", b"OSW_SETUP_V1 register.plan 10 maybe")))
        remote = ProfiledRemote(transport, profile)
        remote.run("secret-command", stdin=b"secret-key", operation="register.bootstrap")
        transport.run.assert_called_once_with("secret-command", stdin=b"secret-key")
        seen = profile.snapshot()
        self.assertEqual(seen["elapsed_ns"], 50)
        self.assertEqual(seen["client_actions"], [{"sequence": 0, "operation": "register.bootstrap",
                         "transport": "ssh", "outcome": "ok", "start_offset_ns": 10, "elapsed_ns": 30}])
        self.assertEqual(seen["remote_operations"], [{"client_sequence": 0,
                         "operation": "register.hash-artifacts", "elapsed_ns": 15, "outcome": "ok"}])
        self.assertEqual(seen["remote_coverage"], "observed")
        self.assertNotIn("secret", json.dumps(seen))

    def test_bounds_and_bad_markers_do_not_change_transport_result(self):
        profile = SetupProfile()
        transport = mock.Mock(profile_transport="simulated")
        result = Result(7, err=b"OSW_SETUP_V1 register.plan 1 failed\n" * (LIMIT + 1))
        transport.run.return_value = result
        remote = ProfiledRemote(transport, profile)
        for _ in range(LIMIT + 1):
            self.assertIs(remote.run("x", operation="register.bootstrap"), result)
        seen = profile.snapshot()
        self.assertEqual(len(seen["client_actions"]), LIMIT)
        self.assertEqual(len(seen["remote_operations"]), LIMIT)
        self.assertGreater(seen["dropped_records"], 0)
        self.assertTrue(all(row["outcome"] == "failed" for row in seen["client_actions"]))
        self.assertLess(len(json.dumps(seen)), 50000)

    def test_clock_and_marker_errors_preserve_original_result_and_exception(self):
        def broken_clock():
            raise OSError("secret clock detail")
        profile = SetupProfile(broken_clock)
        remote = mock.Mock(profile_transport="local")
        remote.run.return_value = Result(0, err=None)
        observed = ProfiledRemote(remote, profile)
        self.assertEqual(observed.run("x", operation="prepare.native").rc, 0)
        failure = Refusal("fixture", "original failure")
        remote.run.side_effect = failure
        with self.assertRaises(Refusal) as caught:
            observed.run("x", operation="prepare.native")
        self.assertIs(caught.exception, failure)
        seen = profile.snapshot()
        self.assertIsNone(seen["elapsed_ns"])
        self.assertEqual(seen["remote_coverage"], "incomplete")
        self.assertEqual(seen["client_actions"][-1]["outcome"], "exception")
        self.assertNotIn("secret", json.dumps(seen))

    def test_invalid_clock_and_full_stderr_are_explicitly_incomplete(self):
        profile = SetupProfile(lambda: -1)
        profile.markers(b"x" * 65536, 0)
        seen = profile.snapshot()
        self.assertIsNone(seen["elapsed_ns"])
        self.assertEqual(seen["stderr_at_limit"], 1)
        self.assertGreater(seen["diagnostic_errors"], 0)
        self.assertEqual(seen["remote_coverage"], "incomplete")

    def test_receipts_preserve_failure_retry_and_wall_clock(self):
        with tempfile.TemporaryDirectory() as tmp:
            worker = mock.Mock(profile_transport="simulated")
            worker.run.return_value = Result(9)
            run = Run.create(Path(tmp) / "test-run", {}, remote_factory=lambda *_: worker, clock=lambda: 42)
            failure = Refusal("fixture", "unchanged")
            def fail(run):
                run.remote().run("secret", operation="prepare.native")
                raise failure
            with self.assertRaises(Refusal) as caught:
                run_step(run, 6, "prepare", fail, "fixture", "native")
            self.assertIs(caught.exception, failure)
            receipt = run.receipt("prepare")
            self.assertEqual(receipt["started_at"], 42)
            self.assertEqual(receipt["finished_at"], 42)
            self.assertEqual(receipt["setup_profile"]["client_actions"][0]["outcome"], "failed")
            self.assertIsNone(run._setup_profile)
            passed = run_step(run, 6, "prepare", lambda _: {}, "fixture", "native")
            self.assertTrue(passed["ok"])
            self.assertEqual(read_json(run.receipts / "06-prepare.failed-1.json"), receipt)
            self.assertEqual(exported(run)["phases"]["register"]["coverage"], "absent")

    def test_snapshot_failure_cannot_mask_operation_failure(self):
        with tempfile.TemporaryDirectory() as tmp:
            run = Run.create(Path(tmp) / "test-run", {})
            failure = Refusal("fixture", "original")
            with mock.patch.object(SetupProfile, "snapshot", side_effect=ValueError("diagnostic")):
                with self.assertRaises(Refusal) as caught:
                    run_step(run, 6, "prepare", mock.Mock(side_effect=failure), "fixture", "native")
            self.assertIs(caught.exception, failure)
            self.assertEqual(run.receipt("prepare")["setup_profile"]["coverage"], "unavailable")

    def test_default_off_does_not_construct_a_profiler_or_wrap_transport(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(os.environ, {"OPENSWARM_SETUP_PROFILE": "0"}):
            worker = mock.Mock()
            run = Run.create(Path(tmp) / "test-run", {}, remote_factory=lambda *_: worker)
            with mock.patch("oswhost.core.SetupProfile", side_effect=AssertionError("must stay off")):
                receipt = run_step(run, 6, "prepare", lambda r: self.assertIs(r.remote(), worker), "fixture", "native")
            self.assertNotIn("setup_profile", receipt)

    def test_unknown_operation_is_not_retained_and_old_coverage_is_absent(self):
        profile = SetupProfile()
        worker = mock.Mock(profile_transport="ssh", run=mock.Mock(return_value=Result(0)))
        ProfiledRemote(worker, profile).run("x", operation="user-controlled secret")
        self.assertEqual(profile.snapshot()["client_actions"], [])
        run = mock.Mock(receipt=mock.Mock(return_value={"ok": True}))
        self.assertTrue(all(p["coverage"] == "absent" for p in exported(run)["phases"].values()))


@mock.patch.dict(os.environ, {"OPENSWARM_SETUP_PROFILE": "1"})
class ControllerStartupTimings(Harness):
    """Exercise the real egress/execute functions against the shared scripted worker."""

    def test_egress_and_controller_start_are_profiled_but_repeated_polls_are_not(self):
        pending = LIMIT * 2
        polls = []

        def poll(command, data):
            polls.append(command)
            if len(polls) <= pending:
                return Result(1, err=b"OSW_SETUP_V1 register.plan 1 ok\nsecret-poll-error")
            return Result(0, b"0\n")

        run = self.make(spec=REAL_SPEC, overrides=[
            (r"echo running", Result(0, b"new\n")),
            (r"^cat \S+/controller-run\.rc", poll),
        ])
        egress = workflow.step(run, "egress")
        execute = workflow.step(run, "execute")
        self.assertTrue(egress["ok"] and execute["ok"])
        self.assertEqual(len(polls), pending + 1)
        expected = {"egress": ["egress.provider"], "execute": [
            "execute.nonroot-check", "execute.config-write", "execute.detached-state", "execute.detached-start"]}
        retained = exported(run)["phases"]
        for name, labels in expected.items():
            with self.subTest(phase=name):
                profile = run.receipt(name)["setup_profile"]
                self.assertEqual([a["operation"] for a in profile["client_actions"]], labels)
                self.assertTrue(all(a["outcome"] == "ok" and a["transport"] == "simulated"
                                    for a in profile["client_actions"]))
                self.assertEqual(profile["remote_operations"], [])
                self.assertEqual(profile["dropped_records"], 0)
                self.assertEqual(profile["diagnostic_errors"], 0)
                self.assertEqual(retained[name]["profile"], profile)
                self.assertNotIn("secret", json.dumps(profile))
        calls = self.worker.calls
        self.assertEqual(sum("setsid nohup" in call.command for call in calls), 1)
        self.assertEqual([call.user for call in calls[:5]],
                         ["root", "controller", "root", "controller", "controller"])

    def test_default_off_keeps_actual_egress_and_execute_without_diagnostic_receipts(self):
        run = self.make(spec=REAL_SPEC)
        with mock.patch.dict(os.environ, {"OPENSWARM_SETUP_PROFILE": "0"}), \
                mock.patch("oswhost.core.SetupProfile", side_effect=AssertionError("must stay off")):
            for name in ("egress", "execute"):
                receipt = workflow.step(run, name)
                self.assertTrue(receipt["ok"])
                self.assertNotIn("setup_profile", receipt)
                self.assertEqual(exported(run)["phases"][name]["coverage"], "absent")
        self.assertEqual(sum("setsid nohup" in call.command for call in self.worker.calls), 1)

    def test_failed_nonroot_check_keeps_first_receipt_and_never_launches_controller(self):
        run = self.make(overrides=[(r"test_nonroot_ssh\.sh", Result(7, err=b"secret-error"))])
        with self.assertRaises(Refusal) as caught:
            workflow.step(run, "execute")
        self.assertEqual(caught.exception.code, "controller-not-isolated")
        original = run.receipt("execute")
        profile = original["setup_profile"]
        self.assertEqual([(a["operation"], a["outcome"]) for a in profile["client_actions"]],
                         [("execute.nonroot-check", "failed")])
        self.assertEqual(len(self.worker.calls), 1)
        self.assertNotIn("secret", json.dumps(profile))
        self.worker.handlers.pop(0)
        self.assertTrue(workflow.step(run, "execute")["ok"])
        self.assertEqual(read_json(run.receipts / "09-execute.failed-1.json"), original)

    def test_failed_optional_config_write_and_full_profile_do_not_change_execution(self):
        run = self.make(overrides=[(r"^umask 022 && cat >", Result(9, err=b"secret-write-error"))])
        with mock.patch("oswhost.setup_profile.LIMIT", 2):
            receipt = workflow.step(run, "execute")
        self.assertTrue(receipt["ok"])
        profile = receipt["setup_profile"]
        self.assertEqual([(a["operation"], a["outcome"]) for a in profile["client_actions"]],
                         [("execute.nonroot-check", "ok"), ("execute.config-write", "failed")])
        self.assertEqual(profile["dropped_records"], 2)
        self.assertEqual(profile["remote_coverage"], "incomplete")
        self.assertNotIn("secret", json.dumps(profile))
        self.assertEqual((run.root / "deployment-config.log").read_bytes(), b"secret-write-error")

    def test_dead_detached_controller_is_not_restarted_when_profiled(self):
        run = self.make(overrides=[(r"echo running", Result(0, b"dead\n"))])
        with self.assertRaises(Refusal) as caught:
            workflow.step(run, "execute")
        self.assertEqual(caught.exception.code, "run-failed")
        profile = run.receipt("execute")["setup_profile"]
        self.assertEqual([a["operation"] for a in profile["client_actions"]],
                         ["execute.nonroot-check", "execute.config-write", "execute.detached-state"])
        self.assertFalse(any("setsid nohup" in call.command for call in self.worker.calls))

    def test_bounded_detached_retries_keep_each_attempt_without_changing_policy(self):
        states = iter((Result(255), Result(0, b"new\n")))
        starts = iter((Result(255), Result(0)))
        run = self.make(overrides=[
            (r"echo running", lambda command, data: next(states)),
            (r"setsid nohup", lambda command, data: next(starts)),
        ])
        sleeps = []
        run.sleep = sleeps.append
        receipt = workflow.step(run, "execute")
        self.assertTrue(receipt["ok"])
        self.assertEqual(sleeps, [15, 15])
        self.assertEqual([(a["operation"], a["outcome"]) for a in receipt["setup_profile"]["client_actions"]], [
            ("execute.nonroot-check", "ok"), ("execute.config-write", "ok"),
            ("execute.detached-state", "failed"), ("execute.detached-state", "ok"),
            ("execute.detached-start", "failed"), ("execute.detached-start", "ok")])
