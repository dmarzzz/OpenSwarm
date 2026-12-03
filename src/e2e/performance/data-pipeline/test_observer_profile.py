"""Offline correctness checks; no timed cases, host services or network calls."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[3]
spec = importlib.util.spec_from_file_location("observer_profile_tested", HERE / "observer_profile.py")
p = importlib.util.module_from_spec(spec)
spec.loader.exec_module(p)
DEPLOY = ROOT / "src/host/oswhost/deploy.py"


class ReaderTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()

    def fixture(self, target=4096):
        runs, state = self.root / "runs", self.root / "state"
        state.mkdir()
        count = p.corpus(runs, target, 123456)
        return runs, state, count

    def actual_progress(self, code, runs, state):
        # Production gives every probe a new interpreter. Reusing exec globals
        # in this test would keep the program's flock alive until Python GC.
        output = subprocess.run([sys.executable, "-I", "-B", "-c", code, p.RUN, "120",
                                 str(runs), "123456", str(state)], capture_output=True,
                                text=True, timeout=10, check=True)
        return json.loads(output.stdout)

    def test_real_progress_initial_append_and_unchanged(self):
        runs, state, count = self.fixture()
        code = p.progress_literal(DEPLOY)
        first = self.actual_progress(code, runs, state)
        p.validate_progress(first, count)
        saved = json.loads((state / f"{p.RUN}.json").read_text())
        self.assertEqual(saved["files"]["witness/events.jsonl"]["off"],
                         (runs / p.RUN / "witness/events.jsonl").stat().st_size)
        p.append(runs, 123456)
        after = self.actual_progress(code, runs, state)
        p.validate_progress(after, count + p.APPEND)
        self.assertEqual(after, self.actual_progress(code, runs, state))

    def test_fixture_bytes_equal_across_component_copies(self):
        left, right = self.root / "left", self.root / "right"
        self.assertEqual(p.corpus(left, 8192, 7), p.corpus(right, 8192, 7))
        self.assertEqual(p.inventory(left), p.inventory(right))
        p.append(left, 7)
        self.assertNotEqual(p.inventory(left), p.inventory(right))
        p.append(right, 7)
        self.assertEqual(p.inventory(left), p.inventory(right))

    def test_fixture_bounds_and_receipts(self):
        runs, _, count = self.fixture()
        self.assertEqual(len(list((runs / p.RUN / "helper").iterdir())), 10)
        self.assertEqual(len((runs / p.RUN / "witness/events.jsonl").read_bytes().splitlines()), count)
        with self.assertRaises(p.Refused):
            p.corpus(self.root / "too-large", 25 * p.MIB, 1)
        self.assertFalse((self.root / "too-large").exists())

    def test_progress_refuses_corrupt_counts_or_incomplete_coverage(self):
        runs, state, count = self.fixture()
        value = self.actual_progress(p.progress_literal(DEPLOY), runs, state)
        for key, bad in (("calls", count - 1), ("catching_up", True), ("stall_check", False)):
            with self.subTest(key=key), self.assertRaises(p.Refused):
                p.validate_progress({**value, key: bad}, count)

    def test_progress_torn_append_waits_for_newline(self):
        runs, state, count = self.fixture()
        code = p.progress_literal(DEPLOY)
        self.actual_progress(code, runs, state)
        event, _ = p.records(123456)
        path = runs / p.RUN / "witness/events.jsonl"
        row = event.splitlines()[0]
        with path.open("ab") as stream:
            stream.write(row)
        value = self.actual_progress(code, runs, state)
        self.assertEqual(value["actions"], count)
        with path.open("ab") as stream:
            stream.write(b"\n")
        self.assertEqual(self.actual_progress(code, runs, state)["actions"], count + 1)

    @unittest.skipUnless(os.environ.get("OPENSWARM_EXPORTER_SOURCE"), "explicit external exporter source required")
    def test_real_exporter_initial_append_and_unchanged(self):
        runs, _, count = self.fixture()
        source = Path(os.environ["OPENSWARM_EXPORTER_SOURCE"])
        self.assertEqual(p.digest(source), "fb6e9b4ea30f229c7a7e0c69fdec17c59ea94ea2d861e480f95ae7f1b779e474")
        exporter = p.load_exporter(source)
        exporter.BASE = str(runs)
        # The offline fixture tests no process census. Timing runs call the real pgrep.
        with patch.object(exporter, "firecracker_processes", return_value=0):
            p.validate_exporter(exporter.render(), count)
            p.append(runs, 123456)
            p.validate_exporter(exporter.render(), count + p.APPEND)
            p.validate_exporter(exporter.render(), count + p.APPEND)

    def exporter_text(self, count):
        suffix = '{run="' + p.RUN + '"}'
        fields = {"openswarm_runs": 1, "openswarm_firecracker_processes": 0,
                  "openswarm_exporter_scrape_seconds": 0.1}
        for key, value in {"agents_seen": 10, "agents_ready": 10, "agents_acting": 10,
                           "actions_total": count, "witness_events_total": count,
                           "model_calls_total": count, "model_calls_refused_total": 0,
                           "tokens_in_total": count * 2, "tokens_out_total": count * 3}.items():
            fields["openswarm_" + key + suffix] = value
        fields['openswarm_agents_by_state{run="' + p.RUN + '",state="running"}'] = 10
        return "\n".join(f"{k} {v}" for k, v in fields.items()) + "\n"

    def test_exporter_refuses_missing_wrong_duplicate_or_live_counts(self):
        raw = self.exporter_text(20)
        p.validate_exporter(raw, 20)
        bad = [raw.replace("openswarm_runs 1\n", ""), raw + "openswarm_runs 1\n",
               raw.replace("openswarm_firecracker_processes 0", "openswarm_firecracker_processes 1")]
        for value in bad:
            with self.assertRaises(p.Refused):
                p.validate_exporter(value, 20)
        with self.assertRaises(p.Refused):
            p.validate_exporter(raw, 21)

    def test_source_pin_copies_exact_bytes_and_refuses_overwrite(self):
        source, target = self.root / "source.py", self.root / "copy.py"
        source.write_bytes(b"# exact source\n")
        with self.assertRaises(p.Refused):
            p.pin_copy(source, "0" * 64, target)
        self.assertFalse(target.exists())
        record = p.pin_copy(source, p.digest(source), target)
        self.assertEqual(target.read_bytes(), source.read_bytes())
        self.assertEqual(record["sha256"], p.digest(target))
        with self.assertRaises(FileExistsError):
            p.pin_copy(source, p.digest(source), target)

    def test_progress_literal_is_not_an_import(self):
        source = self.root / "deploy.py"
        source.write_text('raise RuntimeError("must not import")\nPROGRESS = "print(1)"\n')
        self.assertEqual(p.progress_literal(source), "print(1)")
        source.write_text('PROGRESS = "a"\nPROGRESS = "b"\n')
        with self.assertRaises(p.Refused):
            p.progress_literal(source)

    def test_existing_output_is_not_modified(self):
        output = self.root / "existing"
        output.mkdir()
        (output / "retained").write_text("first failure")
        with patch.object(p.sys, "platform", "linux"), self.assertRaises(FileExistsError):
            p.run(argparse.Namespace(output=output))
        self.assertEqual((output / "retained").read_text(), "first failure")
        self.assertEqual(len(list(output.iterdir())), 1)

    def test_failed_census_is_retained_before_any_fixture(self):
        output = self.root / "new"
        with patch.object(p.sys, "platform", "linux"), \
                patch.object(p, "idle_census", side_effect=p.Refused("busy")), self.assertRaises(p.Refused):
            p.run(argparse.Namespace(output=output))
        self.assertEqual(p.read(output / "failure.json")["reason"], "busy")
        self.assertFalse((output / "sources").exists())

    def test_measurement_keeps_empty_overhead_separate(self):
        with patch.object(p, "usage", side_effect=[{"cpu": 1, "bytes": 5}, {"cpu": 2, "bytes": 12}]), \
                patch.object(p.time, "monotonic_ns", side_effect=[100, 200]):
            value, cost = p.measured(lambda: "actual")
        self.assertEqual(value, "actual")
        self.assertEqual(cost, {"wall_ns": 100, "cpu": 1, "bytes": 7})


if __name__ == "__main__":
    unittest.main()
