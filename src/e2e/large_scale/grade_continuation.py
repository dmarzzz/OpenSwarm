#!/usr/bin/env python3
"""Resume one transferred, untouched 43-agent grade through existing shared slots.

Scheduling only: the unchanged driver performs authenticated extraction checks,
fixed project merges and the original campaign grader commands. No cache, model,
host operation, extra grading worker or shared-file mutation is introduced.
"""
from __future__ import annotations

import argparse
import contextlib
import fcntl
import json
import os
import re
import shutil
import subprocess
import time
import types
from pathlib import Path

import driver

RUN = driver.ROOT / ".runs/large-scale-20261114-v3/feature43/runs/r1114-230224"
CONTROL = Path.home() / "osw-projects/cb/a12-priority-grades-control.json"
RETIRED_PID = 62804
FRESH_CONTROL = "project5/runs/r1114-231614"


def historical_verifier(trial: Path, original):
    """Use exactly two archived inputs; every executing grader pin stays strict."""
    def verify(declaration):
        pins = declaration["pins"]
        if not set(map(str, driver.frozen_files())) <= set(pins):
            raise ValueError("declaration omits required source pins")
        exceptions = {}
        for canonical, reason in (
            (driver.NATIVE / "cb.py", "execute exact frozen helper with canonical __file__"),
            (driver.NATIVE.parent / "guest_client.py", "archival run input; not executed by grading"),
        ):
            snapshot = trial / "source-snapshots" / canonical.name
            expected = pins[str(canonical)]
            if snapshot.is_symlink() or driver.digest(snapshot) != expected:
                raise ValueError(f"frozen source snapshot differs: {canonical.name}")
            exceptions[str(canonical)] = {"snapshot": str(snapshot), "sha256": expected, "reason": reason}
        checked = {**declaration, "pins": {name: sha for name, sha in pins.items() if name not in exceptions}}
        original(checked)
        return declaration
    return verify


def load_frozen_helper(trial: Path):
    canonical = driver.NATIVE / "cb.py"
    module = types.ModuleType("large_scale_frozen_cb")
    module.__file__ = str(canonical)
    exec(compile((trial / "source-snapshots/cb.py").read_bytes(), str(canonical), "exec"), module.__dict__)
    return module


def snapshot_exceptions(trial: Path, declaration: dict):
    return {
        str(path): {"snapshot": str(trial / "source-snapshots" / path.name),
                    "sha256": declaration["pins"][str(path)],
                    "use": "frozen executing helper" if path.name == "cb.py" else "archival only; not executed"}
        for path in (driver.NATIVE / "cb.py", driver.NATIVE.parent / "guest_client.py")
    }


def required_inputs(declaration: dict) -> set[str]:
    arm = declaration.get("arm")
    if arm not in ("feature43", "project5") or declaration.get("assignments") != driver.assignments(arm):
        raise ValueError("only the two declared large-scale arms are supported")
    return {"declaration.json", "export/manifest.json", "submissions/receipt.json", "merged-products/merges.json",
            *(f"submissions/{row['agent']}.patch" for row in declaration["assignments"]),
            *(f"merged-products/{name}.patch" for name in driver.PROJECTS)}


def verify_preserved(run: Path, entries: dict, declaration: dict):
    if not required_inputs(declaration) <= set(entries):
        raise ValueError("transfer does not pin every primary input")
    for name, expected in entries.items():
        relative = Path(name)
        if relative.is_absolute() or ".." in relative.parts:
            raise ValueError("unsafe transfer input path")
        path = run / relative
        if path.resolve() != path.absolute() or not path.is_file():
            raise ValueError(f"indirect or missing input: {name}")
        if path.stat().st_size != expected["bytes"] or driver.digest(path) != expected["sha256"]:
            raise ValueError(f"preserved primary input changed: {name}")


def no_writers(cb, run: Path):
    process_list = subprocess.run(["ps", "ax", "-o", "pid=", "-o", "command="],
                                  capture_output=True, text=True, check=True)
    for line in process_list.stdout.splitlines():
        pid, command = line.strip().split(None, 1)
        if int(pid) == os.getpid():
            continue
        writer = ("campaign_grader.py" in command or re.search(r"driver\.py\s+grade\s", command)
                  or "grade_continuation.py" in command)
        implicit_default = "grade_continuation.py" in command and "--run-dir" not in command and run == RUN
        if writer and (str(run) in command or implicit_default):
            raise RuntimeError(f"another grading owner exists: PID {pid}")


def verify_transfer(run: Path, transfer: dict, cb, verifier=None):
    declaration = json.loads((run / "declaration.json").read_text())
    required_inputs(declaration)
    parent_pid = transfer.get("parent_pid")
    if (transfer.get("schema") != "openswarm-large-scale-grade-transfer/1"
            or transfer.get("run") != str(run) or type(parent_pid) is not int or parent_pid <= 0
            or (declaration["arm"] == "feature43" and parent_pid != RETIRED_PID)
            or not transfer.get("parent_identity")
            or any(transfer.get(key) is not True for key in
                   ("retired", "parent_exit_verified", "childless_verified", "grade_outputs_absent"))):
        raise ValueError("reviewed grade ownership transfer is missing or mismatched")
    if cb.process_identity(parent_pid) == transfer["parent_identity"]:
        raise RuntimeError("prior grading owner still exists")
    no_writers(cb, run)
    if any(run.glob("grade-*")) or (run / "graded-result.json").exists():
        raise RuntimeError("existing grading evidence is preserved; no automatic replacement")
    (verifier or driver.verify_declaration_pins)(declaration)
    if not driver.accepted_export(run):
        raise ValueError("accepted replay-matching export required")
    verify_preserved(run, transfer.get("preserved_files") or {}, declaration)


def fresh_inputs(run: Path, declaration: dict, cb, verifier):
    expected = driver.ROOT / ".runs/large-scale-20261114-v3" / FRESH_CONTROL
    if run != expected or declaration.get("arm") != "project5":
        raise ValueError("fresh ownership is restricted to the declared accepted five-worker control")
    required_inputs(declaration)
    verifier(declaration)
    no_writers(cb, run)
    if any(run.glob("grade-*")) or (run / "graded-result.json").exists() or (run / "merged-products").exists():
        raise RuntimeError("fresh grading requires untouched outputs")
    if not driver.accepted_export(run):
        raise ValueError("fresh control must have an accepted replay-matching export")
    # Extraction already completed before native teardown. Do not substitute
    # unauthenticated patches or invent a retired grading process for this arm.
    base_names = {name for name in required_inputs(declaration) if not name.startswith("merged-products/")}
    for name in base_names:
        if not (run / name).is_file() or (run / name).is_symlink():
            raise ValueError(f"fresh primary input missing or indirect: {name}")
    driver.merge_projects(cb, declaration["assignments"], run / "submissions", run / "merged-products", cb.mktasks.catalog())
    entries = {name: {"bytes": (run / name).stat().st_size, "sha256": driver.digest(run / name)}
               for name in required_inputs(declaration)}
    verify_preserved(run, entries, declaration)
    return entries


def admission_allowed(control: Path, disk_root: Path) -> bool:
    policy = json.loads(control.read_text())
    if policy.get("admit_new_jobs") is not True or policy.get("max_total_shared_slots") != 8:
        return False
    # These mirror the established eight-slot continuations, without adopting
    # their cache acceleration or introducing another concurrent grading worker.
    if shutil.disk_usage(disk_root).free < 3 * 1024**3:
        return False
    result = subprocess.run(["memory_pressure"], capture_output=True, text=True, check=True)
    match = re.search(r"System-wide memory free percentage:\s*(\d+)%", result.stdout)
    return bool(match and int(match[1]) >= 25)


def bounded_slot(original_slot, admission, sleep=time.sleep):
    @contextlib.contextmanager
    def slot():
        while True:
            if admission():
                with original_slot():
                    if admission():
                        yield
                        return
            sleep(5)
    return slot


def continue_grade(transfer_path: Path | None, run: Path = RUN, fresh=False):
    run = run.resolve()
    relative = run.relative_to(driver.ROOT / ".runs/large-scale-20261114-v3")
    if len(relative.parts) != 3 or relative.parts[0] not in ("feature43", "project5") or relative.parts[1] != "runs":
        raise ValueError("run is outside the two owned large-scale arms")
    trial = run.parent.parent
    with (trial / "grade-continuation.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        declaration = json.loads((run / "declaration.json").read_text())
        original_verifier = driver.verify_declaration_pins
        verifier = historical_verifier(trial, original_verifier)
        verifier(declaration)
        cb = load_frozen_helper(trial)
        if fresh:
            if transfer_path is not None:
                raise ValueError("fresh ownership cannot assert a retirement transfer")
            preserved = fresh_inputs(run, declaration, cb, verifier)
        else:
            if transfer_path is None:
                raise ValueError("retirement transfer is required")
            transfer = json.loads(transfer_path.read_text())
            verify_transfer(run, transfer, cb, verifier)
            preserved = transfer["preserved_files"]
        attestation = {
            "schema": "openswarm-large-scale-grade-continuation/1", "run": str(run),
            "wrapper_sha256": driver.digest(Path(__file__)),
            "driver_sha256": driver.digest(Path(driver.__file__)),
            "ownership": "fresh-control" if fresh else "retired-owner-transfer",
            "transfer_sha256": driver.digest(transfer_path) if transfer_path else None,
            "preserved_files": preserved, "source_pins": declaration["pins"],
            "snapshot_exceptions": snapshot_exceptions(trial, declaration),
            "scheduling": {"shared_slots": 8, "workers": 1, "min_disk_free_gib": 3,
                           "min_memory_available_pct": 25, "admission_control": str(CONTROL)},
            "grader_commands_unchanged": True, "cache_adoption": False,
        }
        driver.write_json(trial / "grade-continuation-attestation.json", attestation, exclusive=True)
        original_helper, original_slot, original_count = driver.helper, cb.grade_slot, cb.GRADE_SLOTS
        cb.GRADE_SLOTS = 8
        cb.grade_slot = bounded_slot(original_slot, lambda: admission_allowed(CONTROL, cb.P))
        driver.helper = lambda: cb
        driver.verify_declaration_pins = verifier
        try:
            result = driver.grade(run)
            verify_preserved(run, preserved, declaration)
            print(json.dumps(result, indent=2), flush=True)
            return result
        finally:
            driver.helper, cb.grade_slot, cb.GRADE_SLOTS = original_helper, original_slot, original_count
            driver.verify_declaration_pins = original_verifier


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    ownership = parser.add_mutually_exclusive_group(required=True)
    ownership.add_argument("--transfer", type=Path)
    ownership.add_argument("--fresh", action="store_true")
    parser.add_argument("--run-dir", type=Path, default=RUN)
    args = parser.parse_args()
    continue_grade(args.transfer, args.run_dir, args.fresh)


if __name__ == "__main__":
    main()
