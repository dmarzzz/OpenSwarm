"""Failure-oriented tests for the Docker data acceptance checker, without Docker.

    python3 -IB -m unittest discover -s src/rust/scripts -p test_check_docker_data.py

The in-memory provider is a contract fixture. These tests do not establish that
Docker, the Rust provider, or a real guest has passed acceptance.
"""

import copy
import importlib.util
import io
import json
import sys
import tarfile
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit

SPEC = importlib.util.spec_from_file_location("check_docker_data", Path(__file__).with_name("check-docker-data.py"))
checker = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(checker)

# Keep the served contract independent of the checker's expectation: deriving it from
# PERF_UNITS let a stale checker silently pass its own fixture after the API added think_ms.
PERF_CATALOGUE = [
    ("vm", "start_wait_ms", "ms"),
    ("vm", "start_ms", "ms"),
    ("vm", "start_run_ms", "ms"),
    ("vm", "start_verify_ms", "ms"),
    ("vm", "start_facts_ms", "ms"),
    ("vm", "facts_first_ms", "ms"),
    ("vm", "boot_ms", "ms"),
    ("vm", "runner_start_ms", "ms"),
    ("vm", "guest_ready_ms", "ms"),
    ("vm", "host_ready_ms", "ms"),
    ("vm", "runner_exit_ms", "ms"),
    ("vm", "teardown_ms", "ms"),
    ("vm", "stopped_ms", "ms"),
    ("orchestrator", "image_ms", "ms"),
    ("orchestrator", "open_ms", "ms"),
    ("orchestrator", "close_ms", "ms"),
    ("orchestrator", "replay_ms", "ms"),
    ("orchestrator", "seal_ms", "ms"),
    ("orchestrator", "record_bytes", "B"),
    ("orchestrator", "first_ready_to_open", "ms"),
    ("orchestrator", "last_ready_to_open", "ms"),
    ("edge", "request_ms", "ms"),
    ("edge", "bytes", "B"),
    ("edge", "bytes_in", "B"),
    ("agent", "think_ms", "ms"),
    ("gateway", "model_rtt_ms", "ms"),
    ("gateway", "admission_ms", "ms"),
    ("gateway", "refused", "calls"),
    ("gateway", "input_tokens", "tokens"),
    ("gateway", "output_tokens", "tokens"),
    ("gateway", "cached_tokens", "tokens"),
    ("world", "act_p50_ms", "ms"),
    ("world", "act_p95_ms", "ms"),
    ("world", "loop_lag_p95_ms", "ms"),
    ("world", "requests_per_s", "1/s"),
    ("collector", "lag_p50_ms", "ms"),
    ("collector", "lag_max_ms", "ms"),
    ("collector", "stream_bytes", "B"),
    ("collector", "events", "events"),
    ("run", "wall_ms", "ms"),
    ("run", "acts", "acts"),
    ("run", "calls", "calls"),
]


def encoded(value):
    return json.dumps(value, separators=(",", ":")).encode() + b"\n"


class Fixture:
    def __init__(self, root):
        self.run = root / "docker-test"
        self.run.mkdir()
        (self.run / "live").mkdir()
        (self.run / "logs").mkdir()
        self.prefix = "/v1/runs/docker-test"
        self.plan = {
            "schema": "openswarm.plan/1",
            "sandbox": dict(checker.PROTOTYPE),
            "agents": [{"agent": "agent-1", "slot": 1}],
            "services": ["edge"],
            "image": {"digest": "sha256:" + "a" * 64},
            "gateway": {"recordBodies": True, "mode": "mock"},
        }
        self.body = {
            "call": 1,
            "agent": "local/agent-1",
            "request": "req-1",
            "model": "mock",
            "route": "/v1/responses",
            "status": 200,
            "t": 10,
            "requestBody": {"input": "test prompt"},
            "responseBody": {"output": "test reply"},
            "truncated": {"request": False, "response": False},
        }
        self.spend = {
            "call": 1,
            "agent": "local/agent-1",
            "request": "req-1",
            "model": "mock",
            "route": "/v1/responses",
            "status": 200,
            "at_ms": 10,
            "basis": "usage",
            "input_tokens": 2,
            "output_tokens": 3,
            "cached_tokens": 0,
            "ms": 5,
        }
        self.episodes = [
            {
                "k": "prototype-episode",
                "agent": "agent-1",
                "n": n,
                "launch": f"launch-{n}",
                "state": "exited",
                "exit_code": 0,
                "ms": 5,
                "stdout_bytes": n * 10,
                "stderr_bytes": n,
                "truncated": False,
                "agent_procs": 0,
                "up": n,
                "guestT": n + 9,
            }
            for n in (1, 2)
        ]
        self.records = {
            "plan.json": encoded(self.plan),
            "replay.json": encoded({"match": True}),
            "inputs.jsonl": encoded({"k": "act", "agent": "agent-1", "seq": 1}),
            "events.jsonl": encoded({"n": 1, "kind": "task.post"}),
            "facts.jsonl": b"".join(map(encoded, self.episodes))
            + encoded({"k": "done", "agent": "agent-1", "up": 3, "guestT": 12}),
            "timings.jsonl": b"".join(
                encoded({"source": "host", "phase": p, "atMs": 10})
                for p in ("open", "close", "replay", "seal", "record")
            ),
            "stats.jsonl": encoded(dict.fromkeys(("actP50Ms", "actP95Ms", "loopLagP95Ms", "loopLagMaxMs"), 0)),
            "bodies.jsonl": encoded(self.body),
            "spend.jsonl": encoded(self.spend),
            "access.jsonl": b"".join(
                encoded(
                    {
                        "agent": "local/agent-1",
                        "path": "/world/act?ignored=1",
                        "status": 200,
                        "at_ms": 10,
                        "ms": ms,
                        "bytes_out": 10,
                        "bytes_in": 3,
                    }
                )
                for ms in (1, 2, 3, 4, 100)
            ),
            "logs/agent-1.log": b"local-only output\n",
        }
        self.records["timings.jsonl"] += encoded({"source": "host", "phase": "image", "ms": 4, "atMs": 2})
        self.records["timings.jsonl"] += b"".join(
            encoded({"source": "host", "agent": "agent-1", "phase": phase, "ms": ms, "atMs": at})
            for phase, ms, at in (
                ("starting", 0, 4),
                ("start.run", 2, 6),
                ("start.verify", 1, 7),
                ("start.facts", 2, 9),
                ("start", 5, 9),
                ("facts.first", 1, 10),
            )
        )
        self.manifest = {
            "run": "docker-test",
            "sandbox": dict(checker.PROTOTYPE),
            "outcome": {"ok": True},
            "stops": [
                {"provider": "docker", "sandbox": "a" * 64, "checks": [f"docker inspect {'a' * 64}: No such container"]}
            ],
            "stopErrors": [],
            "files": {k: checker.digest(v) for k, v in self.records.items()},
        }
        for name, data in self.records.items():
            (self.run / name).write_bytes(data)
        (self.run / "manifest.json").write_bytes(encoded(self.manifest))
        self.events = []

        def event(kind, **fields):
            self.events.append(
                {
                    "seq": len(self.events) + 1,
                    "kind": kind,
                    "rid": "docker-test",
                    "host": "test",
                    "t": 10,
                    "via": "lifecycle",
                    "claimed_origin": "host",
                    **fields,
                }
            )

        event("run.plan")
        for state in ("starting", "booted", "ready", "running", "stopped"):
            event("vm.state", agent="agent-1", state=state)
        event("agent.episode", agent="agent-1", state="started")
        for ep in self.episodes:
            event(
                "agent.episode.result",
                agent="agent-1",
                n=ep["n"],
                launch=ep["launch"],
                state="exited",
                exit=0,
                ms=ep["ms"],
                stdoutBytes=ep["stdout_bytes"],
                stderrBytes=ep["stderr_bytes"],
                truncated=False,
                agentProcs=0,
                up=ep["up"],
                guestT=ep["guestT"],
                resourceScope="container",
                claimed_origin="guest",
                via="facts-socket",
            )
        event(
            "agent.episode",
            agent="agent-1",
            state="ended",
            scope="runner",
            episodes=2,
            ms=10,
            stdoutBytes=30,
            stderrBytes=3,
            truncated=False,
            exit=0,
            agentProcs=0,
            resourceScope="container",
        )
        event("agent.done", agent="agent-1")
        event("agent.survivors", agent="agent-1", n=0)
        event("probe", agent="agent-1", ok=True)
        for state in ("up", "exited"):
            event("svc.state", svc="edge", state=state)
        for kind in ("world.open", "world.closed", "world.stats", "edge.request"):
            event(kind)
        event(
            "model.call", agent="agent-1", call=1, phase="settled", tokensIn=2, tokensOut=3, cached=0, status=200, ms=5
        )
        event("run.sealed", verdict={"match": True})
        self.snapshot = {"plan": self.plan, "verdict": {"match": True}, "totals": {"acts": 1}}
        (self.run / "live/stream.jsonl").write_bytes(b"".join(map(encoded, self.events)))
        (self.run / "live/snapshot.json").write_bytes(encoded(self.snapshot))
        (self.run / "live/cursor.json").write_bytes(encoded({"seq": len(self.events)}))
        (self.run / "live/metrics.jsonl").write_bytes(
            encoded(
                {
                    "appendedAt": 10,
                    "seqFrom": 1,
                    "seqTo": len(self.events),
                    "catchUp": False,
                    "lagMs": {"p50": 0, "max": 0},
                }
            )
        )
        self.run_digest = checker.check_seal(self.run)[3]
        self.row = {"rid": "docker-test", "state": "sealed", "ok": True, "digest": self.run_digest, "rev": 1}
        members = {
            "plan.json": encoded(self.plan),
            "stream.jsonl": b"".join(map(encoded, self.events)),
            "row.json": encoded(self.row),
            "snapshot.json": encoded(self.snapshot),
            "records/bodies.jsonl": encoded(self.body),
        }
        members["bundle.json"] = encoded(
            {
                "schema": "openswarm.bundle/1",
                "digest": self.run_digest,
                "missing": [],
                "members": [{"name": k, "size": len(v), "sha256": checker.digest(v)} for k, v in members.items()],
                "records": [{"name": k, "sha256": v} for k, v in self.manifest["files"].items()],
            }
        )
        self.members = members
        self.bundle = self.tar(members)
        self.served_body = encoded(self.body)
        self.served_events = self.events
        extract, _ = checker.perf_oracle("extract")
        summarize, _ = checker.perf_oracle("summarize")
        self.perf_samples = {"samples": extract.Run(str(self.run)).extract(), "truncated": False}
        self.perf_catalogue = {
            "schema": "openswarm.perf-metrics/1",
            "metrics": [
                {"component": c, "metric": m, "unit": u, "from": "fixture record", "meaning": "fixture measurement"}
                for c, m, u in PERF_CATALOGUE
            ],
        }
        self.perf_summaries = {}
        for by in ("experiment", "run", "agents"):
            metrics, groups = summarize.summarize(self.perf_samples["samples"], by, False)
            self.perf_summaries[by] = {
                "schema": "openswarm.perf-summary/1",
                "by": by,
                "groups": groups,
                "percentiles": "nearest-rank, exact over sorted samples",
                "metrics": metrics,
            }
        self.perf_requests = []

    @staticmethod
    def tar(members):
        data = io.BytesIO()
        with tarfile.open(fileobj=data, mode="w", format=tarfile.USTAR_FORMAT) as archive:
            for name, content in members.items():
                info = tarfile.TarInfo(name)
                info.size = len(content)
                archive.addfile(info, io.BytesIO(content))
        return data.getvalue()

    def json(self, route, expected=200, **kwargs):
        if route.startswith("/v1/perf/"):
            self.perf_requests.append((route, expected, kwargs.get("method", "GET")))
        if kwargs.get("method") == "POST" or kwargs.get("headers", {}).get("Host"):
            return {"status": expected}
        if route == "/v1/host":
            return {
                "securityAccepted": False,
                "service": {"uptimeMs": 0, "watchers": 0, "lagP50Ms": None, "lagP95Ms": None},
            }
        if route == self.prefix:
            return {**self.row, "snapshot": self.snapshot}
        if route == self.prefix + "/plan":
            return self.plan
        if expected == 404:
            return {"error": "not yet"}
        if expected == 400:
            return {"status": 400}
        url = urlsplit(route)
        if url.path == "/v1/perf/metrics":
            return self.perf_catalogue
        if url.path in ("/v1/perf/samples", "/v1/perf/summary"):
            query = parse_qs(url.query)
            assert query["run"] == [self.run.name], "performance query is not scoped to this run"
            if url.path.endswith("/samples"):
                assert query["limit"] == ["200000"]
                return self.perf_samples
            return self.perf_summaries[query["by"][0]]
        raise AssertionError(route)

    def get(self, route, headers=None):
        h = {"cache-control": "immutable"}
        if "/events?since=" in route:
            since = int(route.split("since=")[1])
            return (
                200,
                h,
                encoded({"schema": checker.SCHEMA, "head": len(self.events)})
                + b"".join(map(encoded, self.served_events[since : since + 3])),
            )
        if route == self.prefix + "/calls/1":
            return 200, h, self.served_body
        if route == self.prefix + "/bundle":
            if headers:
                return 206, {"content-range": f"bytes 10-19/{len(self.bundle)}"}, self.bundle[10:20]
            return 200, {**h, "etag": self.run_digest}, self.bundle
        raise AssertionError(route)

    def frames(self, route, count, headers=None, until=None):
        if route.startswith("/v1/watch"):
            return [(None, "row", self.row)]
        hello = (None, "hello", {"schema": checker.SCHEMA})
        if headers:
            cut = int(headers["Last-Event-ID"])
            return [hello] + [(str(e["seq"]), e["kind"], e) for e in self.events[cut:]]
        return [hello, (str(len(self.events)), "snapshot", self.snapshot)]


class DataAcceptanceTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="openswarm-docker-data-test-")
        self.addCleanup(self.tmp.cleanup)
        self.fixture = Fixture(Path(self.tmp.name))

    def test_complete_contract_reports_local_only_logs_without_claiming_export(self):
        result = checker.check_api(self.fixture.run, self.fixture)
        self.assertTrue(result["ok"])
        self.assertEqual(result["recordedCalls"], 1)
        self.assertEqual(result["gatewayMode"], "mock")
        self.assertIn("logs/agent-1.log", result["localOnlyRecords"])
        self.assertEqual(result["oracle"]["status"], "not run")
        self.assertEqual(result["performance"]["samples"], len(self.fixture.perf_samples["samples"]))
        self.assertEqual(result["performance"]["catalogueMetrics"], 42)
        startup = {
            row["metric"]: row["value"]
            for row in self.fixture.perf_samples["samples"]
            if row["metric"] in ("image_ms", "start_run_ms", "start_verify_ms", "start_facts_ms", "facts_first_ms")
        }
        self.assertEqual(
            startup, {"image_ms": 4, "start_run_ms": 2, "start_verify_ms": 1, "start_facts_ms": 2, "facts_first_ms": 1}
        )
        for which in ("samples", "summary", "metrics"):
            self.assertIn((f"/v1/perf/{which}", 405, "POST"), self.fixture.perf_requests)
        for which in ("samples", "summary"):
            refusals = [
                request
                for request in self.fixture.perf_requests
                if request[0].startswith(f"/v1/perf/{which}?") and request[1] == 400
            ]
            self.assertEqual(len(refusals), 7)

    def test_performance_rejects_truncation_missing_samples_and_wrong_run(self):
        original = copy.deepcopy(self.fixture.perf_samples)
        mutations = [
            ({**original, "truncated": True}, "truncated"),
            ({**original, "samples": original["samples"][:-1]}, "extraction oracle"),
            (
                {**original, "samples": [{**row, "run": "another-run"} for row in original["samples"]]},
                "extraction oracle",
            ),
        ]
        for value, message in mutations:
            with self.subTest(message=message):
                self.fixture.perf_samples = value
                with self.assertRaisesRegex(checker.CheckError, message):
                    checker.check_performance(self.fixture.run, self.fixture)

    def test_think_time_matches_world_to_action_gap_including_model_round_trip(self):
        access = [
            {"agent": "local/agent-1", "path": path, "at_ms": at, "ms": ms, "status": 200}
            for path, at, ms in (("/world/view", 1, 2), ("/v1/responses", 4, 5), ("/world/act", 15, 1))
        ]
        (self.fixture.run / "access.jsonl").write_bytes(b"".join(map(encoded, access)))
        extract, _ = checker.perf_oracle("extract")
        summarize, _ = checker.perf_oracle("summarize")
        samples = extract.Run(str(self.fixture.run)).extract()
        think = [row for row in samples if (row["component"], row["metric"]) == ("agent", "think_ms")]
        self.assertEqual(len(think), 1)
        self.assertEqual(
            {key: think[0][key] for key in ("agent", "path", "value", "unit", "t")},
            {"agent": "agent-1", "path": "/world/act", "value": 12, "unit": "ms", "t": 15},
        )
        self.fixture.perf_samples = {"samples": samples, "truncated": False}
        for by in ("experiment", "run", "agents"):
            metrics, groups = summarize.summarize(samples, by, False)
            self.fixture.perf_summaries[by].update(metrics=metrics, groups=groups)
        self.assertEqual(checker.check_performance(self.fixture.run, self.fixture)["catalogueMetrics"], 42)
        for mutation in ("missing", "wrong_value", "wrong_unit"):
            self.fixture.perf_samples["samples"] = copy.deepcopy(samples)
            rows = self.fixture.perf_samples["samples"]
            row = next(row for row in rows if (row["component"], row["metric"]) == ("agent", "think_ms"))
            if mutation == "missing":
                rows.remove(row)
            elif mutation == "wrong_value":
                row["value"] = 6  # Incorrectly exclude the model request from the gap.
            else:
                row["unit"] = "seconds"
            with self.subTest(mutation=mutation), self.assertRaises(checker.CheckError):
                checker.check_performance(self.fixture.run, self.fixture)

    def test_performance_rejects_catalogue_units_duplicates_and_fabricated_resources(self):
        original = copy.deepcopy(self.fixture.perf_catalogue)
        for mutation in ("unit", "duplicate", "missing_think", "cpu", "memory", "usd"):
            self.fixture.perf_catalogue = copy.deepcopy(original)
            rows = self.fixture.perf_catalogue["metrics"]
            if mutation == "unit":
                rows[0]["unit"] = "seconds"
            elif mutation == "duplicate":
                rows.append(dict(rows[0]))
            elif mutation == "missing_think":
                rows[:] = [row for row in rows if (row["component"], row["metric"]) != ("agent", "think_ms")]
            else:
                rows.append({**rows[0], "metric": mutation})
            with self.subTest(mutation=mutation), self.assertRaisesRegex(checker.CheckError, "catalogue"):
                checker.check_performance(self.fixture.run, self.fixture)

    def test_performance_rejects_sample_value_units_and_fabricated_fields(self):
        original = copy.deepcopy(self.fixture.perf_samples)
        for field, value, message in (
            ("value", True, "non-numeric"),
            ("value", float("nan"), "non-finite"),
            ("value", -12345, "extraction oracle"),
            ("unit", "seconds", "unit differs"),
            ("cpuUs", 0, "extraction oracle"),
            ("peakMemB", 0, "extraction oracle"),
            ("usd", 0, "extraction oracle"),
        ):
            self.fixture.perf_samples = copy.deepcopy(original)
            self.fixture.perf_samples["samples"][0][field] = value
            with self.subTest(field=field, value=value), self.assertRaisesRegex(checker.CheckError, message):
                checker.check_performance(self.fixture.run, self.fixture)

    def test_performance_summary_compares_exact_percentiles_and_group_counts(self):
        original = copy.deepcopy(self.fixture.perf_summaries)
        for field in ("p95", "n", "mean"):
            self.fixture.perf_summaries = copy.deepcopy(original)
            row = next(
                row
                for row in self.fixture.perf_summaries["run"]["metrics"]
                if row["component"] == "edge" and row["metric"] == "request_ms"
            )
            self.assertEqual((row["p50"], row["p95"], row["n"], row["mean"]), (3, 100, 5, 22))
            row["by"][self.fixture.run.name][field] = 99
            with self.subTest(field=field), self.assertRaisesRegex(checker.CheckError, "summary differs"):
                checker.check_performance(self.fixture.run, self.fixture)

    def test_performance_reads_matrix_tags_from_the_independent_record_oracle(self):
        matrix = {"experiment": "tagged", "runs": [{"run": self.fixture.run.name, "index": 7}]}
        (self.fixture.run.parent / "matrix-test.json").write_bytes(encoded(matrix))
        with self.assertRaisesRegex(checker.CheckError, "extraction oracle"):
            checker.check_performance(self.fixture.run, self.fixture)

    def test_performance_oracle_does_not_ignore_malformed_or_symlinked_inputs(self):
        path = self.fixture.run / "calls.jsonl"
        path.write_bytes(b"{torn")
        with self.assertRaisesRegex(checker.CheckError, "torn last line"):
            checker.check_performance(self.fixture.run, self.fixture)
        path.unlink()
        path.symlink_to(self.fixture.run / "spend.jsonl")
        with self.assertRaisesRegex(checker.CheckError, "symlink"):
            checker.check_performance(self.fixture.run, self.fixture)

    def test_performance_oracle_import_does_not_create_bytecode(self):
        root = Path(self.tmp.name) / "oracle"
        (root / "perf").mkdir(parents=True)
        source = b"value = 7\n"
        (root / "perf/extract.py").write_bytes(source)
        with (
            patch.object(checker, "__file__", str(root / "checker.py")),
            patch.object(sys, "dont_write_bytecode", False),
        ):
            module, sha = checker.perf_oracle("extract")
            self.assertEqual((module.value, sha), (7, checker.digest(source)))
            self.assertFalse(sys.dont_write_bytecode)
        self.assertFalse(list(root.rglob("*.pyc")))
        self.assertFalse(list(root.rglob("__pycache__")))

    def test_mutated_producer_record_fails_manifest_integrity(self):
        (self.fixture.run / "inputs.jsonl").write_bytes(b"{}\n")
        with self.assertRaisesRegex(checker.CheckError, "manifest digest mismatch"):
            checker.check_api(self.fixture.run, self.fixture)

    def test_model_body_mismatch_fails_without_printing_body(self):
        self.fixture.served_body = b'{"credential":"do-not-print"}\n'
        with self.assertRaises(checker.CheckError) as result:
            checker.check_api(self.fixture.run, self.fixture)
        self.assertIn("API body bytes differ", str(result.exception))
        self.assertNotIn("do-not-print", str(result.exception))

    def test_missing_event_page_fails_even_with_correct_head(self):
        self.fixture.served_events = self.fixture.events[:-1]
        with self.assertRaisesRegex(checker.CheckError, "ended before head"):
            checker.check_api(self.fixture.run, self.fixture)

    def test_bundle_payload_mutation_fails_member_digest(self):
        members = copy.deepcopy(self.fixture.members)
        members["records/bodies.jsonl"] = b"{}\n"
        self.fixture.bundle = self.fixture.tar(members)
        with self.assertRaisesRegex(checker.CheckError, "bundle member hash differs"):
            checker.check_api(self.fixture.run, self.fixture)

    def test_missing_telemetry_is_failure(self):
        (self.fixture.run / "live/metrics.jsonl").write_bytes(b"")
        with self.assertRaisesRegex(checker.CheckError, "collector telemetry incomplete"):
            checker.check_api(self.fixture.run, self.fixture)

    def test_call_truncation_is_not_full_fidelity(self):
        truncated = copy.deepcopy(self.fixture.body)
        truncated["truncated"]["response"] = True
        (self.fixture.run / "bodies.jsonl").write_bytes(encoded(truncated))
        with self.assertRaisesRegex(checker.CheckError, "call 1 was truncated"):
            checker.check_calls(
                self.fixture.run, self.fixture, self.fixture.prefix, self.fixture.plan, self.fixture.events
            )

    def test_manifest_paths_cannot_escape_or_follow_symlink(self):
        with self.assertRaisesRegex(checker.CheckError, "unsafe record name"):
            checker.record_path(self.fixture.run, "../outside")
        (self.fixture.run / "linked").symlink_to(self.fixture.run / "plan.json")
        with self.assertRaisesRegex(checker.CheckError, "symlink"):
            checker.record_path(self.fixture.run, "linked")

    def test_torn_record_is_not_silently_ignored(self):
        with self.assertRaisesRegex(checker.CheckError, "torn last line"):
            checker.lines(b'{"call":1}', "bodies.jsonl")

    def test_missing_earlier_episode_result_is_failure(self):
        events = [e for e in self.fixture.events if not (e["kind"] == "agent.episode.result" and e["n"] == 1)]
        with self.assertRaisesRegex(checker.CheckError, "episode results incomplete"):
            checker.check_episodes({"agent-1"}, self.fixture.episodes, events)

    def test_runner_summary_cannot_keep_only_last_episode(self):
        events = copy.deepcopy(self.fixture.events)
        for event in events:
            if event["kind"] == "agent.episode" and event["state"] == "ended":
                event["stdoutBytes"] = 20
        with self.assertRaisesRegex(checker.CheckError, "runner episode totals differ"):
            checker.check_episodes({"agent-1"}, self.fixture.episodes, events)

    def test_security_acceptance_claim_is_rejected(self):
        manifest = copy.deepcopy(self.fixture.manifest)
        manifest["sandbox"]["securityAcceptance"] = True
        (self.fixture.run / "manifest.json").write_bytes(encoded(manifest))
        with self.assertRaisesRegex(checker.CheckError, "explicit prototype security/resource profile"):
            checker.check_seal(self.fixture.run)

    def test_docker_stop_proof_uses_immutable_id_not_agent_name(self):
        checker.check_seal(self.fixture.run)
        for sandbox in ("os-docker-test-agent-1", "z" * 64, "a" * 63, None):
            with self.subTest(sandbox=sandbox):
                manifest = copy.deepcopy(self.fixture.manifest)
                manifest["stops"][0]["sandbox"] = sandbox
                (self.fixture.run / "manifest.json").write_bytes(encoded(manifest))
                with self.assertRaisesRegex(checker.CheckError, "immutable container ID"):
                    checker.check_seal(self.fixture.run)

    def test_docker_stop_proof_requires_exact_independent_absence(self):
        for checks in ([], ["removed"], [f"docker inspect {'b' * 64}: No such container"], ["daemon unavailable"]):
            with self.subTest(checks=checks):
                manifest = copy.deepcopy(self.fixture.manifest)
                manifest["stops"][0]["checks"] = checks
                (self.fixture.run / "manifest.json").write_bytes(encoded(manifest))
                with self.assertRaisesRegex(checker.CheckError, "exact independent absence verification"):
                    checker.check_seal(self.fixture.run)

    def test_http_client_reads_sse_comments_frames_and_target_watch_row(self):
        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(
                    b': heartbeat\r\n\r\nevent: row\r\ndata: {"rid":"other"}\r\n\r\n'
                    b'event: row\ndata: {"rid":"wanted"}\n\n'
                )

            def log_message(self, *_args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        worker = threading.Thread(target=server.serve_forever)
        worker.start()
        try:
            client = checker.Client(f"http://127.0.0.1:{server.server_port}")
            frames = client.frames("/watch", 100, until=lambda row: row["rid"] == "wanted")
            self.assertEqual(frames, [(None, "row", {"rid": "other"}), (None, "row", {"rid": "wanted"})])
        finally:
            server.shutdown()
            server.server_close()
            worker.join(timeout=3)
            self.assertFalse(worker.is_alive())


if __name__ == "__main__":
    unittest.main()
