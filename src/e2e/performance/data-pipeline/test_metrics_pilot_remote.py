"""Owned operator admission and best-effort shutdown, with no root/cloud calls."""

import hashlib
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location(
    "remote", Path(__file__).with_name("metrics_pilot_remote.py")
)
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


class Controls(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name).resolve()

    def test_expired_or_drifted_source_refuses_admission_but_allows_cleanup(self):
        source = self.root / "script.py"
        source.write_text("original")
        path = self.root / "campaign.json"
        config = {
            "boot_id": "owned-boot",
            "expires_at": 1,
            "files": {str(source): hashlib.sha256(source.read_bytes()).hexdigest()},
            "allocation": [{"run": "metricstrace-p1-on", "mode": "on"}],
        }
        path.write_text(json.dumps(config))
        digest = m.digest(path)
        with (
            mock.patch.object(m, "ROOT", self.root),
            mock.patch.object(m.os, "geteuid", return_value=0),
            mock.patch.object(m.sys, "platform", "linux"),
            mock.patch.object(m, "host_boot_id", return_value="owned-boot"),
        ):
            with self.assertRaisesRegex(
                RuntimeError, "^lease expired or installed source changed$"
            ):
                m.context(path, digest, "metricstrace-p1-on", "arm")
            source.write_text("changed")
            for action in ("finish", "readback", "census"):
                value, _, _ = m.context(path, digest, "metricstrace-p1-on", action)
                self.assertEqual(value["observed_source_drift"], [str(source)])
            with self.assertRaisesRegex(RuntimeError, "^campaign identity$"):
                m.context(path, "0" * 64, "metricstrace-p1-on", "finish")

    def test_failed_observer_and_sender_do_not_bypass_owned_stops(self):
        out = self.root / "arm"
        out.mkdir()
        (out / "observer").mkdir()
        (out / "observer/receipt.json").write_text('{"ok":false}')
        calls = []
        fake = {"ActiveState": "inactive", "MainPID": "0", "Result": "success"}
        with (
            mock.patch.object(
                m, "sender_processes", return_value=[{"pid": 123, "start_ticks": 456}]
            ),
            mock.patch.object(m, "command", side_effect=lambda args, **kwargs: calls.append(args)),
            mock.patch.object(m, "status", return_value=fake),
        ):
            result = m.finish(
                {"observed_source_drift": []}, {"run": "metricstrace-p1-on", "mode": "on"}, out
            )
        self.assertFalse(result["finished"])
        self.assertIn("observer_stop_failed", result["errors"])
        self.assertIn("sender_active_after_stop", result["errors"])
        expected = m.SERVICES + ["osw-observer-metricstrace-p1-on", "osw-trace-metricstrace-p1-on"]
        self.assertEqual({args[-1] for args in calls}, set(expected))
        self.assertEqual(len(calls), len(expected))
        # A retry preserves the first failed outcome, rather than hiding it.
        self.assertEqual(m.finish({}, {}, out), result)

    def test_one_stop_failure_does_not_skip_later_stops(self):
        out = self.root / "arm"
        out.mkdir()
        (out / "observer").mkdir()
        (out / "observer/receipt.json").write_text('{"ok":true}')
        calls = []

        def call(args, **kwargs):
            calls.append(args[-1])
            if args[-1] == "prometheus":
                raise RuntimeError("owned test failure")

        with (
            mock.patch.object(m, "sender_processes", return_value=[]),
            mock.patch.object(m, "command", side_effect=call),
            mock.patch.object(
                m,
                "status",
                return_value={"ActiveState": "inactive", "MainPID": "0", "Result": "success"},
            ),
        ):
            result = m.finish(
                {"observed_source_drift": []}, {"run": "metricstrace-p1-off", "mode": "off"}, out
            )
        self.assertFalse(result["finished"])
        self.assertEqual(result["errors"], ["unit_stop_failed:prometheus"])
        self.assertEqual(set(calls), set(m.SERVICES + ["osw-observer-metricstrace-p1-off"]))

    def test_failed_finish_keeps_available_evidence_and_names_missing_files(self):
        out = self.root / "arm"
        (out / "observer").mkdir(parents=True)
        (out / "finished.json").write_text('{"finished":false}')
        (out / "observer/receipt.json").write_text('{"ok":false}')
        result = m.readback({}, {"mode": "on"}, out)
        self.assertFalse(result["complete"])
        self.assertEqual(set(result["files"]), {"finished.json", "observer/receipt.json"})
        self.assertIn("sender/trace.json", result["errors"])
        self.assertIn("render/trace.json", result["errors"])
        self.assertEqual(result["sha256"]["finished.json"], m.digest(out / "finished.json"))

    def test_readback_does_not_follow_symlinks(self):
        out = self.root / "arm"
        out.mkdir()
        (out / "finished.json").write_text('{"finished":false}')
        target = self.root / "outside"
        target.write_text("must not return this")
        (out / "armed.json").symlink_to(target)
        result = m.readback({}, {"mode": "off"}, out)
        self.assertIn("armed.json", result["errors"])
        self.assertNotIn("armed.json", result["files"])

    def test_inventory_hides_only_publisher_temporary_file_and_keeps_type_checks(self):
        evidence = self.root / 'controller/evidence'
        evidence.mkdir(parents=True)
        names = ['controller-run.rc', 'controller-run.rc.tmp', 'keep.tmp']
        for name in names:
            (evidence / name).write_text('synthetic\n')
        (self.root / 'secrets').mkdir()
        (self.root / 'secrets/key').write_text('synthetic excluded\n')
        rules = ['H /controller/evidence/controller-run.rc.tmp', '+ /controller/',
                 '+ /controller/evidence/', '+ /controller/evidence/**', '- *']
        rows = m.mirror_inventory(self.root, rules)
        self.assertEqual([r['path'] for r in rows],
                         ['controller/evidence/controller-run.rc', 'controller/evidence/keep.tmp'])
        self.assertEqual(len(m.mirror_inventory(self.root, rules[1:])), 3)
        for hide in ('H /controller/evidence/*.tmp', 'H /controller/evidence/controller-run.rc',
                     '- /controller/evidence/controller-run.rc.tmp', 'H /secrets/**'):
            with self.subTest(hide=hide), self.assertRaisesRegex(RuntimeError, '^viewer filter form$'):
                m.mirror_inventory(self.root, [hide, *rules[1:]])
        (evidence / 'keep.tmp').unlink()
        (evidence / 'keep.tmp').symlink_to(self.root / 'secrets/key')
        with self.assertRaisesRegex(RuntimeError, '^mirror input type or bound$'):
            m.mirror_inventory(self.root, rules)


if __name__ == "__main__":
    unittest.main()
