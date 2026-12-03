"""Evidence refusal tests independent of native run execution."""

import copy
import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location(
    "pilot", Path(__file__).with_name("metrics_pilot_evidence.py")
)
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


def fixture():
    n = 1_000_000_000
    attempts = [
        {"start_ns": i * 10 * n, "end_ns": i * 10 * n + n, "exit_code": 0} for i in range(6)
    ]
    sender_rows = [
        {
            "pid": i + 1,
            "started_ns": (i * 10 + 2) * n,
            "ended_ns": (i * 10 + 3) * n,
            "user_ns": 12,
            "system_ns": 13,
            "peak_rss": 1024,
            "input_blocks": 0,
            "output_blocks": 0,
            "exit_code": 0,
            "interrupted": 0,
        }
        for i in range(6)
    ]
    renders = [
        {
            "thread": 1,
            "start_ns": (i * 5 + 10) * n,
            "acquired_ns": (i * 5 + 10) * n + 10,
            "end_ns": (i * 5 + 10) * n + 100,
            "cpu_start_ns": i * 100,
            "cpu_acquired_ns": i * 100 + 5,
            "cpu_end_ns": i * 100 + 50,
            "ok": 1,
            "lock_acquired": 1,
        }
        for i in range(6)
    ]
    return dict(
        profile=True,
        exporter_sha256="a" * 64,
        sender_config_sha256="b" * 64,
        viewer={
            "schema": "openswarm.viewer-attempts.v1",
            "ok": True,
            "failure": None,
            "profile": True,
            "sender_config_sha256": "b" * 64,
            "mirrors": [
                {
                    "complete": True,
                    "failure": None,
                    "storage_bytes": 1024 * 3 * 8,
                    "records": attempts,
                }
            ],
        },
        sender={
            "schema": "openswarm.viewer-sender-intervals.v1",
            "ok": True,
            "failure": None,
            "admitted": 6,
            "completed": 6,
            "records": sender_rows,
            "storage_bytes": 1024 * 10 * 8,
            "started_ns": 0,
            "ended_ns": 65 * n,
            "cpu_ns": 17,
            "peak_rss": 1024,
        },
        exporter={
            "schema": "openswarm.metrics-render-intervals.v1",
            "ok": True,
            "failure": None,
            "profile": True,
            "request_workers_joined": True,
            "source_sha256": "a" * 64,
            "started_ns": 0,
            "ended_ns": 65 * n,
            "intervals": {
                "schema": "openswarm.metrics-render-intervals.v1",
                "complete": True,
                "capacity": 4096,
                "storage_bytes": 4096 * 9 * 8,
                "records": renders,
            },
        },
        scrapes=[(110 + i * 5, 1) for i in range(6)],
        clock_samples=[
            {"at_ns": (100 + i) * n, "mono_ns": i * n, "clock_bracket_ns": 10} for i in range(66)
        ],
        window=[105, 140],
    )


class TraceAudit(unittest.TestCase):
    def test_valid_trace_matches_host_clock_not_local_clock(self):
        result = m.audit_traces(**fixture())
        self.assertTrue(result["trace_gate"])
        self.assertEqual(result["matched_inner_scrapes"], 6)
        self.assertEqual(result["sender_child_cpu_ns"], 150)

    def test_disabled_requires_absent_host_traces(self):
        data = fixture()
        data["profile"] = data["viewer"]["profile"] = False
        data["viewer"]["sender_config_sha256"] = None
        with self.assertRaisesRegex(m.Refused, "^disabled arm has diagnostics$"):
            m.audit_traces(**data)
        data["sender"] = data["exporter"] = None
        self.assertTrue(m.audit_traces(**data)["trace_gate"])

    def test_missing_duplicate_failed_and_unmatched_work_refused(self):
        transforms = [
            lambda d: d["sender"]["records"].pop(),
            lambda d: d["sender"]["records"].__setitem__(1, d["sender"]["records"][0]),
            lambda d: d["sender"]["records"][0].update(exit_code=23),
            lambda d: d["viewer"]["mirrors"][0]["records"][0].update(exit_code=124),
            lambda d: d["exporter"]["intervals"]["records"][0].update(ok=0),
            lambda d: d["exporter"]["intervals"]["records"][0].update(
                cpu_end_ns=0, cpu_acquired_ns=5
            ),
            lambda d: d["exporter"].update(request_workers_joined=False),
            lambda d: d["sender"].update(storage_bytes=1000000000),
            lambda d: d["exporter"].update(source_sha256="c" * 64),
            lambda d: d["viewer"].update(sender_config_sha256="c" * 64),
            lambda d: d["scrapes"].__setitem__(0, (112, 1)),
            lambda d: d["scrapes"].__setitem__(0, (110, 0)),
            lambda d: d["clock_samples"][1].update(at_ns=0),
            lambda d: d["clock_samples"].__setitem__(1, d["clock_samples"][0]),
            lambda d: d["clock_samples"][1].update(clock_bracket_ns=1_000_000),
            lambda d: d["window"].__setitem__(1, 150),
        ]
        for index, change in enumerate(transforms):
            with self.subTest(index=index):
                data = fixture()
                change(data)
                with self.assertRaises(m.Refused):
                    m.audit_traces(**data)

    def test_extra_interior_render_refused_and_boundary_tolerance_explicit(self):
        data = fixture()
        extra = copy.deepcopy(data["exporter"]["intervals"]["records"][-1])
        for key in ("start_ns", "acquired_ns", "end_ns"):
            extra[key] += 1_000_000_000
        data["exporter"]["intervals"]["records"].append(extra)
        with self.assertRaisesRegex(m.Refused, "^unaccounted render within common window$"):
            m.audit_traces(**data)
        data = fixture()
        data["window"][0] = 110
        for key in ("start_ns", "acquired_ns", "end_ns"):
            data["exporter"]["intervals"]["records"][0][key] -= 100_000_000
        self.assertTrue(m.audit_traces(**data)["trace_gate"])

    def test_fixed_allocation_and_original_confidence_gates(self):
        pairs = [{"pair": i, "latency_ratio": 1, "throughput_ratio": 1} for i in range(1, 13)]
        result = m.compare_pairs(pairs)
        self.assertTrue(result["instrumentation_qualified"])
        self.assertFalse(result["publication_qualified"])
        for rows in (pairs[:-1], pairs + [pairs[0]], [pairs[0]] * 12):
            with self.assertRaises(m.Refused):
                m.compare_pairs(rows)
        bad = copy.deepcopy(pairs)
        for row in bad:
            row["latency_ratio"] = 1.06
        self.assertFalse(m.compare_pairs(bad)["instrumentation_qualified"])
        for row in bad:
            row["latency_ratio"] = 1
            row["throughput_ratio"] = 0.94
        self.assertFalse(m.compare_pairs(bad)["instrumentation_qualified"])


if __name__ == "__main__":
    unittest.main()
