#!/usr/bin/env python3
"""Package finished private large-scale experiment evidence with verified provenance.

No model calls, grading, infrastructure, artifact filing or source mutation.
The output directory also receives ingredients.json and verification.json.
"""
from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import json
import os
import re
import subprocess
import tarfile
from pathlib import Path

PROJECTS = {"pallets_click-2068": 12, "pallets_jinja-1621": 10,
            "samuelcolvin_dirty_equals-43": 9, "dspy-8563": 6, "dspy-8635": 6}
TRIAL_FILES = ("declaration.json", "spec.toml", "grade-continuation-attestation.json",
               "grading-transfer.json", "down.log", "native.log", "controller.log",
               "grade-continuation.log", "status.json", "admission-checkpoint.json")
TRIAL_DIRS = ("source-snapshots", "failure-sources", "diagnostics", "reused-lane-before")
SECRET = re.compile(rb"-----BEGIN (?:[A-Z ]+ )?PRIVATE KEY-----|\bsk-(?:proj|svcacct)-[A-Za-z0-9_-]{24,}")


def json_bytes(value):
    return (json.dumps(value, indent=2, sort_keys=True) + "\n").encode()


def excluded(path: Path):
    if any(part in (".git", ".ssh", "private_keys", "credentials") for part in path.parts):
        return "source repository or credential directory"
    if path.name in ("ssh_config", "known_hosts", "authorized_keys", "id_rsa", "id_ed25519", "root.key", ".env"):
        return "SSH or credential file"
    if path.name.endswith((".pid", ".lock")) or path.name in ("attempt.json", "launcher.json", ".large-scale-owner.json"):
        return "runtime ownership or lock file"
    if path.suffix.lower() in (".vmdk", ".qcow2", ".raw", ".img", ".sock"):
        return "runtime image or socket"
    return None


def fingerprint(path: Path):
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"not a regular direct input: {path}")
    before = path.stat()
    h, tail = hashlib.sha256(), b""
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            if SECRET.search(tail + chunk):
                raise ValueError(f"credential-shaped content refused: {path}")
            tail = chunk[-256:]
            h.update(chunk)
    after = path.stat()
    if (before.st_dev, before.st_ino, before.st_size, before.st_mtime_ns) != (
            after.st_dev, after.st_ino, after.st_size, after.st_mtime_ns):
        raise RuntimeError(f"input changed during read: {path}")
    return {"sha256": h.hexdigest(), "bytes": after.st_size}


class Inputs:
    def __init__(self):
        self.rows, self.members, self.exclusions = {}, {}, []

    def consume(self, path: Path, member=None, role="evidence"):
        path = path.absolute()
        row = {"path": str(path), **fingerprint(path), "role": role}
        old = self.rows.get(str(path))
        if old and any(old[key] != row[key] for key in ("sha256", "bytes")):
            raise RuntimeError(f"input changed between reads: {path}")
        if old:
            row = old
        self.rows[str(path)] = row
        if member:
            if member in self.members and self.members[member] != str(path):
                raise ValueError(f"archive member collision: {member}")
            self.members[member] = str(path)
        return row

    def read_json(self, path: Path):
        self.consume(path, role="validation")
        data = path.read_bytes()
        if hashlib.sha256(data).hexdigest() != self.rows[str(path.absolute())]["sha256"]:
            raise RuntimeError(f"JSON input changed: {path}")
        return json.loads(data)

    def tree(self, root: Path, prefix: str):
        for directory, folders, files in os.walk(root, followlinks=False):
            base = Path(directory)
            for name in list(folders):
                item = base / name
                reason = excluded(item.relative_to(root)) or ("symbolic link" if item.is_symlink() else None)
                if reason:
                    folders.remove(name)
                    self.exclusions.append({"path": str(item.absolute()), "reason": reason})
            for name in sorted(files):
                path = base / name
                relative = path.relative_to(root)
                reason = excluded(relative)
                if reason:
                    self.exclusions.append({"path": str(path.absolute()), "reason": reason})
                    continue
                self.consume(path, prefix + "/" + relative.as_posix())


def stopped_controller(inputs: Inputs, trial: Path, run: Path):
    files = [trial / "grade-continuation.pid", run / "grading-controller.pid"]
    found = [path for path in files if path.is_file()]
    if not found:
        raise ValueError(f"grading controller identity missing: {trial}")
    observations = []
    for path in found:
        inputs.consume(path, role="validation-only; PID file excluded from archive")
        pid = int(path.read_text().strip())
        if pid <= 0:
            raise ValueError("invalid grading PID")
        result = subprocess.run(["ps", "-p", str(pid), "-o", "stat="], capture_output=True, text=True)
        state = result.stdout.strip()
        if result.returncode not in (0, 1) or (state and not state.startswith("Z")):
            raise RuntimeError(f"grading controller {pid} is still active or cannot be inspected")
        observations.append({"pid": pid, "state": "zombie-finished" if state else "absent"})
    return observations


def validate_trial(inputs: Inputs, trial: Path):
    runs = sorted(path.parent for path in (trial / "runs").glob("*/graded-result.json"))
    if len(runs) != 1:
        raise ValueError(f"exactly one graded accepted run required: {trial}")
    run = runs[0]
    grade = inputs.read_json(run / "graded-result.json")
    record = inputs.read_json(run / "run.json")
    acceptance = inputs.read_json(run / "export/acceptance.json")
    if (record.get("state") != "completed" or record.get("id") != run.name
            or record.get("results", {}).get("accepted") is not True
            or record.get("results", {}).get("replay_match") is not True
            or acceptance.get("export_acceptance_passed") is not True
            or acceptance.get("world_replay_match") is not True):
        raise ValueError("accepted replay-matching execution required")
    if grade.get("valid") is not True or grade.get("total_features") != 43 or set(grade.get("projects", {})) != set(PROJECTS):
        raise ValueError("complete valid 43-feature grading required")
    total = 0
    for name, count in PROJECTS.items():
        receipt = inputs.read_json(run / f"grade-{name}/receipt.json")
        result = receipt.get("result") or {}
        features = result.get("features") or {}
        if (not receipt.get("finished_at") or receipt.get("passed") is not True or receipt.get("errors")
                or result.get("error") is not None
                or any(type(features.get(str(i), {}).get("passed")) is not bool for i in range(1, count + 1))):
            raise ValueError(f"invalid or incomplete grading receipt: {name}")
        cleanup = receipt.get("cleanup") or []
        if (not cleanup or any(row.get("absent") is not True for row in cleanup)
                or {row["name"] for row in cleanup} != set(receipt.get("owned_containers", []))):
            raise ValueError(f"grading cleanup incomplete: {name}")
        passed = sum(features[str(i)]["passed"] for i in range(1, count + 1))
        if grade["projects"][name] != {"valid": True, "feature_count": count, "passed": passed}:
            raise ValueError(f"grade aggregate disagrees with receipt: {name}")
        total += passed
    if grade.get("passed") != total:
        raise ValueError("total score disagrees with complete receipts")
    stopped = stopped_controller(inputs, trial, run)
    return run, {"run": run.name, "passed": total, "total_features": 43, "grading_controllers": stopped}


def select_trial(inputs: Inputs, trial: Path, prefix: str):
    for name in TRIAL_FILES:
        path = trial / name
        if path.is_file():
            inputs.consume(path, prefix + "/" + name)
    for name in TRIAL_DIRS:
        path = trial / name
        if path.is_dir():
            inputs.tree(path, prefix + "/" + name)


def tar_entry(archive, name, data, size):
    item = tarfile.TarInfo(name)
    item.size, item.mode, item.mtime = size, 0o644, 0
    item.uid = item.gid = 0
    item.uname = item.gname = ""
    archive.addfile(item, data)


def inner_member_digest(stream, member):
    found = None
    with tarfile.open(fileobj=stream, mode="r|gz") as archive:
        for item in archive:
            if item.name != member:
                continue
            if found is not None or not item.isfile():
                raise ValueError(f"ambiguous or non-file native archive member: {member}")
            h, size = hashlib.sha256(), 0
            content = archive.extractfile(item)
            for chunk in iter(lambda: content.read(1 << 20), b""):
                h.update(chunk)
                size += len(chunk)
            found = {"sha256": h.hexdigest(), "bytes": size}
    if found is None:
        raise ValueError(f"native archive member missing: {member}")
    return found


def deduplicate_gateway_body(inputs: Inputs, run: Path, prefix: str):
    """Omit only the expanded body already preserved in its unchanged native archive."""
    inner_name = f"var/lib/openswarm/{run.name}/gateway/bodies.jsonl"
    expanded = run / "export/tree" / inner_name
    native = run / "export/evidence.tar.gz"
    outer_name = prefix + "/export/tree/" + inner_name
    archive_name = prefix + "/export/evidence.tar.gz"
    if inputs.members.get(outer_name) != str(expanded.absolute()) or inputs.members.get(archive_name) != str(native.absolute()):
        raise ValueError("both exact gateway representations must be present before deduplication")
    expected = {key: inputs.rows[str(expanded.absolute())][key] for key in ("sha256", "bytes")}
    with native.open("rb") as stream:
        if inner_member_digest(stream, inner_name) != expected:
            raise ValueError("native gateway body differs from expanded evidence")
    del inputs.members[outer_name]
    preservation = {"archive_member": archive_name, "member": inner_name}
    inputs.rows[str(expanded.absolute())]["preserved_in"] = preservation
    return {"source": str(expanded.absolute()), **expected, "preserved_in": preservation}


def verify_archive(path: Path, manifest: dict):
    expected = {name: manifest["inputs"][source] for name, source in manifest["members"].items()}
    expected["manifest.json"] = {"sha256": hashlib.sha256(json_bytes(manifest)).hexdigest(), "bytes": len(json_bytes(manifest))}
    observed = set()
    with tarfile.open(path, "r:gz") as archive:
        for item in archive:
            if not item.isfile() or item.name in observed or item.name not in expected:
                raise ValueError(f"unexpected archive member: {item.name}")
            if item.mode != 0o644 or item.mtime != 0 or item.uid != 0 or item.gid != 0:
                raise ValueError("non-deterministic archive metadata")
            content = archive.extractfile(item)
            h, size = hashlib.sha256(), 0
            for chunk in iter(lambda: content.read(1 << 20), b""):
                h.update(chunk)
                size += len(chunk)
            if {"sha256": h.hexdigest(), "bytes": size} != {key: expected[item.name][key] for key in ("sha256", "bytes")}:
                raise ValueError(f"archive readback mismatch: {item.name}")
            observed.add(item.name)
    if observed != set(expected):
        raise ValueError("archive members missing")
    # Verify the two omitted outer duplicates from the actual packaged inner
    # archives, not merely from their pre-package source copies.
    with tarfile.open(path, "r:gz") as archive:
        for row in manifest.get("deduplicated", []):
            location = row["preserved_in"]
            content = archive.extractfile(location["archive_member"])
            if inner_member_digest(content, location["member"]) != {key: row[key] for key in ("sha256", "bytes")}:
                raise ValueError("packaged inner gateway body failed readback")
    return len(observed)


def bundle(evidence: Path, output: Path, failures=(), extras=(), prompt_file=None):
    evidence, output = evidence.resolve(), output.absolute()
    if not output.name.endswith(".tar.gz"):
        raise ValueError("--output must end in .tar.gz")
    if "artifacts" in output.parts or output.is_relative_to(evidence):
        raise ValueError("working output must be outside artifacts and input evidence")
    output.parent.mkdir(parents=True, exist_ok=True)
    ingredients, verification = output.parent / "ingredients.json", output.parent / "verification.json"
    if any(path.exists() for path in (output, ingredients, verification)):
        raise FileExistsError("retain existing bundle and sidecars; choose a new output directory")
    inputs, results, deduplicated = Inputs(), {}, []
    for arm in ("feature43", "project5"):
        trial = evidence / arm
        run, results[arm] = validate_trial(inputs, trial)
        prefix = f"accepted/{arm}/runs/{run.name}"
        inputs.tree(run, prefix)
        deduplicated.append(deduplicate_gateway_body(inputs, run, prefix))
        select_trial(inputs, trial, f"accepted/{arm}")
    for number, failure in enumerate(failures, 1):
        failure = failure.resolve()
        trial = failure if (failure / "declaration.json").is_file() else failure / "feature43"
        if not (trial / "declaration.json").is_file():
            raise ValueError(f"explicit failed trial declaration missing: {failure}")
        select_trial(inputs, trial, f"failed/{number:02d}-{failure.name}")
    for number, path in enumerate(extras, 1):
        path = path.resolve()
        if excluded(path):
            raise ValueError(f"refused extra input: {path}")
        inputs.consume(path, f"extras/{number:02d}-{path.name}", role="explicit extra")
    if prompt_file:
        inputs.consume(prompt_file.resolve(), "provenance/user-prompt.txt", role="user prompt")
    inputs.consume(Path(__file__).resolve(), "producer/bundle_evidence.py", role="producer")
    manifest = {"schema": "openswarm-private-experiment-bundle/1", "results": results,
                "inputs": dict(sorted(inputs.rows.items())), "members": dict(sorted(inputs.members.items())),
                "exclusions": sorted(inputs.exclusions, key=lambda row: row["path"]),
                "deduplicated": deduplicated,
                "policy": "Private raw evidence; immutable native export archives retained byte-for-byte; runtime ownership files excluded from outer archive"}
    with output.open("xb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0, compresslevel=6) as zipped:
            with tarfile.open(fileobj=zipped, mode="w|", format=tarfile.PAX_FORMAT) as archive:
                data = json_bytes(manifest)
                tar_entry(archive, "manifest.json", io.BytesIO(data), len(data))
                for name, source in manifest["members"].items():
                    path = Path(source)
                    with path.open("rb") as stream:
                        tar_entry(archive, name, stream, manifest["inputs"][source]["bytes"])
    count = verify_archive(output, manifest)
    for source, expected in manifest["inputs"].items():
        if fingerprint(Path(source)) != {key: expected[key] for key in ("sha256", "bytes")}:
            raise RuntimeError(f"source changed while bundling: {source}")
    # Check the owners again; completed source bytes must not be re-entered by a live grader.
    for arm in results:
        trial = evidence / arm
        stopped_controller(inputs, trial, trial / "runs" / results[arm]["run"])
    ingredient_rows = [dict(row, archive_members=[name for name, source in inputs.members.items() if source == path])
                       for path, row in sorted(inputs.rows.items())]
    ingredients.write_bytes(json_bytes({"schema": "input-list/1", "inputs": ingredient_rows}))
    receipt = {"schema": "openswarm-private-bundle-verification/1", "verified": True,
               "archive": str(output), **fingerprint(output), "members": count, "input_files": len(inputs.rows),
               "verified_inner_gateway_bodies": len(deduplicated),
               "results": results, "ingredients": str(ingredients)}
    verification.write_bytes(json_bytes(receipt))
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--failure", type=Path, action="append", default=[])
    parser.add_argument("--extra", type=Path, action="append", default=[])
    parser.add_argument("--prompt-file", type=Path)
    args = parser.parse_args()
    print(json.dumps(bundle(args.evidence, args.output, args.failure, args.extra, args.prompt_file), indent=2))


if __name__ == "__main__":
    main()
