"""Offline sender contract checks with tiny local copies, never SSH."""
import importlib.util
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import zlib

HERE = Path(__file__).resolve().parent


def module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    result = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(result)
    return result


r = module("rsync_profile_tested", HERE / "rsync_profile.py")
p = module("observer_helpers_tested", HERE / "observer_profile.py")


class SenderTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()

    def viewer(self):
        value = os.environ.get("OPENSWARM_VIEWER_SOURCE")
        if not value:
            self.skipTest("explicit viewer source required")
        path = Path(value)
        expected = os.environ.get("OPENSWARM_VIEWER_SHA256", "bbe70b7d7fbb73c2a0e70f041dd2110bf7ca778eb42aa301b27727745b75fabc")
        self.assertEqual(r.sha(path), expected)
        return path

    def test_only_exclusive_owned_namespace_is_accepted(self):
        self.assertEqual(str(r.owned_root(r.PREFIX + "reader-21")), r.PREFIX + "reader-21")
        for value in ("/var/lib/openswarm/live", r.PREFIX + "../escape", r.PREFIX + "a/b", r.PREFIX + "a;sh"):
            with self.subTest(value=value), self.assertRaises(RuntimeError):
                r.owned_root(value)

    def test_filter_extracts_data_without_import(self):
        path = self.root / "viewer.py"
        path.write_text('raise RuntimeError("never import")\nclass Remote:\n NATIVE_FILTER=["+ /x/**", "- *"]\n')
        self.assertEqual(r.native_filters(path), ["+ /x/**", "- *"])
        path.write_text('class Remote:\n NATIVE_FILTER=["+ /x/***", "- *"]\n')
        with self.assertRaises(RuntimeError):
            r.native_filters(path)

    def test_native_filter_excludes_unrelated_files(self):
        rules = r.native_filters(self.viewer())
        names = ("deployment.json", "witness/events.jsonl", "gateway/bodies.jsonl",
                 "evidence/receipts/event-0.json", "helper/event-0.json", "public/calls.jsonl",
                 "secrets/key", "drives/rootfs.ext4", "kit/artifacts/openswarm")
        files = [{"path": name, "bytes": 1, "sha256": "a" * 64} for name in names]
        self.assertEqual([x["path"] for x in r.projected(files, rules)], list(names[:4]))

    def test_projection_hides_only_exact_temporary_name_and_rejects_broader_rules(self):
        names = ['controller/evidence/controller-run.rc.tmp', 'controller/evidence/controller-run.rc',
                 'controller/evidence/keep.tmp', 'controller/evidence/sub/controller-run.rc.tmp', 'secrets/key']
        files = [{'path': name} for name in names]
        rules = [r.CONTROLLER_TEMP_HIDE, '+ /controller/', '+ /controller/evidence/',
                 '+ /controller/evidence/**', '- *']
        self.assertEqual([x['path'] for x in r.projected(files, rules)], names[1:4])
        self.assertEqual([x['path'] for x in r.projected(files, rules[1:])], names[:4])
        for hide in ('H /controller/evidence/*.tmp', 'H /controller/evidence/controller-run.rc',
                     '- /controller/evidence/controller-run.rc.tmp', 'H /secrets/**'):
            with self.subTest(hide=hide), self.assertRaisesRegex(RuntimeError, '^unsupported filter form$'):
                r.projected(files, [hide, *rules[1:]])

    def test_body_bytes_are_deterministic_bounded_and_less_compressible(self):
        a, b = self.root / "a", self.root / "b"
        count = r.bodies(a, 32768)
        self.assertEqual(count, r.bodies(b, 32768))
        self.assertEqual(a.read_bytes(), b.read_bytes())
        self.assertLessEqual(a.stat().st_size, 32768)
        self.assertGreater(len(zlib.compress(a.read_bytes())) / a.stat().st_size, 0.5)
        previous = a.read_bytes()
        self.assertEqual(r.bodies(a, 0, append=True), 100)
        self.assertTrue(a.read_bytes().startswith(previous))
        self.assertGreater(a.stat().st_size, len(previous))

    def stats(self, literal=400, received=100):
        return (f"Total bytes sent: 40\nTotal bytes received: {received}\nLiteral data: {literal} bytes\n"
                "Matched data: 600 bytes\nTotal file size: 1,000 bytes\nTotal transferred file size: 1,000 bytes\n")

    def test_compression_indicator_uses_literal_not_matched_bytes(self):
        stats = r.transfer_stats(self.stats())
        self.assertEqual(stats["literal_bytes_per_received_byte"], 4)
        self.assertEqual(stats["received_bytes_per_literal_byte"], 0.25)
        self.assertEqual(stats["transferred_file_bytes"], 1000)
        self.assertIsNone(r.transfer_stats(self.stats(literal=0))["received_bytes_per_literal_byte"])

    def test_missing_duplicate_and_malformed_stats_refuse(self):
        for raw in (self.stats().replace("Total bytes sent: 40\n", ""), self.stats() + "Total bytes sent: 40\n",
                    self.stats().replace("400 bytes", "unknown")):
            with self.assertRaises(RuntimeError):
                r.transfer_stats(raw)

    def test_observed_openrsync_statistics_have_the_same_units(self):
        raw = (self.stats().replace("Total bytes sent", "Total sent")
               .replace("Total bytes received", "Total received").replace("Literal data", "Unmatched data")
               .replace(" bytes", " B"))
        self.assertEqual(r.transfer_stats(raw), r.transfer_stats(self.stats()))

    def test_manifest_rejects_missing_extra_size_or_hash_changes(self):
        expected = [{"path": "witness/events.jsonl", "bytes": 2, "sha256": "a" * 64}]
        r.same_files(expected, expected)
        for actual in ([], expected + expected, [{**expected[0], "bytes": 3}],
                       [{**expected[0], "sha256": "b" * 64}]):
            with self.assertRaises(RuntimeError):
                r.same_files(actual, expected)

    def test_sender_argument_separator_preserves_server_arguments(self):
        captured = []
        argv = ["rsync_profile.py", "--root", r.PREFIX + "unit-test", "--remote", "sender", "--size", "small",
                "--phase", "initial", "--", "--server", "--sender", "-logDtprze.iLsfxCIvu", ".", "/owned/"]
        with patch.object(sys, "argv", argv), patch.object(r, "remote_sender", side_effect=captured.append):
            r.main()
        self.assertEqual(captured[0].sender_args[-5:], ["--server", "--sender", "-logDtprze.iLsfxCIvu", ".", "/owned/"])
        self.assertEqual(shlex.split(shlex.join(argv)), argv)

    def test_setup_script_parses_without_executing(self):
        compile(r.SETUP, "remote-setup", "exec")

    @unittest.skipUnless(Path("/usr/bin/rsync").exists(), "local rsync prerequisite")
    def test_actual_local_rsync_filter_append_and_unchanged(self):
        rules = r.native_filters(self.viewer())
        runs = self.root / "runs"
        p.corpus(runs, 4096, 7)
        source = runs / p.RUN
        receipts = source / "evidence/receipts"
        receipts.mkdir(parents=True)
        (receipts / "event-0.json").write_bytes(b'{"synthetic":true}\n')
        r.bodies(source / "gateway/bodies.jsonl", 4096)
        target = self.root / "receiver"
        target.mkdir()
        evidence = source / 'controller/evidence'
        evidence.mkdir(parents=True)
        for name in ('controller-run.rc', 'controller-run.rc.tmp', 'keep.tmp'):
            (evidence / name).write_text('synthetic\n')
        (target / 'controller/evidence').mkdir(parents=True)
        (target / 'controller/evidence/controller-run.rc.tmp').write_text('stale\n')
        for phase in r.PHASES:
            if phase == "append":
                p.append(runs, 7)
                r.bodies(source / "gateway/bodies.jsonl", 0, append=True)
            argv = ["/usr/bin/rsync", "-az", "--delete", "--stats"]
            for rule in rules:
                argv.extend(["--filter", rule])
            argv.extend([str(source) + "/", str(target)])
            result = subprocess.run(argv, capture_output=True, text=True, timeout=10, check=True)
            self.assertEqual(p.inventory(target), r.projected(p.inventory(source), rules))
            if r.CONTROLLER_TEMP_HIDE in rules:
                self.assertFalse((target / 'controller/evidence/controller-run.rc.tmp').exists())
            stats = r.transfer_stats(result.stdout)
            if phase == "unchanged":
                self.assertEqual(stats["literal_bytes"], 0)


if __name__ == "__main__":
    unittest.main()
