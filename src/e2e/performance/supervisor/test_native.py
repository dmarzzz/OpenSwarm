"""Adapter/retention contracts. Scripted host coverage is never native acceptance."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from dataclasses import asdict, replace
import json
from pathlib import Path
import sys
import tempfile
import time
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.supervisor import ArchiveIdle, Binding, Budget, CleanupReadback, Refused, Trial
from performance.supervisor import native
from performance.supervisor.local import run_local
from performance.supervisor.native_transport import Limits, TarLimits, preflight_gzip_tar

sys.path.insert(0, str(native.SRC / "host/tests"))
from test_host import Harness
from oswhost import workflow
from oswhost.remote import FakeRemote


class NativeContracts(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="perf-native-contract-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def limits(self, **changes):
        return native.AggregateLimits(
            **dict(
                commands=20,
                stdin_bytes=1000000,
                output_bytes=1000000,
                download_bytes=1000000,
                expanded_bytes=1000000,
                archive_members=1000,
                **changes,
            )
        )

    def trial(self):
        trial = Trial(
            self.root / "campaign", Binding("host", "lease", "trial"), Budget(1, 10, 8, 8, 8, 5)
        )
        self.addCleanup(trial.close)
        return trial

    def test_atomic_whole_phase_reservation_and_torn_write(self):
        budget = native.TransferBudget(self.root, replace(self.limits(), commands=5))

        def attempt(_):
            try:
                budget.reserve(commands=1, output_bytes=10)
                return True
            except Refused:
                return False

        with ThreadPoolExecutor(max_workers=8) as pool:
            accepted = list(pool.map(attempt, range(20)))
        self.assertEqual(sum(accepted), 5)
        rows = [
            json.loads(line) for line in (self.root / "transfers.jsonl").read_bytes().splitlines()
        ]
        self.assertEqual([row["seq"] for row in rows], list(range(5)))
        self.assertEqual(sum(row["output_bytes"] for row in rows), 50)
        self.assertTrue((self.root / "transfers.closed").exists())

    def test_torn_and_fsync_failed_budget_cannot_be_retried(self):
        budget = native.TransferBudget(self.root, self.limits())
        (self.root / "transfers.jsonl").write_bytes(b'{"seq":0')
        with self.assertRaises(ValueError):
            budget.reserve(commands=1)
        self.assertTrue((self.root / "transfers.closed").exists())
        separate = self.root / "fsync"
        separate.mkdir()
        budget = native.TransferBudget(separate, self.limits())
        with mock.patch.object(native.os, "fsync", side_effect=OSError("fixture write failure")):
            with self.assertRaises(OSError):
                budget.reserve(commands=1)
        with self.assertRaisesRegex(Refused, "admission closed"):
            budget.reserve(commands=1)

    def test_exhausted_workload_keeps_separate_retention_reserve(self):
        for lane in ("workload", "retention"):
            (self.root / lane).mkdir()
        workload = native.TransferBudget(self.root / "workload", replace(self.limits(), commands=1))
        retention = native.TransferBudget(
            self.root / "retention", replace(self.limits(), commands=1)
        )
        workload.reserve(commands=1)
        with self.assertRaises(Refused):
            workload.reserve(commands=1)
        retention.reserve(commands=1)
        self.assertFalse((self.root / "retention/transfers.closed").exists())

    def test_missing_budget_prevents_transport_call(self):
        transport = mock.Mock(limits=Limits(stdout_bytes=100, stderr_bytes=100))
        remote = native.BudgetedRemote(
            transport,
            native.TransferBudget(self.root, replace(self.limits(), output_bytes=199)),
            TarLimits(),
        )
        with self.assertRaisesRegex(Refused, "budget exhausted"):
            remote.run("echo no")
        transport.run.assert_not_called()

    def test_unknown_workload_does_not_block_retention_or_get_cleared(self):
        trial = self.trial()
        trial.bind_native(b"{}")
        trial.advance("setup")
        number, _, _ = trial.reserve_local_command("a" * 64)
        trial.fail("UNKNOWN_NATIVE_LAUNCH")
        result = run_local(
            trial,
            [sys.executable, "-IB", "-c", 'print("retained")'],
            cwd=self.root,
            trusted=True,
            retention=True,
        )
        self.assertIsNone(result["failure"])
        self.assertEqual(trial._local_pending, {number})
        self.assertEqual(trial.first_failure, "UNKNOWN_NATIVE_LAUNCH")
        with self.assertRaisesRegex(Refused, "A13"):
            trial.release_fixture_host(
                CleanupReadback(trial.binding, ()), ArchiveIdle(trial.binding, 1)
            )
        self.assertTrue(trial.claim.exists())

    def test_retention_expiry_cannot_reserve_another_command(self):
        trial = self.trial()
        trial.advance("setup")
        trial.fail("ORIGINAL")
        trial._phase_start_ns = time.monotonic_ns() - 6_000_000_000
        with self.assertRaisesRegex(Refused, "retention deadline expired"):
            trial.reserve_local_command("a" * 64, retention=True)
        self.assertEqual(trial.first_failure, "ORIGINAL")

    def test_controller_envelope_does_not_claim_work_phase(self):
        trial = self.trial()
        trial.bind_native(b"{}")
        trial.advance("setup")
        trial.begin_controller_envelope()
        _, deadline, code = trial.reserve_local_command("a" * 64)
        self.assertEqual(deadline, trial._start_ns + int(trial.budget.ttl_s * 1e9))
        self.assertEqual(code, "WORKLOAD_TTL_EXPIRED")
        row = json.loads((trial.directory / "ledger.jsonl").read_text().splitlines()[-2])
        self.assertEqual(row["phase"], "controller")
        self.assertFalse(row["authoritative_phase_cut"])


class ScriptedWorkflow(Harness):
    def plan(self, run):
        limits = native.AggregateLimits(256, 1 << 30, 1 << 30, 1 << 30, 1 << 30, 100000)
        return native.Plan(
            str(run.root),
            run.config_digest(),
            native.sha(self.known),
            native.source_digest(),
            "a" * 64,
            "/usr/bin/ssh",
            native.sha(Path("/usr/bin/ssh")),
            10000,
            1 << 20,
            asdict(Limits()),
            asdict(TarLimits()),
            {"workload": asdict(limits), "retention": asdict(limits)},
        )

    def test_pin_changes_and_boolean_bounds_refuse(self):
        run = self.make(on_host="/opt/fixture-kit")
        plan = self.plan(run)
        plan.verify()
        self.known.write_text("changed host key")
        with self.assertRaisesRegex(Refused, "host key pin"):
            plan.verify()
        with self.assertRaises(Refused):
            replace(plan, heartbeat_ms=True)
        with self.assertRaises(Refused):
            replace(plan, aggregate={"workload": plan.aggregate["workload"]})
        with self.assertRaises(Refused):
            replace(plan, ssh_sha256="missing")

    def test_host_resolver_refuses_before_default_remote_or_preflight(self):
        run = self.make(on_host="/opt/fixture-kit")
        config = dict(run.config)
        config["spec"] = dict(config["spec"], resolver={"host": True})
        config["simulated"] = False
        (run.root / "config.json").write_text(json.dumps(config))
        run = native.Run(run.root)
        plan = self.plan(run)
        path = self.tmp / "setup-request.json"
        path.write_text(json.dumps({"plan": asdict(plan), "operation": "setup"}))
        with (
            mock.patch.object(
                native.Run, "remote", side_effect=AssertionError("default remote")
            ) as remote,
            mock.patch.object(native.workflow, "step") as preflight,
            mock.patch.object(native, "install_owner") as install,
        ):
            with self.assertRaisesRegex(Refused, "pinned local resolver"):
                native.phase_child(path)
            remote.assert_not_called()
            preflight.assert_not_called()
            install.assert_not_called()

    def test_controller_gate_refuses_before_any_command(self):
        run = self.make(on_host="/opt/fixture-kit")
        plan = self.plan(run)
        directory = self.tmp / "native"
        directory.mkdir()
        (directory / "host-owner.json").write_text(
            json.dumps(
                {"worker": "/root/pinned-worker.py", "token": "a" * 64, "ssh_sha256": "b" * 64}
            )
        )
        request = {
            "plan": asdict(plan),
            "operation": "controller",
            "directory": str(directory),
            "deadline_posix_ns": time.clock_gettime_ns(time.CLOCK_MONOTONIC) + 1000000000,
        }
        path = directory / "request.json"
        path.write_text(json.dumps(request))
        with (
            mock.patch.object(native, "remote_factory") as factory,
            mock.patch.object(native, "controller_receipt") as execute,
        ):
            with self.assertRaisesRegex(Refused, "NATIVE_BUDGET_READBACK_AND_PHASE_GATES_PENDING"):
                native.phase_child(path)
            execute.assert_not_called()
            factory.return_value.assert_not_called()

    def test_existing_prepare_and_rejected_export_through_budgeted_remote(self):
        run = self.make()
        workflow.phase(run, "setup")
        original = run.remote_factory
        budget_dir = self.tmp / "bounded"
        budget_dir.mkdir()
        budget = native.TransferBudget(
            budget_dir, native.AggregateLimits(256, 1 << 30, 1 << 30, 1 << 30, 1 << 30, 100000)
        )

        fixture_tar = TarLimits(
            compressed_bytes=1 << 20, expanded_bytes=1 << 20, file_bytes=1 << 20, members=100
        )

        class FixtureTransport:
            limits = Limits(
                stdin_bytes=1 << 20, download_bytes=1 << 20, stdout_bytes=65536, stderr_bytes=65536
            )

            def __init__(self, user):
                self.inner = FakeRemote(self_worker, user)

            def run(self, *args, **kwargs):
                return self.inner.run(*args, **kwargs)

            def fetch(self, remote, local, timeout=3600):
                result = self.inner.fetch(remote, local, timeout=timeout)
                if result.rc == 0:
                    preflight_gzip_tar(local, time.monotonic_ns() + 1000000000, fixture_tar)
                return result

        self_worker = self.worker
        run.remote_factory = lambda _run, user: native.BudgetedRemote(
            FixtureTransport(user), budget, fixture_tar
        )
        workflow.step(run, "prepare")
        self.assertTrue(run.receipt("prepare")["data"]["prepared"]["prepared"])
        # Existing fixture controller is executed by the existing helper, not this adapter.
        run.remote_factory = original
        workflow.phase(run, "run")
        run.remote_factory = lambda _run, user: native.BudgetedRemote(
            FixtureTransport(user), budget, fixture_tar
        )
        self.refuses("evidence-rejected", workflow.step, run, "export")
        manifest = json.loads((run.root / "export/manifest.json").read_text())
        self.assertFalse(run.ok("export"))
        self.assertFalse(manifest["verify_native"]["ran"])
        self.assertTrue((run.root / "export/host-cleanup.json").exists())
        self.assertTrue((budget_dir / "transfers.jsonl").exists())


if __name__ == "__main__":
    unittest.main()
