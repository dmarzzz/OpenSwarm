"""Bounded factory evidence fixtures; no host, viewer, model or cloud calls."""
import argparse
import copy
import hashlib
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("factory_analysis_tests", HERE / "analyze.py")
analysis = importlib.util.module_from_spec(spec)
spec.loader.exec_module(analysis)
RUN = "imgab102111a"
BOOT = "12345678-1234-1234-1234-123456789abc"


def interval(offset, elapsed):
    return {"offset_ns": offset, "elapsed_ns": elapsed, "complete": True}


def config():
    def artifact(n):
        return {"sha256": f"{n:064x}", "max_bytes": 100}
    return {"run": RUN, "firecracker": artifact(1), "jailer": artifact(2), "ip": artifact(3),
            "kernel": artifact(4), "recipes": [{"rootfs": artifact(5 if i < 10 else 6),
                "bundle": None if i < 10 else artifact(7)} for i in range(12)]}


def records():
    summary = {"schema": analysis.SCHEMA, "run": RUN, "config": "a" * 64, "incarnation": "b" * 32,
        "process": {"pid": 42, "start_ticks": 100, "boot_id": BOOT}, "identity_available": True,
        "clock": "process_local_instant", "checkpoint_offset_ns": 2000,
        "limits": {"queue": 1, "summaries": 1, "checkpoints": 1, "file_bytes": 16384},
        "queue": {"offered": 1, "queued": 1, "full": 0, "disconnected": 0},
        "writer": {"summaries_received": 1, "summaries_retained": 0, "summaries_failed": 0,
                   "summaries_capped": 0, "checkpoint_attempted": False, "checkpoint_retained_before_this_file": False},
        "record": {"type": "summary", "origin": "helper_entry", "worker_success": True, "returned": True,
                   "overflow": False, "intervals": {"dispatch": interval(100, 10), "worker": interval(110, 1000),
                       "return_to_async": interval(1110, 20), "enclosing": interval(100, 1030)}, "classes": {}}}
    expected = analysis.inventory(config(), RUN)
    for kind in analysis.CLASSES:
        summary["record"]["classes"][kind] = {}
        for mode in analysis.MODES:
            n = expected[kind]["count"] if mode == "Fresh" else 0
            summary["record"]["classes"][kind][mode] = {"attempted": n, "completed": n,
                "bytes": n * 50, "elapsed_ns": n * 10,
                "operations": {op: {"calls": n, "completed": n, "elapsed_ns": n} for op in analysis.OPERATIONS}}
    checkpoint = copy.deepcopy(summary)
    checkpoint["checkpoint_offset_ns"] = 2100
    checkpoint["record"] = {"type": "checkpoint", "producers_closed": False}
    checkpoint["writer"].update(summaries_retained=1, checkpoint_attempted=True)
    final = copy.deepcopy(summary)
    final["schema"] = "openswarm.lifecycle.startup-profile.v1"
    final["checkpoint_offset_ns"] = 3000
    final["record"] = {"type": "final", "producers_closed": True, "delivery_complete": True, "daemon": "returned"}
    preparation = interval(99, 1040)
    return summary, checkpoint, final, preparation, expected


class FactoryRecords(unittest.TestCase):
    def check(self, rows):
        return analysis.factory_profile(*rows)

    def test_complete_profile_reports_disjoint_remainders_and_explicit_zero_classes(self):
        result = self.check(records())
        self.assertEqual(result["artifact_total_ns"], 70)
        self.assertEqual(result["worker_nonartifact_ns"], 930)
        self.assertEqual(result["artifact_nonoperation_ns"], 28)
        self.assertEqual(result["preparation_outside_enclosing_ns"], 10)
        self.assertEqual(result["operation_totals_ns"]["Copy"], 7)

    def test_inventory_deduplicates_rootfs_and_bundle_in_one_map(self):
        value = config()
        result = analysis.inventory(value, RUN)
        self.assertEqual({key: row["count"] for key, row in result.items()},
                         {"Tool": 3, "Kernel": 1, "Rootfs": 2, "Bundle": 1})
        value["recipes"][10]["bundle"] = value["recipes"][0]["rootfs"]
        value["recipes"][11]["bundle"] = value["recipes"][0]["rootfs"]
        self.assertEqual(analysis.inventory(value, RUN)["Bundle"]["count"], 0)

    def test_reused_operations_are_exact_and_do_not_imply_recipe_dedup(self):
        rows = records()
        modes = rows[0]["record"]["classes"]["Rootfs"]
        modes["Fresh"], modes["Reused"] = modes["Reused"], modes["Fresh"]
        for op in set(analysis.OPERATIONS) - {"Verify", "SetMode"}:
            modes["Reused"]["operations"][op] = {"calls": 0, "completed": 0, "elapsed_ns": 0}
        self.assertEqual(self.check(rows)["operation_totals_ns"]["Copy"], 5)

    def test_loss_failed_delivery_binding_and_missing_coverage_refuse(self):
        cases = [
            (lambda r: r[0].update(clock="wall"), "schema_or_clock"),
            (lambda r: r[0].update(config="c" * 64), "process_binding"),
            (lambda r: r[1]["process"].update(pid=43), "process_binding"),
            (lambda r: r[0]["limits"].update(queue=2), "limits"),
            (lambda r: r[0]["queue"].update(full=1), "queue_loss"),
            (lambda r: r[1]["writer"].update(summaries_retained=0), "writer_loss"),
            (lambda r: r[1]["writer"].update(summaries_failed=1), "writer_loss"),
            (lambda r: r[1]["writer"].update(summaries_capped=1), "writer_loss"),
            (lambda r: r[1]["record"].update(producers_closed=True), "checkpoint"),
            (lambda r: r[1].update(checkpoint_offset_ns=1999), "publication_order"),
            (lambda r: r[0]["record"].update(worker_success=False), "incomplete"),
            (lambda r: r[0]["record"].update(returned=False), "incomplete"),
            (lambda r: r[0]["record"].update(overflow=True), "incomplete"),
            (lambda r: r[0]["record"]["intervals"].update(worker=None), "interval_missing"),
            (lambda r: r[0]["record"]["intervals"]["worker"].update(complete=False), "incomplete_interval"),
            (lambda r: r[0]["record"]["intervals"]["worker"].update(offset_ns=111), "interval_sequence"),
            (lambda r: r[3].update(offset_ns=101), "outside_preparation"),
            (lambda r: r[0]["record"]["classes"].pop("Bundle"), "class_coverage"),
            (lambda r: r[0]["record"]["classes"]["Tool"].pop("Reused"), "mode_coverage"),
        ]
        for mutate, code in cases:
            with self.subTest(code=code):
                rows = records()
                mutate(rows)
                with self.assertRaisesRegex(analysis.startup.base.EvidenceError, code):
                    self.check(rows)

    def test_operation_and_inventory_inconsistency_refuse(self):
        cases = [
            (lambda a: a.update(completed=2), "artifact_incomplete"),
            (lambda a: a.update(bytes=301), "inventory_mismatch"),
            (lambda a: a.update(bytes=0), "missing_bytes"),
            (lambda a: a.update(elapsed_ns=1001), "artifacts_outside_worker"),
            (lambda a: a["operations"].pop("Verify"), "operation_coverage"),
            (lambda a: a["operations"]["Copy"].update(completed=2), "operation_incomplete"),
            (lambda a: a["operations"]["Verify"].update(elapsed_ns=31), "operations_outside_artifact"),
            (lambda a: a["operations"]["Verify"].update(calls=True), "invalid_monotonic_duration"),
        ]
        for mutate, code in cases:
            with self.subTest(code=code):
                rows = records()
                mutate(rows[0]["record"]["classes"]["Tool"]["Fresh"])
                with self.assertRaisesRegex(analysis.startup.base.EvidenceError, code):
                    self.check(rows)


class RetainedFactory(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.export = self.root / "export"
        self.export.mkdir()
        self.prefix = f"tree/var/lib/openswarm/{RUN}/evidence/timings/"
        summary, checkpoint, final, preparation, _ = records()
        self.summary_name = self.prefix + f"factory-v1-{'b' * 32}-summary.json"
        self.files = {self.summary_name: summary,
            self.prefix + f"factory-v1-{'b' * 32}-checkpoint.json": checkpoint,
            self.prefix + "startup-v1-final.json": final,
            self.prefix + "startup-v1-preparation.json": {"record": {"type": "preparation",
                "stage": "NativeFactoryLoad", "interval": preparation}},
            f"tree/etc/openswarm/deployments/{RUN}/helper.json": config()}
        self.prior = {"controller": {"sha256": "e" * 64}, "status": "extracted"}
        self.startup_path = self.root / "startup-analysis.json"
        self.startup_path.write_text(json.dumps(self.prior))
        self.args = argparse.Namespace(export=self.export, run_id=RUN, startup_analysis=self.startup_path,
            startup_sha256=self.sha(self.startup_path))
        self.write_export()
        patch = mock.patch.object(analysis, "startup_analysis", return_value=self.prior)
        patch.start()
        self.addCleanup(patch.stop)

    @staticmethod
    def sha(path):
        return hashlib.sha256(path.read_bytes()).hexdigest()

    def write_export(self):
        pins = {}
        for name, value in self.files.items():
            path = self.export / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(json.dumps(value))
            pins[name] = self.sha(path)
        manifest = self.export / "manifest.json"
        manifest.write_text(json.dumps({"schema": "openswarm.host.export.v1", "files": pins}))
        self.args.manifest_sha256 = self.sha(manifest)

    def test_pinned_complete_export_retains_all_read_hashes(self):
        result = analysis.factory_analysis(self.args)
        self.assertEqual(result["status"], "extracted")
        self.assertFalse(result["performance_acceptance"])
        self.assertEqual(len(result["sources"]), len(self.files) + 2)

    def test_changed_bytes_and_extra_or_missing_factory_files_refuse(self):
        path = self.export / self.summary_name
        path.write_text(path.read_text() + " ")
        with self.assertRaisesRegex(analysis.startup.base.EvidenceError, "input_digest_mismatch"):
            analysis.factory_analysis(self.args)
        self.files[self.prefix + "factory-v1-extra.json"] = {}
        self.write_export()
        with self.assertRaisesRegex(analysis.startup.base.EvidenceError, "factory_file_coverage"):
            analysis.factory_analysis(self.args)
        del self.files[self.prefix + "factory-v1-extra.json"]
        del self.files[self.summary_name]
        self.write_export()
        with self.assertRaisesRegex(analysis.startup.base.EvidenceError, "factory_file_coverage"):
            analysis.factory_analysis(self.args)

    def test_stale_startup_success_and_oversized_diagnostic_refuse(self):
        with mock.patch.object(analysis, "startup_analysis", return_value={"status": "changed"}):
            with self.assertRaisesRegex(analysis.startup.base.EvidenceError, "startup_analysis_changed"):
                analysis.factory_analysis(self.args)
        self.files[self.summary_name]["padding"] = "x" * 16384
        self.write_export()
        with self.assertRaisesRegex(analysis.startup.base.EvidenceError, "factory_file_bound"):
            analysis.factory_analysis(self.args)

    def test_change_during_extraction_is_detected(self):
        original = analysis.inventory
        def mutate(*args):
            result = original(*args)
            path = self.export / self.summary_name
            path.write_text(path.read_text() + " ")
            return result
        with mock.patch.object(analysis, "inventory", side_effect=mutate):
            with self.assertRaisesRegex(analysis.startup.base.EvidenceError, "input_changed"):
                analysis.factory_analysis(self.args)


if __name__ == "__main__":
    unittest.main()
