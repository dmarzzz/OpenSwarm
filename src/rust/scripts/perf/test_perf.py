"""Offline CLI regression tests for performance extraction and reporting."""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent


class PerfUsageTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="openswarm-perf-test-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.run = self.root / "test-run"
        (self.run / "live").mkdir(parents=True)
        self.write_json("manifest.json", {
            "spec": {"name": "usage-test", "world": "commons", "agents": 2},
            "wallMs": 1000, "endedAtMs": 2000, "ledger": {"calls": 2},
        })
        self.write_json("live/row.json", {"acts": 3, "calls": 2, "sealed": 2000})

    def write_json(self, name, value):
        (self.run / name).write_text(json.dumps(value), encoding="utf-8")

    def write_jsonl(self, name, rows):
        (self.run / name).write_text(
            "".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")

    def cli(self, script, *args):
        result = subprocess.run(
            [sys.executable, "-I", "-B", str(SCRIPTS / script), *map(str, args)],
            capture_output=True, text=True, timeout=20,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def extract(self):
        return [json.loads(line) for line in self.cli("extract.py", self.run).splitlines()]

    def test_extract_preserves_usage_latency_and_refusals_without_money(self):
        self.write_jsonl("spend.jsonl", [
            {"agent": "local/agent-01", "at_ms": 1100, "ms": 80, "status": 200,
             "route": "/v1/responses", "basis": "actual", "input_tokens": 120,
             "output_tokens": 20, "cached_tokens": 100, "usd": 123.45},
            {"agent": "local/agent-02", "at_ms": 1200, "ms": 90, "status": 200,
             "route": "/v1/responses", "basis": "actual", "input_tokens": 200,
             "output_tokens": 30, "cached_tokens": 0},
            {"agent": "local/agent-02", "at_ms": 1300, "status": 429,
             "route": "/v1/responses", "basis": "refused"},
            {"at_ms": 1000, "status": 401, "route": "/v1/models", "basis": "refused"},
        ])
        self.write_jsonl("calls.jsonl", [
            {"agent": "local/agent-01", "phase": "dispatched", "at_ms": 1100,
             "t": 1105, "usd_reserved": 500},
        ])
        self.write_json("live/row.json", {"acts": 3, "calls": 2, "sealed": 2000, "usd": 900})
        before = {path: path.read_bytes() for path in self.run.rglob("*") if path.is_file()}
        rows = self.extract()
        values = {}
        for row in rows:
            values.setdefault((row["component"], row["metric"]), []).append(row["value"])
        self.assertEqual(values[("gateway", "input_tokens")], [120, 200])
        self.assertEqual(values[("gateway", "output_tokens")], [20, 30])
        self.assertEqual(values[("gateway", "cached_tokens")], [100, 0])
        self.assertEqual(values[("gateway", "model_rtt_ms")], [80, 90])
        self.assertEqual(values[("gateway", "admission_ms")], [5])
        self.assertEqual(values[("gateway", "refused")], [1])
        self.assertEqual(values[("run", "calls")], [2])
        self.assertEqual(values[("run", "acts")], [3])
        refusal = next(row for row in rows if row["metric"] == "refused")
        self.assertEqual((refusal["agent"], refusal["status"]), ("agent-2", 429))
        self.assertFalse(any(row["metric"] == "usd" or row["unit"] == "usd" for row in rows))
        self.assertEqual(before, {path: path.read_bytes() for path in before})

    def test_missing_usage_does_not_become_zero(self):
        self.write_jsonl("spend.jsonl", [
            {"agent": "agent-1", "at_ms": 1100, "ms": 80, "status": 502,
             "basis": "uncertain"},
        ])
        gateway = [row for row in self.extract() if row["component"] == "gateway"]
        self.assertEqual([(row["metric"], row["value"], row["status"]) for row in gateway],
                         [("model_rtt_ms", 80, 502)])

    def test_summary_and_report_ignore_historical_currency_samples(self):
        self.write_jsonl("spend.jsonl", [
            {"agent": "agent-1", "at_ms": 1100, "ms": 80, "status": 200,
             "basis": "actual", "input_tokens": 120, "output_tokens": 20,
             "cached_tokens": 100},
        ])
        rows = self.extract()
        base = rows[0]
        samples = self.root / "samples.ndjson"
        samples.write_text("".join(json.dumps(row) + "\n" for row in [*rows,
            {**base, "component": "gateway", "metric": "usd", "unit": "usd", "value": 500},
            {**base, "component": "run", "metric": "usd", "unit": "usd", "value": 900},
        ]), encoding="utf-8")
        summary = self.root / "summary.json"
        markdown = self.cli("summarize.py", samples, "--json", summary)
        metrics = json.loads(summary.read_text(encoding="utf-8"))["metrics"]
        self.assertEqual(sum(metric["n"] for metric in metrics), len(rows))
        usage = next(metric for metric in metrics if metric["metric"] == "input_tokens")
        self.assertEqual((usage["n"], usage["p50"], usage["mean"]), (1, 120, 120))
        self.assertNotIn("usd", markdown)
        self.assertFalse(any(metric["metric"] == "usd" or metric["unit"] == "usd"
                             for metric in metrics))
        report = self.root / "report.html"
        result = self.cli("report.py", samples, "--out", report)
        page = report.read_text(encoding="utf-8")
        self.assertIn(f"{len(rows):,} samples", result)
        self.assertIn("model call p50", page)
        self.assertIn("<th>calls</th>", page)
        self.assertIn("<td>3</td><td>2</td>", page)
        self.assertNotIn("usd", page)
        self.assertNotIn("spent", page)
        self.assertNotIn("$", page)


if __name__ == "__main__":
    unittest.main()
