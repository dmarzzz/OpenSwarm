#!/usr/bin/env python3
"""Read-only, record-level audit of declared single-project CooperBench cells.

This does not rerun the native verifier or tests. It checks recorded acceptance,
complete typed test results, the graded patch hash and unique cell selection.
No model calls, infrastructure operations or changes to experiment records occur.
"""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def declarations(paths):
    cells = {}
    for path in paths:
        for line in path.read_text().splitlines():
            if not line.strip() or line.lstrip().startswith("#"):
                continue
            task, features, arm, *options = line.split()
            options = dict(item.split("=", 1) for item in options)
            key = (options["tag"], task)
            if key in cells:
                raise ValueError(f"duplicate declaration: {key}")
            cells[key] = {"task": task, "features": [int(f) for f in features.split(",")],
                          "arm": arm, **options}
    return cells


def grade_errors(receipt, expected):
    errors = []
    if receipt.get("passed") is not True or receipt.get("errors") != []:
        errors.append("grading receipt unsuccessful or errors missing/nonempty")
    result = receipt.get("result") or {}
    rows = result.get("features") or {}
    if result.get("error") is not None or set(rows) != {str(f) for f in expected}:
        errors.append("grading error or feature coverage mismatch")
    for feature in expected:
        row = rows.get(str(feature))
        if not isinstance(row, dict) or type(row.get("passed")) is not bool:
            errors.append(f"feature {feature}: missing typed outcome")
            continue
        if row.get("error") is not None:
            errors.append(f"feature {feature}: harness error")
        counts = [row.get(k) for k in ("tests_passed", "tests_failed", "tests_total")]
        if not all(type(n) is int and n >= 0 for n in counts):
            errors.append(f"feature {feature}: invalid test counts")
        elif counts[2] == 0 or counts[0] + counts[1] != counts[2]:
            errors.append(f"feature {feature}: no tests or inconsistent counts")
        elif row["passed"] != (counts[1] == 0):
            errors.append(f"feature {feature}: verdict disagrees with counts")
    return errors


def inspect_run(run, declaration):
    row = {"run": run.name, "score": None, "errors": []}
    try:
        cell = json.loads((run / "cell.json").read_text())
        record = json.loads((run / "run.json").read_text())
        results = record.get("results") or {}
        row["recordState"] = record.get("state")
        if record.get("state") != "completed" or results.get("accepted") is not True or results.get("replay_match") is not True:
            row["errors"].append("run not recorded as completed, accepted and replay-matched")
        for key in ("task", "features", "arm", "tag"):
            if cell.get(key) != declaration[key]:
                row["errors"].append(f"declaration mismatch: {key}")
        for key, default in (("prompt", ""), ("integrator", 0), ("output_tokens", 16384),
                             ("model", "gpt-5.5-2026-04-23"), ("effort", "medium"),
                             ("duration", 1800), ("deadline", 0), ("share", 0),
                             ("seed", 20261111), ("memory_mib", 8192), ("cpus", 1)):
            if str(cell.get(key, default)) != str(declaration.get(key, default)):
                row["errors"].append(f"declaration mismatch: {key}")
        expected_agents = 1 if cell["arm"] == "solo" else len(declaration["features"]) + int(declaration.get("integrator", 0))
        if cell.get("agents") != expected_agents:
            row["errors"].append("participant count mismatch")
        row["declaredOutputTokens"] = int(declaration.get("output_tokens", 16384))
        receipt_path = run / "grade/receipt.json"
        if not receipt_path.exists():
            row["errors"].append("grading receipt pending")
            return row
        receipt = json.loads(receipt_path.read_text())
        row["receiptSha256"] = sha256(receipt_path)
        row["errors"].extend(grade_errors(receipt, declaration["features"]))
        task_id = int(declaration["task"].rsplit("-", 1)[1])
        if receipt.get("task", {}).get("task") != task_id or receipt.get("task", {}).get("features") != declaration["features"]:
            row["errors"].append("receipt task declaration mismatch")
        if cell.get("integrator"):
            patch = run / "submissions" / f"agent-{len(declaration['features']) + 1}.patch"
        elif cell["arm"] == "solo":
            patch = run / "submissions/agent-1.patch"
        else:
            patch = run / "merged.patch"
        pins = receipt.get("patches", [])
        if len(pins) != 1 or Path(pins[0].get("path", "")).resolve() != patch.resolve() or pins[0].get("sha256") != sha256(patch):
            row["errors"].append("graded patch does not match final product")
        row["gradingProvenance"] = {key: receipt.get(key) for key in (
            "image", "upstream_commit", "producer_sha256", "backend_source_sha256", "resources")}
        row["gradingProvenance"]["datasetDigest"] = hashlib.sha256(
            json.dumps(receipt.get("dataset_files"), sort_keys=True).encode()).hexdigest()
        if not row["errors"]:
            row["score"] = sum(receipt["result"]["features"][str(f)]["passed"] for f in declaration["features"])
    except (OSError, ValueError, TypeError, KeyError, AttributeError) as error:
        row["errors"].append(f"unreadable evidence: {type(error).__name__}: {error}")
    return row


def summarize(cells):
    totals = {}
    for cell in cells:
        total = totals.setdefault(cell["tag"], {"score": 0, "features": 0, "validCells": 0, "declaredCells": 0})
        total["declaredCells"] += 1
        total["features"] += len(cell["features"])
        valid = [attempt for attempt in cell["attempts"] if not attempt["errors"]]
        cell["selection"] = "unique" if len(valid) == 1 else "missing" if not valid else "ambiguous"
        if len(valid) == 1:
            total["score"] += valid[0]["score"]
            total["validCells"] += 1
    for total in totals.values():
        if total["validCells"] != total["declaredCells"]:
            total["score"] = None
    return totals


def audit(root, declared):
    cells = {key: {**value, "attempts": []} for key, value in declared.items()}
    for path in sorted((root / "runs").glob("*/cell.json")):
        cell = json.loads(path.read_text())
        key = (cell.get("tag"), cell.get("task"))
        if key in cells:
            cells[key]["attempts"].append(inspect_run(path.parent, declared[key]))
    rows = list(cells.values())
    return {"scope": "record-level checks; no independent replay or live cleanup verification",
            "totals": summarize(rows), "cells": rows}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--project", type=Path, required=True)
    parser.add_argument("manifests", type=Path, nargs="+")
    args = parser.parse_args()
    print(json.dumps(audit(args.project, declarations(args.manifests)), indent=2))
