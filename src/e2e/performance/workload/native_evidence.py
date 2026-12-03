"""Offline P-SMOKE-10 evidence adapter; never launches, stops or destroys a host.

The caller pins the export manifest and remote compressed-archive hashes from its
owned transport receipts. A hash proves byte identity, not truth of the host.
A private snapshot prevents later export edits from changing the audit's inputs.
"""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import math
import os
from pathlib import Path, PurePosixPath
import re
import stat
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.workload.verify import verify_run  # noqa: E402

HEX = re.compile(r"[0-9a-f]{64}")
RUN = re.compile(r"[a-z][a-z0-9-]{0,22}[a-z0-9]")
MAX_FILES = 32768
MAX_FILE = 128 << 20
MAX_TOTAL = 2 << 30
STOP_KEYS = {"vmm_gone", "cgroup_removed", "jail_removed", "namespace_removed",
             "uid_claim_released", "uid_processes_gone", "tasks_drained", "transient_files_removed"}
VIEW = {**{n: "witness" for n in ("inputs.jsonl", "events.jsonl", "final.json", "replay.json")},
        **{n: "gateway" for n in ("spend.jsonl", "bodies.jsonl", "ledger-detail.json")}}


class EvidenceError(ValueError):
    """Bounded failure code, never record contents."""


def require(ok, code):
    if not ok:
        raise EvidenceError(code)


def pairs(items):
    result = {}
    for k, v in items:
        require(k not in result, "DUPLICATE_JSON_KEY")
        result[k] = v
    return result


def decode(data):
    try:
        value = json.loads(data, object_pairs_hook=pairs,
                           parse_constant=lambda _: (_ for _ in ()).throw(EvidenceError("NONFINITE_JSON")))
        pending = [(value, 0)]
        while pending:
            item, depth = pending.pop()
            require(depth <= 64, "JSON_DEPTH_BOUND")
            if type(item) is float:
                require(math.isfinite(item), "NONFINITE_JSON")
            elif isinstance(item, (dict, list)):
                pending.extend((v, depth + 1) for v in (item.values() if isinstance(item, dict) else item))
        return value
    except (ValueError, RecursionError, UnicodeError) as error:
        raise EvidenceError("INVALID_JSON") from error


def digest(data):
    return hashlib.sha256(data).hexdigest()


def _identity(info):
    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def _path(name):
    require(type(name) is str and len(name) <= 4096, "INVALID_MEMBER_PATH")
    p = PurePosixPath(name)
    require(not p.is_absolute() and p.parts and str(p) == name and
            all(part not in (".", "..") for part in p.parts) and
            not any(ord(c) < 32 or c == "\\" for c in name), "INVALID_MEMBER_PATH")
    return p.parts


def _open(root_fd, name):
    parts = _path(name)
    parent = os.dup(root_fd)
    try:
        for part in parts[:-1]:
            child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
            os.close(parent)
            parent = child
        return os.open(parts[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
    finally:
        os.close(parent)


def _copy(root_fd, name, expected, limit, target=None):
    """Bounded streaming hash, optionally copying into the new private snapshot."""
    fd = _open(root_fd, name)
    sink = None
    try:
        before = os.fstat(fd)
        require(stat.S_ISREG(before.st_mode) and before.st_nlink == 1 and before.st_size <= limit,
                "UNSAFE_OR_OVERSIZED_MEMBER")
        if target:
            target.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
            sink = target.open("xb", buffering=0)
        total, hashed = 0, hashlib.sha256()
        while True:
            block = os.read(fd, min(65536, limit + 1 - total))
            if not block:
                break
            total += len(block)
            require(total <= limit, "MEMBER_GREW_PAST_BOUND")
            hashed.update(block)
            if sink:
                require(sink.write(block) == len(block), "SNAPSHOT_SHORT_WRITE")
        require(_identity(before) == _identity(os.fstat(fd)) and total == before.st_size,
                "MEMBER_CHANGED")
        require(hashed.hexdigest() == expected, "MEMBER_DIGEST_MISMATCH")
        return total
    finally:
        # Never let cleanup replace a source/digest/write failure. Unbuffered
        # output has no pending flush; close errors still fail an otherwise good copy.
        active = sys.exception()
        first_close_error = None
        for close in ([sink.close] if sink else []) + [lambda: os.close(fd)]:
            try:
                close()
            except OSError as error:
                if first_close_error is None:
                    first_close_error = error
        if active is None and first_close_error is not None:
            raise first_close_error


def snapshot_export(export: Path, output: Path, manifest_sha256: str,
                    archive_sha256: str, run_id: str) -> Path:
    """Verify all manifest members; copy all except the separately retained tar.

    Bounds limit parser/copy work, not a run's spend or admission policy. Partial
    snapshots remain on failure; no final success receipt is written for them.
    The original compressed archive must remain retained beside the source export.
    """
    require(HEX.fullmatch(manifest_sha256) and HEX.fullmatch(archive_sha256) and RUN.fullmatch(run_id),
            "INVALID_PIN")
    output.mkdir(mode=0o700, parents=False, exist_ok=False)
    fd = os.open(export, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        _copy(fd, "manifest.json", manifest_sha256, 8 << 20, output / "manifest.json")
        manifest = decode((output / "manifest.json").read_bytes())
        require(type(manifest) is dict, "INVALID_MANIFEST")
        require(manifest.get("schema") == "openswarm.host.export.v1" and
                manifest.get("run_id") == run_id and manifest.get("archive_sha256") == archive_sha256,
                "EXPORT_BINDING_MISMATCH")
        files = manifest.get("files")
        require(type(files) is dict and 1 <= len(files) <= MAX_FILES, "INVALID_MEMBER_COUNT")
        require(files.get("evidence.tar.gz") == archive_sha256 and "manifest.json" not in files,
                "ARCHIVE_PIN_MISSING")
        total = 0
        for name, expected in sorted(files.items()):
            _path(name)
            require(type(expected) is str and HEX.fullmatch(expected), "INVALID_MEMBER_DIGEST")
            # The compressed archive is verified in place, not duplicated into this audit view.
            limit = (1 << 30) if name.endswith(".tar.gz") else MAX_FILE
            total += _copy(fd, name, expected, min(limit, MAX_TOTAL - total),
                           None if name == "evidence.tar.gz" else output / name)
            require(total <= MAX_TOTAL, "EXPORT_BYTE_BOUND")
        require(manifest.get("missing_paths") == [] and
                type(manifest.get("execution")) is dict and manifest["execution"].get("ok") is True and
                all(type(manifest.get(k)) is int and manifest[k] == 0
                    for k in ("service_stop_exit", "host_cleanup_exit")) and
                manifest.get("host_cleanup_ok") is True,
                "EXPORT_INCOMPLETE")
        return output
    finally:
        os.close(fd)


def native_module():
    source = Path(__file__).resolve().parents[3] / "native-lifecycle-diagnostics/verify_native.py"
    spec = importlib.util.spec_from_file_location("native_evidence_audit", source)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def exact_lifecycle(snapshot: Path, run_id: str, agents: int = 10):
    """Reuse native audit, then strengthen its upper-bound episode rule for Echo."""
    require(type(agents) is int and 2 <= agents <= 100, "INVALID_AGENT_COUNT")
    base = snapshot / "tree/var/lib/openswarm" / run_id
    controllers = sorted((base / "controller/evidence" / run_id).glob("*/controller.json"))
    require(len(controllers) == 1, "CONTROLLER_NOT_UNIQUE")
    audit = native_module()
    native = audit.audit(controllers[0], base / "witness", base / "evidence/receipts",
                         agents, 3, None, action="any")
    controller = decode(controllers[0].read_bytes())
    selected = {g["handle"]: g for g in controller["drive"]["guests"]}
    require({g["participant"] for g in selected.values() if g["role"] == "agent"} ==
            {f"local/agent-{n}" for n in range(1, agents + 1)}, "AGENT_IDENTITIES_DIFFER")
    paths = sorted((base / "evidence/receipts").glob("event-*.json"))
    exact = _exact_receipts(selected, (decode(p.read_bytes()) for p in paths), agents, run_id)
    return {"nativeAudit": native, **exact,
            "participants": sorted(g["participant"] for g in selected.values() if g["role"] == "agent"),
            "source": "root receipts joined by native audit"}


def _exact_receipts(selected, rows, agents, run_id):
    """Additional fixture-testable rules; only exact_lifecycle performs the native audit."""
    require(len(selected) == agents + 2, "EXACT_STOP_SET_REQUIRED")
    episodes = {h: [] for h, g in selected.items() if g["role"] == "agent"}
    require(len(episodes) == agents, "AGENT_IDENTITIES_DIFFER")
    last = {}
    for row in rows:
        require(row["run"] == run_id, "ROOT_RUN_MISMATCH")
        handle = row["status"]["handle"]
        require(handle in selected, "UNEXPECTED_HANDLE")
        last[handle] = row["status"]
        fact = row.get("fact")
        if handle in episodes and fact and fact.get("k") == "episode":
            episodes[handle].append(fact)
    for facts in episodes.values():
        require(len(facts) == 3 and all(type(r["n"]) is int for r in facts) and
                [r["n"] for r in facts] == [1, 2, 3], "EXACT_THREE_EPISODES_REQUIRED")
        for row in facts:
            require(row.get("launch") == "command", "UNEXPECTED_EPISODE_LAUNCH")
            require(row.get("state") == "exited" and row.get("signal") is None and
                    all(type(row.get(k)) is int and row[k] == 0 for k in
                        ("exit_code", "oom_kills", "escaped", "agent_procs")) and
                    row.get("cgroup_empty") is True and row.get("truncated") is False,
                    "UNCLEAN_EPISODE")
    require(set(last) == set(selected) and
            all(s["state"] == "stopped" and s["failure"] is None and s["facts"] == "complete" and
                set(s["readback"]) == STOP_KEYS and all(v is True for v in s["readback"].values())
                for s in last.values()), "EXACT_STOP_SET_REQUIRED")
    return {"exactAgentEpisodes": agents * 3, "stoppedVMs": len(last)}


def workload_view(snapshot: Path, view: Path, run_id: str):
    """The seven names change directories only; their bytes and hashes do not change."""
    view.mkdir(mode=0o700, exist_ok=False)
    base = snapshot / "tree/var/lib/openswarm" / run_id
    files = {}
    fd = os.open(snapshot, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        manifest = decode((snapshot / "manifest.json").read_bytes())
        for name, owner in VIEW.items():
            source = str((base / owner / name).relative_to(snapshot))
            expected = manifest["files"].get(source)
            require(type(expected) is str and HEX.fullmatch(expected), "REQUIRED_MEMBER_UNPINNED")
            size = _copy(fd, source, expected, MAX_FILE, view / name)
            files[name] = {"source": source, "sha256": expected, "bytes": size}
    finally:
        os.close(fd)
    (view / "provenance.json").write_text(json.dumps(files, indent=2) + "\n")
    return files


def native_model_identities(record: Path, participants):
    """Bind the gateway's full authenticated names to the root/controller cohort.

    The process-rehearsal checker accepts namespace prefixes; native evidence
    must independently match the exact deployment participants instead.
    """
    expected = set(participants)
    for filename in ("spend.jsonl", "bodies.jsonl"):
        with (record / filename).open("rb") as source:
            count = 0
            while raw := source.readline((4 << 20) + 1):
                count += 1
                require(len(raw) <= 4 << 20 and count <= 10000, "MODEL_IDENTITY_READ_BOUND")
                row = decode(raw)
                if filename == "bodies.jsonl" or row.get("call") is not None:
                    require(row.get("agent") in expected, "NATIVE_MODEL_IDENTITY_MISMATCH")


def verify_smoke(export: Path, output: Path, manifest_sha256: str,
                 archive_sha256: str, run_id: str, expected_model: str):
    """No boolean supplied by a guest/report can bypass either independent verifier."""
    output.mkdir(mode=0o700, exist_ok=False)
    try:
        snapshot = snapshot_export(export, output / "snapshot", manifest_sha256, archive_sha256, run_id)
        native = exact_lifecycle(snapshot, run_id)
        provenance = workload_view(snapshot, output / "record", run_id)
        native_model_identities(output / "record", native["participants"])
        workload = verify_run(output / "record", agents=10, expected_model=expected_model)
        report = {"scope": "P-SMOKE-10 offline workload/lifecycle evidence only", "performanceEligible": False,
                  "manifestSha256": manifest_sha256, "archiveSha256": archive_sha256,
                  "runId": run_id, "native": native, "workload": workload, "files": provenance,
                  "freshSessionCensusRequired": True, "cloudDeletionReadbackRequired": True,
                  "archiveAcceptance": False}
        (output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
        return report
    except (OSError, ValueError, KeyError, TypeError, RecursionError) as error:
        # Preserve partial data and the original exception; no arbitrary record text in failure output.
        try:
            (output / "failure.json").write_text(json.dumps({"errorType": type(error).__name__,
                "code": str(error) if isinstance(error, EvidenceError) else "EVIDENCE_REJECTED"}) + "\n")
        except OSError:
            # The original error remains the caller's outcome even if this disk is full.
            pass
        raise


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("export", "output"):
        parser.add_argument("--" + option, type=Path, required=True)
    for option in ("manifest-sha256", "archive-sha256", "run-id", "model"):
        parser.add_argument("--" + option, required=True)
    args = parser.parse_args()
    verify_smoke(args.export, args.output, args.manifest_sha256, args.archive_sha256, args.run_id, args.model)
