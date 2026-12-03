#!/usr/bin/env python3
"""Validate complete startup evidence and extract the fixed finalization interval."""
from __future__ import annotations

import argparse
import importlib.util
import json
import os
from pathlib import Path

HERE = Path(__file__).resolve().parent


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


startup = load("ssh_finalization_startup_analysis", HERE.parent / "startup-profile/analyze.py")
driver = load("ssh_finalization_analysis_driver", HERE / "run_trial.py")
require = startup.require
OPERATIONS = {"A": ("register.controller-key", "register.controller-identity", "register.descriptor"),
              "B": ("register.controller-finalize",)}
START_OPERATIONS = {"egress": ("egress.provider",), "execute": (
    "execute.nonroot-check", "execute.config-write", "execute.detached-state", "execute.detached-start")}


def finalization(profile, arm):
    names = OPERATIONS[arm]
    all_names = set(OPERATIONS["A"] + OPERATIONS["B"])
    rows = [row for row in profile["client_actions"] if row["operation"] in all_names]
    require(tuple(row["operation"] for row in rows) == names, "finalization_operation_coverage")
    require(all(row["transport"] == "ssh" and row["outcome"] == "ok" for row in rows), "finalization_request_failed")
    require([row["sequence"] for row in rows] == list(range(rows[0]["sequence"], rows[0]["sequence"] + len(rows))),
            "finalization_sequence_gap")
    for earlier, later in zip(rows, rows[1:]):
        require(earlier["start_offset_ns"] + earlier["elapsed_ns"] <= later["start_offset_ns"],
                "finalization_request_overlap")
    return {"arm": arm, "operations": list(names), "request_count": len(rows),
            "client_request_sum_ns": sum(row["elapsed_ns"] for row in rows),
            "first_start_to_last_end_ns": rows[-1]["start_offset_ns"] + rows[-1]["elapsed_ns"] - rows[0]["start_offset_ns"],
            "registration_elapsed_ns": profile["elapsed_ns"],
            "meaning": "Primary is sum of controller SSH request durations; includes remote work, excludes intervening local gaps"}


def controller_start_profiles(reader, receipt_root, run_id):
    exported = reader.read("setup-profile.json")
    require(exported["schema"] == startup.setup_schema.SCHEMA and exported["source"] == "controller-receipts"
            and exported["sealed"] is False, "controller_start_export_schema")
    result = {}
    for step, filename in (("egress", "08-egress.json"), ("execute", "09-execute.json")):
        receipt = reader.read(receipt_root / filename, outside=True)
        require(receipt["ok"] is True and receipt["run_id"] == run_id and receipt["step"] == step,
                "controller_start_receipt_mismatch")
        profile = receipt["setup_profile"]
        require(profile["schema"] == startup.setup_schema.SCHEMA and profile["source"] == "controller-diagnostics"
                and profile["sealed"] is False and profile["clock"] == "monotonic", "controller_start_schema")
        require(profile["diagnostic_errors"] == profile["dropped_records"] == profile["stderr_at_limit"] == 0
                and profile["remote_coverage"] == "absent" and profile["remote_operations"] == [],
                "controller_start_diagnostic_loss")
        require(exported["phases"][step] == {"coverage": "observed", "ok": True, "profile": profile},
                "controller_start_export_mismatch")
        elapsed = startup.ns(profile["elapsed_ns"])
        require(elapsed <= startup.setup_schema.MAX_NS, "controller_start_duration_bound")
        rows = profile["client_actions"]
        require(tuple(row["operation"] for row in rows) == START_OPERATIONS[step], "controller_start_coverage")
        previous_end = 0
        for sequence, row in enumerate(rows):
            require(type(row["sequence"]) is int and row["sequence"] == sequence
                    and row["outcome"] == "ok" and row["transport"] == "ssh", "controller_start_action")
            start, duration = startup.ns(row["start_offset_ns"]), startup.ns(row["elapsed_ns"])
            require(previous_end <= start and start + duration <= elapsed, "controller_start_interval")
            previous_end = start + duration
        result[step] = profile
    return result


def analyze(args):
    controller = driver.controller(args.controller)
    # The schema belongs to the frozen controller, including the common added
    # fixed labels. Native world/helper validators remain byte-identical.
    startup.setup_schema = load("ssh_finalization_frozen_setup_schema",
                                Path(controller["root"]) / "src/host/oswhost/setup_profile.py")
    result = startup.analyze(args)
    result["controller"] = driver.old.pin(args.controller)
    result["finalization"] = finalization(result["setup"]["register"], args.arm)
    reader = startup.base.Reader(args.export, args.manifest_sha256)
    result["controller_start"] = controller_start_profiles(reader, args.host_receipts, args.run_id)
    reader.finish()
    result["sources"].update(reader.sources)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("export", "analysis", "host-receipts", "controller", "output"):
        parser.add_argument("--" + name, type=Path, required=True)
    for name in ("manifest-sha256", "run-id", "boot-id"):
        parser.add_argument("--" + name, required=True)
    parser.add_argument("--arm", choices=("A", "B"), required=True)
    args = parser.parse_args()
    os.umask(0o077)
    try:
        result = analyze(args)
    except (driver.old.Refused, ValueError, KeyError, TypeError, OSError, IndexError, AttributeError) as error:
        result = {"schema": "openswarm.ssh-finalization.failure.v1", "ok": False,
                  "error": str(error) if isinstance(error, (startup.base.EvidenceError, driver.old.Refused))
                  else type(error).__name__}
        with args.output.open("x") as stream:
            json.dump(result, stream, indent=2)
        raise SystemExit(1) from None
    with args.output.open("x") as stream:
        json.dump(result, stream, indent=2)
        stream.write("\n")


if __name__ == "__main__":
    main()
