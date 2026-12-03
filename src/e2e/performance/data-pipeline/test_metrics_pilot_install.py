"""Exercise remote-result capture through real local child processes, without SSH."""

import importlib.util
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

spec = importlib.util.spec_from_file_location(
    "pilot_install", Path(__file__).with_name("metrics_pilot_install.py")
)
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


class LocalTransport:
    @staticmethod
    def ssh(owned, command, *, script, timeout):
        result = subprocess.run(
            [sys.executable, "-IB", "-"],
            input=script,
            text=True,
            capture_output=True,
            timeout=timeout,
            check=True,
        )
        return result.stdout

    @staticmethod
    def retain(path, value):
        with path.open("x") as stream:
            json.dump(value, stream)


class Capture(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.stem = Path(self.tmp.name) / "probe"

    def receipt(self):
        return json.loads(self.stem.with_suffix(".remote.receipt.json").read_text())

    def test_nonzero_retains_original_error_and_source(self):
        script = (
            "import sys;print('before failure');print('diagnostic',file=sys.stderr);sys.exit(7)"
        )
        with self.assertRaisesRegex(RuntimeError, "bounded output retained"):
            m.remote_call(LocalTransport, None, script, self.stem, 5)
        self.assertEqual(self.receipt()["code"], 7)
        self.assertEqual(self.stem.with_suffix(".remote.stdout").read_text(), "before failure\n")
        self.assertEqual(self.stem.with_suffix(".remote.stderr").read_text(), "diagnostic\n")
        self.assertEqual(self.stem.with_suffix(".remote.py").read_text(), script)

    def test_output_tail_is_bounded_and_truncation_explicit(self):
        value = m.remote_call(
            LocalTransport, None, "print('x'*300000);print('terminal')", self.stem, 5
        )
        self.assertEqual(len(value), 128 * 1024)
        self.assertTrue(value.endswith("terminal\n"))
        self.assertEqual(self.receipt()["truncated"], [True, False])
        self.assertGreater(self.receipt()["counts"][0], len(value))

    def test_deadline_retains_failed_outcome(self):
        with self.assertRaisesRegex(RuntimeError, "bounded output retained"):
            m.remote_call(LocalTransport, None, "import time;time.sleep(30)", self.stem, 0.1)
        value = self.receipt()
        self.assertTrue(value["timed_out"])
        self.assertTrue(value["joined"])
        self.assertNotEqual(value["code"], 0)


class ViewerPreflight(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.base = Path(self.temp.name)
        self.carried = self.base / "carried"
        shutil.copytree(m.ROOT / "src/viewer", self.carried)
        self.intent = {"source_files": {"src/viewer/tap/osviz.py": m.sha(self.carried / "tap/osviz.py")}}
        (self.base / "pilot-intent.json").write_text(json.dumps(self.intent))

    def test_stages_actual_carried_viewer_and_removes_temporary_code(self):
        m.viewer_preflight(self.base, self.intent, LocalTransport, self.carried)
        receipt = json.loads((self.base / "viewer-preflight.json").read_text())
        self.assertTrue(receipt["passed"] and receipt["temporary_stage_removed"])
        self.assertEqual(receipt["viewer_sha256"], m.sha(self.carried / "tap/osviz.py"))
        self.assertEqual(receipt["intent_sha256"], m.sha(self.base / "pilot-intent.json"))
        self.assertFalse(list(self.base.glob("viewer-preflight-*")))

    def test_stale_manifest_refuses_without_success_receipt(self):
        sys.path.insert(0, str(m.ROOT / "src/host"))
        from oswhost.core import Refusal

        manifest_path = self.carried / "vendor.json"
        manifest = json.loads(manifest_path.read_text())
        manifest["files"]["tap/osviz.py"]["sha256"] = "0" * 64
        manifest_path.write_text(json.dumps(manifest))
        with self.assertRaises(Refusal) as caught:
            m.viewer_preflight(self.base, self.intent, LocalTransport, self.carried)
        self.assertEqual(caught.exception.code, "missing-prerequisite")
        self.assertIn("tap/osviz.py does not match its vendor.json", str(caught.exception))
        self.assertFalse((self.base / "viewer-preflight.json").exists())
        self.assertFalse(list(self.base.glob("viewer-preflight-*")))


if __name__ == "__main__":
    unittest.main()
