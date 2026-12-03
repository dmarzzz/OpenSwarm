"""Byte bridge and stricter smoke facts. Synthetic facts do not prove native runs."""
from __future__ import annotations

import copy
import json
import os
from pathlib import Path
import shutil
import tempfile
import unittest
from unittest.mock import patch

import native_evidence as evidence
from fixture import MODEL

RUN = "r1017-smoke"


def export_fixture(root, members=None):
    root.mkdir()
    members = members or {"tree/example": b"original\n"}
    members = {"evidence.tar.gz": b"compressed-placeholder", **members}
    hashes = {}
    for name, raw in members.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(raw)
        hashes[name] = evidence.digest(raw)
    manifest = {"schema": "openswarm.host.export.v1", "run_id": RUN,
                "archive_sha256": hashes["evidence.tar.gz"], "files": hashes,
                "missing_paths": [], "execution": {"ok": True}, "service_stop_exit": 0,
                "host_cleanup_exit": 0, "host_cleanup_ok": True}
    return write_manifest(root, manifest), manifest


def write_manifest(root, manifest):
    raw = json.dumps(manifest).encode()
    (root / "manifest.json").write_bytes(raw)
    return (evidence.digest(raw), manifest["archive_sha256"], RUN)


def root_facts():
    selected = {f"h{n}": {"role": "agent" if n <= 10 else "world-live" if n == 11 else "world-replay"}
                for n in range(1, 13)}
    rows = []
    for handle, guest in selected.items():
        status = {"handle": handle, "state": "running"}
        if guest["role"] == "agent":
            for n in (1, 2, 3):
                rows.append({"run": RUN, "status": status,
                             "fact": {"k": "episode", "n": n, "launch": "command", "state": "exited",
                                      "exit_code": 0, "signal": None, "oom_kills": 0, "escaped": 0,
                                      "agent_procs": 0, "cgroup_empty": True, "truncated": False}})
        rows.append({"run": RUN, "fact": None, "status": {"handle": handle, "state": "stopped",
                     "failure": None, "facts": "complete", "readback": dict.fromkeys(evidence.STOP_KEYS, True)}})
    return selected, rows


class SnapshotTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.export = self.root / "export"
        self.pins, self.manifest = export_fixture(self.export)

    def snapshot(self):
        return evidence.snapshot_export(self.export, self.root / "snapshot", *self.pins)

    def test_exact_copy_and_archive_pin(self):
        out = self.snapshot()
        self.assertEqual((out / "tree/example").read_bytes(), b"original\n")
        self.assertFalse((out / "evidence.tar.gz").exists())
        (self.export / "tree/example").write_bytes(b"changed")
        self.assertEqual((out / "tree/example").read_bytes(), b"original\n")

    def test_bad_manifest_archive_or_member_refuses(self):
        for name in ("manifest.json", "evidence.tar.gz", "tree/example"):
            with self.subTest(name=name):
                raw = (self.export / name).read_bytes()
                (self.export / name).write_bytes(raw + b"changed")
                with self.assertRaises(evidence.EvidenceError):
                    self.snapshot()
                (self.export / name).write_bytes(raw)
                shutil.rmtree(self.root / "snapshot")

    def test_incomplete_or_malformed_export_refuses(self):
        for key, value in (("missing_paths", ["missing"]), ("execution", []),
                           ("service_stop_exit", False), ("host_cleanup_ok", False)):
            with self.subTest(key=key):
                altered = {**self.manifest, key: value}
                self.pins = write_manifest(self.export, altered)
                with self.assertRaisesRegex(evidence.EvidenceError, "EXPORT_INCOMPLETE"):
                    self.snapshot()
                shutil.rmtree(self.root / "snapshot")

    def test_missing_symlink_and_hardlink_refuse(self):
        target = self.export / "tree/example"
        target.unlink()
        with self.assertRaises(FileNotFoundError):
            self.snapshot()
        shutil.rmtree(self.root / "snapshot")
        target.symlink_to(self.export / "evidence.tar.gz")
        with self.assertRaises(OSError):
            self.snapshot()
        shutil.rmtree(self.root / "snapshot")
        target.unlink()
        os.link(self.export / "evidence.tar.gz", target)
        with self.assertRaisesRegex(evidence.EvidenceError, "UNSAFE_OR_OVERSIZED_MEMBER"):
            self.snapshot()

    def test_unsafe_paths_counts_and_byte_bounds_refuse(self):
        for name in ("../escape", "/escape", "tree//example", "tree/./example", "tree\\example"):
            with self.subTest(path=name), self.assertRaises(evidence.EvidenceError):
                evidence._path(name)
        with patch.object(evidence, "MAX_FILES", 1), self.assertRaises(evidence.EvidenceError):
            self.snapshot()
        shutil.rmtree(self.root / "snapshot")
        with patch.object(evidence, "MAX_TOTAL", 2), self.assertRaises(evidence.EvidenceError):
            self.snapshot()

    def test_native_full_model_identity_must_match_root_cohort(self):
        for filename in ("spend.jsonl", "bodies.jsonl"):
            (self.root / filename).write_text(json.dumps({"agent": "local/agent-1", "call": 1}) + "\n")
        evidence.native_model_identities(self.root, ["local/agent-1"])
        for filename in ("spend.jsonl", "bodies.jsonl"):
            (self.root / filename).write_text(json.dumps({"agent": "unexpected/agent-1", "call": 1}) + "\n")
        with self.assertRaisesRegex(evidence.EvidenceError, "NATIVE_MODEL_IDENTITY_MISMATCH"):
            evidence.native_model_identities(self.root, ["local/agent-1"])

    def test_json_duplicates_depth_and_nonfinite_refuse(self):
        for raw in (b'{"x":1,"x":2}', b'{"x":NaN}', b"[" * 2000 + b"]" * 2000):
            with self.subTest(raw=raw[:20]), self.assertRaises(evidence.EvidenceError):
                evidence.decode(raw)

    def test_failure_receipt_error_does_not_replace_original(self):
        original = evidence.EvidenceError("ORIGINAL_EXPORT_REJECTED")
        with patch.object(evidence, "snapshot_export", side_effect=original), \
                patch.object(Path, "write_text", side_effect=OSError("disk full")):
            with self.assertRaises(evidence.EvidenceError) as raised:
                evidence.verify_smoke(self.export, self.root / "verify", *self.pins, "pinned-model")
        self.assertIs(raised.exception, original)

    def test_short_snapshot_write_refuses(self):
        fd = os.open(self.export, os.O_RDONLY | os.O_DIRECTORY)
        self.addCleanup(os.close, fd)
        class Sink:
            def write(self, block):
                return len(block) - 1
            def close(self):
                pass
        with patch.object(Path, "open", return_value=Sink()):
            with self.assertRaisesRegex(evidence.EvidenceError, "SNAPSHOT_SHORT_WRITE"):
                evidence._copy(fd, "tree/example", evidence.digest(b"original\n"), 100, self.root / "out")

    def test_close_failure_preserves_digest_failure_and_closes_input(self):
        fd = os.open(self.export, os.O_RDONLY | os.O_DIRECTORY)
        self.addCleanup(os.close, fd)
        class Sink:
            def write(self, block):
                return len(block)
            def close(self):
                raise OSError("close failed")
        with patch.object(Path, "open", return_value=Sink()), patch.object(evidence.os, "close", wraps=os.close) as close:
            with self.assertRaisesRegex(evidence.EvidenceError, "MEMBER_DIGEST_MISMATCH"):
                evidence._copy(fd, "tree/example", "0" * 64, 100, self.root / "out")
            self.assertGreaterEqual(close.call_count, 2)


class ExactFactsTests(unittest.TestCase):
    def test_exact_ten_agents_three_episodes_twelve_stops(self):
        selected, rows = root_facts()
        self.assertEqual(evidence._exact_receipts(selected, rows, 10, RUN),
                         {"exactAgentEpisodes": 30, "stoppedVMs": 12})

    def test_failed_middle_episode_wrong_launch_or_noninteger_is_not_hidden(self):
        for field, value in (("state", "deadline"), ("exit_code", 1), ("exit_code", False),
                             ("signal", 15), ("oom_kills", 1), ("escaped", 1), ("agent_procs", 1),
                             ("cgroup_empty", False), ("truncated", True), ("launch", "swarm"), ("n", True)):
            selected, rows = root_facts()
            rows[1]["fact"][field] = value
            with self.subTest(field=field, value=value), self.assertRaises(evidence.EvidenceError):
                evidence._exact_receipts(selected, rows, 10, RUN)

    def test_missing_duplicate_episode_or_stop_refuses(self):
        selected, rows = root_facts()
        for changed in (rows[1:], rows + [rows[0]], rows[:-1]):
            with self.assertRaises(evidence.EvidenceError):
                evidence._exact_receipts(selected, changed, 10, RUN)

    def test_exact_stop_keys_bool_and_run_binding(self):
        selected, original = root_facts()
        for change in ("renamed", "integer", "run"):
            rows = copy.deepcopy(original)
            if change == "renamed":
                rows[-1]["status"]["readback"]["renamed"] = rows[-1]["status"]["readback"].pop("vmm_gone")
            elif change == "integer":
                rows[-1]["status"]["readback"]["vmm_gone"] = 1
            else:
                rows[0]["run"] = "different"
            with self.subTest(change=change), self.assertRaises(evidence.EvidenceError):
                evidence._exact_receipts(selected, rows, 10, RUN)


class RetainedEvidenceTests(unittest.TestCase):
    @unittest.skipUnless(os.environ.get("OPENSWARM_RETAINED_WORKLOAD"), "retained actual 10-agent CLI records required")
    def test_actual_ten_agent_bytes_survive_native_layout_bridge(self):
        source = Path(os.environ["OPENSWARM_RETAINED_WORKLOAD"])
        members = {f"tree/var/lib/openswarm/{RUN}/{owner}/{name}": (source / name).read_bytes()
                   for name, owner in evidence.VIEW.items()}
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            pins, _ = export_fixture(root / "export", members)
            snap = evidence.snapshot_export(root / "export", root / "snapshot", *pins)
            provenance = evidence.workload_view(snap, root / "record", RUN)
            for name in evidence.VIEW:
                self.assertEqual((root / "record" / name).read_bytes(), (source / name).read_bytes())
                self.assertEqual(provenance[name]["sha256"], evidence.digest((source / name).read_bytes()))
            report = evidence.verify_run(root / "record", agents=10, expected_model=MODEL)
            self.assertEqual((report["logicalDecisions"], report["taskActions"], report["messages"], report["deliveries"]),
                             (300, 3000, 120, 600))
            self.assertFalse(report["performanceEligible"])

    @unittest.skipUnless(os.environ.get("OPENSWARM_RETAINED_NATIVE"), "retained historical native export required")
    def test_historical_native_export_cannot_be_promoted_to_echo_smoke(self):
        source = Path(os.environ["OPENSWARM_RETAINED_NATIVE"])
        raw = (source / "manifest.json").read_bytes()
        manifest = json.loads(raw)
        with tempfile.TemporaryDirectory() as temp:
            snapshot = evidence.snapshot_export(source, Path(temp) / "snapshot", evidence.digest(raw),
                                                manifest["archive_sha256"], manifest["run_id"])
            # This is a historical native cohort, not the required 10×3 Echo run.
            with self.assertRaises((AssertionError, ValueError)):
                evidence.exact_lifecycle(snapshot, manifest["run_id"], agents=10)
