"""Fixed-allocation analyzer tests with tiny synthetic evidence, not native proof."""

import importlib.util
import json
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location(
    "pilot_analyze", Path(__file__).with_name("metrics_pilot_analyze.py")
)
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


def write(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value))


class Analysis(unittest.TestCase):
    experiment = "instrumentation"

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.base = Path(self.tmp.name).resolve()
        rows = m.module("metrics_campaign").allocation({"experiment": self.experiment})
        write(self.base / "native-spec.toml", {"fixture": True})
        self.spec_sha = m.sha(self.base / "native-spec.toml")
        plan = {
            "allocation": rows,
            "experiment": self.experiment,
            "source": "source",
            "kit_digest": "kit",
            "boot_id": "boot",
            "history_sha256": "history",
            "scripts": {"native-spec.toml": self.spec_sha},
            "source_files": {},
        }
        write(self.base / "pilot-plan.json", plan)
        for row in rows:
            out = self.base / "native-comparison" / row["run"]
            run = self.base / "native-host-runs" / row["run"]
            write(run / "config.json", {"run": row["run"]})
            write(run / "export/manifest.json", {"files": {}})
            write(out / "diagnostic.json", {"fixture": True})
            accepted = {
                "run": row["run"],
                "mode": row["mode"],
                "accepted": True,
                "experiment": self.experiment,
                "metrics_enabled": row["mode"] == "on",
                "host_diagnostics": False,
                "source": "source",
                "kit_digest": "kit",
                "boot_id": "boot",
                "history_sha256": "history",
                "spec_sha256": self.spec_sha,
                "rid": row["run"],
                "plan_sha256": m.sha(self.base / "pilot-plan.json"),
                "config_sha256": m.sha(run / "config.json"),
                "export_manifest_sha256": m.sha(run / "export/manifest.json"),
                "evidence_sha256": {"diagnostic.json": m.sha(out / "diagnostic.json")},
                "work": {"p95_ns": 1000, "throughput_per_s": 100},
                "usage": {},
                "trace_gate": {},
            }
            write(out / "accepted.json", accepted)
            clean = {
                k: []
                for k in (
                    "guest_cgroups",
                    "guest_netns",
                    "jail_dirs",
                    "jail_mounts",
                    "vmm_processes",
                )
            }
            clean.update(ok=True, services_stopped=True)
            write(
                out / "archived.json",
                {
                    "archived": True,
                    "cleanup": clean,
                    "source": "/var/lib/openswarm/" + row["run"],
                    "retained": "/opt/openswarm-metrics-trace/retained/" + row["run"],
                },
            )
        self.first = self.base / "native-comparison" / rows[0]["run"]

    def test_complete_fixed_pilot_never_qualifies_publication(self):
        result = m.analyze(self.base)
        self.assertEqual(len(result["pairs"]), 12)
        self.assertTrue(result["result"]["instrumentation_qualified"])
        self.assertFalse(result["result"]["publication_qualified"])

    def test_missing_arm_cannot_be_replaced_by_partial_analysis(self):
        (self.first / "accepted.json").unlink()
        with self.assertRaises(FileNotFoundError):
            m.analyze(self.base)

    def test_changed_diagnostic_cannot_reuse_acceptance(self):
        write(self.first / "diagnostic.json", {"changed": True})
        with self.assertRaisesRegex(ValueError, "evidence changed"):
            m.analyze(self.base)

    def test_failed_cleanup_cannot_qualify(self):
        path = self.first / "archived.json"
        data = m.read(path)
        data["cleanup"]["vmm_processes"] = [1]
        write(path, data)
        with self.assertRaisesRegex(ValueError, "cleanup missing"):
            m.analyze(self.base)

    def test_changed_frozen_script_refused(self):
        write(self.base / "native-spec.toml", {"changed": True})
        with self.assertRaisesRegex(ValueError, "evidence changed"):
            m.analyze(self.base)

    def test_archive_from_other_run_refused(self):
        path = self.first / "archived.json"
        value = m.read(path)
        value["source"] = "/var/lib/openswarm/other"
        write(path, value)
        with self.assertRaisesRegex(ValueError, "archive run identity"):
            m.analyze(self.base)


class ConfirmationAnalysis(Analysis):
    experiment = "exporter-confirmation"

    def test_complete_fixed_pilot_never_qualifies_publication(self):
        result = m.analyze(self.base)
        self.assertEqual(len(result["pairs"]), 24)
        self.assertTrue(result["result"]["native_qualified"])
        # Native evidence alone does not establish component gates or publication.
        self.assertFalse(result["result"]["publication_qualified"])
        self.assertEqual(result["schema"], "openswarm.metrics-exporter-confirmation.v1")

    def test_latency_regression_fails_original_limit(self):
        for path in self.base.glob("native-comparison/*-on/accepted.json"):
            value = m.read(path)
            value["work"]["p95_ns"] = 1060
            write(path, value)
        self.assertFalse(m.analyze(self.base)["result"]["native_qualified"])

    def test_throughput_regression_fails_original_limit(self):
        for path in self.base.glob("native-comparison/*-on/accepted.json"):
            value = m.read(path)
            value["work"]["throughput_per_s"] = 94
            write(path, value)
        self.assertFalse(m.analyze(self.base)["result"]["native_qualified"])

    def test_wrong_condition_refused(self):
        path = self.first / "accepted.json"
        value = m.read(path)
        value["metrics_enabled"] = True
        write(path, value)
        with self.assertRaisesRegex(ValueError, "confirmation condition mismatch"):
            m.analyze(self.base)


if __name__ == "__main__":
    unittest.main()
