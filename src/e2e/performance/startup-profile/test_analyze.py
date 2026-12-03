"""Bounded retained-schema fixtures; these do not establish native performance or isolation."""
from __future__ import annotations

import argparse
import copy
import hashlib
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("profile_analysis", HERE / "analyze.py")
analysis = importlib.util.module_from_spec(spec)
spec.loader.exec_module(analysis)

RUN = "imgab1011a"
CONFIG = "a" * 64
BOOT = "12345678-1234-1234-1234-123456789abc"


def world():
    stages = dict.fromkeys(sorted(analysis.RPC_STAGES), 10)
    stages["cleanup"] = None
    return {
        "schema": "openswarm.world-startup-profile.v1", "startup_complete": True,
        "startup_failed": False, "engine_build_returned": True, "rpc_capture_complete": True,
        "identity_complete": True, "process": {"pid": 41, "incarnation": "1" * 32},
        "bounds": {"rpc_records": 32, "file_bytes": 32768},
        "rpc_counts": {"full": 0, "disconnected": 0, "offered": 2, "queued": 2, "retained": 2},
        "markers_ns": dict(zip(("service_entered", "listeners_bound", "guest_slot_bound", "guest_stream_accepted",
                                "engine_build_start", "engine_build_end", "api_accept_tasks_spawned"),
                               (0, 10, 20, 30, 40, 300, 350))),
        "rpc": [{"call": i, "operation": operation, "outcome": "Validated", "elapsed_ns": 80,
                 "stages_ns": copy.deepcopy(stages)} for i, operation in enumerate(("Hello", "Setup"), 1)],
    }


def interval(offset=0, elapsed=1):
    return {"offset_ns": offset, "elapsed_ns": elapsed, "complete": True}


def helper():
    guests = [{"handle": f"{i:032x}", "role": role} for i, role in enumerate(
        ["world-live"] + ["agent"] * 10 + ["world-replay"], 1)]
    envelope = {
        "schema": "openswarm.lifecycle.startup-profile.v1", "run": RUN, "config": CONFIG,
        "incarnation": "2" * 32, "identity_available": True,
        "process": {"pid": 42, "start_ticks": 100, "boot_id": BOOT},
        "clock": "process_local_instant", "checkpoint_offset_ns": 20000,
        "limits": {"queue": 256, "observations": 4096, "preparations": 8, "checkpoints": 256, "file_bytes": 16384},
        "queue": {kind: {"offered": 12, "queued": 12, "full": 0, "disconnected": 0} for kind in ("Start", "Ready")},
        "writer": {"kind_order": ["Start", "Ready"], "received": [12, 12], "retained": [12, 12],
                   "failed": [0, 0], "capped": [0, 0], "preparations_received": 6, "preparations_retained": 6,
                   "preparations_failed": 0, "preparations_queue_lost": 0, "publication_failures": 0,
                   "checkpoints_attempted": 1, "checkpoints_retained_before_this_file": 1, "checkpoint_limit_reached": False},
    }
    records = []

    def append(row):
        value = copy.deepcopy(envelope)
        value["record"] = row
        records.append(value)

    for i, stage in enumerate(sorted(analysis.PREPARATIONS)):
        append({"type": "preparation", "origin": "helper_entry", "stage": stage, "interval": interval(i * 10, 5)})
    for i, guest in enumerate(guests):
        for kind in ("Start", "Ready"):
            append({"type": "observation", "origin": "handle_registration", "registration_offset_ns": i * 1000,
                    "handle": guest["handle"], "role": analysis.ROLE[guest["role"]], "warm": False, "kind": kind,
                    "outcome": "Running" if kind == "Start" else "ReadyRetained", "cancellation_requested": False,
                    "end_offset_ns": 100 if kind == "Start" else 400,
                    "helper": ({s: interval(i + 1, 2) for i, s in enumerate(sorted(analysis.START_STAGES))}
                               if kind == "Start" else {"ReadyValidation": interval(200, 10), "ReadyRetention": interval(300, 20)}),
                    "cleanup": "NotEntered", "cleanup_retained": None,
                    "provider": {"coverage": "Cold" if kind == "Start" else None, "cleanup": "NotEntered",
                                 "stages": {s: interval(10, 1) for s in sorted(analysis.PROVIDER_STAGES)} if kind == "Start" else {}}})
    append({"type": "checkpoint", "producers_closed": False})
    append({"type": "final", "producers_closed": True, "delivery_complete": True, "daemon": "returned"})
    records[-1]["checkpoint_offset_ns"] = 30000
    return records, guests


def setup(step):
    remote = ({"kit.verify"} if step == "transfer" else {"kit.prepare"} if step == "prepare"
              else analysis.setup_schema.REMOTE_OPERATIONS - {"kit.prepare"})
    operation = {"transfer": "transfer.verify", "prepare": "prepare.native", "register": "register.bootstrap"}[step]
    actions = [{"sequence": 0, "operation": operation, "transport": "ssh", "outcome": "ok",
                "start_offset_ns": 10, "elapsed_ns": 1000}]
    if step != "transfer":
        actions.append({"sequence": 1, "operation": step + ".exists", "transport": "ssh", "outcome": "failed",
                        "start_offset_ns": 1100, "elapsed_ns": 100})
    if step == "register":
        actions.append({"sequence": 2, "operation": "register.verify", "transport": "ssh", "outcome": "ok",
                        "start_offset_ns": 1200, "elapsed_ns": 100})
    return {"schema": analysis.setup_schema.SCHEMA, "source": "controller-diagnostics", "sealed": False,
            "clock": "monotonic", "elapsed_ns": 2000, "client_actions": actions,
            "remote_operations": [{"client_sequence": 2 if step == "register" and op == "kit.verify" else 0,
                                   "operation": op, "outcome": "ok", "elapsed_ns": 100}
                                  for op in sorted(remote)],
            "remote_coverage": "observed", "diagnostic_errors": 0, "dropped_records": 0, "stderr_at_limit": 0}


class WorldProfiles(unittest.TestCase):
    def test_complete_native_rpc_profile_retains_actual_process_identity(self):
        value = world()
        result = analysis.world_profile(value)
        self.assertEqual(result["identity"], value["process"])
        self.assertEqual(result["durations_ns"]["engine_build_start_to_engine_build_end"], 260)
        self.assertEqual([r["operation"] for r in result["rpc"]], ["Hello", "Setup"])

    def test_loss_missing_stage_duplicate_call_and_invalid_intervals_are_rejected(self):
        cases = [
            (lambda v: v["rpc_counts"].update(full=1), "world_rpc_loss"),
            (lambda v: v["rpc"][0]["stages_ns"].update(begin=None), "startup_rpc_stage_missing"),
            (lambda v: v["rpc"][1].update(call=1), "startup_rpc_call_order"),
            (lambda v: v["rpc"][0].update(elapsed_ns=1), "startup_rpc_duration_mismatch"),
            (lambda v: v["markers_ns"].update(engine_build_end=41), "startup_rpc_outside_build"),
            (lambda v: v["process"].update(incarnation=""), "world_incarnation"),
            (lambda v: v["markers_ns"].update(service_entered=False), "invalid_monotonic_duration"),
        ]
        for mutate, code in cases:
            with self.subTest(code=code):
                value = world()
                mutate(value)
                with self.assertRaisesRegex(analysis.base.EvidenceError, "^" + code + "$"):
                    analysis.world_profile(value)


class HelperProfiles(unittest.TestCase):
    def check(self, records, guests, **overrides):
        return analysis.helper_profile(records, guests, **{"run_id": RUN, "config_digest": CONFIG, "boot_id": BOOT, **overrides})

    def test_complete_cohort_uses_same_helper_clock_and_includes_provider_stages(self):
        records, guests = helper()
        result = self.check(records, guests)
        self.assertEqual(result["agent_registration_to_last_retained_ready_ns"], 9320)
        self.assertEqual(result["live_world_registration_to_last_agent_ready_ns"], 10320)
        self.assertEqual(result["median_ready_retention_ns"], 20)
        self.assertEqual(set(result["guests"][0]["provider_stages_ns"]), analysis.PROVIDER_STAGES)

    def test_loss_incomplete_boundaries_wrong_roles_and_stale_bindings_are_rejected(self):
        cases = [
            (lambda r: r[-1]["queue"]["Ready"].update(full=1), "helper_queue_loss"),
            (lambda r: r[-1]["writer"].update(preparations_retained=5), "helper_preparation_loss"),
            (lambda r: r[-1]["writer"].update(checkpoint_limit_reached=True), "helper_checkpoint_loss"),
            (lambda r: r[-1]["record"].update(producers_closed=False), "helper_delivery_incomplete"),
            (lambda r: r[6]["record"].update(role="agent"), "helper_guest_binding"),
            (lambda r: r[6]["record"]["helper"]["Ownership"].update(complete=False), "incomplete_interval"),
            (lambda r: r[7]["record"]["helper"]["ReadyRetention"].update(elapsed_ns=101), "interval_outside_record"),
            (lambda r: r[6]["record"]["provider"]["stages"].pop("Assets"), "provider_stage_coverage"),
            (lambda r: r.append(copy.deepcopy(r[6])), "helper_handle_or_duplicate"),
            (lambda r: r.pop(), "helper_final_missing"),
        ]
        for mutate, code in cases:
            with self.subTest(code=code):
                records, guests = helper()
                mutate(records)
                with self.assertRaisesRegex(analysis.base.EvidenceError, "^" + code + "$"):
                    self.check(records, guests)
        for overrides, code in (({"run_id": "other"}, "helper_run_or_config_mismatch"),
                                ({"config_digest": "b" * 64}, "helper_run_or_config_mismatch"),
                                ({"boot_id": "87654321-1234-1234-1234-123456789abc"}, "helper_process_binding")):
            with self.subTest(overrides=overrides):
                records, guests = helper()
                with self.assertRaisesRegex(analysis.base.EvidenceError, "^" + code + "$"):
                    self.check(records, guests, **overrides)


class PinnedExport(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.export = self.root / "export"
        self.export.mkdir()
        self.receipts = self.root / "receipts"
        self.receipts.mkdir()
        self.files = {}
        self.profiles = {step: setup(step) for step in ("transfer", "prepare", "register")}
        self.aggregate = {"schema": analysis.setup_schema.SCHEMA, "source": "controller-receipts", "sealed": False,
                          "phases": {step: {"coverage": "observed", "ok": True, "profile": profile}
                                     for step, profile in self.profiles.items()}}
        self.write("setup-profile.json", self.aggregate)
        for i, (step, profile) in enumerate(self.profiles.items(), 5):
            (self.receipts / f"{i:02d}-{step}.json").write_text(json.dumps(
                {"run_id": RUN, "step": step, "ok": True, "setup_profile": profile}))
        prefix = f"tree/var/lib/openswarm/{RUN}/"
        self.write(prefix + "world/startup-profile.json", world())
        records, guests = helper()
        for i, record in enumerate(records):
            self.write(prefix + f"evidence/timings/startup-v1-{'2' * 32}-{i:04d}.json", record)
        self.write(prefix + "evidence/receipts/event-0001.json", {"run": RUN, "config": CONFIG})
        manifest = {"schema": "openswarm.host.export.v1", "run_id": RUN, "execution": {"ok": True},
                    "host_cleanup_ok": True, "host_cleanup_exit": 0, "service_stop_exit": 0, "missing_paths": [],
                    "files": self.files}
        manifest_path = self.export / "manifest.json"
        manifest_path.write_text(json.dumps(manifest))
        pin = hashlib.sha256(manifest_path.read_bytes()).hexdigest()
        self.prior = self.root / "analysis.json"
        self.prior.write_text(json.dumps({"schema": "openswarm.image-verification-ab.trial.v1", "status": "extracted",
                                         "run_id": RUN, "manifest_sha256": pin, "validation": {}, "guests": guests, "startup": {}}))
        self.args = argparse.Namespace(export=self.export, manifest_sha256=pin, analysis=self.prior,
                                       host_receipts=self.receipts, run_id=RUN, boot_id=BOOT)

    def write(self, name, value):
        path = self.export / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(value))
        self.files[name] = hashlib.sha256(path.read_bytes()).hexdigest()

    def test_complete_pinned_export_and_expected_failed_existence_probes(self):
        result = analysis.analyze(self.args)
        self.assertEqual(result["status"], "extracted")
        self.assertEqual(result["world"]["process"]["pid"], 41)
        self.assertEqual(set(result["setup"]), {"transfer", "prepare", "register"})
        self.assertIn(str(self.prior.resolve()), result["sources"])

    def test_tampered_manifest_member_is_refused(self):
        path = self.export / f"tree/var/lib/openswarm/{RUN}/world/startup-profile.json"
        path.write_text(json.dumps(world()) + " ")
        with self.assertRaisesRegex(analysis.base.EvidenceError, "^input_digest_mismatch$"):
            analysis.analyze(self.args)

    def test_setup_truncation_missing_clock_failed_command_and_unbound_receipt_are_refused(self):
        cases = [
            (lambda v: v["setup_profile"].update(stderr_at_limit=1), "setup_profile_loss"),
            (lambda v: v["setup_profile"].update(remote_coverage="absent"), "setup_profile_loss"),
            (lambda v: v["setup_profile"]["client_actions"][0].update(outcome="failed"), "setup_operation_failed"),
            (lambda v: v["setup_profile"]["client_actions"][0].update(start_offset_ns=None), "invalid_monotonic_duration"),
            (lambda v: v.update(run_id="other"), "setup_failed_or_mismatch"),
        ]
        for mutate, code in cases:
            with self.subTest(code=code):
                receipt = {"run_id": RUN, "step": "transfer", "ok": True, "setup_profile": setup("transfer")}
                mutate(receipt)
                aggregate = copy.deepcopy(self.aggregate)
                aggregate["phases"]["transfer"]["profile"] = receipt["setup_profile"]

                class Reader:
                    def read(inner, name, **kwargs):
                        if str(name) == "setup-profile.json":
                            return aggregate
                        if Path(name).name == "05-transfer.json":
                            return receipt
                        return json.loads(Path(name).read_text())

                with self.assertRaisesRegex(analysis.base.EvidenceError, "^" + code + "$"):
                    analysis.setup_profiles(Reader(), self.receipts, RUN)

    def test_external_setup_receipt_must_equal_pinned_export_copy(self):
        receipt = self.receipts / "05-transfer.json"
        value = json.loads(receipt.read_text())
        value["setup_profile"]["elapsed_ns"] += 1
        receipt.write_text(json.dumps(value))
        with self.assertRaisesRegex(analysis.base.EvidenceError, "^setup_export_mismatch$"):
            analysis.analyze(self.args)


if __name__ == "__main__":
    unittest.main()
