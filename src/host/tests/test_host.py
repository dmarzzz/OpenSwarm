"""Offline contract tests for the host workflow and build-kit orchestration.

A scripted host stands in for SSH; nothing here touches a network, a VM or a cloud. They prove
ordering, refusals, resume, secret handling and evidence checks, never KVM or isolation.
Run: python3 -m unittest discover -s src/host/tests -v
"""
import contextlib
import hashlib
import io
import argparse
import os
import json
import re
import shutil
import socket
import subprocess
import sys
import time
import tarfile
import tempfile
import threading
import unittest
from unittest import mock
from pathlib import Path

HOST = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HOST))
sys.path.insert(0, str(HOST / "worker"))

from oswhost import buildkit, cli, remote, workflow  # noqa: E402
from oswhost.core import RID, Refusal, Run, mint_rid, read_json  # noqa: E402
from oswhost.remote import FakeRemote, FakeWorker, Result, split_host  # noqa: E402
from oswhost.simulate import fixture_resolved_plan, make_fixture_kit, simulated_worker  # noqa: E402
import render_registration  # noqa: E402

ENTRY = HOST / "openswarm-host"
SPEC = (workflow.SRC / "native" / "specs" / "nanocodex-5-mock.toml").read_text()
POLICY = workflow.SRC / "native-fixture" / "policy.example.json"
EXAMPLE = (workflow.SRC / "native" / "registration.example.toml").read_text()
NATIVE1 = Path("/path/to/OpenSwarm/.runs/rust-migration/native-build/"
               "native1-evidence/evidence.tar.gz")
REAL_SPEC = SPEC.replace('mode = "mock"', 'mode = "openai"\nupstream = "https://api.openai.com"')
SECRET = b"sk-test-NEVER-LEAK-0123456789"
ADDR = "192.0.2.10"
HOSTKEY = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFakeSimulatedHostKeyOnlyForTests0000"
PREPARED_DESCRIPTOR = r"^python3 -I -c (?s:.*) /etc/openswarm/deployments/\S+/deployment\.json$"


class Harness(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="osw-host-test-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.identity = self.tmp / "id_ed25519"
        self.identity.write_text("placeholder\n")
        self.identity.chmod(0o600)
        self.known = self.tmp / "known_hosts"
        self.known.write_text(f"{ADDR} {HOSTKEY}\n")

    def make(self, run_id="t-1", spec=SPEC, key=None, overrides=None, archive=None,
             admission="fixture", expect_actions=None, kit_digest=None, host=f"root@{ADDR}", on_host=None,
             clock=None, faults=None, extra=None):
        kit = self.tmp / f"kit-{run_id}"
        digest = (hashlib.sha256((kit / "kit.json").read_bytes()).hexdigest() if kit.exists()
                  else make_fixture_kit(kit))
        spec_path = self.tmp / f"{run_id}.toml"
        spec_path.write_text(spec)
        command = (f"{sys.executable} -I {ENTRY} _fixture-plans {{probe}} {{agents}}"
                   if admission == "fixture" else admission)
        config = {"host": host, "identity": str(self.identity), "known_hosts": str(self.known),
                  "rid": "01JTESTRID0000000000000000",
                  "spec": {"path": str(spec_path), "sha256": hashlib.sha256(spec.encode()).hexdigest(),
                           "summary": workflow.spec_summary(workflow.parse_spec(spec)),
                           "resolved_plan": fixture_resolved_plan(spec)},
                  "kit": {"path": str(kit), "digest": kit_digest or digest, **({"on_host": on_host} if on_host else {})},
                  "provider_key_file": str(key) if key else None,
                  "policy": {"path": str(POLICY), "sha256": hashlib.sha256(POLICY.read_bytes()).hexdigest()},
                  "admission_command": command, "expect_actions": expect_actions, "simulated": True,
                  **({"faults": faults} if faults else {}), **(extra or {})}
        run = Run.create(self.tmp / "runs" / run_id, config)
        if clock is not None:
            run.clock = clock
        self.worker = simulated_worker(run, archive, overrides)
        run.remote_factory = lambda r, user: FakeRemote(self.worker, user)
        run.sleep = lambda s: None
        return run

    def refuses(self, code, fn, *args, **kwargs):
        with self.assertRaises(Refusal) as caught:
            fn(*args, **kwargs)
        self.assertEqual(caught.exception.code, code, str(caught.exception))
        return caught.exception


class Journey(Harness):
    @mock.patch.dict(os.environ, {"OPENSWARM_SETUP_PROFILE": "1"})
    def test_setup_profile_covers_named_setup_actions_with_separate_remote_spans(self):
        run = self.make(overrides=[(r".* sh /root/openswarm-host/bootstrap.sh .*", Result(
            0, err=b"OSW_SETUP_V1 accounts.hash-artifacts 11 ok\nOSW_SETUP_V1 bootstrap.accounts-plan 25 ok\n"))])
        workflow.phase(run, "setup")
        workflow.step(run, "prepare")
        workflow.step(run, "register")
        profiles = {step: run.receipt(step)["setup_profile"] for step in ("transfer", "prepare", "register")}
        self.assertEqual([row["operation"] for row in profiles["transfer"]["client_actions"]],
                         ["transfer.rsync", "transfer.ownership", "transfer.readback", "transfer.verify"])
        self.assertEqual([row["operation"] for row in profiles["prepare"]["client_actions"]],
                         ["prepare.spec", "prepare.admission", "prepare.incomplete", "prepare.exists", "prepare.native"])
        registration = profiles["register"]
        self.assertEqual([row["operation"] for row in registration["client_actions"]],
                         ["register.bootstrap-script", "register.ssh-test", "register.ssh-config", "register.verify",
                          "register.exists", "register.bootstrap", "register.controller-finalize"])
        self.assertEqual([row["client_sequence"] for row in registration["remote_operations"]], [5, 5])
        self.assertTrue(all(row["transport"] == "simulated" for row in registration["client_actions"]))
        self.assertFalse(registration["sealed"])
        native_calls = [c.command for c in self.worker.calls if "native kit verify" in c.command
                        or "native kit prepare" in c.command or " sh /root/openswarm-host/bootstrap.sh " in c.command]
        self.assertTrue(all(c.startswith("OPENSWARM_SETUP_PROFILE=1 ") for c in native_calls))

    def test_prepare_only_has_separate_receipt_and_never_becomes_ready(self):
        run = self.make()
        workflow.phase(run, "setup")
        workflow.step(run, "prepare")
        prepared = workflow.register_prepared(run)
        self.assertEqual(prepared["data"]["registration_state"], "prepared")
        self.assertFalse(prepared["data"]["services_activated"])
        self.assertFalse(run.ok("register"))
        bootstrap = [c.command for c in self.worker.calls if " sh /root/openswarm-host/bootstrap.sh " in c.command]
        self.assertEqual(len(bootstrap), 1)
        self.assertTrue(bootstrap[0].endswith(" --prepare-only"))
        count = len(self.worker.calls)
        self.assertEqual(workflow.register_prepared(run), prepared)
        self.assertEqual(len(self.worker.calls), count)
        self.refuses("registration-failed", workflow.step, run, "register")
        self.assertTrue(workflow.step(run, "close")["data"]["controller_key_revoked_on_host"])

    def test_prepare_only_refuses_existing_or_ordinary_registration(self):
        run = self.make(overrides=[(PREPARED_DESCRIPTOR, Result(0))])
        workflow.phase(run, "setup")
        workflow.step(run, "prepare")
        self.refuses("registration-failed", workflow.register_prepared, run)
        self.assertFalse(any(" sh /root/openswarm-host/bootstrap.sh " in c.command for c in self.worker.calls))
        self.assertFalse(workflow.step(run, "close")["data"]["controller_key_revoked_on_host"])
        second = self.make(run_id="t-2")
        workflow.phase(second, "setup")
        workflow.step(second, "prepare")
        workflow.step(second, "register")
        self.refuses("registration-failed", workflow.register_prepared, second)

    def test_failed_prepare_identity_still_revokes_owned_controller_key(self):
        run = self.make(overrides=[(r"sha256sum /etc/openswarm/deployments", Result(1))])
        workflow.phase(run, "setup")
        workflow.step(run, "prepare")
        self.refuses("remote-failed", workflow.register_prepared, run)
        self.assertTrue((run.keys / "controller_ed25519.pub").exists())
        closed = workflow.step(run, "close")["data"]
        self.assertTrue(closed["controller_key_revoked_on_host"])
        self.assertFalse((run.keys / "controller_ed25519").exists())

    def test_prepare_only_refuses_unknown_descriptor_before_bootstrap_or_key(self):
        for rc in (1, 2, 124, 255):
            with self.subTest(rc=rc):
                run = self.make(run_id=f"t-unknown-{rc}", overrides=[
                    (PREPARED_DESCRIPTOR, Result(rc))])
                workflow.phase(run, "setup")
                workflow.step(run, "prepare")
                start = len(self.worker.calls)
                self.refuses("registration-failed", workflow.register_prepared, run)
                calls = self.worker.calls[start:]
                self.assertFalse(any(" sh /root/openswarm-host/bootstrap.sh " in c.command
                                     for c in calls))
                self.assertFalse(any("controller.authorized_keys" in c.command for c in calls))
                self.assertRegex(calls[-1].command, PREPARED_DESCRIPTOR)
                self.assertFalse((run.keys / "controller_ed25519").exists())
                self.assertFalse(run.ok("register-prepared"))

    def test_prepare_only_descriptor_filesystem_probe_does_not_follow_links(self):
        cases = {"absent": 3, "missing-ancestor": 3, "regular": 0,
                 "leaf-loop": 0, "dangling-leaf": 0, "ancestor-loop": 1,
                 "ancestor-file": 1, "ancestor-symlink": 1, "dangling-ancestor": 1}
        for case, expected in cases.items():
            with self.subTest(case=case):
                # macOS's /var may itself be a link. Resolve only the fixture
                # root; all deliberately malformed descendants remain intact.
                parent = self.tmp.resolve() / f"descriptor-{case}"
                parent.mkdir()
                descriptor = parent / "deployment.json"
                if case == "missing-ancestor":
                    parent.rmdir()
                elif case == "regular":
                    descriptor.write_text("{}\n")
                elif case == "leaf-loop":
                    descriptor.symlink_to(descriptor.name)
                elif case == "dangling-leaf":
                    descriptor.symlink_to("missing")
                elif case in ("ancestor-loop", "ancestor-file", "dangling-ancestor"):
                    parent.rmdir()
                    if case == "ancestor-file":
                        parent.write_text("not a directory\n")
                    else:
                        parent.symlink_to(parent.name if case == "ancestor-loop" else "missing")
                elif case == "ancestor-symlink":
                    real = self.tmp.resolve() / "real-parent"
                    parent.rename(real)
                    parent.symlink_to(real)
                observed = []
                run_id = f"t-fs-{case}"

                def shell(command, _stdin):
                    command = command.replace(f"/etc/openswarm/deployments/{run_id}/deployment.json",
                                              str(descriptor))
                    result = subprocess.run(["/bin/sh", "-c", command], capture_output=True, timeout=5)
                    observed.append(result.returncode)
                    return Result(result.returncode, result.stdout, result.stderr)

                run = self.make(run_id=run_id, overrides=[(PREPARED_DESCRIPTOR, shell)])
                workflow.phase(run, "setup")
                workflow.step(run, "prepare")
                start = len(self.worker.calls)
                if expected == 3:
                    workflow.register_prepared(run)
                else:
                    self.refuses("registration-failed", workflow.register_prepared, run)
                self.assertEqual(observed, [expected])
                calls = self.worker.calls[start:]
                self.assertEqual(sum(" sh /root/openswarm-host/bootstrap.sh " in c.command
                                     for c in calls), int(expected == 3))
                self.assertEqual(any("controller.authorized_keys" in c.command for c in calls),
                                 expected == 3)
                self.assertEqual((run.keys / "controller_ed25519").exists(), expected == 3)
                self.assertEqual(run.ok("register-prepared"), expected == 3)

    def test_interrupted_preparation_revokes_without_receipt_and_keeps_failed_identity(self):
        run = self.make()
        workflow.phase(run, "setup")
        workflow.step(run, "prepare")
        original = workflow.remote_ok

        def interrupted(result, what, *args):
            if what == "controller finalization":
                raise KeyboardInterrupt()
            return original(result, what, *args)

        with mock.patch.object(workflow, "remote_ok", side_effect=interrupted):
            with self.assertRaises(KeyboardInterrupt):
                workflow.register_prepared(run)
        self.assertIsNone(run.receipt("register-prepared"))
        self.assertTrue((run.keys / "controller_ed25519.pub").exists())
        self.worker.handlers.insert(0, (r"f=/etc/openswarm/ssh/controller.authorized_keys", Result(1)))
        self.refuses("remote-failed", workflow.step, run, "close")
        self.assertTrue((run.keys / "controller_ed25519").exists())
        self.assertTrue((run.keys / "controller_ed25519.pub").exists())
        self.worker.handlers.pop(0)
        self.assertTrue(workflow.step(run, "close")["data"]["controller_key_revoked_on_host"])
        self.assertFalse((run.keys / "controller_ed25519.pub").exists())

    def test_key_revoke_shell_preserves_identity_on_unknown_readback(self):
        run = self.make()
        workflow.phase(run, "setup")
        workflow.step(run, "prepare")
        workflow.register_prepared(run)
        owned = self.tmp / "authorized_keys"
        owned.write_text((run.keys / "controller_ed25519.pub").read_text())
        tools = self.tmp / "tools"
        tools.mkdir()
        grep = tools / "grep"
        grep.write_text("#!/bin/sh\nexit 2\n")
        grep.chmod(0o700)

        def shell(command, _stdin):
            command = command.replace("/etc/openswarm/ssh/controller.authorized_keys", str(owned))
            result = subprocess.run(["/bin/sh", "-c", command], capture_output=True, timeout=5,
                                    env=dict(os.environ, PATH=str(tools) + os.pathsep + os.environ["PATH"]))
            return Result(result.returncode, result.stdout, result.stderr)

        self.worker.handlers.insert(0, (r"f=/etc/openswarm/ssh/controller.authorized_keys", shell))
        self.refuses("remote-failed", workflow.step, run, "close")
        self.assertTrue((run.keys / "controller_ed25519.pub").exists())
        self.assertTrue(owned.read_text())
        grep.unlink()
        self.assertTrue(workflow.step(run, "close")["data"]["controller_key_revoked_on_host"])
        self.assertEqual(owned.read_text(), "")

    def test_key_revoke_parent_errors_keep_identity_until_verified_retry(self):
        for case in ("loop", "missing", "not-directory"):
            with self.subTest(case=case):
                run = self.make(run_id=f"t-parent-{case}")
                workflow.phase(run, "setup")
                workflow.step(run, "prepare")
                workflow.register_prepared(run)
                parent = self.tmp / f"owned-{case}"
                parent.mkdir()
                owned = parent / "authorized_keys"
                owned.write_text((run.keys / "controller_ed25519.pub").read_text())
                retained = self.tmp / f"retained-{case}"
                parent.rename(retained)
                if case == "loop":
                    parent.symlink_to(parent.name)
                elif case == "not-directory":
                    parent.write_text("not a directory\n")

                def shell(command, _stdin):
                    command = command.replace("/etc/openswarm/ssh/controller.authorized_keys", str(owned))
                    result = subprocess.run(["/bin/sh", "-c", command], capture_output=True, timeout=5)
                    return Result(result.returncode, result.stdout, result.stderr)

                self.worker.handlers.insert(0, (r"f=/etc/openswarm/ssh/controller.authorized_keys", shell))
                self.refuses("remote-failed", workflow.step, run, "close")
                self.assertTrue((run.keys / "controller_ed25519").exists())
                self.assertTrue((run.keys / "controller_ed25519.pub").exists())
                self.assertTrue((retained / "authorized_keys").read_text())
                if case != "missing":
                    parent.unlink()
                retained.rename(parent)
                self.assertTrue(workflow.step(run, "close")["data"]["controller_key_revoked_on_host"])
                self.assertEqual(owned.read_text(), "")
                self.assertFalse((run.keys / "controller_ed25519").exists())

    def test_mock_journey_runs_in_order_and_closes(self):
        run = self.make()
        workflow.phase(run, "setup")
        workflow.phase(run, "run")
        # The simulated archive is not native evidence; export must refuse, not pass.
        self.refuses("evidence-rejected", workflow.phase, run, "export")
        self.assertTrue((run.root / "export" / "manifest.json").exists())
        closed = workflow.phase(run, "close")[0]["data"]
        self.assertTrue(closed["controller_key_revoked_on_host"])
        self.assertFalse((run.keys / "controller_ed25519").exists())
        revoke = [c.command for c in self.worker.calls if "controller.authorized_keys" in c.command][-1]
        self.assertIn("grep -v -F", revoke)
        users = {c.user for c in self.worker.calls}
        self.assertEqual(users, {"root", "controller"})
        controller_cmds = [c.command for c in self.worker.calls if c.user == "controller"]
        launch = next(c for c in controller_cmds if "openswarm run --deployment" in c)
        # the rid reaches the host's public plan and seal through the controller (LIVE_API N2)
        self.assertIn(f" --rid {run.config['rid']}", launch)
        # the claims travel in the deployment's config.json, never as flags an older controller would refuse
        self.assertNotIn("--lock-sha256", launch)
        self.assertNotIn("--kit-", launch)
        written = self.worker.received[f"/etc/openswarm/deployments/{run.id}/config.json"]
        self.assertEqual(json.loads(written).get("rid"), run.config["rid"])

    def bounded_remotes(self, run):
        """Record every remote call's timeout, so a test can check the cut path ends by the lease's hard stop."""
        seen = []
        worker = self.worker

        class Timed(FakeRemote):
            def run(self, command, stdin=None, timeout=600, stdin_path=None):
                seen.append((command, timeout, time.time()))
                return super().run(command, stdin, timeout, stdin_path)

            def fetch(self, remote_path, local, timeout=3600):
                seen.append((f"fetch {remote_path}", timeout, time.time()))
                return super().fetch(remote_path, local, timeout)
        run.remote_factory = lambda r, user: Timed(worker, user)
        return seen

    def test_a_controller_cut_at_the_lease_deadline_kills_it_first_and_still_exports(self):
        """A plugin destroys its host at the TTL (no archive gate), so on a leased host the controller's wait ends
        EXPORT_RESERVE_S before it. The cut kills the controller's process group before stopping the services (the
        start lock is released and the tar reads no changing files), runs no collector, fails `run-failed`, and
        `export` packs the evidence from the failed receipt with every call bounded by the lease's hard stop."""
        expires = time.time() + workflow.EXPORT_RESERVE_S + 1200
        run = self.make(extra={"lease_expires_at": expires})
        workflow.phase(run, "setup")
        seen = self.bounded_remotes(run)
        waited = []

        def timed_out(remote_, command, rc_path, log_path, sleep, deadline_s, restart_if_dead, **kw):
            waited.append((deadline_s, kw["wall_deadline"]))
            run.clock = lambda: expires - workflow.EXPORT_RESERVE_S  # the wait ended at the lease's cut
            return remote.Result(124, b"", f"no exit code after {deadline_s}s".encode())
        with mock.patch.object(workflow, "detached", side_effect=timed_out), \
                mock.patch.object(workflow, "collect") as collected:
            error = self.refuses("run-failed", workflow.phase, run, "run")
        collected.assert_not_called()
        self.assertTrue(1200 - 60 < waited[0][0] <= 1200)
        self.assertEqual(waited[0][1], expires - workflow.EXPORT_RESERVE_S, "the wall-clock cut travels with it")
        self.assertIn(workflow.LEASE_CUT, str(error))
        self.assertTrue(error.collect_after_export)
        self.assertTrue(run.receipt("execute")["error"]["collect_after_export"], "typed in the receipt as well")
        commands = [c for c, _, _ in seen]
        kill = next(i for i, c in enumerate(commands) if "kill -TERM --" in c)
        stop = next(i for i, c in enumerate(commands) if c.startswith("systemctl stop"))
        self.assertLess(kill, stop, "the controller is killed before the services stop")
        self.assertIn("echo 143 >", commands[kill], "an exit code is written, so the start lock is released")
        self.assertIs(run.receipt("execute")["ok"], False)
        self.refuses("evidence-rejected", workflow.phase, run, "export")
        self.assertTrue((run.root / "export/evidence.tar.gz").is_file())
        hard_stop = expires - workflow.LEASE_TAIL_S
        self.assertTrue(all(at + timeout <= hard_stop + 1 for _, timeout, at in seen),
                        "every call on the cut path ends by the lease's hard stop")

    def test_a_124_before_the_cut_is_not_a_lease_cut(self):
        """A launch whose SSH call timed out (or a controller that exited 124) long before the lease's cut keeps its
        own message, kills nothing, and still fails closed."""
        run = self.make(extra={"lease_expires_at": time.time() + workflow.EXPORT_RESERVE_S + 7200})
        workflow.phase(run, "setup")
        with mock.patch.object(workflow, "detached", return_value=remote.Result(124, b"", b"ssh timed out")):
            error = self.refuses("run-failed", workflow.phase, run, "run")
        self.assertNotIn(workflow.LEASE_CUT, str(error))
        self.assertFalse(error.collect_after_export)
        self.assertFalse(any("kill -TERM --" in c.command for c in self.worker.calls))

    def test_a_leased_run_leaves_the_collector_until_after_the_export(self):
        """On a leased host `execute` never runs the collector (it could take the whole reserve): it is `deferred`,
        with why, and `run --on` runs it after the export."""
        run = self.make(extra={"lease_expires_at": time.time() + workflow.LEASE_TAIL_S + 7200},
                        overrides=[(r"echo running", Result(0, b"running\n"))])
        workflow.phase(run, "setup")
        with mock.patch.object(workflow, "collect") as collected:
            workflow.phase(run, "run")
        collected.assert_not_called()
        collector = run.receipt("execute")["data"]["collector"]
        self.assertEqual(collector["state"], "deferred")
        self.assertEqual(collector["why"], workflow.COLLECTOR_DEFERRED)

    def test_the_export_near_the_hard_stop_bounds_its_calls_and_skips_the_metrics(self):
        run = self.make(extra={"lease_expires_at": time.time() + workflow.LEASE_TAIL_S + 200})
        workflow.phase(run, "setup")
        with mock.patch.object(workflow, "detached", return_value=remote.Result(124, b"", b"late")):
            self.refuses("run-failed", workflow.phase, run, "run")
        seen = self.bounded_remotes(run)
        self.refuses("evidence-rejected", workflow.phase, run, "export")
        self.assertTrue((run.root / "export/evidence.tar.gz").is_file(), "the evidence leaves first")
        self.assertTrue(all(timeout <= 201 for _, timeout, _ in seen), [t for _, t, _ in seen])
        self.assertIn("skipped", read_json(run.root / "export/metrics.json"))
        self.assertFalse(any("openswarm-metrics" in c for c, _, _ in seen))

    def test_a_lease_too_short_for_the_game_is_not_launched(self):
        run = self.make(extra={"lease_expires_at": time.time() + workflow.EXPORT_RESERVE_S + 120})
        workflow.phase(run, "setup")
        error = self.refuses("lease-short", workflow.phase, run, "run")
        self.assertIn("the controller was not launched", str(error))
        self.assertFalse(any("openswarm run --deployment" in c.command for c in self.worker.calls))

    def test_a_resumed_execute_polls_its_running_controller_whatever_the_lease(self):
        """A rerun of `execute` while the controller runs never refuses `lease-short`: the controller is already
        spending, so it is polled with the cut, never abandoned."""
        run = self.make(extra={"lease_expires_at": time.time() + workflow.EXPORT_RESERVE_S + 120},
                        overrides=[(r"echo running", Result(0, b"running\n"))])
        workflow.phase(run, "setup")
        workflow.phase(run, "run")
        self.assertTrue(run.ok("execute"))
        self.assertFalse(any("openswarm run --deployment" in c.command for c in self.worker.calls))

    def test_a_host_without_a_lease_keeps_the_run_budget(self):
        run = self.make()
        s = workflow.summary(run)
        self.assertEqual(workflow.controller_deadline_s(run.config, s, time.time()), (workflow.run_budget_s(s), False))

    def test_phase_out_of_order_refuses(self):
        run = self.make()
        self.refuses("out-of-order", workflow.phase, run, "run")
        self.refuses("out-of-order", workflow.phase, run, "export")

    @mock.patch.dict(os.environ, {"OPENSWARM_SETUP_PROFILE": "1"})
    def test_failed_execution_exports_diagnostics_and_reads_back_cleanup(self):
        failed = [(r"^cat .*controller\.json", Result(0, b'{"outcome":"failed",'
                   b'"drive":{"failure":"agent client exited 1"}}'))]
        run = self.make(overrides=failed)
        workflow.phase(run, "setup")
        self.refuses("run-failed", workflow.phase, run, "run")
        original = run.receipt_path(9, "execute").read_bytes()

        error = self.refuses("evidence-rejected", workflow.phase, run, "export")
        self.assertIn("execute did not succeed; failure evidence was collected", str(error))
        self.assertEqual(run.receipt_path(9, "execute").read_bytes(), original)
        self.assertTrue((run.root / "export/evidence.tar.gz").is_file())
        manifest = read_json(run.root / "export/manifest.json")
        self.assertEqual(manifest["execution"], {"ok": False, "error": run.receipt("execute")["error"]})
        self.assertEqual(manifest["service_stop_exit"], 0)
        self.assertTrue(manifest["host_cleanup_ok"])
        setup = read_json(run.root / "export/setup-profile.json")
        self.assertEqual(setup["source"], "controller-receipts")
        self.assertFalse(setup["sealed"])
        self.assertEqual(setup["phases"]["register"]["profile"], run.receipt("register")["setup_profile"])
        self.assertEqual(setup["phases"]["register-prepared"]["coverage"], "absent")
        self.assertIn("setup-profile.json", manifest["files"])
        calls = [c.command for c in self.worker.calls]
        stop = next(i for i, c in enumerate(calls) if c.startswith("systemctl stop "))
        cleanup = next(i for i, c in enumerate(calls) if "cleanup_check.py --run-id" in c)
        self.assertLess(stop, cleanup)
        self.assertTrue((run.keys / "controller_ed25519").exists(), "export does not revoke access")

        # A repeated diagnostic export retains both the original execution failure and prior refusal.
        self.refuses("evidence-rejected", workflow.phase, run, "export")
        self.assertEqual(run.receipt_path(9, "execute").read_bytes(), original)
        self.assertTrue((run.receipts / "10-export.failed-1.json").is_file())
        self.assertFalse(workflow.status(run)["steps"]["execute"]["ok"])

    def test_export_refuses_until_execution_has_a_terminal_receipt(self):
        run = self.make()
        workflow.phase(run, "setup")
        for step in ("prepare", "register", "egress"):
            workflow.step(run, step)
        error = self.refuses("out-of-order", workflow.phase, run, "export")
        self.assertIn("`execute`", str(error))
        self.assertFalse(any(c.command.startswith("systemctl stop ") for c in self.worker.calls))

    def test_failed_run_export_cli_keeps_execution_failed(self):
        run = self.make(overrides=[
            (r"^cat .*controller\.json", Result(0, b'{"outcome":"failed","refusal":"original"}'))])
        workflow.phase(run, "setup")
        self.refuses("run-failed", workflow.phase, run, "run")
        original = run.receipt_path(9, "execute").read_bytes()
        command = [sys.executable, "-I", str(ENTRY), "--runs-root", str(run.root.parent)]
        exported = subprocess.run(command + ["export", run.id], capture_output=True, text=True, timeout=30)
        self.assertEqual(exported.returncode, 2, exported.stderr)
        refusal = json.loads(exported.stdout)
        self.assertEqual(refusal["refusal"], "evidence-rejected")
        self.assertIn("execute did not succeed; failure evidence was collected", refusal["message"])
        self.assertTrue((run.root / "export/evidence.tar.gz").is_file())
        manifest = read_json(run.root / "export/manifest.json")
        self.assertTrue(manifest["host_cleanup_ok"])
        self.assertEqual(manifest["service_stop_exit"], 0)
        self.assertEqual(run.receipt_path(9, "execute").read_bytes(), original)
        status = subprocess.run(command + ["status", run.id], capture_output=True, text=True, timeout=30)
        self.assertEqual(status.returncode, 0, status.stderr)
        self.assertFalse(json.loads(status.stdout)["steps"]["execute"]["ok"])

    def test_failed_execution_cannot_be_accepted_by_a_successful_archive_verifier(self):
        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
            for path in ("witness", "evidence/receipts"):
                member = tarfile.TarInfo(f"var/lib/openswarm/t-1/{path}")
                member.type = tarfile.DIRTYPE
                archive.addfile(member)
            body = b'{"outcome":"completed","simulated":true}\n'
            member = tarfile.TarInfo("var/lib/openswarm/t-1/controller/evidence/t-1/1/controller.json")
            member.size = len(body)
            archive.addfile(member, io.BytesIO(body))
        run = self.make(archive=buffer.getvalue(), overrides=[
            (r"^cat .*controller\.json", Result(0, b'{"outcome":"failed","refusal":"test failure"}'))])
        workflow.phase(run, "setup")
        self.refuses("run-failed", workflow.phase, run, "run")
        # Isolate the outer acceptance predicate: even a successful verifier cannot erase execution failure.
        with mock.patch.object(workflow.subprocess, "run", return_value=subprocess.CompletedProcess(
                [], 0, b"", b"")) as verifier:
            error = self.refuses("evidence-rejected", workflow.phase, run, "export")
        verifier.assert_called_once()
        self.assertIn("execute did not succeed", str(error))
        manifest = read_json(run.root / "export/manifest.json")
        self.assertEqual(manifest["verify_native"]["exit"], 0)
        self.assertTrue(manifest["host_cleanup_ok"])
        self.assertFalse(manifest["execution"]["ok"])
        self.assertFalse(run.ok("export"))

    def test_a_failed_run_is_still_collected_before_its_refusal(self):
        """#8 A13: with archiving on, the controller exited with a failure, so the collector (`--final`) still runs,
        before the refusal: it packs the run's partial bundle, which the push after the export sends. With archiving
        off (R9) nothing changes: no collector, the refusal as before."""
        failed = [(r"^cat .*controller\.json", Result(0, b'{"outcome":"failed","refusal":"test failure"}'))]
        archived = SPEC + '\n[archive]\nenabled = true\nurl = "https://archive.invalid/v1"\n'
        run = self.make(spec=archived, overrides=failed)
        workflow.phase(run, "setup")
        error = self.refuses("run-failed", workflow.phase, run, "run")
        self.assertIn("(collector ", str(error))
        self.assertTrue(any("openswarm-t-1-collector.service" in c.command for c in self.worker.calls))
        off = self.make(run_id="t-2", overrides=failed)
        workflow.phase(off, "setup")
        error = self.refuses("run-failed", workflow.phase, off, "run")
        self.assertEqual(str(error).split(": ", 1)[-1], "controller outcome failed: test failure")
        self.assertFalse(any("openswarm-t-2-collector.service" in c.command for c in self.worker.calls))

    def test_a_failed_runs_refusal_carries_the_controllers_probe_line_only_when_well_formed(self):
        """The controller's own probe line (one formatter, in Rust) ends the refusal as written; anything else the
        controller.json says under `probes.line` is not shown."""
        line = "probes: 71 passed, 0 skipped, 0 failed, 21 missing"
        for run_id, said, shown in (("t-3", line, True), ("t-4", "probes: all fine\u001b[2J", False)):
            body = json.dumps({"outcome": "failed", "drive": {"failure": "agent-2: required probes not passed"},
                               "probes": {"line": said}}).encode()
            run = self.make(run_id=run_id, overrides=[(r"^cat .*controller\.json", Result(0, body))])
            workflow.phase(run, "setup")
            error = str(self.refuses("run-failed", workflow.phase, run, "run")).split(": ", 1)[-1]
            expected = "controller outcome failed: agent-2: required probes not passed"
            self.assertEqual(error, f"{expected}; {line}" if shown else expected)

    def test_stop_failure_still_collects_diagnostics_and_independent_readback(self):
        run = self.make(overrides=[(r"^systemctl stop ", Result(1, b"", b"unit stop failed"))])
        workflow.phase(run, "setup")
        workflow.phase(run, "run")
        error = self.refuses("evidence-rejected", workflow.phase, run, "export")
        self.assertIn("stop run services exited 1", str(error))
        self.assertTrue(any("cleanup_check.py --run-id" in c.command for c in self.worker.calls))
        manifest = read_json(run.root / "export/manifest.json")
        self.assertEqual(manifest["service_stop_exit"], 1)
        self.assertTrue(manifest["host_cleanup_ok"])
        self.assertTrue((run.root / "export/evidence.tar.gz").is_file())
        stop = read_json(run.root / "export/service-stop.json")
        self.assertIsInstance(stop.pop("seconds"), float)
        self.assertEqual(stop, {"exit": 1, "stderr_tail": "unit stop failed"})

    def test_cleanup_failure_preserves_execute_failure_and_diagnostics(self):
        for index, readback in enumerate((Result(1, b'{"ok":true}'), Result(1, b"not json"))):
            with self.subTest(readback=readback):
                run = self.make(run_id=f"failed-{index}", overrides=[
                    (r"^cat .*controller\.json", Result(0, b'{"outcome":"failed","refusal":"original"}')),
                    (r"cleanup_check\.py --run-id", readback)])
                workflow.phase(run, "setup")
                self.refuses("run-failed", workflow.phase, run, "run")
                original = run.receipt_path(9, "execute").read_bytes()
                error = self.refuses("evidence-rejected", workflow.phase, run, "export")
                self.assertIn("host cleanup readback failed or found survivors", str(error))
                self.assertEqual(run.receipt_path(9, "execute").read_bytes(), original)
                manifest = read_json(run.root / "export/manifest.json")
                self.assertFalse(manifest["host_cleanup_ok"])
                self.assertEqual(manifest["host_cleanup_exit"], 1)
                self.assertEqual(manifest["execution"]["error"], run.receipt("execute")["error"])
                self.assertTrue((run.root / "export/evidence.tar.gz").is_file())

    def test_export_carries_receipts_once_and_the_world_stats(self):
        """The real packing shell over a scratch host tree: `helper/` leaves the export when it is a byte copy
        of `evidence/receipts` and comes with it when it differs; the world's stats come from either layout."""
        for case in ("same", "differs"):
            with self.subTest(case=case):
                run_id = f"t-a6-{case}"
                root = self.tmp / f"host-{case}"
                state = root / "var/lib/openswarm" / run_id
                for d in ("evidence/receipts", "helper", "witness", "public/world", "world"):
                    (state / d).mkdir(parents=True)
                for n in range(3):
                    receipt = f'{{"sequence":{n}}}\n'.encode()
                    (state / f"evidence/receipts/event-{n:012}.json").write_bytes(receipt)
                    (state / f"helper/event-{n:012}.json").write_bytes(receipt)
                (state / "helper/helper.lock").write_bytes(b"")
                (state / "witness/inputs.jsonl").write_text("{}\n")
                if case == "same":
                    stats = "public/world/stats.jsonl"
                else:
                    (state / "helper/event-000000000001.json").write_bytes(b'{"sequence":9}\n')
                    stats = "world/stats.jsonl"  # a kit from before N3
                (state / stats).write_text('{"t":2000}\n')

                def pack(command, _stdin, root=root):
                    work = re.search(r"rm -f (\S+/evidence\.tar\.gz)", command).group(1)
                    local = root / "evidence.tar.gz"
                    shell = command.replace("cd /;", f"cd {root};").replace(work, str(local))
                    # macOS tar would add AppleDouble `._` members; a Linux host's GNU tar adds none
                    result = subprocess.run(["/bin/sh", "-c", shell], capture_output=True, timeout=30,
                                            env=dict(os.environ, COPYFILE_DISABLE="1"))
                    self.worker.files[work] = local.read_bytes()
                    return Result(result.returncode, result.stdout.replace(str(local).encode(), work.encode()),
                                  result.stderr)

                run = self.make(run_id=run_id, overrides=[(r"tar -czf", pack)])
                workflow.phase(run, "setup")
                workflow.phase(run, "run")
                # the scratch tree holds no controller evidence: export must refuse, after recording the shape
                self.refuses("evidence-rejected", workflow.phase, run, "export")
                manifest = read_json(run.root / "export/manifest.json")
                tree = f"tree/var/lib/openswarm/{run_id}"
                files = manifest["files"]
                self.assertEqual(manifest["receipts"]["path"], f"{tree}/evidence/receipts")
                self.assertEqual(manifest["receipts"]["helper"], case)
                self.assertEqual(manifest["world_stats"], f"{tree}/{stats}")
                self.assertIn(f"{tree}/{stats}", files)
                self.assertNotIn(f"var/lib/openswarm/{run_id}/world/stats.jsonl", manifest["missing_paths"])
                self.assertEqual(sum(f"{tree}/evidence/receipts/" in f for f in files), 3)
                helper = [f for f in files if f.startswith(f"{tree}/helper/")]
                if case == "same":
                    self.assertEqual(helper, [])
                    self.assertIsNone(manifest["receipts"]["helper_path"])
                else:
                    self.assertEqual(len(helper), 4)
                    self.assertEqual(manifest["receipts"]["helper_path"], f"{tree}/helper")

    def test_export_packs_optional_world_startup_profile_without_private_world_files(self):
        """Exercise packing, fetch, extraction and hashing; the native verdict alone is stubbed."""
        profile = b'{"schema":"openswarm.world-startup-profile.v1","startup_complete":true}\n'
        for present in (True, False):
            with self.subTest(profile_present=present):
                run_id = f"t-profile-{int(present)}"
                root = self.tmp / f"host-profile-{int(present)}"
                for template in workflow.EXPORT_PATHS:
                    path = root / template.format(r=run_id)
                    path.parent.mkdir(parents=True, exist_ok=True)
                    if path.suffix:
                        path.write_bytes(b"{}\n")
                    else:
                        path.mkdir(exist_ok=True)
                state = root / "var/lib/openswarm" / run_id
                controller = state / "controller/evidence" / run_id / "1/controller.json"
                controller.parent.mkdir(parents=True)
                controller.write_bytes(b"{}\n")
                (state / "witness/inputs.jsonl").write_bytes(b"{}\n")
                (state / "world/logs").mkdir(parents=True)
                (state / "world/config.json").write_bytes(b'{"private":"excluded"}\n')
                (state / "world/logs/private.log").write_bytes(b"excluded log body\n")
                profile_path = f"var/lib/openswarm/{run_id}/world/startup-profile.json"
                conns_path = f"var/lib/openswarm/{run_id}/edge/connections.jsonl"
                conns = b'{"at_ms":1,"agent":"local/agent-1","conn":1,"event":"open","open":1}\n'
                if present:
                    (root / profile_path).write_bytes(profile)
                    (root / conns_path).write_bytes(conns)

                def pack(command, _stdin, root=root):
                    work = re.search(r"rm -f (\S+/evidence\.tar\.gz)", command).group(1)
                    local = root / "evidence.tar.gz"
                    shell = command.replace("cd /;", f"cd {root};").replace(work, str(local))
                    result = subprocess.run(["/bin/sh", "-c", shell], capture_output=True, timeout=30,
                                            env=dict(os.environ, COPYFILE_DISABLE="1"))
                    self.worker.files[work] = local.read_bytes()
                    return Result(result.returncode, result.stdout.replace(str(local).encode(), work.encode()),
                                  result.stderr)

                run = self.make(run_id=run_id, overrides=[(r"tar -czf", pack)])
                workflow.phase(run, "setup")
                workflow.phase(run, "run")
                actual_run = subprocess.run

                def verify_fixture(command, *args, **kwargs):
                    if isinstance(command, list) and any(str(p).endswith("/verify_native.py") for p in command):
                        return subprocess.CompletedProcess(command, 0, b"", b"")
                    return actual_run(command, *args, **kwargs)

                with mock.patch.object(workflow.subprocess, "run", side_effect=verify_fixture):
                    self.assertTrue(workflow.phase(run, "export")[0]["ok"])
                exported = run.root / "export"
                manifest = read_json(exported / "manifest.json")
                self.assertEqual(manifest["missing_paths"], [])
                member = f"tree/{profile_path}"
                with tarfile.open(exported / "evidence.tar.gz", "r:gz") as archive:
                    self.assertEqual(profile_path in archive.getnames(), present)
                    # the edge's connection log is optional the same way: carried when there, never missing
                    self.assertEqual(conns_path in archive.getnames(), present)
                    if present:
                        self.assertEqual(archive.extractfile(profile_path).read(), profile)
                        self.assertEqual(archive.extractfile(conns_path).read(), conns)
                    self.assertFalse(any(name.startswith(f"var/lib/openswarm/{run_id}/world/")
                                         and name != profile_path for name in archive.getnames()))
                self.assertEqual(member in manifest["files"], present)
                self.assertEqual((exported / member).exists(), present)
                if present:
                    self.assertEqual((exported / member).read_bytes(), profile)
                    self.assertEqual(manifest["files"][member], hashlib.sha256(profile).hexdigest())

    @unittest.skipUnless(NATIVE1.exists(), "historical native1 evidence archive not on this machine")
    def test_real_native1_evidence_passes_export_and_verify_native(self):
        spec = SPEC.replace("count = 5", "count = 1")
        run = self.make(run_id="native1", spec=spec, archive=NATIVE1.read_bytes(), expect_actions=2)
        workflow.phase(run, "setup")
        workflow.phase(run, "run")
        self.assertTrue(workflow.phase(run, "export")[0]["ok"])
        manifest = read_json(run.root / "export" / "manifest.json")
        self.assertEqual(manifest["verify_native"]["exit"], 0)
        acceptance = read_json(run.root / "export" / "acceptance.json")
        self.assertTrue(acceptance["export_acceptance_passed"])
        self.assertEqual(acceptance["actions"], 2)


BOOTSTRAP = r" sh /root/openswarm-host/bootstrap.sh "
OWNERSHIP = r"^python3 -I -c '# openswarm recover ownership"


def owner_says(run_id, verdict="stopped", why=None, controller="never-started", stop_exit=0):
    body = {"verdict": verdict, "why": why, "controller": controller,
            "descriptor": {"state": "owned", "run_id": run_id, "sha256": "ab" * 32},
            "keys": {"state": "ours", "entries": 1}}
    if verdict == "stopped":
        body["stop"] = {"exit": stop_exit, "seconds": 0.1}
    return Result(0, (json.dumps(body) + "\n").encode())


class Recover(Harness):
    """S1b: `recover` after a run whose execute never succeeded. Scripted SSH proves the wrapper contract only:
    ordering, ownership refusals, the deadline and the unresolved list, never a real host's cleanup."""

    def failed_register(self, run_id="t-1", extra=None, **kw):
        run = self.make(run_id=run_id, overrides=list(extra or []) + [
            (BOOTSTRAP, Result(1, b"", b"groupadd: GID 2001 already exists"))], **kw)
        workflow.phase(run, "setup")
        self.refuses("registration-failed", workflow.phase, run, "run")
        first = run.receipt_path(7, "register").read_bytes()
        self.refuses("registration-failed", workflow.phase, run, "run")  # a retry keeps the first as failed-1
        return run, first

    def test_failed_register_recovers_and_status_keeps_first_failure_and_unresolved(self):
        survivors = {"ok": False, "schema": "openswarm.host.cleanup.v1", "run_id": "t-1",
                     "services": {"edge": {"registered": True, "ActiveState": "active", "MainPID": "4242"},
                                  "world": {"registered": True, "ActiveState": "inactive", "MainPID": "0"}},
                     "collector": {"state": "absent"}, "vmm_processes": [{"pid": 77, "comm": "firecracker"}],
                     "guest_cgroups": [], "jail_dirs": [], "guest_netns": ["os-a1"], "jail_mounts": []}
        run, first = self.failed_register(extra=[
            (r"cleanup_check\.py --run-id", Result(1, (json.dumps(survivors) + "\n").encode()))])
        self.assertEqual((run.receipts / "07-register.failed-1.json").read_bytes(), first)
        error = self.refuses("recovery-incomplete", workflow.phase, run, "recover")
        self.assertIn("vmm:77 (firecracker still running)", str(error))
        record = read_json(run.root / "recovery/recovery.json")
        self.assertEqual([u["what"] for u in record["unresolved"]], ["service:edge", "vmm:77", "netns:os-a1"])
        self.assertEqual(record["first_failure"]["receipt"], "receipts/07-register.failed-1.json")
        self.assertEqual(record["first_failure"]["error"]["code"], "registration-failed")
        self.assertFalse(record["accepted"])
        self.assertTrue((run.root / "recovery/salvage.tar.gz").is_file())
        # ownership and the stop are one host script, before the independent readback; no register succeeded,
        # so no descriptor digest is expected
        calls = [c.command for c in self.worker.calls]
        owner = next(i for i, c in enumerate(calls) if "# openswarm recover ownership" in c)
        self.assertIn("systemctl stop", calls[owner])
        self.assertRegex(calls[owner], r"controller-run\.rc - ")
        check = next(i for i, c in enumerate(calls) if "cleanup_check.py --run-id" in c)
        self.assertLess(owner, check)
        self.assertFalse(any(c.startswith("u=") or c.startswith("systemctl stop") for c in calls),
                         "no stop outside the locked host script")
        self.assertEqual((run.receipts / "07-register.failed-1.json").read_bytes(), first, "first failure kept")
        status = workflow.status(run)
        self.assertEqual(status["first_failure"]["step"], "register")
        self.assertEqual(status["recovery"]["unresolved"], record["unresolved"])
        self.assertFalse(status["steps"]["recover"]["ok"])
        self.assertIsNone(status["steps"]["execute"]["ok"])
        self.refuses("out-of-order", workflow.phase, run, "export")
        # a second attempt keeps the first record, its archive and a failed receipt of each
        self.refuses("recovery-incomplete", workflow.phase, run, "recover")
        self.assertTrue((run.root / "recovery/recovery.1.json").is_file())
        self.assertTrue((run.root / "recovery/salvage.1.tar.gz").is_file())
        self.assertTrue((run.receipts / "10-recover.failed-1.json").is_file())
        # bootstrap failed before the controller key was made: close has nothing to revoke and says so
        self.assertFalse(workflow.step(run, "close")["data"]["controller_key_revoked_on_host"])

    def test_failed_register_cli_recover_status_and_close(self):
        run, first = self.failed_register()
        command = [sys.executable, "-I", str(ENTRY), "--runs-root", str(run.root.parent)]
        recovered = subprocess.run(command + ["recover", run.id], capture_output=True, text=True, timeout=60)
        self.assertEqual(recovered.returncode, 0, recovered.stdout + recovered.stderr)
        out = json.loads(recovered.stdout)["steps"]["recover"]
        self.assertEqual(out["unresolved"], [])
        self.assertEqual(out["first_failure"]["receipt"], "receipts/07-register.failed-1.json")
        status = subprocess.run(command + ["status", run.id], capture_output=True, text=True, timeout=30)
        shown = json.loads(status.stdout)
        self.assertEqual(shown["first_failure"]["step"], "register")
        self.assertEqual(shown["recovery"]["unresolved"], [])
        self.assertTrue(shown["steps"]["recover"]["ok"])
        self.assertFalse(shown["steps"]["register"]["ok"])
        self.assertEqual((run.receipts / "07-register.failed-1.json").read_bytes(), first)
        closed = subprocess.run(command + ["close", run.id], capture_output=True, text=True, timeout=30)
        self.assertEqual(closed.returncode, 0, closed.stdout)

    def recording(self, run, timeouts):
        inner = run.remote_factory

        class Recording:
            def __init__(self, remote):
                self.remote = remote

            def run(self, command, **kw):
                timeouts.append(kw.get("timeout"))
                return self.remote.run(command, **kw)

            def fetch(self, *a, **kw):
                timeouts.append(kw.get("timeout"))
                return self.remote.fetch(*a, **kw)
        run.remote_factory = lambda r, user: Recording(inner(r, user))

    def test_deadline_expiry_yields_unresolved_entries_not_a_hang(self):
        now = [0.0]
        timeouts = []

        def slow_stop(command, _stdin):
            now[0] += 1000.0  # the stop outlived its budget on the host and the deadline passed
            return owner_says("t-1", stop_exit=124)
        run, _ = self.failed_register(extra=[(OWNERSHIP, slow_stop)])
        run.monotonic = lambda: now[0]
        self.recording(run, timeouts)
        before = len(self.worker.calls)
        with mock.patch.object(workflow, "RECOVER_DEADLINE_S", 60):
            error = self.refuses("recovery-incomplete", workflow.phase, run, "recover")
        record = read_json(run.root / "recovery/recovery.json")
        self.assertEqual([u["what"] for u in record["unresolved"]],
                         ["step:service-stop", "step:host-cleanup", "step:diagnostics"])
        self.assertIn("timed out", record["unresolved"][0]["why"])
        self.assertEqual(record["unresolved"][1]["why"], "deadline passed before it ran")
        self.assertEqual(record["deadline_s"], 60)
        self.assertIn("step:service-stop", str(error))
        self.assertTrue(timeouts and all(t is not None and t <= 60 for t in timeouts), timeouts)
        later = [c.command for c in self.worker.calls[before:]]
        self.assertRegex(later[0], r" 1$", "the host-side stop budget leaves room before SSH gives up")
        self.assertFalse(any("cleanup_check.py" in c for c in later), "nothing runs after the deadline")

    def test_foreign_or_unknown_ownership_and_a_live_controller_refuse_before_any_readback(self):
        cases = (("not-owned", "not-owned", dict(verdict="not-owned", why="the descriptor names run 'x'")),
                 ("alive", "controller-alive", dict(verdict="controller-alive", controller="running")),
                 ("unreadable", "recovery-incomplete", dict(verdict="unreadable", why="controller state unknown")))
        for i, (name, code, says) in enumerate(cases):
            with self.subTest(name):
                run, _ = self.failed_register(run_id=f"own-{i}", extra=[(OWNERSHIP, owner_says(f"own-{i}", **says))])
                before = len(self.worker.calls)
                self.refuses(code, workflow.phase, run, "recover")
                later = [c.command for c in self.worker.calls[before:]]
                self.assertFalse(any("cleanup_check.py" in c or "tar -czf" in c for c in later), later)
                record = read_json(run.root / "recovery/recovery.json")
                self.assertEqual(record["ownership"]["verdict"], says["verdict"])
                self.assertFalse(run.ok("recover"))

    def test_malformed_host_json_is_unresolved_never_a_crash(self):
        cases = (("truncated-ownership", [(OWNERSHIP, Result(0, b'{"verdict": "stop'))], "step:ownership"),
                 ("non-dict-descriptor", [(OWNERSHIP, Result(0, b'{"verdict": "stopped", "descriptor": "x", '
                                                            b'"keys": {}}\n'))], "step:ownership"),
                 ("truncated-cleanup", [(r"cleanup_check\.py --run-id", Result(1, b'{"ok": fal'))], "host-cleanup"),
                 ("malformed-cleanup", [(r"cleanup_check\.py --run-id",
                                         Result(1, b'{"ok": false, "vmm_processes": ["x"]}\n'))], "host-cleanup"))
        for i, (name, extra, what) in enumerate(cases):
            with self.subTest(name):
                run, _ = self.failed_register(run_id=f"bad-{i}", extra=extra)
                self.refuses("recovery-incomplete", workflow.phase, run, "recover")
                record = read_json(run.root / "recovery/recovery.json")
                self.assertIn(what, [u["what"] for u in record["unresolved"]], record["unresolved"])

    def test_a_fetch_that_times_out_or_raises_still_writes_the_record(self):
        # the transport: a timed-out copy is exit 124 and leaves no partial file to be rotated as if whole
        partial = self.tmp / "partial.tar.gz"
        slow = remote._fetch([sys.executable, "-I", "-c", "import sys, time; sys.stdout.write('part'); "
                              "sys.stdout.flush(); time.sleep(30)"], partial, 0.5)
        self.assertEqual(slow.rc, 124)
        self.assertFalse(partial.exists())
        # recover: a fetch that raises (any transport fault) is recorded as unresolved and the record is written
        run, _ = self.failed_register()
        workflow.phase(run, "recover")  # a clean first record, rotated by the next attempt
        inner = run.remote_factory

        class Raising:
            def __init__(self, remote):
                self.remote = remote

            def run(self, command, **kw):
                return self.remote.run(command, **kw)

            def fetch(self, *a, **kw):
                raise subprocess.TimeoutExpired("ssh", 1)
        run.remote_factory = lambda r, user: Raising(inner(r, user))
        (run.receipts / "10-recover.json").unlink()  # force a fresh attempt of an ok step
        self.refuses("recovery-incomplete", workflow.phase, run, "recover")
        record = read_json(run.root / "recovery/recovery.json")
        self.assertEqual([u["what"] for u in record["unresolved"]], ["step:recover"])
        self.assertIn("TimeoutExpired", record["unresolved"][0]["why"])
        self.assertEqual(read_json(run.root / "recovery/recovery.1.json")["unresolved"], [])

    def test_a_fault_campaign_reads_back_with_its_foreign_sentinels_then_removes_them(self):
        run, _ = self.failed_register(faults={"slow_start": True})
        before = len(self.worker.calls)
        workflow.phase(run, "recover")
        later = [c.command for c in self.worker.calls[before:]]
        check = next(i for i, c in enumerate(later) if "cleanup_check.py" in c)
        self.assertTrue(later[check].endswith(f"--foreign {workflow.foreign_sentinel(run)}"))
        remove = next(i for i, c in enumerate(later) if c.startswith("ip netns delete osw-foreign-t-1"))
        self.assertLess(check, remove)

    def test_a_killed_controller_without_execute_receipt_recovers_cleanly(self):
        run = self.make(overrides=[(OWNERSHIP, owner_says("t-1", controller="dead"))])
        self.refuses("out-of-order", workflow.phase, run, "recover")
        workflow.phase(run, "setup")
        for step in ("prepare", "register", "egress"):
            workflow.step(run, step)
        receipt = workflow.phase(run, "recover")[0]
        self.assertEqual(receipt["data"]["unresolved"], [])
        self.assertIsNone(receipt["data"]["first_failure"])
        owner = next(c.command for c in self.worker.calls if "# openswarm recover ownership" in c.command)
        self.assertIn(f" {run.receipt('register')['data']['descriptor_sha256']} ", owner,
                      "the registered descriptor digest is what the host compares")
        count = len(self.worker.calls)
        self.assertEqual(workflow.phase(run, "recover")[0], receipt, "a finished recovery is reused")
        self.assertEqual(len(self.worker.calls), count)
        done = self.make(run_id="t-2")
        workflow.phase(done, "setup")
        workflow.phase(done, "run")
        self.refuses("out-of-order", workflow.phase, done, "recover")

    def test_the_real_ownership_script_over_a_scratch_tree(self):
        import fcntl
        root = self.tmp / "host"
        deployments = root / "etc/openswarm/deployments/t-1"
        deployments.mkdir(parents=True)
        (root / "etc/openswarm/ssh").mkdir(parents=True)
        evidence = root / "var/lib/openswarm/t-1/controller/evidence"
        rc = "/var/lib/openswarm/t-1/controller/evidence/controller-run.rc"
        stopped = self.tmp / "stopped"

        def probe(key="AAAAours", registered="-"):
            if stopped.exists():
                stopped.unlink()
            out = subprocess.run([sys.executable, "-I", "-c", workflow.OWNERSHIP_PROBE, "t-1", key, rc, registered,
                                  f"echo stopped > {stopped}", "30", str(root)],
                                 capture_output=True, text=True, timeout=60)
            self.assertEqual(out.returncode, 0, out.stderr)
            return json.loads(out.stdout)
        # nothing registered: no controller directory, nothing to lock; the stop still runs (it finds no unit)
        seen = probe()
        self.assertEqual((seen["verdict"], seen["descriptor"]["state"], seen["keys"]["state"], seen["controller"]),
                         ("stopped", "absent", "absent", "never-started"))
        self.assertTrue(stopped.exists())
        # a register receipt with a digest, but the descriptor is gone: not owned, nothing stopped
        self.assertEqual(probe(registered="ab" * 32)["verdict"], "not-owned")
        self.assertFalse(stopped.exists())
        body = b'{"run_id": "t-1"}'
        (deployments / "deployment.json").write_bytes(body)
        (root / "etc/openswarm/ssh/controller.authorized_keys").write_text("restrict,pty ssh-ed25519 AAAAours c\n")
        evidence.mkdir(parents=True)
        self.assertEqual(probe(registered="cd" * 32)["why"], "the descriptor for t-1 is not the one this run "
                         "registered")
        self.assertEqual(probe(registered=hashlib.sha256(body).hexdigest())["verdict"], "stopped")
        self.assertTrue((evidence / "controller-run.rc.recovered").is_file(), "a waiting start now refuses")
        self.assertEqual(probe("AAAAother")["verdict"], "not-owned")
        self.assertEqual(probe("-")["verdict"], "not-owned")
        exited = subprocess.Popen([sys.executable, "-I", "-c", "pass"])
        exited.wait()
        (evidence / "controller-run.rc.started").write_text(f"{exited.pid}\n")
        self.assertEqual(probe()["controller"], "dead")
        (evidence / "controller-run.rc.started").write_text(f"{os.getpid()}\n")
        self.assertEqual((probe()["verdict"], stopped.exists()), ("controller-alive", False))
        (evidence / "controller-run.rc.started").unlink()
        # a launched controller holds its start lock for its whole life
        with open(evidence / "controller-run.rc.lock") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            seen = probe()
        self.assertEqual((seen["verdict"], seen["controller"], stopped.exists()),
                         ("controller-alive", "running", False))
        (evidence / "controller-run.rc").write_text("143\n")
        self.assertEqual(probe()["controller"], "exited")
        (deployments / "deployment.json").write_text('{"run_id": "t-9"}')
        self.assertEqual(probe()["descriptor"], {"state": "foreign", "run_id": "t-9",
                                                 "sha256": hashlib.sha256(b'{"run_id": "t-9"}').hexdigest()})
        # a FIFO where the lock or the pid file goes: refused as unreadable, never a hang, nothing stopped
        (deployments / "deployment.json").write_bytes(body)
        (evidence / "controller-run.rc").unlink()
        lock = evidence / "controller-run.rc.lock"
        lock.unlink()
        os.mkfifo(lock)
        self.assertEqual((probe()["verdict"], stopped.exists()), ("unreadable", False))
        lock.unlink()
        os.mkfifo(evidence / "controller-run.rc.started")
        seen = probe()
        self.assertEqual((seen["verdict"], seen["controller"], stopped.exists()), ("unreadable", "unknown", False))

    def test_a_refused_locked_launch_is_125_with_its_own_reason(self):
        for code, reason in ((75, b"stayed held"), (76, b"could not be opened"), (77, b"was recovered")):
            worker = FakeWorker(handlers=[(r"echo running", Result(0, b"new\n")), (r"flock -w 30 9", Result(code))])
            result = remote.detached(FakeRemote(worker), "openswarm run x", "/w/run.rc", "/w/run.log",
                                     lambda s: None, 60, restart_if_dead=False, lock=True)
            self.assertEqual(result.rc, 125)
            self.assertIn(reason, result.err)
        # an exit 0 without a launch (a resend that found the run) polls the same run
        worker = FakeWorker(handlers=[(r"echo running", Result(0, b"new\n")), (r"^cat \S+\.rc", Result(0, b"0\n")),
                                      (r"^tail -c", Result(0, b"tail\n"))])
        result = remote.detached(FakeRemote(worker), "openswarm run x", "/w/run.rc", "/w/run.log",
                                 lambda s: None, 60, restart_if_dead=False, lock=True)
        self.assertEqual(result.rc, 0)

    @unittest.skipUnless(shutil.which("flock"), "flock(1) not installed (util-linux; `brew install flock` on a Mac)")
    def test_the_locked_launch_under_dash_and_bash(self):
        """The generated launch run for real in a scratch directory with flock(1). `setsid` is a pass-through shim
        here (macOS has none): the session detach is not what this proves."""
        shells = [sh for sh in ("/bin/dash", "/bin/bash") if Path(sh).exists()]
        bin_dir = self.tmp / "bin"
        bin_dir.mkdir()
        (bin_dir / "setsid").write_text('#!/bin/sh\nexec "$@"\n')
        (bin_dir / "setsid").chmod(0o755)
        env = dict(os.environ, PATH=f"{bin_dir}:{os.environ['PATH']}")

        def wait_for(cond, seconds=20):
            end = time.monotonic() + seconds
            while not cond() and time.monotonic() < end:
                time.sleep(0.05)
            return cond()

        for shell in shells:
            with self.subTest(shell=shell):
                ev = self.tmp / Path(shell).name / "ev"
                ev.mkdir(parents=True)
                rc, log, count = ev / "run.rc", ev / "run.log", ev / "count"
                lock = Path(f"{rc}.lock")

                def launch(command, timeout=60):
                    script = remote.locked_launch(command, str(rc), str(log))
                    return subprocess.run([shell, "-c", script], env=env, capture_output=True, timeout=timeout,
                                          stdin=subprocess.DEVNULL).returncode

                def lock_free():
                    return subprocess.run(["flock", "-n", str(lock), "true"]).returncode == 0

                def clean():
                    for f in ev.iterdir():
                        f.unlink()
                # the wrapper holds the lock for the command's life and releases it once the exit code is written,
                # even though the command left a child running (the child never had fd 9)
                self.assertEqual(launch(f'echo x >> {count}; sh -c "sleep 4 &"; sleep 1'), 0)
                self.assertTrue(Path(f"{rc}.started").is_file())
                self.assertFalse(lock_free(), "the wrapper holds the start lock while the command runs")
                self.assertTrue(wait_for(rc.exists))
                self.assertTrue(wait_for(lock_free, 5), "a lingering child must not keep the lock")
                # a resend over an existing exit code never relaunches
                self.assertEqual(launch(f"echo x >> {count}"), 0)
                self.assertEqual(count.read_text().count("x"), 1)
                clean()
                # a resend while the first is still running waits for the lock, finds the exit code, and polls
                self.assertEqual(launch(f"echo x >> {count}; sleep 2"), 0)
                self.assertEqual(launch(f"echo x >> {count}"), 0)
                self.assertTrue(rc.exists())
                self.assertEqual(count.read_text().count("x"), 1)
                clean()
                # a controller launched before the lock existed (pre-S1b): its live pid is never launched over
                alive = subprocess.Popen(["sleep", "30"])
                self.addCleanup(alive.kill)
                Path(f"{rc}.started").write_text(f"{alive.pid}\n")
                self.assertEqual(launch(f"echo x >> {count}"), 0)
                self.assertFalse(count.exists())
                alive.kill()
                alive.wait()
                clean()
                # a pid that is not digits only (`-1` signals every process, `0` the group) never skips a launch
                for bogus in ("-1", "0x1", " 1"):
                    Path(f"{rc}.started").write_text(f"{bogus}\n")
                    self.assertEqual(launch(f"echo x >> {count}"), 0)
                    self.assertTrue(wait_for(rc.exists), bogus)
                    self.assertEqual(count.read_text().count("x"), 1, bogus)
                    clean()
                # recovered: refused under the lock, nothing launched
                Path(f"{rc}.recovered").write_text("1\n")
                self.assertEqual(launch(f"echo x >> {count}"), remote.LAUNCH_RECOVERED)
                self.assertFalse(count.exists())
                clean()
                # no evidence directory, or a FIFO where the lock goes: refused, never a hang or a shell error 2
                gone = self.tmp / Path(shell).name / "gone" / "run.rc"
                script = remote.locked_launch("true", str(gone), str(log))
                out = subprocess.run([shell, "-c", script], env=env, capture_output=True, timeout=10)
                self.assertEqual(out.returncode, remote.LAUNCH_NO_LOCK)
                os.mkfifo(lock)
                self.assertEqual(launch("true", timeout=10), remote.LAUNCH_NO_LOCK)
                lock.unlink()

    def test_repeated_export_and_salvage_keep_every_archive(self):
        failed = [(r"^cat .*controller\.json", Result(0, b'{"outcome":"failed","refusal":"x"}'))]
        run = self.make(overrides=failed)
        workflow.phase(run, "setup")
        self.refuses("run-failed", workflow.phase, run, "run")
        self.refuses("evidence-rejected", workflow.phase, run, "export")
        first = (run.root / "export/evidence.tar.gz").read_bytes()
        self.refuses("evidence-rejected", workflow.phase, run, "export")
        self.assertEqual((run.root / "export/evidence.1.tar.gz").read_bytes(), first)
        self.assertTrue((run.root / "export/evidence.tar.gz").is_file())
        self.assertEqual(read_json(run.root / "export/manifest.json")["kept_earlier_archive"], "evidence.1.tar.gz")
        # rotation never overwrites: an existing .1 pushes the next copy to .2
        self.refuses("evidence-rejected", workflow.phase, run, "export")
        self.assertEqual((run.root / "export/evidence.1.tar.gz").read_bytes(), first)
        self.assertTrue((run.root / "export/evidence.2.tar.gz").is_file())
        # a later salvage whose fetch fails never loses the earlier diagnostics
        self.worker.files[f"/root/openswarm-host/{run.id}/salvage.tar.gz"] = b"first salvage"
        self.assertTrue(workflow.salvage(run)["salvaged"])
        del self.worker.files[f"/root/openswarm-host/{run.id}/salvage.tar.gz"]
        again = workflow.salvage(run)
        self.assertFalse(again["salvaged"])
        self.assertEqual(again["kept_earlier"], "salvage.1.tar.gz")
        self.assertEqual((run.root / "salvage/salvage.1.tar.gz").read_bytes(), b"first salvage")
        self.assertFalse((run.root / "salvage/salvage.tar.gz").exists())


class HostContract(Harness):
    def test_host_must_be_root_at_an_address(self):
        self.assertEqual(split_host("root@203.0.113.7"), ("root", "203.0.113.7"))
        for bad in ("203.0.113.7", "ubuntu@203.0.113.7", "root@", "root@a b"):
            with self.subTest(bad=bad):
                self.refuses("bad-input", split_host, bad)

    def test_unpinned_host_key_refuses_before_any_connection(self):
        self.known.write_text(f"198.51.100.1 {HOSTKEY}\n")
        run = self.make()
        self.refuses("unpinned-host-key", workflow.phase, run, "setup")
        self.assertEqual(self.worker.calls, [])

    def test_identity_must_be_private(self):
        self.identity.chmod(0o644)
        run = self.make()
        self.refuses("secret-exposure", workflow.phase, run, "setup")

    def test_ssh_config_pins_and_separates_identities(self):
        run = self.make()
        workflow.step(run, "preflight")
        text = (run.root / "ssh_config").read_text()
        self.assertIn("StrictHostKeyChecking yes", text)
        self.assertIn(f"UserKnownHostsFile {self.known}", text)
        self.assertIn(f"IdentityFile {self.identity}", text)
        self.assertIn(f"IdentityFile {run.keys / 'controller_ed25519'}", text)
        self.assertNotIn("StrictHostKeyChecking no", text)

    def test_viewer_mirrors_the_run_root_as_the_operator(self):
        run = self.make()
        self.refuses("out-of-order", workflow.viewer_command, run, Path("osviz.py"))
        workflow.step(run, "preflight")
        cmd = workflow.viewer_command(run, Path("osviz.py"))
        argv = cmd["argv"]
        self.assertEqual(argv[argv.index("--ssh") + 1], f"osw-{run.id}")
        self.assertEqual(argv[argv.index("--remote-root") + 1], f"/var/lib/openswarm/{run.id}")
        self.assertIn("--native", argv)
        self.assertIn(str(run.root / "ssh_config"), cmd["env"]["RSYNC_RSH"])
        self.assertNotIn("--allow-host", " ".join(argv))
        argv = workflow.viewer_command(run, Path("osviz.py"), allow_hosts=["localhost:9999", "[::1]"])["argv"]
        self.assertEqual(argv[-2:], ["--allow-host=localhost:9999", "--allow-host=[::1]"])

    def test_view_runs_the_staged_carried_viewer_unless_openswarm_viz_names_one(self):
        run = self.make()
        workflow.step(run, "preflight")
        args = argparse.Namespace(runs_root=str(self.tmp / "runs"), run_id=run.id, viz=None, print_only=True,
                                  port=8793)
        commit = workflow.viewer_source(env={})["commit"]
        state = self.tmp / "state"
        with mock.patch.dict(os.environ, {"OPENSWARM_STATE_DIR": str(state), "OPENSWARM_VIZ": ""}):
            argv = cli.cmd_view(args)["argv"]
        self.assertEqual(argv[:4], [sys.executable, "-I", "-B", str(state / "viewer" / commit[:12] / "tap" / "osviz.py")])
        self.assertEqual(argv[argv.index("--port") + 1], "8793")
        tap = self.tmp / "osviz.py"
        tap.write_text("")
        with mock.patch.dict(os.environ, {"OPENSWARM_STATE_DIR": str(state), "OPENSWARM_VIZ": str(tap)}):
            self.assertEqual(cli.cmd_view(args)["argv"][3], str(tap))
            with self.assertRaises(Refusal) as caught:
                os.environ["OPENSWARM_VIZ"] = str(self.tmp / "absent.py")
                cli.cmd_view(args)
        self.assertEqual(caught.exception.code, "missing-prerequisite")


class Resume(Harness):
    def test_failure_mid_setup_resumes_at_the_failed_step(self):
        bad = [(r"sha256sum kit\.json", Result(0, b"00  kit.json\n"))]
        run = self.make(overrides=bad)
        self.refuses("kit-mismatch", workflow.phase, run, "setup")
        self.assertTrue(run.ok("admit") and not run.ok("transfer"))
        self.worker.handlers = self.worker.handlers[1:]  # the operator fixes the host copy
        workflow.phase(run, "setup")
        self.assertTrue(run.ok("transfer"))
        self.assertTrue((run.receipts / "05-transfer.failed-1.json").exists(), "first failure kept")
        probes = [c for c in self.worker.calls if "probe.py --guest-parent" in c.command]
        self.assertEqual(len(probes), 1, "the probe did not rerun")

    def test_changed_config_refuses_reuse_of_run_id(self):
        self.make()
        self.refuses("config-changed", self.make, "t-1", SPEC.replace("count = 5", "count = 3"))


class Refusals(Harness):
    def test_missing_or_mismatched_kit(self):
        run = self.make(kit_digest="0" * 64)
        self.refuses("kit-mismatch", workflow.phase, run, "setup")
        run2 = self.make(run_id="t-2")
        shutil.rmtree(self.tmp / "kit-t-2")
        self.refuses("missing-prerequisite", workflow.phase, run2, "setup")
        self.assertEqual(self.worker.calls, [])

    def test_tampered_kit_artifact(self):
        run = self.make()
        target = self.tmp / "kit-t-1" / "artifacts" / "kernel"
        target.chmod(0o644)
        target.write_bytes(b"tampered\n")
        self.refuses("kit-mismatch", workflow.phase, run, "setup")

    def test_real_provider_needs_a_private_key_file(self):
        self.refuses("missing-prerequisite", workflow.phase, self.make(spec=REAL_SPEC), "setup")
        loose = self.tmp / "loose.key"
        loose.write_bytes(SECRET)
        loose.chmod(0o644)
        self.refuses("secret-exposure", workflow.phase, self.make(run_id="t-2", spec=REAL_SPEC, key=loose), "setup")
        tight = self.tmp / "tight.key"
        tight.write_bytes(SECRET)
        tight.chmod(0o600)
        self.refuses("bad-input", workflow.phase, self.make(run_id="t-3", key=tight), "setup")

    def test_spec_key_file_and_non_firecracker_refuse(self):
        self.refuses("secret-exposure", workflow.spec_summary,
                     workflow.parse_spec(SPEC + 'key_file = "/tmp/k"\n'))
        self.refuses("bad-input", workflow.spec_summary,
                     workflow.parse_spec(SPEC.replace('"firecracker"', '"process"')))

    def test_host_that_fails_checks_is_not_admitted(self):
        failing = [(r"python3 -I \S+host_check\.py", Result(1, b'{"ok": false, "failed": ["kvm"]}\n'))]
        run = self.make(overrides=failing)
        self.assertIn("kvm", str(self.refuses("host-not-admitted", workflow.phase, run, "setup")))
        self.assertFalse(any("probe.py --guest-parent" in c.command for c in self.worker.calls))

    def test_a_kit_kept_on_its_host_is_copied_there_and_still_read_back(self):
        run = self.make(run_id="onhost", admission=None, on_host="/opt/openswarm-build/c-mapnet/kit")
        for artifact in (Path(run.config["kit"]["path"]) / "artifacts").iterdir():
            artifact.chmod(0o600)
            artifact.unlink()  # only kit.json stays local
        workflow.phase(run, "setup")
        calls = [c.command for c in self.worker.calls]
        self.assertTrue(any("cp -a /opt/openswarm-build/c-mapnet/kit/." in c for c in calls), calls)
        self.assertFalse(any(c.startswith("rsync") for c in calls), "nothing is uploaded")
        self.assertTrue(any("install -m 0500 /opt/openswarm-build/c-mapnet/kit/artifacts/openswarm" in c
                            for c in calls))
        self.assertTrue(any("sha256sum kit.json artifacts/*" in c for c in calls), "every pin is still read back")

    def test_salvage_copies_a_failed_runs_evidence_without_verifying_it(self):
        run = self.make(run_id="salv")
        self.worker.files["/root/openswarm-host/salv/salvage.tar.gz"] = b"tarbytes"
        result = workflow.salvage(run)
        self.assertTrue(result["salvaged"])
        self.assertEqual((run.root / "salvage" / "salvage.tar.gz").read_bytes(), b"tarbytes")
        packed = [c.command for c in self.worker.calls if "salvage.tar.gz" in c.command][0]
        self.assertIn("var/lib/openswarm/salv/gateway", packed)
        self.assertIn("var/lib/openswarm/salv/edge", packed)
        self.assertIn("journal.txt", packed)
        self.assertTrue(any("journalctl" in c.command and "openswarm-salv-*" in c.command for c in self.worker.calls))
        self.assertFalse((run.root / "receipts" / "10-export.json").exists(), "no receipt: it proves nothing")

    def test_the_kits_own_planner_admits_the_spec_cohort_on_the_host(self):
        run = self.make(admission=None)
        workflow.phase(run, "setup")
        planned = [c.command for c in self.worker.calls if "native kit plan " in c.command]
        self.assertEqual(len(planned), 1)
        self.assertIn("--spec /root/openswarm-host/planner/spec.toml", planned[0])
        self.assertIn(f"--digest {run.config['kit']['digest']}", planned[0])
        self.assertTrue((run.root / "admission" / "plans.json").exists())
        self.assertNotIn("cargo", " ".join(c.command for c in self.worker.calls))

    def test_admission_recipes_follow_the_pinned_kit_profile(self):
        for amount in (50000, 100000):
            with self.subTest(quota=amount):
                run_id = f"quota-{amount}"
                kit = self.tmp / f"kit-{run_id}"
                make_fixture_kit(kit)
                manifest = read_json(kit / "kit.json")
                manifest["registration_template"]["world_limits"]["cpu_quota"] = f"{amount} 100000"
                (kit / "kit.json").write_text(json.dumps(manifest))
                run = self.make(run_id=run_id, admission=None)
                with mock.patch.object(workflow, "read_profile", side_effect=AssertionError("checkout profile read")):
                    workflow.phase(run, "setup")
                recipes = read_json(run.root / "admission" / "policy.json")["guest_recipes"]
                self.assertEqual(recipes["world"]["cpu_quota_us"], amount)
                self.assertEqual(recipes["world"]["guest_memory_mib"],
                                 manifest["registration_template"]["world"]["memory_mib"])
                self.assertEqual(recipes["agent"]["guest_memory_mib"],
                                 run.config["spec"]["summary"]["memory_mib"])
                self.assertTrue(run.ok("admit") and run.ok("transfer"))

    def test_kit_manifest_changed_after_probe_refuses_before_planner(self):
        run = self.make(admission=None)
        for name in ("preflight", "connect", "probe"):
            workflow.step(run, name)
        path = Path(run.config["kit"]["path"]) / "kit.json"
        manifest = read_json(path)
        manifest["registration_template"]["world_limits"]["cpu_quota"] = "100000 100000"
        path.write_text(json.dumps(manifest))
        with mock.patch.object(workflow, "plan_on_host") as planner:
            self.refuses("kit-mismatch", workflow.step, run, "admit")
        planner.assert_not_called()
        self.assertFalse((run.root / "admission" / "policy.json").exists())
        self.assertFalse(run.ok("admit"))

    def test_admission_must_cover_the_cohort_and_bind_to_this_probe(self):
        wrong = [(r"sha256sum \S+/planner/openswarm$", Result(0, b"00" * 32 + b"  openswarm\n"))]
        self.refuses("kit-mismatch", workflow.phase, self.make(admission=None, overrides=wrong), "setup")
        stale = [(r"native kit plan ", Result(0, b'{"observed_utc": "2020-01-01T00:00:00+00:00", "plans": []}\n'))]
        self.refuses("stale-admission", workflow.phase, self.make(run_id="stale", admission=None,
                                                                  overrides=stale), "setup")
        # The fake planner and fake host probe share one observation, even across a wall-clock second.
        observed_at = time.time()
        probe_utc = time.strftime("%Y-%m-%dT%H:%M:%S+00:00", time.gmtime(observed_at))
        full = [(r"native kit plan ", Result(0, (json.dumps({"observed_utc": probe_utc, "plans": [],
                 "unavailable_plans": [{"name": "5-agents-2-worlds", "reason": "cpu exhausted"}]}) + "\n").encode()))]
        run = self.make(run_id="full2", admission=None, overrides=full, clock=lambda: observed_at)
        self.assertIn("cpu exhausted",
                      str(self.refuses("cohort-not-admitted", workflow.phase, run, "setup")))
        self.assertEqual(len([c for c in self.worker.calls if "probe.py --guest" in c.command]), 1)

class Secrets(Harness):
    def test_provider_key_travels_only_on_stdin_and_is_removed(self):
        key = self.tmp / "provider.key"
        key.write_bytes(SECRET)
        key.chmod(0o600)
        run = self.make(spec=REAL_SPEC, key=key)
        workflow.phase(run, "setup")
        workflow.phase(run, "run")
        staged = [c for c in self.worker.calls if c.stdin_path == str(key)]
        self.assertEqual(len(staged), 1)
        self.assertRegex(staged[0].command, r"cat > /root/openswarm-host/t-1/provider\.key")
        self.assertTrue(any(re.search(r"rm -f \S+/provider\.key && test ! -e", c.command)
                            for c in self.worker.calls))
        prepare = [c.command for c in self.worker.calls if "native kit prepare" in c.command][0]
        self.assertIn("--provider-key-source /root/openswarm-host/t-1/provider.key", prepare)
        for call in self.worker.calls:
            self.assertNotIn(SECRET.decode(), call.command)
        for path in run.root.rglob("*"):
            if path.is_file():
                self.assertNotIn(SECRET, path.read_bytes(), f"secret bytes in {path}")
        self.assertEqual(run.receipt("egress")["data"]["unauthenticated_status"], 401)


class Archives(unittest.TestCase):
    def test_unsafe_members_refuse(self):
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        escape = tarfile.TarInfo("../escape")
        escape.size = 1
        link = tarfile.TarInfo("var/link")
        link.type, link.linkname = tarfile.SYMTYPE, "/etc/passwd"
        for i, member in enumerate((escape, link)):
            buffer = io.BytesIO()
            with tarfile.open(fileobj=buffer, mode="w:gz") as tar:
                tar.addfile(member, io.BytesIO(b"x") if member.isfile() else None)
            path = tmp / f"{i}.tgz"
            path.write_bytes(buffer.getvalue())
            with self.assertRaises(Refusal) as caught:
                workflow.safe_extract(path, tmp / f"out-{i}")
            self.assertEqual(caught.exception.code, "evidence-rejected")
            self.assertFalse((tmp / f"out-{i}").exists())


class ControllerClaims(unittest.TestCase):
    """#8 A5: the controller's lock and kit pins reach the native controller through the deployment's config.json,
    never as flags (a baked kit's older controller rejects unknown flags); each value well-formed lowercase hex, the
    kit's source and commit only when the lock pins the kit the run uses."""

    def test_claims_are_hex_and_name_the_run_kit_only(self):
        lock, kit, src, commit = "1" * 64, "2" * 64, "3" * 64, "4" * 40
        pin = {"digest": kit, "source": src, "commit": commit}
        claims = workflow.controller_claims(lock, pin, kit)
        self.assertEqual(claims, {"lock_sha256": lock, "kit_digest": kit, "kit_source": src, "kit_commit": commit})
        self.assertEqual(json.loads(workflow.deployment_config("01JRID", claims)),
                         {"rid": "01JRID", "claims": claims})
        # the lock pins another kit: its source and commit say nothing about this run
        self.assertEqual(workflow.controller_claims(None, dict(pin, digest="5" * 64), kit), {"kit_digest": kit})
        self.assertEqual(workflow.controller_claims("not hex; rm -rf /", None, None), {})
        self.assertEqual(json.loads(workflow.deployment_config("../bad", {"lock_sha256": "x; reboot",
                                                                          "kit_commit": commit, "other": lock})),
                         {"claims": {"kit_commit": commit}})
        self.assertEqual(json.loads(workflow.deployment_config(None, None)), {})


class SpecParser(unittest.TestCase):
    def test_flat_reader_matches_example_spec(self):
        summary = workflow.spec_summary(workflow.parse_spec(SPEC))
        self.assertEqual((summary["agents"], summary["episodes"], summary["duration_s"]), (5, 2, 300))
        self.assertEqual(summary["models"], ["gpt-6-luna"])


class SpecReader(unittest.TestCase):
    def test_fallback_reader_parses_catalog_world_specs(self):
        """Without tomllib (Python < 3.11), inline tables such as mapnet's `params = {...}` still parse."""
        spec = (workflow.SRC / "worlds" / "mapnet" / "specs" / "native-smoke-3-mock.toml").read_text()
        with mock.patch.dict(sys.modules, {"tomllib": None}):
            parsed = workflow.parse_spec(spec)
        self.assertEqual(parsed["world"]["params"]["towns"], 200)
        self.assertEqual(parsed["world"]["budget"], {"actions": 60, "perSecond": 1, "burst": 4})
        self.assertEqual(parsed["world"]["channels"]["topology"], "all")
        self.assertEqual(parsed["gateway"]["models"], ["gpt-6-luna"])
        try:
            import tomllib
        except ImportError:
            return
        self.assertEqual(parsed, tomllib.loads(spec))


PINS = {"artifacts": {n: f"/opt/openswarm-build/c/artifacts/{n}" for n in render_registration.REQUIRED},
        "guest_launches_digest": "a" * 64, "world_launches_digest": "b" * 64,
        "sdk_sha256": "c" * 64, "python_sha256": "d" * 64}


class Registration(unittest.TestCase):
    def test_render_fills_pins_and_keeps_the_reviewed_profile(self):
        text = render_registration.render(EXAMPLE, PINS)
        self.assertNotIn("FILL-FROM-ROOT-IMAGE-PINS", text)
        self.assertIn('witness = "/opt/openswarm-build/c/artifacts/witness"', text)
        self.assertIn(f'launches_digest = "{"a" * 64}"', text)
        self.assertIn(f'launches_digest = "{"b" * 64}"', text)
        self.assertNotIn("0909090909", text)
        # Everything after [artifacts] apart from the four pins is byte-identical.
        strip = re.compile(r'^(launches_digest|sdk_sha256|python_sha256) = .*$', re.M)
        tail = lambda t: strip.sub("", t[t.index("\n[roles.coordinator]"):])  # noqa: E731
        self.assertEqual(tail(text), tail(EXAMPLE))
        try:
            import tomllib
        except ImportError:
            return
        parsed = tomllib.loads(text)
        self.assertEqual(sorted(parsed["artifacts"]), sorted(render_registration.REQUIRED))
        self.assertEqual(parsed["guest"]["sdk_sha256"], "c" * 64)
        self.assertEqual(parsed["world"]["launches_digest"], "b" * 64)

    def test_render_refuses_missing_or_malformed_pins(self):
        for change in ({"sdk_sha256": "FILL"}, {"artifacts": {"openswarm": "/x"}},
                       {"artifacts": dict(PINS["artifacts"], kernel="relative/vmlinux")}):
            with self.subTest(change=change), self.assertRaises(ValueError):
                render_registration.render(EXAMPLE, dict(PINS, **change))


    def test_render_refuses_a_world_kit(self):
        # kits carry no world (src/docs/WORLD_DRIVES.md): the drive is per run
        for change in ({"world_bundle": {"bundle_sha256": "e" * 64, "entry": "task:MapNet"}},
                       {"artifacts": dict(PINS["artifacts"], **{"world-bundle": "/opt/b/artifacts/world-bundle"})}):
            with self.subTest(change=change), self.assertRaises(ValueError):
                render_registration.render(EXAMPLE, dict(PINS, **change))


class LocalMode(unittest.TestCase):
    """`--host local`: the workflow on the worker itself, without SSH (the newcomer had to set up SSH-to-self)."""

    def test_the_local_transport_runs_and_copies_here(self):
        tmp = Path(tempfile.mkdtemp(prefix="osw-local-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        here = remote.Local("root")
        self.assertEqual(here.run("cat", stdin=b"hi").text, "hi")
        (tmp / "a").mkdir()
        (tmp / "a" / "f").write_text("x")
        self.assertEqual(here.push_tree(tmp / "a", str(tmp / "b")).rc, 0)
        self.assertEqual((tmp / "b" / "f").read_text(), "x")
        self.assertEqual(here.fetch(str(tmp / "b" / "f"), tmp / "g").rc, 0)
        self.assertEqual((tmp / "g").read_text(), "x")
        self.assertEqual(remote.Local("controller")._argv("id")[:3], ["runuser", "-u", "openswarm-controller"])

    def test_a_local_run_needs_no_ssh_inputs_and_refuses_off_the_worker(self):
        tmp = Path(tempfile.mkdtemp(prefix="osw-local-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        kit = tmp / "kit"
        digest = make_fixture_kit(kit)
        spec = tmp / "s.toml"
        spec.write_text(SPEC)
        resolver = tmp / "resolver"
        resolver.write_text(f"#!{sys.executable}\nimport json, sys\n"
                            "if sys.argv[1] == 'world':\n    sys.stderr.write('built-in: takes no drive'); sys.exit(1)\n"
                            f"print(json.dumps({fixture_resolved_plan(SPEC)!r}))\n")
        resolver.chmod(0o700)
        ns = argparse.Namespace(host="local", identity=None, known_hosts=None, spec=str(spec), kit=str(kit),
                                kit_digest=digest, kit_on_host=None, provider_key_file=None, policy=str(POLICY),
                                admission_command=None, expect_actions=None, resolver=str(resolver),
                                world_manifest=None)
        config = cli.new_config(ns)
        self.assertEqual((config["host"], config["identity"], config["known_hosts"]), ("local", None, None))
        run = Run.create(tmp / "runs" / "l-1", config)
        run = cli.open_run(tmp / "runs", "l-1")
        self.assertIsInstance(run.remote("controller"), remote.Local)
        if os.geteuid() != 0 or sys.platform != "linux":
            with self.assertRaises(Refusal) as caught:
                workflow.preflight(run)
            self.assertEqual(caught.exception.code, "missing-prerequisite")


class HostResolver(unittest.TestCase):
    """`--resolver host`: the kit's own binary resolves the spec on the host that keeps the kit."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="osw-hostres-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.kit_dir = self.tmp / "kit"
        self.digest = make_fixture_kit(self.kit_dir)
        self.kit = read_json(self.kit_dir / "kit.json")
        self.kit["_manifest_path"] = str(self.kit_dir / "kit.json")
        self.spec = self.tmp / "s.toml"
        self.spec.write_text(SPEC)

    def resolve(self, handlers):
        worker = FakeWorker(handlers=handlers)
        return workflow.resolve_spec_on_host(self.spec, FakeRemote(worker), "/opt/b/kit", self.kit, self.digest), worker

    def test_the_kits_binary_resolves_there_and_is_pinned(self):
        pin = self.kit["artifacts"]["openswarm"]["sha256"]
        plan = fixture_resolved_plan(SPEC)
        (got, resolver), worker = self.resolve([
            (r"^sha256sum /opt/b/kit/artifacts/openswarm$", Result(0, f"{pin}  x\n".encode())),
            (r"/opt/b/kit/artifacts/openswarm plan ", Result(0, json.dumps(plan).encode())),
        ])
        self.assertEqual(got, plan)
        self.assertEqual(resolver, {"host": True, "path": "/opt/b/kit/artifacts/openswarm", "sha256": pin})
        command = [c.command for c in worker.calls if " plan " in c.command][0]
        self.assertIn(f"--kit-digest {self.digest}", command)

    def test_a_foreign_binary_or_a_refusal_is_refused(self):
        with self.assertRaises(Refusal) as caught:
            self.resolve([(r"^sha256sum", Result(0, b"00" * 32 + b"  x\n"))])
        self.assertEqual(caught.exception.code, "kit-mismatch")
        pin = self.kit["artifacts"]["openswarm"]["sha256"]
        with self.assertRaises(Refusal) as caught:
            self.resolve([(r"^sha256sum", Result(0, f"{pin}  x\n".encode())),
                          (r" plan ", Result(1, b"", b"world.params.x is not declared"))])
        self.assertEqual(caught.exception.code, "invalid-spec")


class Detached(unittest.TestCase):
    """`remote.detached`: a long host command outlives the SSH session and a rerun never starts it twice."""

    def run_with(self, state, rc_replies, restart):
        replies = iter(rc_replies)
        worker = FakeWorker(handlers=[
            (r"echo running", Result(0, (state + "\n").encode())),
            (r"^cat \S+\.rc", lambda cmd, data: Result(0, next(replies))),
            (r"^tail -c", Result(0, b"tail\n")),
        ])
        slept = []
        result = remote.detached(FakeRemote(worker), "openswarm run x", "/w/run.rc", "/w/run.log", slept.append,
                                 3600, restart_if_dead=restart, clock=lambda: len(slept))
        return result, [c.command for c in worker.calls], slept

    def test_new_starts_detached_and_polls_to_the_exit_code(self):
        result, calls, slept = self.run_with("new", [b"", b"", b"0\n"], restart=False)
        self.assertEqual((result.rc, result.text), (0, "tail\n"))
        self.assertEqual(sum("setsid nohup sh -c 'openswarm run x > /w/run.log" in c for c in calls), 1)
        self.assertEqual(len(slept), 2)

    def test_a_running_command_is_polled_not_started_again(self):
        result, calls, _ = self.run_with("running", [b"3\n"], restart=False)
        self.assertEqual(result.rc, 3)
        self.assertFalse(any("setsid" in c for c in calls))

    def test_a_dead_controller_is_never_restarted_but_a_dead_build_is(self):
        result, calls, _ = self.run_with("dead", [], restart=False)
        self.assertEqual(result.rc, 125)
        self.assertFalse(any("setsid" in c for c in calls))
        result, calls, _ = self.run_with("dead", [b"0\n"], restart=True)
        self.assertEqual(result.rc, 0)
        self.assertTrue(any("setsid" in c for c in calls))

    def test_the_wall_clock_cuts_the_wait_when_the_monotonic_clock_stops(self):
        """A Mac asleep stops `time.monotonic`; a lease's TTL does not. Each poll reads the wall clock too."""
        worker = FakeWorker(handlers=[(r"echo running", Result(0, b"running\n")), (r"^cat \S+\.rc", Result(0, b""))])
        walls = iter([100.0, 100.0, 5000.0])
        launched = []
        result = remote.detached(FakeRemote(worker), "openswarm run x", "/w/run.rc", "/w/run.log", lambda s: None,
                                 3600, restart_if_dead=False, clock=lambda: 0.0, wall_deadline=1000.0,
                                 wall=lambda: next(walls), before_launch=lambda: launched.append(1))
        self.assertEqual(result.rc, 124)
        self.assertIn("lease's cut", result.err.decode())
        self.assertEqual(launched, [], "a running command is polled, never launched again")

    def test_with_a_wall_deadline_every_call_is_bounded_and_retries_stop_at_it(self):
        timeouts = []
        worker = FakeWorker(handlers=[(r"echo running", Result(0, b"running\n")), (r"^cat \S+\.rc", Result(0, b"0\n"))])

        class Timed(FakeRemote):
            def run(self, command, stdin=None, timeout=600, stdin_path=None):
                timeouts.append(timeout)
                return super().run(command, stdin, timeout, stdin_path)
        result = remote.detached(Timed(worker), "openswarm run x", "/w/run.rc", "/w/run.log", lambda s: None, 3600,
                                 restart_if_dead=False, wall_deadline=1100.0, wall=lambda: 1000.0)
        self.assertEqual(result.rc, 0)
        self.assertTrue(timeouts and all(t <= 100.0 for t in timeouts), timeouts)
        dropped = mock.Mock()
        dropped.run.return_value = Result(255, b"", b"Connection reset")
        slept = []
        remote.Retrying(dropped, slept.append, until=50.0, wall=lambda: 60.0).run("cat x")
        self.assertEqual((dropped.run.call_count, slept), (1, []), "no retry past the cut")
        # each attempt's timeout is what is left to the cut (at least 30 s): it shrinks as the retries go
        walls = iter([0.0, 0.0, 400.0, 400.0, 900.0, 900.0, 1000.0, 1000.0])
        dropped.run.reset_mock()
        remote.Retrying(dropped, slept.append, until=1000.0, wall=lambda: next(walls)).run("cat x", timeout=600)
        self.assertEqual([c.kwargs["timeout"] for c in dropped.run.call_args_list], [600.0, 600.0, 100.0, 30.0])

    def test_before_launch_may_refuse_a_new_launch(self):
        worker = FakeWorker(handlers=[(r"echo running", Result(0, b"new\n"))])

        def refuse():
            raise Refusal("lease-short", "no")
        with self.assertRaises(Refusal):
            remote.detached(FakeRemote(worker), "openswarm run x", "/w/run.rc", "/w/run.log", lambda s: None, 3600,
                            restart_if_dead=False, before_launch=refuse)
        self.assertFalse(any("setsid" in c.command for c in worker.calls))

    def test_a_dropped_poll_is_retried_by_the_retrying_remote(self):
        worker = FakeWorker(handlers=[(r"^cat", Result(0, b"0\n"))])
        flaky = iter([Result(255, b"", b"Connection reset")])
        base = FakeRemote(worker)
        real = base.run
        base.run = lambda cmd, **kw: next(flaky, None) or real(cmd, **kw)
        slept = []
        r = remote.Retrying(base, slept.append).run("cat /w/run.rc")
        self.assertEqual((r.rc, slept), (0, [15]))


class BuildKit(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="osw-buildkit-test-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.identity = self.tmp / "id"
        self.identity.write_text("x\n")
        self.identity.chmod(0o600)
        self.known = self.tmp / "known_hosts"
        self.known.write_text(f"{ADDR} {HOSTKEY}\n")
        self.commit = subprocess.run(["git", "-C", str(workflow.REPO), "rev-parse", "HEAD"],
                                     capture_output=True, text=True).stdout.strip()
        self.ref = "HEAD"

    def remote(self, check_ok=True):
        kit = self.tmp / "remote-kit"
        if not kit.exists():
            self.digest = make_fixture_kit(kit)
        work = f"/opt/openswarm-build/{self.commit}"
        check = {"ok": check_ok, "failed": [] if check_ok else ["x86_64"], "arch": "x86_64"}
        worker = FakeWorker(handlers=[
            (r"build_kit\.sh check", Result(0 if check_ok else 1, (json.dumps(check) + "\n").encode())),
            (r"build_kit\.sh build", Result(0)),
            (r"^cat \S+/build\.rc", Result(0, b"0\n")),
            (r"^tail -c \d+ \S+/build\.log", Result(0, (json.dumps({"kit_digest": self.digest}) + "\n").encode())),
        ], files={f"{work}/build-receipt.json": b'{"schema": "openswarm.host.build-kit.v1"}\n'},
            trees={f"{work}/kit": kit})
        return worker, FakeRemote(worker)

    def build(self, transport, **kw):
        return buildkit.build(f"root@{ADDR}", str(self.identity), str(self.known), self.ref,
                              self.tmp / "kits", transport=transport, **kw)

    def test_check_only_never_uploads_source_or_builds(self):
        worker, transport = self.remote()
        result = self.build(transport, check_only=True)
        self.assertFalse(result["built"])
        self.assertFalse(any("source.bundle" in c.command or "build_kit.sh build" in c.command
                             for c in worker.calls))

    def test_wrong_build_host_refuses(self):
        worker, transport = self.remote(check_ok=False)
        with self.assertRaises(Refusal) as caught:
            self.build(transport)
        self.assertEqual(caught.exception.code, "build-host-not-admitted")

    def test_build_verifies_locally_and_reuses_without_a_host(self):
        worker, transport = self.remote()
        first = self.build(transport)
        self.assertFalse(first["reused"])
        self.assertEqual(first["kit_digest"], self.digest)
        self.assertTrue(first["independent_local_verify"])
        built = [c.command for c in worker.calls if "build_kit.sh build" in c.command][0]
        bundle = self.tmp / "kits" / self.commit / "source.bundle"
        self.assertIn(f"build {self.commit} {hashlib.sha256(bundle.read_bytes()).hexdigest()}", built)
        listed = subprocess.run(["git", "bundle", "list-heads", str(bundle)], capture_output=True, text=True)
        self.assertIn(self.commit, listed.stdout)
        second = self.build(transport=None)  # no transport needed: the verified kit is reused
        self.assertTrue(second["reused"])

    def test_a_world_argument_builds_the_same_world_free_kit(self):
        # kits carry no world (src/docs/WORLD_DRIVES.md); --world is accepted for one release
        worker, transport = self.remote()
        result = self.build(transport, world="mapnet")
        self.assertNotIn("world", result)
        built = [c.command for c in worker.calls if "build_kit.sh build" in c.command][0]
        self.assertIn(f"/opt/openswarm-build/{self.commit}/build_kit.sh build {self.commit} ", built)
        self.assertNotIn("mapnet", built)

    def test_build_waits_for_a_fresh_hosts_ssh(self):
        worker, transport = self.remote()
        refused = iter([Result(255, b"", b"Connection refused")] * 2)
        real_run = transport.run
        transport.run = lambda cmd, **kw: next(refused, None) or real_run(cmd, **kw) if cmd == "true" else real_run(cmd, **kw)
        slept = []
        result = self.build(transport, sleep=slept.append)
        self.assertFalse(result["reused"])
        self.assertEqual(slept, [15, 15], "two SSH transport failures (exit 255) are retried, then it builds")

    def test_keep_on_host_downloads_only_the_manifest(self):
        worker, transport = self.remote()
        kit = self.tmp / "remote-kit"
        worker.files[f"/opt/openswarm-build/{self.commit}/kit/kit.json"] = (kit / "kit.json").read_bytes()
        result = self.build(transport, keep_on_host=True)
        self.assertEqual(result["kit_on_host"], f"/opt/openswarm-build/{self.commit}/kit")
        self.assertFalse(result["independent_local_verify"])
        self.assertFalse(any("rsync" in c.command for c in worker.calls), "the kit is not downloaded")
        local = Path(result["kit"])
        self.assertEqual(sorted(p.name for p in local.iterdir()), ["kit.json"])
        self.assertTrue(local.parent.name.endswith(f"-onhost-{ADDR}"), "keyed by its host")
        self.assertIn("--kit-on-host", result["next"])

    def test_bare_commit_without_a_ref_refuses(self):
        worker, transport = self.remote()
        self.ref = self.commit
        with self.assertRaises(Refusal) as caught:
            self.build(transport)
        self.assertEqual(caught.exception.code, "bad-input")

    def test_tampered_download_is_refused(self):
        worker, transport = self.remote()
        artifact = self.tmp / "remote-kit" / "artifacts" / "jailer"
        artifact.chmod(0o644)
        artifact.write_bytes(b"tampered\n")
        with self.assertRaises(Refusal) as caught:
            self.build(transport)
        self.assertEqual(caught.exception.code, "kit-mismatch")
        self.assertFalse((self.tmp / "kits" / self.commit / "build-kit.json").exists())


if __name__ == "__main__":
    unittest.main()


class EffectiveGatewayEndpoint(Harness):
    def test_anthropic_egress_uses_the_resolved_endpoint(self):
        spec = REAL_SPEC.replace('mode = "openai"', 'mode = "anthropic"').replace(
            "https://api.openai.com", "https://api.anthropic.com")
        run = self.make(spec=spec)
        receipt = workflow.egress(run)
        self.assertEqual(receipt["upstream"], "https://api.anthropic.com")
        self.assertEqual(receipt["unauthenticated_status"], 401)
        self.assertIn("https://api.anthropic.com/v1/models", self.worker.calls[-1].command)
        self.assertNotIn("api.openai.com", self.worker.calls[-1].command)
        self.assertNotIn("Authorization", self.worker.calls[-1].command)
        self.assertEqual(self.worker.calls[-1].stdin_bytes, 0)
        self.assertIsNone(self.worker.calls[-1].stdin_path)

    def test_upstream_proxy_with_public_model_list_passes_but_openai_200_is_refused(self):
        from types import SimpleNamespace
        from unittest import mock
        answer = SimpleNamespace(text="200")
        spec = REAL_SPEC.replace('mode = "openai"', 'mode = "upstream"').replace(
            "https://api.openai.com", "https://openrouter.ai/api")
        with mock.patch.object(workflow, "remote_ok", return_value=answer):
            receipt = workflow.egress(self.make(run_id="public-list", spec=spec))
            self.assertEqual(receipt["unauthenticated_status"], 200)
            with self.assertRaises(workflow.Refusal):
                workflow.egress(self.make(run_id="openai-200", spec=REAL_SPEC))

    def test_literal_loopback_http_and_quoted_prefix_are_forwarded_exactly(self):
        import shlex
        for n, upstream in enumerate(("http://127.0.0.1:8000", "http://[::1]:8000/prefix",
                                      "https://provider.example/prefix;literal")):
            with self.subTest(upstream=upstream):
                spec = REAL_SPEC.replace('mode = "openai"', 'mode = "upstream"').replace(
                    "https://api.openai.com", upstream)
                run = self.make(run_id=f"endpoint-{n}", spec=spec)
                receipt = workflow.egress(run)
                self.assertEqual(receipt["upstream"], upstream)
                args = shlex.split(self.worker.calls[-1].command)
                self.assertEqual(args[-2:], ["--", upstream + "/v1/models"])
                self.assertIn("--globoff", args)

    def test_missing_effective_upstream_is_refused_without_remote_access(self):
        run = self.make(spec=REAL_SPEC)
        run.config["spec"]["resolved_plan"]["spec"]["gateway"].pop("upstream")
        self.refuses("invalid-resolved-plan", workflow.egress, run)
        self.assertEqual(self.worker.calls, [])


class ResolvedPreflight(Harness):
    """A real host CLI process with a local resolver stand-in; SSH must never be reached."""

    def resolver(self, plan=None, refusal=None):
        path = self.tmp / "resolver"
        path.write_text(f"#!{sys.executable}\nimport json, sys\n"
                        + "if sys.argv[1] == 'world':\n    sys.stderr.write('the built-in world takes no drive'); sys.exit(1)\n"
                        + (f"sys.stderr.write({refusal!r}); sys.exit(1)\n" if refusal else
                           f"print(json.dumps({plan!r}))\n"))
        path.chmod(0o700)
        return path

    def setup_args(self, resolver):
        kit = self.tmp / "input-kit"
        digest = make_fixture_kit(kit)
        spec = self.tmp / "spec.toml"
        spec.write_text(SPEC)
        return ["--runs-root", str(self.tmp / "runs"), "setup", "resolve-1",
                "--host", f"root@{ADDR}", "--identity", str(self.identity),
                "--known-hosts", str(self.known), "--spec", str(spec), "--kit", str(kit),
                "--kit-digest", digest, "--resolver", str(resolver)]

    def test_cli_resolver_refusal_creates_no_run(self):
        args = self.setup_args(self.resolver(refusal="world.params.unknown is not declared"))
        result = subprocess.run([sys.executable, "-I", str(ENTRY), *args], capture_output=True)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertEqual(json.loads(result.stdout)["refusal"], "invalid-spec")
        self.assertIn(b"world.params.unknown", result.stdout)
        self.assertFalse((self.tmp / "runs").exists())

    def test_cli_kit_capacity_refusal_precedes_key_and_remote_access(self):
        # the example profile permits 1024 VMs: 1023 agents plus the two worlds is one too many
        for field, value, diagnostic in [("count", 1023, "VMs"), ("start_parallel", 9, "start_parallel")]:
            with self.subTest(field=field):
                plan = fixture_resolved_plan(SPEC)
                if field == "count":
                    plan["spec"]["agents"][field] = value
                    plan["required_vms"] = value + 2
                else:
                    plan["spec"]["sandbox"][field] = value
                args = self.setup_args(self.resolver(plan))
                args += ["--provider-key-file", str(self.tmp / "absent-key")]
                result = subprocess.run([sys.executable, "-I", str(ENTRY), *args], capture_output=True)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertEqual(json.loads(result.stdout)["refusal"], "kit-capacity")
                self.assertIn(diagnostic.encode(), result.stdout)
                self.assertFalse((self.tmp / "runs").exists())
                shutil.rmtree(self.tmp / "input-kit")

    def test_projection_preserves_fractional_duration_and_requires_versioned_native_plan(self):
        plan = fixture_resolved_plan(SPEC)
        plan["spec"]["world"]["duration_s"] = 0.125
        path = self.tmp / "spec.toml"
        path.write_text(SPEC)
        actual, receipt = workflow.resolve_spec(path, str(self.resolver(plan)))
        self.assertEqual(workflow.spec_summary(actual["spec"])["duration_s"], 0.125)
        self.assertEqual(receipt["sha256"], hashlib.sha256(Path(receipt["path"]).read_bytes()).hexdigest())
        for key, wrong in [("schema", "openswarm.plan/1"), ("profile", "development")]:
            bad = dict(plan, **{key: wrong})
            self.refuses("invalid-resolved-plan", workflow.resolve_spec, path, str(self.resolver(bad)))
        self.refuses("missing-prerequisite", workflow.resolve_spec, path, str(self.tmp / "absent"))

    def test_cli_missing_effective_upstream_creates_no_run(self):
        plan = fixture_resolved_plan(SPEC)
        plan["spec"]["gateway"]["mode"] = "anthropic"
        plan["spec"]["gateway"].pop("upstream", None)
        args = self.setup_args(self.resolver(plan))
        result = subprocess.run([sys.executable, "-I", str(ENTRY), *args], capture_output=True)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertEqual(json.loads(result.stdout)["refusal"], "invalid-resolved-plan")
        self.assertFalse((self.tmp / "runs").exists())

    def test_a_custom_world_gets_a_drive_from_the_resolver_and_a_built_in_none(self):
        from oswhost import cli
        plan = fixture_resolved_plan(SPEC)
        ns = cli.parser().parse_args(self.setup_args(self.resolver(plan)))
        self.assertIsNone(cli.new_config(ns, self.tmp)["world"], "a built-in world takes no drive")
        # a supplied drive is identified from its own bytes
        doc = b'{"files":{"task.py":"x"},"manifest":{"api":2,"entry":"task:W","name":"www","params":{}},' \
              b'"schema":"openswarm.world-bundle.v1"}'
        drive = bytearray(64 << 10)
        drive[:8] = b"OSWDRV01"
        drive[8:16] = len(doc).to_bytes(8, "little")
        drive += doc + bytes(-len(doc) % 4096)
        supplied = self.tmp / "w.drive"
        supplied.write_bytes(bytes(drive))
        ns.world_drive = str(supplied)
        scratch = self.tmp / "scratch"
        scratch.mkdir()
        world = cli.new_config(ns, scratch)["world"]
        self.assertEqual(world["drive_sha256"], hashlib.sha256(bytes(drive)).hexdigest())
        self.assertEqual(world["bundle_sha256"], hashlib.sha256(doc).hexdigest())
        self.assertEqual(world["entry"], "task:W")
        supplied.write_bytes(b"not a drive")
        (self.tmp / "scratch2").mkdir()
        self.refuses("bad-input", cli.new_config, ns, self.tmp / "scratch2")
        self.assertFalse((self.tmp / "runs").exists())

    def test_the_world_directory_a_spec_names_is_found_as_data(self):
        mapnet = workflow.SRC / "worlds" / "mapnet" / "specs" / "native-smoke-3-mock.toml"
        self.assertEqual(workflow.spec_world_dir(mapnet), workflow.SRC / "worlds" / "mapnet" / "world")
        spec = self.tmp / "market.toml"
        spec.write_text(SPEC)
        self.assertIsNone(workflow.spec_world_dir(spec), "a built-in world has no directory")

    def test_prepare_and_registry_must_name_this_runs_world(self):
        run = self.make()
        run.config["world"] = {"bundle_sha256": "a" * 64, "drive_sha256": "b" * 64, "entry": "task:W"}
        workflow.check_world(run, dict(run.config["world"]), "prepared.json")
        for wrong in ({"drive_sha256": "c" * 64}, {"entry": "task:X"}, {"bundle_sha256": "d" * 64}):
            with self.subTest(wrong=wrong):
                self.refuses("world-mismatch", workflow.check_world, run,
                             dict(run.config["world"], **wrong), "prepared.json")
        self.refuses("world-mismatch", workflow.check_world, run, None, "prepared.json")
        # a swapped local drive is caught before anything is sent
        (run.root / workflow.WORLD_DRIVE).write_bytes(b"swapped")
        self.refuses("world-mismatch", workflow.run_drive, run)

    def test_resume_re_resolves_saved_plan_before_remote_access(self):
        run = self.make()
        plan = run.config["spec"]["resolved_plan"]
        binary = self.resolver(plan)
        run.config["spec"]["resolver"] = {"path": str(binary), "sha256": hashlib.sha256(binary.read_bytes()).hexdigest()}
        run.config["simulated"] = False
        workflow.launch_plan(run)
        # Editing the saved projection cannot turn it into authority, even with an unchanged spec.
        run.config["spec"]["resolved_plan"]["required_vms"] += 1
        self.refuses("config-changed", workflow.launch_plan, run)
        self.assertEqual(self.worker.calls, [])


class ProbeCpuinfo(unittest.TestCase):
    """A 60-CPU host's /proc/cpuinfo is bigger than the planner's 64 KiB text bound (2026-10-15, c-60-intel:
    "missing text: cpuinfo"); the probe forwards only the keys the planner reads."""

    def test_cpuinfo_is_reduced_to_the_planners_keys_and_fits(self):
        import importlib.util
        spec = importlib.util.spec_from_file_location("probe", HOST.parent / "native-fixture" / "probe.py")
        probe = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(probe)
        block = ("processor\t: {n}\nvendor_id\t: GenuineIntel\nmodel name\t: Intel(R) Xeon(R)\nphysical id\t: 0\n"
                 "core id\t: {c}\nflags\t\t: " + " ".join(f"flag{i}" for i in range(180)) + "\nbugs\t\t: spectre\n\n")
        text = "".join(block.format(n=n, c=n // 2) for n in range(60))
        self.assertGreater(len(text), probe.MAX_TEXT, "the real problem: the raw text is over the bound")
        reduced = probe.reduce_cpuinfo(text)
        self.assertLess(len(reduced), 8 * 1024)
        self.assertEqual(reduced.count("processor\t:"), 60)
        self.assertEqual(reduced.count("core id\t:"), 60)
        self.assertNotIn("flags", reduced)
        self.assertEqual(reduced.count("\n\n"), 60, "one blank separator per processor block")
        self.assertEqual(probe.reduce_cpuinfo(""), "")


class RunIds(unittest.TestCase):
    def test_mint_rid_is_a_ulid_unique_within_a_millisecond(self):
        # ADR-0006, #8 A1: two controllers planning runs in the same second get different rids
        ms = 1_792_161_000_000
        ids = {mint_rid(ms) for _ in range(64)}
        self.assertEqual(len(ids), 64)
        for rid in ids:
            self.assertRegex(rid, RID)
            self.assertEqual(rid[:10], mint_rid(ms)[:10], "the time prefix")
        # the ULID reference layout, the same as openswarm_record::rid in the Rust workspace
        self.assertEqual(mint_rid((1 << 48) - 1)[:10], "7ZZZZZZZZZ")
        self.assertRegex(mint_rid(), RID)
        self.assertGreater(mint_rid(ms + 1)[:10], mint_rid(ms)[:10])


class ArchiveContract(unittest.TestCase):
    """The controller's side of the archive contract (ARCHIVE_CONTRACT.md) against tests/archive_stub.py: the test
    double for the service, with a local blob store. No network beyond loopback."""

    @classmethod
    def setUpClass(cls):
        from oswhost import archive as arch_mod
        cls.arch_mod = arch_mod
        cls.tmp = Path(tempfile.mkdtemp(prefix="osw-archive-test-"))
        stub = HOST.parents[1] / "tests" / "archive_stub.py"
        cls.proc = subprocess.Popen([sys.executable, "-I", str(stub), "--state", str(cls.tmp / "stub"),
                                     "--token", "test-controller-token", "--port", "0"],
                                    stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        cls.url = json.loads(cls.proc.stdout.readline())["url"]
        cls.base = cls.url[: -len("/v1")]

    @classmethod
    def tearDownClass(cls):
        cls.proc.kill()
        cls.proc.wait()
        shutil.rmtree(cls.tmp, ignore_errors=True)

    def client(self):
        return self.arch_mod.Archive(self.url, "test-controller-token", backoff_s=0.005)

    def admin(self, path, body=None):
        import urllib.request
        data = None if body is None else json.dumps(body).encode()
        req = urllib.request.Request(self.base + path, data=data, method="POST" if body is not None else "GET",
                                     headers={"content-type": "application/json"})
        with urllib.request.urlopen(req, timeout=10) as r:
            return json.loads(r.read())

    def requests_seen(self):
        return [f"{r['method']} {r['path']}" for r in self.admin("/admin/requests")["requests"]]

    def test_the_policy_comes_from_the_spec_and_the_token_from_the_environment(self):
        Archive = self.arch_mod.Archive
        self.assertEqual(Archive.from_spec({"name": "x"}), ("off", None))
        self.assertEqual(Archive.from_spec({"archive": {"enabled": False, "url": self.url}}), ("off", None))
        with mock.patch.dict(os.environ, {"OSW_TEST_TOKEN": ""}, clear=False):
            with self.assertRaises(Refusal) as e:
                Archive.from_spec({"archive": {"enabled": True, "url": self.url, "token_env": "OSW_TEST_TOKEN"}})
            self.assertIn("OSW_TEST_TOKEN", str(e.exception))
        with mock.patch.dict(os.environ, {"OSW_TEST_TOKEN": " tok "}):
            state, a = Archive.from_spec({"archive": {"enabled": True, "url": self.url + "/", "token_env": "OSW_TEST_TOKEN",
                                                      "gate": False}})
            self.assertEqual((state, a.url, a.gate, a.bodies), ("on", self.url, False, True))
            self.assertNotIn("tok", repr(a))
            state, _ = Archive.from_spec({"archive": {"enabled": True, "url": self.url, "token_env": "OSW_TEST_TOKEN"}},
                                         no_archive=True)
            self.assertEqual(state, "opted-out")
        with self.assertRaises(Refusal):
            Archive.from_spec({"archive": {"enabled": True}})
        self.assertEqual(self.arch_mod.lease_of_host("root@Host-7.Example.NET"), "host-7.example.net")
        self.assertEqual(self.arch_mod.utc(1_792_161_000), "2026-10-16T14:30:00Z")

    def test_the_pull_fallback_fields_are_sent_echoed_and_readdressed(self):
        """ARCHIVE_CONTRACT.md §5.1 `address` and §5.3 `duration_secs`: optional, sent when known, kept by the
        service; a changed address goes out with PATCH."""
        m, a = self.arch_mod, self.client()
        self.assertEqual(m.ssh_address("203.0.113.7", 22), {"host": "203.0.113.7", "port": 22})
        self.assertEqual(m.ssh_address("root@host-7.example.net", None), {"host": "host-7.example.net", "port": 22})
        self.assertEqual(m.ssh_address("local")["host"], socket.gethostname())
        self.assertIsNone(m.ssh_address(None))
        self.assertEqual([m.duration_secs(v) for v in (60, 0.5, "x", None, float("nan"), -1)], [60, 1, None, None,
                                                                                                None, None])
        self.assertEqual(a.register("do", "osw1017090000", address={"host": "203.0.113.7", "port": 22}), 201)
        self.assertEqual(a.register("do", "osw1017090001"), 201, "address is optional")
        self.assertEqual(a.readdress("do", "osw1017090000", {"host": "203.0.113.8", "port": 2222}), 200)
        self.assertEqual(a.readdress("do", "osw-never-registered", {"host": "203.0.113.9", "port": 22}), 404)
        status, _ = a._call("POST", "/hosts", {"target": "do", "lease": "osw1017090002", "address": {"host": "h"}})
        self.assertEqual(status, 400, "a port is required when address is present")
        rid, rid2 = "01M52HXAJ0BRMJXDQH542GA5Z0", "01M52HXAJ0BRMJXDQH542GA5Z1"
        notice = {"rid": rid, "source_name": "r1017-090000", "target": "do", "lease": "osw1017090000",
                  "world": "mapnet", "agents": 4, "spec_digest": "sha256:" + "0" * 64, "duration_secs": 120}
        self.assertEqual(a.planned(notice), 202)
        self.assertEqual(a.planned(dict(notice, rid=rid2, duration_secs=None)), 202, "unknown: sent absent")
        status, reply = a._call("POST", "/runs", dict(notice, state="planned"))
        self.assertEqual((status, reply.get("duration_secs")), (202, 120))
        state = self.admin("/admin/state")
        self.assertEqual(state["hosts"]["do/osw1017090000"]["address"], {"host": "203.0.113.8", "port": 2222})
        self.assertNotIn("address", state["hosts"]["do/osw1017090001"])
        self.assertEqual(state["runs"][rid]["duration_secs"], 120)
        self.assertNotIn("duration_secs", state["runs"][rid2])

    def test_a_host_run_registers_announces_and_the_gate_checks_the_store_when_the_service_is_down(self):
        a = self.client()
        before = len(self.requests_seen())
        # an absent block makes no request at all
        self.assertEqual(self.arch_mod.Archive.from_spec({"name": "no-archive-here"}), ("off", None))
        self.assertEqual(len(self.requests_seen()), before + 1, "only this listing itself")
        # 5.1
        self.assertEqual(a.register("do", "osw1016143000", region="nyc3", size="g-32vcpu-128gb", kit=None,
                                    controller="dev-mac", started_at=self.arch_mod.utc(time.time())), 201)
        self.assertEqual(a.register("do", "osw1016143000"), 200)
        # 5.3 planned, an opted-out run announced with archive false
        rid, rid2 = "01M52HXAJ0BRMJXDQH542GA5Y2", "01M52HXAJ0BRMJXDQH542GA5Y3"
        notice = {"rid": rid, "source_name": "r1016-143000", "target": "do", "lease": "osw1016143000",
                  "world": "mapnet", "agents": 20, "spec_digest": "sha256:" + "0" * 64}
        self.assertEqual(a.planned(notice), 202)
        self.assertEqual(a.planned(notice), 202)
        self.assertEqual(a.planned(dict(notice, rid=rid2), archive=False), 202)
        g = a.has("do", "osw1016143000")
        self.assertEqual((g["ok"], g["missing"], g["secured"]), (False, [rid], []))
        # 5.2 the grant, 5.3 a push done by hand (the host's binary does it for real)
        grant = a.grant("do", "osw1016143000", rid, self.arch_mod.utc(time.time() + 3600))
        self.assertEqual(grant["store"]["key"], f"inbox/do/osw1016143000/{rid}.tar.zst")
        self.assertTrue(grant["notice"]["headers"]["authorization"].startswith("Bearer host."))
        import urllib.request
        body = b"zstd bytes" * 100
        req = urllib.request.Request(grant["url"], data=body, method="PUT", headers=grant["headers"])
        with urllib.request.urlopen(req, timeout=10) as r:
            self.assertEqual(r.status, 201)
            etag = r.headers["ETag"]
        sealed = {"rid": rid, "source_name": "r1016-143000", "target": "do", "lease": "osw1016143000", "state": "sealed",
                  "digest": "sha256:" + hashlib.sha256(body).hexdigest(), "size": len(body),
                  "object_key": grant["store"]["key"], "sealed_at": self.arch_mod.utc(time.time())}
        status, _ = a._call("POST", grant["notice"]["url"], sealed, headers=grant["notice"]["headers"], auth=False)
        self.assertEqual(status, 202)
        status, reply = a._call("POST", grant["notice"]["url"], sealed, headers=grant["notice"]["headers"], auth=False)
        self.assertEqual(status, 409)
        g = a.has("do", "osw1016143000")
        self.assertEqual((g["ok"], g["secured"]), (True, [rid]))
        # the gate function: the project's runs as the state records hold them
        push = {"rid": rid, "object_key": grant["store"]["key"], "size": len(body), "digest": sealed["digest"],
                "etag": etag, "pushed_at": sealed["sealed_at"], "notice": 202}
        runs = [{"id": "r1016-143000", "rid": rid, "target": "do", "lease": "osw1016143000",
                 "archive": {"state": "on", "grant": grant, "push": push}},
                {"id": "r1016-150000", "rid": rid2, "target": "do", "lease": "osw1016143000",
                 "archive": {"state": "opted-out"}},
                {"id": "r1016-160000", "rid": "01M52HXAJ0BRMJXDQH542GA5Y4", "target": "do", "lease": "other",
                 "archive": {"state": "on"}}]
        g = self.arch_mod.gate(a, runs, "do", "osw1016143000", wait_s=0, say=lambda *_: None)
        self.assertEqual((g["ok"], g["expected"], g["source"]), (True, [rid], "service"))
        # the service down: the store answers for the stored object; a missing object refuses
        self.admin("/admin/api", {"up": False})
        try:
            g = self.arch_mod.gate(a, runs, "do", "osw1016143000", wait_s=0, say=lambda *_: None)
            self.assertTrue(g["ok"], g)
            self.assertIn("service unreachable", g["source"])
            self.assertIn("stored", g["checks"][rid])
            (self.tmp / "stub" / "store" / grant["store"]["key"]).unlink()
            g = self.arch_mod.gate(a, runs, "do", "osw1016143000", wait_s=0, say=lambda *_: None)
            self.assertEqual((g["ok"], g["missing"]), (False, [rid]))
            self.assertIn("missing", g["checks"][rid])
            # no push receipt at all: missing, with the reason
            bare = [dict(runs[0], archive={"state": "on", "grant": grant})]
            g = self.arch_mod.gate(a, bare, "do", "osw1016143000", wait_s=0, say=lambda *_: None)
            self.assertEqual((g["ok"], g["checks"][rid]), (False, "no push receipt"))
        finally:
            self.admin("/admin/api", {"up": True})
        # 5.1 retire: 200, then an unknown host 404
        self.assertEqual(a.retire("do", "osw1016143000"), 200)
        self.assertEqual(a.retire("do", "never"), 404)
        # a service that keeps answering not-ok without progress refuses without waiting the whole budget (the
        # service re-checks its store: with the raw copy gone, the run is missing again)
        (self.tmp / "stub" / "store" / "raw" / f"{rid}.tar.zst").unlink()
        slept = []
        g = self.arch_mod.gate(a, runs, "do", "osw1016143000", wait_s=60, poll_s=1, say=lambda *_: None,
                               sleep=slept.append)
        self.assertEqual((g["ok"], g["missing"], slept), (False, [rid], [1]), "one more ask, then no progress")


    # #8 6229154631 and 6229232340: the performance lane's consumer review of A2/A3 at 58e305f. One test per finding.

    def project(self, spec_text: str):
        """A project with `spec_text` as its spec and its own state directory, removed at the test's end."""
        from oswhost.deploy import Project
        d = Path(tempfile.mkdtemp(prefix="osw-gate-test-"))
        self.addCleanup(shutil.rmtree, d, True)
        (d / "proj").mkdir()
        (d / "proj" / "openswarm.toml").write_text(spec_text)
        env = mock.patch.dict(os.environ, {"OPENSWARM_STATE_DIR": str(d / "state")})
        env.start()
        self.addCleanup(env.stop)
        return Project(d / "proj" / "openswarm.toml")

    def test_service_ok_false_is_never_overridden_by_a_local_subset(self):
        rid1, rid2 = "01M52HXAJ0BRMJXDQH542GA5Y2", "01M52HXAJ0BRMJXDQH542GA5Y3"

        class Service:
            def has(self, target, lease):
                return {"ok": False, "secured": [rid1], "missing": [rid2]}

        runs = [{"id": "r1", "rid": rid1, "target": "do", "lease": "l1", "archive": {"state": "on"}}]
        slept = []
        g = self.arch_mod.gate(Service(), runs, "do", "l1", wait_s=60, poll_s=1, say=lambda *_: None,
                               sleep=slept.append)
        self.assertEqual((g["ok"], g["secured"], g["missing"]), (False, [rid1], [rid2]), g)
        self.assertEqual(slept, [1], "one more ask while missing may shrink, then refuse")
        # with no run expected here the service is still asked, and its not-ok still refuses
        g = self.arch_mod.gate(Service(), [], "do", "l1", wait_s=0, say=lambda *_: None)
        self.assertEqual((g["ok"], g["missing"]), (False, [rid2]), g)

    def test_corrupt_local_run_records_never_disappear_from_the_census(self):
        from oswhost.deploy import archive_gate
        project = self.project(f'name = "x"\n[archive]\nenabled = true\nurl = "{self.url}"\n')
        runs_dir = project.state / "runs"
        (runs_dir / "r-good.json").write_text(json.dumps({"id": "r-good", "target": "do", "lease": "l2"}))
        (runs_dir / "r-bad.json").write_text("{ not json")
        (runs_dir / "r-list.json").write_text("[]")
        records, unreadable = project.census()
        self.assertEqual(([r["id"] for r in records], unreadable), (["r-good"], ["r-bad.json", "r-list.json"]))
        before = len(self.requests_seen())
        entry = {}
        ok = archive_gate(project, [self.client()], "do", {"lease": "l2"}, argparse.Namespace(discard_unarchived=True),
                          entry, project.census())
        self.assertFalse(ok, "an unreadable record is not an empty census, even with --discard-unarchived")
        self.assertEqual(entry["archive_gate"]["unreadable"], ["r-bad.json", "r-list.json"])
        self.assertEqual(len(self.requests_seen()), before + 1, "refused before asking anything (only this listing)")

    def test_a_missing_expected_digest_plus_a_failed_get_is_never_accepted_as_stored(self):
        class Store:
            def __init__(self, digest):
                self.digest = digest

            def head_object(self, verify):
                return 200, {"content-length": "1", "etag": '"other"'}

            def get_object_sha256(self, verify, size):
                return self.digest

        grant = {"verify": {"url": "http://127.0.0.1:9/x"}, "expires_at": self.arch_mod.utc(time.time() + 3600)}
        good = "sha256:" + "a" * 64
        at = self.arch_mod.utc(time.time())
        for digest, got in ((None, None), (None, good), ("", None), ("sha256:nothex", "sha256:nothex"), (good, None)):
            run = {"archive": {"grant": grant, "push": {"size": 100, "notice": 202, "digest": digest, "pushed_at": at}}}
            stored, why = self.arch_mod.store_check(Store(got), run)
            self.assertFalse(stored, f"push digest {digest!r}, GET {got!r}: {why}")
        run = {"archive": {"grant": grant, "push": {"size": 100, "notice": 202, "digest": good, "pushed_at": at}}}
        self.assertEqual(self.arch_mod.store_check(Store(good), run)[0], True, "an equal digest still proves it")

    def test_a_failed_notice_with_the_service_down_is_decided_by_the_store(self):
        """RM-0006 E2E-2 criterion 2 (live 2026-10-17, run r1017-044949): the PUT landed, the sealed notice failed
        with HTTP 502 because the service was stopped, and `down` must read the store, not the notice's outcome."""
        import http.server
        import urllib.request

        class BadGateway(http.server.BaseHTTPRequestHandler):
            def answer(self):
                self.send_response(502)
                self.send_header("content-length", "0")
                self.end_headers()
            do_GET = do_POST = do_HEAD = answer

            def log_message(self, *_):
                pass

        proxy = http.server.ThreadingHTTPServer(("127.0.0.1", 0), BadGateway)
        threading.Thread(target=proxy.serve_forever, daemon=True).start()
        self.addCleanup(proxy.server_close)
        self.addCleanup(proxy.shutdown)
        refused = socket.socket()
        refused.bind(("127.0.0.1", 0))
        closed_url = f"http://127.0.0.1:{refused.getsockname()[1]}/v1"
        refused.close()
        a, lease, rid = self.client(), "osw1017044949", "01M54GV5NK7A9P2ZNRJW87VVZE"
        self.assertEqual(a.register("do", lease), 201)
        grant = a.grant("do", lease, rid, self.arch_mod.utc(time.time() + 3600))
        body = b"bundle bytes" * 500
        req = urllib.request.Request(grant["url"], data=body, method="PUT", headers=grant["headers"])
        with urllib.request.urlopen(req, timeout=10) as r:
            etag = r.headers["ETag"]
        digest = "sha256:" + hashlib.sha256(body).hexdigest()
        push = {"schema": "openswarm.archive-push/1", "rid": rid, "object_key": grant["store"]["key"],
                "size": len(body), "digest": digest, "etag": etag, "pushed_at": self.arch_mod.utc(time.time()),
                "notice": f"failed: {self.url}/runs: HTTP 502"}

        def runs(**changes):
            return [{"id": "r1017-044949", "rid": rid, "target": "do", "lease": lease,
                     "archive": {"state": "on", "grant": grant, "push": dict(push, **changes)}}]

        def gate(service_url, records):
            down = self.arch_mod.Archive(service_url, "test-controller-token", backoff_s=0.001)
            return self.arch_mod.gate(down, records, "do", lease, wait_s=0, say=lambda *_: None)

        proxy_url = f"http://127.0.0.1:{proxy.server_address[1]}/v1"
        for service in (proxy_url, closed_url):
            g = gate(service, runs())
            self.assertEqual((g["ok"], g["secured"], g["missing"]), (True, [rid], []), g)
            self.assertIn("service unreachable", g["source"])
            self.assertIn("size and ETag match", g["checks"][rid])
        # the ETag as a store may spell it (unquoted) still matches
        self.assertTrue(gate(proxy_url, runs(etag=etag.strip('"')))["ok"])
        # an ETag that differs (R2's md5 against the stub's) with the same bytes: the GET's sha256 decides
        g = gate(proxy_url, runs(etag='"3b31f01c3d37186a139dd86d161ab488"'))
        self.assertEqual((g["ok"], g["checks"][rid]), (True, "stored: the object's sha256 matches the push"), g)
        # ... and a digest that differs refuses
        g = gate(proxy_url, runs(etag='"3b31f01c3d37186a139dd86d161ab488"', digest="sha256:" + "0" * 64))
        self.assertEqual((g["ok"], g["missing"]), (False, [rid]), g)
        # a size that differs refuses when the bytes do not hash to the push's digest
        g = gate(proxy_url, runs(size=len(body) + 1, digest="sha256:" + "0" * 64))
        self.assertEqual((g["ok"], g["missing"]), (False, [rid]), g)
        # a PUT that never landed (no pushed_at, or too large to push) is missing without asking the store
        for changes in ({"pushed_at": None}, {"notice": "failed: too-large: 6 GiB"}):
            g = gate(proxy_url, runs(**changes))
            self.assertEqual((g["ok"], g["missing"]), (False, [rid]), changes)
            self.assertIn("the PUT never landed", g["checks"][rid])
        # the object gone from the store refuses
        (self.tmp / "stub" / "store" / grant["store"]["key"]).unlink()
        g = gate(proxy_url, runs())
        self.assertEqual((g["ok"], g["checks"][rid]), (False, "the object is missing"), g)

    def drive_run_once(self, name, lease, patches):
        """`deploy.run_once` for a project with `[archive]` on against the stub, everything that would reach a
        plugin or a host mocked: `patches` names what the run does instead. Returns `(refusal, record, project)`."""
        from oswhost import deploy
        project_dir = self.tmp / name
        project_dir.mkdir()
        (project_dir / "openswarm.toml").write_text(
            f'name = "{name}"\n[archive]\nenabled = true\nurl = "{self.url}"\ntoken_env = "OSW_TEST_TOKEN"\n')
        (project_dir / "openswarm.lock").write_text("{}\n")

        class State:
            def __init__(self, project, target):
                self.data = {"lease": lease, "host": "203.0.113.9", "expires_at": time.time() + 3600}

            def ensure(self, need, ttl_s, min_left):
                return {"host": "203.0.113.9", "identity": "id", "known_hosts": "kh"}

            def save(self):
                pass

        plan = {"target": {"kind": "ssh", "name": "ssh"}, "need": {},
                "summary": {"agents": 2, "world": "mapnet", "duration_s": 60}}
        args = argparse.Namespace(spec=str(project_dir / "openswarm.toml"), home=None, ttl=None, on="ssh", rekit=False,
                                  plan=False, id=f"r-{name}"[:24], no_archive=False, faults=None, result=None)
        env = {"OSW_TEST_TOKEN": "test-controller-token", "OPENSWARM_STATE_DIR": str(self.tmp / "state")}
        with contextlib.ExitStack() as stack:
            stack.enter_context(mock.patch.dict(os.environ, env))
            for target, value in {"make_plan": plan, "key_file": None, "world_drive": None}.items():
                stack.enter_context(mock.patch.object(deploy, target, return_value=value))
            stack.enter_context(mock.patch.object(deploy, "TargetState", State))
            stack.enter_context(mock.patch.object(deploy, "print_plan"))
            stack.enter_context(mock.patch.object(deploy, "Keepalive"))
            for target, kwargs in patches.items():
                owner, attr = (deploy, target) if "." not in target else (
                    {"workflow": deploy.workflow, "cli": cli}[target.split(".")[0]], target.split(".")[1])
                stack.enter_context(mock.patch.object(owner, attr, **kwargs))
            refusal = None
            try:
                deploy.run_once(args, {})
            except Refusal as caught:
                refusal = caught
            project = deploy.Project(project_dir / "openswarm.toml")
            record = read_json(project.run_record(args.id))
        return refusal, record, project

    def wait_for_request(self, want, before, timeout_s=10):
        """Until the stub has processed `want` (`METHOD /path`) since request `before`."""
        deadline = time.time() + timeout_s
        while want not in self.requests_seen()[before:] and time.time() < deadline:
            time.sleep(0.05)
        return self.requests_seen()[before:]

    def test_a_refused_start_leaves_no_planned_run(self):
        """#8 A13, live finding (5): a target run refused before its controller starts (here `kit-mismatch` at the
        kit step) registers the host but never sends the planned notice nor asks a grant, so the service holds no
        `planned` run for it; its state record says `announced: false` and the gate does not expect it."""
        lease = "osw-refused-start"
        before = len(self.requests_seen())
        refusal, record, _ = self.drive_run_once("refused", lease, {
            "ensure_kit": {"side_effect": Refusal("kit-mismatch", "pinned elsewhere")}})
        self.assertEqual(refusal.code, "kit-mismatch")
        seen = self.wait_for_request("POST /v1/hosts", before)
        self.assertIn("POST /v1/hosts", seen, "the host itself is registered")
        self.assertNotIn("POST /v1/runs", seen, "no planned notice for a refused start")
        self.assertNotIn("POST /v1/uploads", seen, "no grant for a refused start")
        self.assertNotIn(record["rid"], self.admin("/admin/state")["runs"])
        self.assertEqual((record["state"], record["archive"]["announced"]), ("failed", False))
        self.assertEqual(self.arch_mod.expected_runs([record], "ssh", lease), [])
        self.assertTrue(self.client().has("ssh", lease)["ok"])

    def started_run(self, name, lease, phase, host_push, execute=None, collected=None, extra=None):
        """A run that reaches its controller (announced just before `execute`), then `phase` decides the rest.
        `execute`: the execute receipt the fake run reports (default a failed one)."""
        fake = mock.Mock()
        receipt = execute or {"ok": False}
        fake.receipt.side_effect = lambda step: None if step == "close" else receipt  # not closed yet
        fake.config = {}
        fake.root = self.tmp / f"fake-{name}"
        kit = {"kit_digest": "0" * 64, "kit": "kit", "on_host": "/srv/kit"}
        collected = collected or mock.Mock(return_value={"state": "finished"})
        pushed = mock.Mock(side_effect=host_push)
        refusal, record, project = self.drive_run_once(name, lease, {
            "ensure_kit": {"return_value": kit}, "cli.cmd_setup": {}, "open_host_run": {"return_value": fake},
            "Progress": {}, "workflow.phase": {"side_effect": phase}, "workflow.collect": {"new": collected},
            "host_push": {"new": pushed}, **(extra or {})})
        return refusal, record, project, collected, pushed

    def test_a_stopped_run_is_still_packed_and_pushed(self):
        """#8 A13: `openswarm stop` during the run (its stop file present when the run refuses): the run was
        announced before its controller started, so the collector packs what was recorded and the bundle is pushed
        before the run reports `stopped`."""
        lease = "osw-stopped-run"
        before = len(self.requests_seen())
        holder = {}

        def phase(run, name, before=None):
            if name == "run":
                for step in ("prepare", "register", "egress", "execute"):
                    before(step)
                (holder["project"].state / "runs" / "r-stopped.stop").write_text("")
                raise Refusal("run-failed", "controller exited 143")
            return []

        from oswhost import deploy
        real_project = deploy.Project

        def project_spy(*a, **k):
            holder["project"] = real_project(*a, **k)
            return holder["project"]
        with mock.patch.object(deploy, "Project", side_effect=project_spy):
            refusal, record, _, collected, pushed = self.started_run(
                "stopped", lease, phase, lambda *a: {"push": {"rid": a[5], "notice": 202}})
        self.assertIsNone(refusal, "a stopped run returns 3, it does not raise")
        self.assertEqual(record["state"], "stopped")
        collected.assert_called_once()
        pushed.assert_called_once()
        self.assertEqual(record["archive"]["push"]["notice"], 202)
        self.assertTrue(record["archive"]["announced"])
        self.assertIn("POST /v1/runs", self.wait_for_request("POST /v1/runs", before), "announced before execute")

    def test_a_lease_cut_is_followed_through_export_collector_push_and_close(self):
        """`run_once` after a lease cut: the typed refusal sends it to the export first, then the collector the cut
        skipped, then the push, then close, in that order."""
        order = []

        def phase(run, name, before=None):
            if name == "run":
                for step in ("prepare", "register", "egress", "execute"):
                    before(step)
                raise Refusal("run-failed", f"controller: late; {workflow.LEASE_CUT}", collect_after_export=True)
            order.append(name)
            return []

        def push(*a):
            order.append("push")
            return {"push": {"rid": a[5], "notice": 202}}
        refusal, record, _, collected, pushed = self.started_run(
            "leasecut", "osw-lease-cut", phase, push, extra={"workflow.archives": {"return_value": True}})
        self.assertEqual(refusal.code, "run-failed")
        collected.assert_called_once()
        self.assertEqual(order, ["export", "push", "close"])
        self.assertEqual(record["archive"]["push"]["notice"], 202)

    DEFERRED = {"ok": True, "data": {"collector": {"state": "deferred", "why": workflow.COLLECTOR_DEFERRED}}}

    def test_a_leased_run_that_completes_collects_after_the_export_then_pushes(self):
        """On a leased host `execute` defers the collector; the success path runs it after the export, before the
        push and close."""
        order = []

        def phase(run, name, before=None):
            if name == "run":
                for step in ("prepare", "register", "egress", "execute"):
                    before(step)
            order.append(name)
            return []

        def push(*a):
            order.append("push")
            return {"push": {"rid": a[5], "notice": 202}}
        collected = mock.Mock(side_effect=lambda run: order.append("collect") or {"state": "finished"})
        refusal, record, _, _, _ = self.started_run(
            "leasedok", "osw-leased-ok", phase, push, execute=self.DEFERRED, collected=collected,
            extra={"results": {"return_value": {"actions": 0, "calls": 0}}, "keep_record": {},
                   "agent_episodes": {"return_value": []}})
        self.assertIsNone(refusal)
        self.assertEqual(order, ["run", "export", "collect", "push", "close"])
        self.assertEqual(record["archive"]["collector"]["state"], "finished")

    def test_an_export_failure_after_a_deferred_collector_still_runs_and_records_it(self):
        order = []

        def phase(run, name, before=None):
            if name == "run":
                for step in ("prepare", "register", "egress", "execute"):
                    before(step)
            order.append(name)
            if name == "export":
                raise Refusal("remote-failed", "evidence fetch failed")
            return []
        collected = mock.Mock(side_effect=lambda run: order.append("collect") or {"state": "timed_out"})
        refusal, record, _, _, pushed = self.started_run(
            "exportfail", "osw-export-fail", phase, lambda *a: {"push": {"rid": a[5], "notice": 202}},
            execute=self.DEFERRED, collected=collected)
        self.assertEqual(refusal.code, "remote-failed")
        self.assertEqual(order.count("collect"), 1)
        self.assertLess(order.index("export"), order.index("collect"))
        self.assertEqual(record["archive"]["collector"]["state"], "timed_out")
        pushed.assert_called_once()

    def test_a_rejected_export_after_a_deferred_collector_still_collects_and_pushes(self):
        """A completed leased run whose export is rejected (verify_native.py, survivors, a hash): main had collected
        inside execute; here the deferred collector still runs and the partial push carries the bundle. No close,
        as before."""
        order = []

        def phase(run, name, before=None):
            if name == "run":
                for step in ("prepare", "register", "egress", "execute"):
                    before(step)
            order.append(name)
            if name == "export":
                raise Refusal("evidence-rejected", "verify_native.py exited 1")
            return []
        collected = mock.Mock(side_effect=lambda run: order.append("collect") or {"state": "finished"})

        def push(*a):
            order.append("push")
            return {"push": {"rid": a[5], "notice": 202}}
        refusal, record, _, _, _ = self.started_run("rejected", "osw-rejected", phase, push, execute=self.DEFERRED,
                                                    collected=collected)
        self.assertEqual(refusal.code, "evidence-rejected")
        self.assertEqual(order, ["run", "export", "collect", "push"])
        self.assertEqual(record["archive"]["collector"]["state"], "finished")

    def test_a_rejected_export_without_a_deferred_collector_neither_collects_nor_pushes(self):
        """A host without a lease collected inside execute, as on main: a rejected export there collects and pushes
        nothing more."""
        order = []

        def phase(run, name, before=None):
            if name == "run":
                for step in ("prepare", "register", "egress", "execute"):
                    before(step)
            order.append(name)
            if name == "export":
                raise Refusal("evidence-rejected", "verify_native.py exited 1")
            return []
        collected = mock.Mock(side_effect=lambda run: order.append("collect") or {"state": "finished"})
        pushed = mock.Mock(side_effect=lambda *a: order.append("push") or {"push": {"rid": a[5], "notice": 202}})
        refusal, _, _, _, _ = self.started_run("rejectednolease", "osw-rejected-nl", phase, pushed,
                                               execute={"ok": True, "data": {"collector": {"state": "finished"}}},
                                               collected=collected)
        self.assertEqual(refusal.code, "evidence-rejected")
        self.assertEqual(order, ["run", "export"])

    def test_an_archive_off_cut_spends_no_lease_on_the_collector(self):
        """Main collected a failed run only with archiving on: a cut run with archiving off runs no collector."""
        def phase(run, name, before=None):
            if name == "run":
                for step in ("prepare", "register", "egress", "execute"):
                    before(step)
                raise Refusal("run-failed", f"late; {workflow.LEASE_CUT}", collect_after_export=True)
            return []
        _, record, _, collected, _ = self.started_run(
            "cutoff", "osw-cut-off", phase, lambda *a: {"push": {"rid": a[5], "notice": 202}},
            execute={"ok": False, "error": {"code": "run-failed", "collect_after_export": True}})
        collected.assert_not_called()
        self.assertNotIn("collector", record["archive"])

    def test_a_run_with_no_bundle_names_its_phase(self):
        """#8 A13: announced, then refused before the controller wrote a plan (here the nonroot SSH check): no
        bundle exists, and push.json says `failed: no bundle: <phase>` so the gate names the cause."""
        def phase(run, name, before=None):
            if name == "run":
                for step in ("prepare", "register", "egress", "execute"):
                    before(step)
                raise Refusal("controller-not-isolated", "nonroot SSH checks failed")
            return []
        refusal, record, _, collected, pushed = self.started_run(
            "nobundle", "osw-no-bundle", phase,
            lambda *a: {"push": {"rid": a[5], "notice": "failed: no bundle at /x and no coverage.json saying why"}})
        self.assertEqual(refusal.code, "controller-not-isolated")
        collected.assert_not_called()
        self.assertEqual(record["archive"]["push"]["notice"], "failed: no bundle: controller-not-isolated")
        self.assertIn("no coverage.json", record["archive"]["push"]["detail"])

    def test_a_failure_before_execute_recovers_instead_of_exporting(self):
        """S1b: `run --on` refused in `register` (no execute receipt): the failure path calls `recover`, records its
        unresolved list in the run's state and closes; it never exports. The original refusal still stands."""
        root = self.tmp / "recover-host-run"
        (root / "recovery").mkdir(parents=True)
        (root / "ssh_config").write_text("")
        fake = mock.Mock()
        fake.root = root
        fake.receipt.return_value = None
        unresolved = [{"what": "vmm:77", "why": "firecracker still running"}]
        asked = []

        def phase(run, name, before=None):
            asked.append(name)
            if name == "run":
                raise Refusal("registration-failed", "bootstrap.sh exited 1")
            if name == "recover":
                (root / "recovery/recovery.json").write_text(json.dumps({"unresolved": unresolved}))
                raise Refusal("recovery-incomplete", "1 unresolved")
            return []
        kit = {"kit_digest": "0" * 64, "kit": "kit", "on_host": "/srv/kit"}
        out = io.StringIO()
        with contextlib.redirect_stderr(out), contextlib.redirect_stdout(out):
            refusal, record, _ = self.drive_run_once("recovers", "osw-recovers", {
                "ensure_kit": {"return_value": kit}, "cli.cmd_setup": {}, "open_host_run": {"return_value": fake},
                "Progress": {}, "workflow.phase": {"side_effect": phase}, "push_partial": {}})
        self.assertEqual(refusal.code, "registration-failed")
        self.assertEqual(asked, ["run", "recover", "close"])
        self.assertEqual(record["recovery"]["refusal"], "recovery-incomplete")
        self.assertEqual(record["recovery"]["unresolved"], unresolved)
        self.assertEqual(record["state"], "failed")
        self.assertIn("unresolved vmm:77: firecracker still running", out.getvalue())

    def test_current_spec_edits_never_override_prior_runs_archive_obligations(self):
        from oswhost.deploy import archive_gate, down_archives
        rid = "01M52HXAJ0BRMJXDQH542GA5Y7"
        a = self.client()
        notice = {"rid": rid, "source_name": "r-old", "target": "do", "lease": "l3", "world": "mapnet",
                  "agents": 1, "spec_digest": "sha256:" + "0" * 64}
        self.assertEqual(a.planned(notice), 202)
        record = {"id": "r-old", "rid": rid, "target": "do", "lease": "l3",
                  "archive": {"state": "on", "url": self.url, "gate": True, "token_env": "OSW_TEST_TOKEN"}}
        edits = ['name = "x"\n',
                 f'name = "x"\n[archive]\nenabled = false\nurl = "{self.url}"\n',
                 f'name = "x"\n[archive]\nenabled = true\ngate = false\nurl = "{self.url}"\n']
        for spec in edits:
            project = self.project(spec)
            project.save_run(record)
            with mock.patch.dict(os.environ, {"OSW_TEST_TOKEN": "test-controller-token"}):
                clients = down_archives(project, project.runs())
            self.assertEqual([c.url for c in clients], [self.url], spec)
            entry = {}
            ok = archive_gate(project, clients, "do", {"lease": "l3"}, argparse.Namespace(archive_wait=0), entry,
                              project.census())
            self.assertFalse(ok, f"the run-start policy still gates after the spec became {spec!r}")
            self.assertEqual(entry["archive_gate"]["missing"], [rid])
        # a run that started with its gate off is not gated, whatever the spec says now
        project = self.project('name = "x"\n')
        project.save_run(dict(record, archive=dict(record["archive"], gate=False)))
        self.assertEqual(down_archives(project, project.runs()), [])


class DownArchiveGate(unittest.TestCase):
    """#8 A13 item 8: the plugin `down` request names what OpenSwarm's own archive gate decided (`archive_gate`), so a
    plugin with its own gate does not refuse a `down` OpenSwarm's gate passed or the operator overrode."""

    def down(self, records, discard):
        from oswhost import deploy
        with tempfile.TemporaryDirectory() as d, mock.patch.dict(os.environ, {"OPENSWARM_STATE_DIR": f"{d}/state"}):
            project_dir = Path(d) / "p"
            project_dir.mkdir()
            (project_dir / "openswarm.toml").write_text('name = "p"\n')
            project = deploy.Project(project_dir / "openswarm.toml")
            for r in records:
                project.save_run(r)
            target = {"name": "do", "kind": "plugin"}
            (project.state / "targets" / "do").mkdir(parents=True)
            (project.state / "targets" / "do" / "target.json").write_text(json.dumps(
                {"target": target, "state": "up", "lease": "osw1", "host": "203.0.113.9", "host_key": "k"}))
            calls = []

            def gate(project, clients, name, t, args, entry, census):
                if discard:
                    entry["archive_discarded"] = {"runs": [{"rid": "R"}], "by": "--discard-unarchived"}
                return True
            with mock.patch.object(deploy.TargetState, "call", lambda self, op, **req: calls.append((op, req)) or
                                   {"ok": True, "verified": True}), \
                    mock.patch.object(deploy, "down_archives", return_value=[]), \
                    mock.patch.object(deploy, "archive_gate", side_effect=gate), \
                    mock.patch.object(deploy.targets, "reprobe", return_value={"gone": True, "reason": "gone"}):
                deploy.cmd_down(argparse.Namespace(project=str(project_dir), on=None, discard_unarchived=discard))
            # a lease whose `up` never answered: nothing of it is gated
            pending = deploy.TargetState(project, target)
            pending.data = {"target": target, "state": "pending", "lease": "osw2", "history": []}
            with mock.patch.object(deploy.TargetState, "call", lambda self, op, **req: calls.append((op, req)) or {}):
                pending.release_pending()
        return [req.get("archive_gate") for op, req in calls if op == "down"]

    def test_the_down_request_says_what_the_gate_decided(self):
        archived = [{"id": "r1", "rid": "R", "target": "do", "lease": "osw1", "state": "completed",
                     "archive": {"state": "on", "url": "https://archive.invalid/v1"}}]
        self.assertEqual(self.down([], discard=False), ["not-gated", "not-gated"])
        self.assertEqual(self.down(archived, discard=False), ["passed", "not-gated"])
        self.assertEqual(self.down(archived, discard=True), ["overridden", "not-gated"])


class DownRegistryRetire(unittest.TestCase):
    """RM-0006 finding 12: a `down` whose §5.1 retire did not retire the archive registry's host row says so, with the
    reason, in its output line and its JSON; teardown itself still succeeds. The tag sweep is named only for `do`."""

    PATCH = 'PATCH {url}/hosts/{target}/osw1 {{"state": "gone"}} with the controller token'

    class Client:
        """A stand-in archive client: `retires` answers each retire in turn (a status or an exception to raise),
        `register` answers the register after a 404."""

        def __init__(self, url, *retires, register=201):
            self.url, self.retires, self.register_answer, self.calls = url, list(retires), register, []

        def answer(self, value):
            if isinstance(value, Exception):
                raise value
            return value

        def retire(self, target, lease):
            self.calls.append(("retire", target, lease))
            return self.answer(self.retires.pop(0))

        def register(self, target, lease, **details):
            self.calls.append(("register", target, lease))
            return self.answer(self.register_answer)

    def down(self, clients, target="do", gone=True):
        from oswhost import deploy
        out, said = io.StringIO(), []
        with tempfile.TemporaryDirectory() as d, mock.patch.dict(os.environ, {"OPENSWARM_STATE_DIR": f"{d}/state"}):
            project_dir = Path(d) / "p"
            project_dir.mkdir()
            (project_dir / "openswarm.toml").write_text('name = "p"\n')
            project = deploy.Project(project_dir / "openswarm.toml")
            lease_dir = project.state / "targets" / target
            lease_dir.mkdir(parents=True)
            (lease_dir / "id_ed25519").write_text("not a key")  # the lease's own key, removed once down
            (lease_dir / "target.json").write_text(json.dumps(
                {"target": {"name": target, "kind": "plugin"}, "state": "up", "lease": "osw1", "host": "203.0.113.9",
                 "host_key": "k", "identity": str(lease_dir / "id_ed25519")}))
            with mock.patch.object(deploy.TargetState, "call", return_value={"ok": True, "verified": True}), \
                    mock.patch.object(deploy, "down_archives", return_value=clients), \
                    mock.patch.object(deploy, "archive_gate", return_value=True), \
                    mock.patch.object(deploy, "say", said.append), \
                    mock.patch.object(deploy.targets, "reprobe", return_value={"gone": gone, "reason": "probe"}), \
                    contextlib.redirect_stdout(out):
                code = deploy.cmd_down(argparse.Namespace(project=str(project_dir), on=None, discard_unarchived=False))
            history = json.loads((lease_dir / "target.json").read_text())["history"]
        return code, said, json.loads(out.getvalue().strip().splitlines()[-1]), history[-1]

    def lines(self, said):
        return [line for line in said if "archive registry" in line]

    def test_an_unreachable_archiver_is_said_and_printed_never_passed_over(self):
        from oswhost import archive
        dead = self.Client("https://archive.invalid/v1", archive.Unreachable("https://archive.invalid/v1/hosts: "
                                                                           "connection refused"))
        code, said, result, entry = self.down([dead])
        self.assertEqual((code, result["state"], dead.calls), (0, "down", [("retire", "do", "osw1")]),
                         "teardown still succeeds")
        reason = "archiver unreachable: https://archive.invalid/v1/hosts: connection refused"
        self.assertEqual(result["archive_registry"], [{"url": dead.url, "retired": False, "reason": reason}])
        self.assertEqual(self.lines(said), [
            f"do: archive registry: host row not retired ({reason}); the archiver's tag sweep retires it where the "
            "sweep runs; otherwise retire it by hand: " + self.PATCH.format(url=dead.url, target="do")])
        self.assertEqual(entry["archive_retired"], "failed: https://archive.invalid/v1/hosts: connection refused")

    def test_a_refused_patch_is_not_retired_and_a_200_is(self):
        refused, ok = self.Client("https://a.invalid/v1", 401), self.Client("https://b.invalid/v1", 200)
        code, said, result, _ = self.down([refused, ok])
        self.assertEqual(code, 0)
        self.assertEqual(result["archive_registry"], [
            {"url": refused.url, "retired": False, "reason": "archiver answered HTTP 401"},
            {"url": ok.url, "retired": True}])
        self.assertEqual(self.lines(said), [
            "do: archive registry: host row not retired (archiver answered HTTP 401); the archiver's tag sweep "
            "retires it where the sweep runs; otherwise retire it by hand: "
            + self.PATCH.format(url=refused.url, target="do"),
            "do: archive registry: host row retired"])

    def test_another_target_is_never_promised_the_sweep(self):
        refused = self.Client("https://a.invalid/v1", 400)
        _, said, result, _ = self.down([refused], target="hetzner")
        self.assertEqual(self.lines(said), [
            "hetzner: archive registry: host row not retired (archiver answered HTTP 400); it stays up until retired "
            "by hand: " + self.PATCH.format(url=refused.url, target="hetzner")])
        self.assertNotIn("sweep", self.lines(said)[0])

    def test_a_row_never_registered_is_registered_then_retired_and_says_so(self):
        late = self.Client("https://a.invalid/v1", 404, 200)
        code, said, result, entry = self.down([late])
        self.assertEqual((code, late.calls), (0, [("retire", "do", "osw1"), ("register", "do", "osw1"),
                                                  ("retire", "do", "osw1")]))
        self.assertEqual(result["archive_registry"], [{"url": late.url, "retired": True, "registered_at_down": True}])
        self.assertEqual(self.lines(said), [
            "do: archive registry: host row retired (it was never registered: registered and retired at down)"])
        self.assertEqual(entry["archive_retired"], {"retire": 404, "register": 201, "retire_again": 200})
        # the retry after the register fails: the reason says the row was never registered
        late = self.Client("https://a.invalid/v1", 404, 500)
        _, _, result, _ = self.down([late])
        self.assertEqual(result["archive_registry"], [
            {"url": late.url, "retired": False, "registered_at_down": True,
             "reason": "the row was never registered; registered at down, then the retire failed: archiver answered "
                       "HTTP 500"}])

    def test_a_register_that_raises_is_labelled_by_whether_the_archiver_answered(self):
        from oswhost import archive
        refused = self.Client("https://a.invalid/v1", 404, register=archive.Unreachable("register do/osw1: HTTP 401"))
        _, said, result, entry = self.down([refused])
        reason = ("the row was never registered and registering it at down failed: archiver answered: "
                  "register do/osw1: HTTP 401")
        self.assertEqual(result["archive_registry"], [{"url": refused.url, "retired": False, "reason": reason}])
        self.assertEqual(entry["archive_retired"], {"retire": 404, "register": "failed: register do/osw1: HTTP 401"})
        self.assertIn(f"({reason})", self.lines(said)[0])
        dead = self.Client("https://a.invalid/v1", 404, register=archive.Unreachable("https://a.invalid/v1/hosts: "
                                                                                     "timed out"))
        _, _, result, _ = self.down([dead])
        self.assertEqual(result["archive_registry"][0]["reason"],
                         "the row was never registered and registering it at down failed: archiver unreachable: "
                         "https://a.invalid/v1/hosts: timed out")
        # a 5xx after every retry is an answer, not unreachability
        busy = self.Client("https://a.invalid/v1", archive.Unreachable("https://a.invalid/v1/hosts/do/osw1: HTTP 503"))
        _, _, result, _ = self.down([busy])
        self.assertEqual(result["archive_registry"][0]["reason"],
                         "archiver answered: https://a.invalid/v1/hosts/do/osw1: HTTP 503")

    def test_no_archive_prints_no_registry_field_and_a_suspect_host_says_skipped(self):
        code, said, result, _ = self.down([])
        self.assertEqual(code, 0)
        self.assertNotIn("archive_registry", result)
        self.assertEqual(self.lines(said), [])
        untouched = self.Client("https://a.invalid/v1")
        code, said, result, _ = self.down([untouched], gone=False)
        self.assertEqual((code, result["state"], untouched.calls), (1, "suspect", []))
        self.assertEqual(result["archive_registry"],
                         [{"url": untouched.url, "retired": False, "skipped": "host not confirmed down"}])


class DiscardFlag(unittest.TestCase):
    def test_the_discard_receipt_never_marks_a_run_benchmark_by_glob_iterator_truthiness(self):
        """#8 6229154631: a nonempty generator is truthy, so `any(export.glob(...))` called every run a trial."""
        from oswhost.deploy import scored_trial
        with tempfile.TemporaryDirectory() as d:
            export = Path(d) / "export"
            tree = export / "tree/var/lib/openswarm/r1017-000415"
            (tree / "public").mkdir(parents=True)
            (tree / "live").mkdir()
            (tree / "public" / "plan.json").write_text("{}")
            self.assertFalse(scored_trial(export), "an export with no benchmark.json anywhere is not a trial")
            self.assertFalse(scored_trial(Path(d) / "absent"), "a missing export is not a trial")
            (tree / "public" / "benchmark.json").write_text("{}")
            self.assertTrue(scored_trial(export), "public/benchmark.json on a native run")
            (tree / "public" / "benchmark.json").unlink()
            (tree / "benchmark.json").write_text("{}")
            self.assertTrue(scored_trial(export), "benchmark.json at the record's root on a development run")
            (tree / "benchmark.json").unlink()
            (export / "benchmark.json").write_text("{}")
            self.assertTrue(scored_trial(export), "benchmark.json at the export's root")


class SettledRecords(unittest.TestCase):
    """2026-10-21 native run B (`.runs/native-validate-20261021/`): a `run --on` process killed after `register`
    left its record `running`, so `ps` read `running (process gone)` after `recover`, `close` and `down`. `stop`
    on such a run recovers (or reads back a recovery already done) and settles the record only when the recovery
    says nothing of the run can still run; `down` records every run still in flight on the destroyed lease as
    `gone-with-host`."""

    RUN = "r1021-042743"

    def setUp(self):
        from oswhost import deploy
        self.deploy = deploy
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        env = mock.patch.dict(os.environ, {"OPENSWARM_STATE_DIR": f"{tmp.name}/state"})
        env.start()
        self.addCleanup(env.stop)
        self.dir = Path(tmp.name) / "p"
        self.dir.mkdir()
        (self.dir / "openswarm.toml").write_text('name = "p"\n')
        self.project = deploy.Project(self.dir / "openswarm.toml")
        self.root = self.project.state / "host" / self.RUN
        (self.root / "recovery").mkdir(parents=True)
        (self.root / "config.json").write_text("{}")
        (self.root / "ssh_config").write_text("")
        self.project.save_run({"id": self.RUN, "state": "running", "target": "do", "lease": "osw1", "pid": 1,
                               "pid_identity": "a process that is gone", "started_at": 0})

    def host_run(self, ok=(), receipts=()):
        fake = mock.Mock()
        fake.id = self.RUN
        fake.root = self.root
        # execute never wrote a receipt; `receipts` names the steps that did (failed)
        fake.receipt.side_effect = lambda step: {"ok": False} if step in receipts else None
        fake.ok.side_effect = lambda step: step in ok
        return fake

    def stop(self, fake, phase=None, stopped=None, during_stop=None):
        asked = []

        def record(run, name, before=None):
            asked.append(name)
            return (phase or (lambda name: []))(name)

        def stop_on_host(run, why):
            if during_stop:
                during_stop()
            return stopped or {"clean": True, "controller": "ended"}
        out = io.StringIO()
        stop = mock.Mock(side_effect=stop_on_host)
        with mock.patch.object(self.deploy, "open_host_run", return_value=fake), \
                mock.patch.object(self.deploy.workflow, "phase", side_effect=record), \
                mock.patch.object(self.deploy, "stop_on_host", stop), \
                mock.patch.object(self.deploy, "touch_target"), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            code = self.deploy.cmd_stop(argparse.Namespace(project=str(self.dir), run=self.RUN))
        self.out = out.getvalue()
        return code, asked, stop, read_json(self.project.run_record(self.RUN))

    def ps_state(self) -> str:
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.deploy.cmd_ps(argparse.Namespace(project=str(self.dir), json=True))
        return json.loads(out.getvalue())["runs"][0]["state"]

    def recovered(self, unresolved, verdict="stopped", stop_exit=0, code=None, recorded_exit=True):
        """`recover` writing recovery.json the way workflow.recover does, then refusing like it."""
        def phase(name):
            if name == "recover":
                seen = {"unresolved": unresolved, "ownership": {"verdict": verdict} if verdict else None}
                if verdict == "stopped":
                    seen["service_stop"] = {"exit": stop_exit} if recorded_exit else {}
                (self.root / "recovery/recovery.json").write_text(json.dumps(seen))
                if code:
                    raise Refusal(code, code)
                if unresolved:
                    raise Refusal("recovery-incomplete", f"{len(unresolved)} unresolved")
            return []
        return phase

    def test_stop_on_a_gone_process_before_execute_recovers_closes_and_settles(self):
        self.assertEqual(self.ps_state(), "running (process gone)")
        code, asked, stop, record = self.stop(self.host_run(), self.recovered([]))
        self.assertEqual((code, asked), (0, ["recover", "close"]))
        stop.assert_not_called()
        self.assertEqual(record["state"], "recovered")
        self.assertEqual((record["recovery"]["refusal"], record["recovery"]["unresolved"]), (None, []))
        self.assertEqual(self.ps_state(), "recovered")
        self.assertFalse(self.deploy.progress_path(self.project, self.RUN).exists(), "no progress field written")

    def test_a_recovery_done_out_of_band_is_read_back_not_repeated(self):
        (self.root / "recovery/recovery.json").write_text(json.dumps({"unresolved": []}))
        code, asked, stop, record = self.stop(self.host_run(ok=("recover", "close")))
        self.assertEqual((code, asked), (0, []))
        stop.assert_not_called()
        self.assertEqual(record["state"], "recovered")
        self.assertTrue(record["recovery"]["reused"])

    def test_an_incomplete_recovery_that_stopped_the_units_records_failed(self):
        unresolved = [{"what": "vmm:77", "why": "firecracker still running"}]
        code, asked, stop, record = self.stop(self.host_run(), self.recovered(unresolved))
        self.assertEqual((code, asked), (1, ["recover", "close"]))
        stop.assert_not_called()
        self.assertEqual((record["state"], record["refusal"]), ("failed", "recovery-incomplete"))
        self.assertEqual(record["recovery"]["unresolved"], unresolved)
        self.assertEqual(record["message"], f"recover left 1 unresolved, first vmm:77: firecracker still running; see "
                         f"{self.root / 'recovery/recovery.json'}")

    def assert_not_settled(self, phase, refusal):
        code, asked, stop, record = self.stop(self.host_run(), phase)
        self.assertEqual((code, asked), (1, ["recover"]), "no close: the controller may still run")
        stop.assert_called_once()  # the ordinary stop: the controller's process group, the services, the readback
        self.assertEqual(record["state"], "running", "left in flight for another `stop`")
        self.assertEqual(record["recovery"]["refusal"], refusal)
        self.assertEqual(record["stop"]["controller"], "ended")
        return record

    def test_an_unreadable_ownership_readback_falls_back_to_the_stop_and_stays_in_flight(self):
        unread = [{"what": "step:ownership", "why": "readback unreadable; whether the run's units were stopped is "
                   "unknown"}]
        record = self.assert_not_settled(self.recovered(unread, verdict=None), "recovery-incomplete")
        self.assertIn("first step:ownership: readback unreadable", record["message"])

    def test_a_timed_out_unit_stop_falls_back_to_the_stop(self):
        timed = [{"what": "step:service-stop", "why": "timed out after 360 s on the host"}]
        record = self.assert_not_settled(self.recovered(timed, stop_exit=124), "recovery-incomplete")
        self.assertIn("first step:service-stop: timed out", record["message"])

    def test_a_unit_stop_that_did_not_exit_0_falls_back_to_the_stop(self):
        left = [{"what": "service:edge", "why": "still active"}]
        self.assert_not_settled(self.recovered(left, stop_exit=1), "recovery-incomplete")
        self.assert_not_settled(self.recovered(left, recorded_exit=False), "recovery-incomplete")

    def test_a_failed_recover_step_falls_back_to_the_stop_and_says_no_record(self):
        def phase(name):
            raise TimeoutError("ssh timed out")  # recover_on_host names a non-refusal `step-failed`
        record = self.assert_not_settled(phase, "step-failed")
        self.assertEqual(record["message"], "recover refused step-failed; no recovery record was written")

    def test_not_owned_records_failed_and_touches_nothing_on_the_host(self):
        code, asked, stop, record = self.stop(self.host_run(),
                                              self.recovered([], verdict="not-owned", code="not-owned"))
        self.assertEqual((code, asked), (1, ["recover"]), "no close: the key on the host is not this run's")
        stop.assert_not_called()
        self.assertEqual((record["state"], record["refusal"]), ("failed", "not-owned"))

    def test_a_death_inside_setup_is_out_of_order_and_failed(self):
        def phase(name):
            if name == "recover":
                raise Refusal("out-of-order", "`recover` needs `prepare` to have succeeded first")
            return []
        code, asked, stop, record = self.stop(self.host_run(), phase)
        self.assertEqual((code, asked), (1, ["recover", "close"]))
        stop.assert_not_called()
        self.assertEqual((record["state"], record["refusal"]), ("failed", "out-of-order"))
        self.assertEqual(record["message"], "recover refused out-of-order; no recovery record was written")

    def test_out_of_order_after_a_register_receipt_falls_back_to_the_stop(self):
        def phase(name):
            raise Refusal("out-of-order", "`recover` needs `transfer` to have succeeded first")
        code, asked, stop, record = self.stop(self.host_run(receipts=("register",)), phase)
        self.assertEqual((code, asked), (1, ["recover"]))
        stop.assert_called_once()
        self.assertEqual((record["state"], record["recovery"]["refusal"]), ("running", "out-of-order"))

    def test_a_close_that_fails_after_settling_is_named_on_the_stop_line(self):
        def phase(name):
            if name == "close":
                raise TimeoutError("ssh timed out")
            return self.recovered([])(name)
        code, asked, _, record = self.stop(self.host_run(), phase)
        self.assertEqual((code, asked, record["state"]), (0, ["recover", "close"], "recovered"))
        self.assertIn("close FAILED (TimeoutError: ssh timed out)", self.out)
        self.assertEqual(record["recovery"]["close"], "TimeoutError: ssh timed out")

    def test_a_stop_waiting_on_the_lock_rereads_a_record_settled_meanwhile(self):
        import fcntl
        real = fcntl.flock

        def first_stop_ends(fd, op):
            real(fd, op)
            self.project.save_run(dict(read_json(self.project.run_record(self.RUN)), state="recovered"))
        with mock.patch.object(self.deploy.fcntl, "flock", side_effect=first_stop_ends):
            code, asked, stop, record = self.stop(self.host_run(), self.recovered([]))
        self.assertEqual((code, asked, record["state"]), (0, [], "recovered"))
        stop.assert_not_called()
        self.assertIn("already recovered", self.out)

    def test_a_live_controller_is_stopped_not_recovered(self):
        def phase(name):
            raise Refusal("controller-alive", "the controller is still running")
        code, asked, stop, record = self.stop(self.host_run(), phase)
        self.assertEqual((code, asked), (0, ["recover"]))
        stop.assert_called_once()
        self.assertEqual(record["state"], "stopped")

    def test_a_record_ended_meanwhile_is_never_overwritten(self):
        """A concurrent writer (the first `stop`'s recovery) ended the record while this stop ran: left as it is."""
        def phase(name):
            raise Refusal("controller-alive", "the start lock is held")

        def first_stop_settles():
            self.project.save_run(dict(read_json(self.project.run_record(self.RUN)), state="recovered"))
        code, _, stop, record = self.stop(self.host_run(), phase, during_stop=first_stop_settles)
        stop.assert_called_once()
        self.assertEqual((code, record["state"]), (0, "recovered"))
        self.assertNotIn("stop", record)

    def test_a_second_concurrent_stop_refuses_while_the_first_holds_the_lock(self):
        import fcntl
        with open(self.project.state / "runs" / f"{self.RUN}.stop.lock", "a") as held:
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
            with self.assertRaises(Refusal) as caught:
                self.stop(self.host_run(), self.recovered([]))
        self.assertIn("in progress", str(caught.exception))
        self.assertEqual(read_json(self.project.run_record(self.RUN))["state"], "running")

    def test_down_records_runs_in_flight_on_the_destroyed_lease_as_gone_with_host(self):
        p = self.project
        p.save_run({"id": "r1021-041221", "state": "completed", "target": "do", "lease": "osw1"})
        p.save_run({"id": "r1020-000000", "state": "running", "target": "do", "lease": "osw0"})  # another lease
        p.save_run({"id": "r1019-000000", "state": "setup", "target": "do"})  # recorded before its lease was
        target = {"name": "do", "kind": "plugin"}
        (p.state / "targets" / "do").mkdir(parents=True)
        (p.state / "targets" / "do" / "target.json").write_text(json.dumps(
            {"target": target, "state": "up", "lease": "osw1", "host": "203.0.113.9", "host_key": "k",
             "identity": str(p.state / "targets" / "do" / "id_ed25519")}))
        with mock.patch.object(self.deploy.TargetState, "call", return_value={"ok": True, "verified": True}), \
                mock.patch.object(self.deploy, "down_archives", return_value=[]), \
                mock.patch.object(self.deploy, "stop_on_host") as stop, \
                mock.patch.object(self.deploy.targets, "reprobe", return_value={"gone": True, "reason": "gone"}), \
                contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            code = self.deploy.cmd_down(argparse.Namespace(project=str(self.dir), on=None, discard_unarchived=False))
        self.assertEqual(code, 0)
        stop.assert_not_called()  # the process was gone: nothing live to stop first
        states = {r["id"]: r["state"] for r in p.runs()}
        self.assertEqual(states, {self.RUN: "gone-with-host", "r1021-041221": "completed", "r1020-000000": "running",
                                  "r1019-000000": "gone-with-host"})
        self.assertEqual(read_json(p.run_record(self.RUN))["gone_with_host"], {"down_lease": "osw1", "was": "running"})
        no_lease = read_json(p.run_record("r1019-000000"))
        self.assertNotIn("lease", no_lease)
        self.assertIsNone(no_lease.get("lease"), "the lease stays as recorded")
        self.assertEqual(no_lease["gone_with_host"], {"down_lease": "osw1", "was": "setup"})


    def test_down_leaves_a_record_a_stop_settled_meanwhile(self):
        p = self.project
        (p.state / "targets" / "do").mkdir(parents=True)
        (p.state / "targets" / "do" / "target.json").write_text(json.dumps(
            {"target": {"name": "do", "kind": "plugin"}, "state": "up", "lease": "osw1", "host": "203.0.113.9",
             "host_key": "k", "identity": str(p.state / "targets" / "do" / "id_ed25519")}))

        calls = []

        def gone_and_settled(record):
            # a `stop` settles the run after `down` listed it for gone-with-host (its second look), before it writes
            calls.append(record["id"])
            if len(calls) == 2:
                p.save_run(dict(read_json(p.run_record(record["id"])), state="recovered"))
            return False
        with mock.patch.object(self.deploy.TargetState, "call", return_value={"ok": True, "verified": True}), \
                mock.patch.object(self.deploy, "down_archives", return_value=[]), \
                mock.patch.object(self.deploy, "running", side_effect=gone_and_settled), \
                mock.patch.object(self.deploy.targets, "reprobe", return_value={"gone": True, "reason": "gone"}), \
                contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            code = self.deploy.cmd_down(argparse.Namespace(project=str(self.dir), on=None, discard_unarchived=False))
        self.assertEqual((code, calls), (0, [self.RUN, self.RUN]))
        record = read_json(p.run_record(self.RUN))
        self.assertEqual(record["state"], "recovered")
        self.assertNotIn("gone_with_host", record)


class ProcessIdentity(unittest.TestCase):
    def test_the_identity_of_a_live_process_does_not_depend_on_the_shells_time_zone(self):
        from oswhost import deploy
        seen = set()
        for tz in ("UTC0", "America/Los_Angeles", "Asia/Tokyo"):
            with mock.patch.dict(os.environ, {"TZ": tz}):
                seen.add(deploy.identity_of(os.getpid()))
        self.assertEqual(len(seen), 1, seen)
        record = {"state": "running", "pid": os.getpid(), "pid_identity": seen.pop(),
                  "pid_identity_tz": deploy.IDENTITY_TZ}
        with mock.patch.dict(os.environ, {"TZ": "Asia/Tokyo"}):
            self.assertTrue(deploy.running(record))
            # pid reuse: the same pid with another start time or command is not the run's process
            self.assertFalse(deploy.running(dict(record, pid_identity="Thu Jan  1 00:00:00 1970 other")))
        # a record written before the fixed zone was read in the shell's own
        legacy = dict(record, pid_identity=deploy.identity_of(os.getpid(), tz=None))
        del legacy["pid_identity_tz"]
        self.assertTrue(deploy.running(legacy))
