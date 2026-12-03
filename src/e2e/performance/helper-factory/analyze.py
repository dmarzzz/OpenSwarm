#!/usr/bin/env python3
"""Validate the unchanged startup contract and separate private factory diagnostics."""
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


shared = load("factory_shared_analysis", HERE.parent / "ssh-finalization/analyze.py")
startup, require = shared.startup, shared.require
CLASSES = ("Tool", "Kernel", "Rootfs", "Bundle")
MODES = ("Fresh", "Reused")
OPERATIONS = ("Copy", "SyncBeforeMode", "SetMode", "SyncAfterMode", "Verify", "DirectorySync")
SCHEMA = "openswarm.lifecycle.factory-profile.v1"


def startup_analysis(args):
    controller = shared.driver.controller(args.controller)
    startup.setup_schema = load("factory_frozen_setup_schema",
                                Path(controller["root"]) / "src/host/oswhost/setup_profile.py")
    result = startup.analyze(args)
    result["controller"] = shared.driver.old.pin(args.controller)
    # Current main has the accepted combined controller finalization. This is
    # common pilot instrumentation, not an A/B assignment or a speed claim.
    finalization = shared.finalization(result["setup"]["register"], "B")
    finalization.pop("arm")
    result["registration_finalization"] = finalization
    reader = startup.base.Reader(args.export, args.manifest_sha256)
    result["controller_start"] = shared.controller_start_profiles(reader, args.host_receipts, args.run_id)
    reader.finish()
    result["sources"].update(reader.sources)
    return result


def inventory(config, run_id):
    """Mirror only the serial stage inventory, including the shared digest map."""
    require(config["run"] == run_id and len(config["recipes"]) == 12, "factory_config_binding")
    artifacts = {"Tool": [config[key] for key in ("firecracker", "jailer", "ip")],
                 "Kernel": [config["kernel"]], "Rootfs": [], "Bundle": []}
    seen = set()
    for recipe in config["recipes"]:
        for key, kind in (("rootfs", "Rootfs"), ("bundle", "Bundle")):
            artifact = recipe.get(key)
            require(key == "bundle" or artifact is not None, "factory_rootfs_missing")
            if artifact is not None and artifact["sha256"] not in seen:
                seen.add(artifact["sha256"])
                artifacts[kind].append(artifact)
    result = {}
    for kind, rows in artifacts.items():
        for row in rows:
            startup.spelling(row["sha256"], r"[a-f0-9]{64}", "factory_artifact_digest")
            require(startup.ns(row["max_bytes"]) > 0, "factory_artifact_cap")
        result[kind] = {"count": len(rows), "max_bytes": sum(row["max_bytes"] for row in rows)}
    return result


def exact(value, keys, code):
    require(type(value) is dict and set(value) == set(keys), code)


def factory_profile(summary, checkpoint, final, preparation, expected):
    """All subtractions use the same authenticated helper incarnation's Instant."""
    top = {"schema", "run", "config", "incarnation", "process", "identity_available", "clock",
           "checkpoint_offset_ns", "limits", "queue", "writer", "record"}
    for row in (summary, checkpoint):
        exact(row, top, "factory_schema_fields")
        require(row["schema"] == SCHEMA and row["identity_available"] is True
                and row["clock"] == "process_local_instant", "factory_schema_or_clock")
        require(all(row[key] == final[key] for key in ("run", "config", "incarnation", "process")),
                "factory_process_binding")
        require(row["limits"] == {"queue": 1, "summaries": 1, "checkpoints": 1, "file_bytes": 16384},
                "factory_limits")
        exact(row["queue"], ("offered", "queued", "full", "disconnected"), "factory_queue_fields")
        for value in row["queue"].values():
            startup.ns(value)
        require(row["queue"] == {"offered": 1, "queued": 1, "full": 0, "disconnected": 0}, "factory_queue_loss")
        writer = row["writer"]
        exact(writer, ("summaries_received", "summaries_retained", "summaries_failed", "summaries_capped",
                       "checkpoint_attempted", "checkpoint_retained_before_this_file"), "factory_writer_fields")
        for key in ("summaries_received", "summaries_retained", "summaries_failed", "summaries_capped"):
            startup.ns(writer[key])
        is_checkpoint = row is checkpoint
        require(writer["summaries_received"] == 1 and writer["summaries_retained"] == int(is_checkpoint)
                and writer["summaries_failed"] == writer["summaries_capped"] == 0
                and writer["checkpoint_attempted"] is is_checkpoint
                and writer["checkpoint_retained_before_this_file"] is False, "factory_writer_loss")
    require(checkpoint["record"] == {"type": "checkpoint", "producers_closed": False}, "factory_checkpoint")
    published, checked, closed = (startup.ns(row["checkpoint_offset_ns"]) for row in (summary, checkpoint, final))
    require(published <= checked <= closed, "factory_publication_order")
    record = summary["record"]
    exact(record, ("type", "origin", "intervals", "worker_success", "returned", "overflow", "classes"),
          "factory_summary_fields")
    require(record["type"] == "summary" and record["origin"] == "helper_entry"
            and record["worker_success"] is True and record["returned"] is True
            and record["overflow"] is False, "factory_incomplete")
    intervals = record["intervals"]
    exact(intervals, ("dispatch", "worker", "return_to_async", "enclosing"), "factory_interval_coverage")
    for row in intervals.values():
        exact(row, ("offset_ns", "elapsed_ns", "complete"), "factory_interval_missing")
        startup.interval(row, published)
    dispatch, worker, returned, enclosing = (intervals[key] for key in
                                           ("dispatch", "worker", "return_to_async", "enclosing"))
    require(dispatch["offset_ns"] == enclosing["offset_ns"]
            and dispatch["offset_ns"] + dispatch["elapsed_ns"] == worker["offset_ns"]
            and worker["offset_ns"] + worker["elapsed_ns"] == returned["offset_ns"]
            and sum(row["elapsed_ns"] for row in (dispatch, worker, returned)) == enclosing["elapsed_ns"],
            "factory_interval_sequence")
    duration = startup.interval(preparation)
    require(preparation["offset_ns"] <= enclosing["offset_ns"]
            and enclosing["offset_ns"] + enclosing["elapsed_ns"] <= preparation["offset_ns"] + duration,
            "factory_outside_preparation")
    exact(record["classes"], CLASSES, "factory_class_coverage")
    artifact_sum, operation_sum = 0, 0
    totals = {op: 0 for op in OPERATIONS}
    for kind in CLASSES:
        modes = record["classes"][kind]
        exact(modes, MODES, "factory_mode_coverage")
        count, byte_count = 0, 0
        for mode in MODES:
            aggregate = modes[mode]
            exact(aggregate, ("attempted", "completed", "bytes", "elapsed_ns", "operations"),
                  "factory_aggregate_fields")
            for key in ("attempted", "completed", "bytes", "elapsed_ns"):
                startup.ns(aggregate[key])
            n = aggregate["attempted"]
            require(n == aggregate["completed"], "factory_artifact_incomplete")
            require(n > 0 or aggregate["bytes"] == aggregate["elapsed_ns"] == 0, "factory_empty_aggregate")
            require(n == 0 or aggregate["bytes"] > 0, "factory_missing_bytes")
            count += n
            byte_count += aggregate["bytes"]
            artifact_sum += aggregate["elapsed_ns"]
            exact(aggregate["operations"], OPERATIONS, "factory_operation_coverage")
            subtotal = 0
            used = set(OPERATIONS) if mode == "Fresh" else {"Verify"} | ({"SetMode"} if kind != "Tool" else set())
            for operation, values in aggregate["operations"].items():
                exact(values, ("calls", "completed", "elapsed_ns"), "factory_operation_fields")
                for value in values.values():
                    startup.ns(value)
                calls = n if operation in used else 0
                require(values["calls"] == values["completed"] == calls, "factory_operation_incomplete")
                require(calls > 0 or values["elapsed_ns"] == 0, "factory_empty_operation")
                subtotal += values["elapsed_ns"]
                totals[operation] += values["elapsed_ns"]
            require(subtotal <= aggregate["elapsed_ns"], "factory_operations_outside_artifact")
            operation_sum += subtotal
        require(count == expected[kind]["count"] and byte_count <= expected[kind]["max_bytes"],
                "factory_inventory_mismatch")
    require(artifact_sum <= worker["elapsed_ns"], "factory_artifacts_outside_worker")
    return {"intervals": intervals, "classes": record["classes"], "expected_inventory": expected,
            "operation_totals_ns": totals, "artifact_total_ns": artifact_sum,
            "artifact_nonoperation_ns": artifact_sum - operation_sum,
            "worker_nonartifact_ns": worker["elapsed_ns"] - artifact_sum,
            "preparation_outside_enclosing_ns": duration - enclosing["elapsed_ns"]}


def factory_analysis(args):
    reader = startup.base.Reader(args.export, args.manifest_sha256)
    prior = reader.read(args.startup_analysis, expected=args.startup_sha256, outside=True)
    # Revalidate every old gate against these bytes; a stale derived success is
    # never enough. No new record is fed to the historical v1 validator.
    current = startup_analysis(args)
    require(prior == current, "factory_startup_analysis_changed")
    prefix = f"tree/var/lib/openswarm/{args.run_id}/evidence/timings/"
    def diagnostic(name):
        value = reader.read(name)
        require(reader.sources[str((reader.root / name).resolve())]["bytes"] <= 16384, "factory_file_bound")
        return value
    helper_names = [name for name in reader.manifest["files"] if name.startswith(prefix + "startup-v1-")]
    helper = [diagnostic(name) for name in helper_names]
    final = [row for row in helper if row["record"]["type"] == "final"]
    preparation = [row for row in helper if row["record"].get("stage") == "NativeFactoryLoad"]
    require(len(final) == len(preparation) == 1, "factory_startup_coverage")
    final, preparation = final[0], preparation[0]
    names = [prefix + f"factory-v1-{final['incarnation']}-{kind}.json" for kind in ("summary", "checkpoint")]
    actual = {name for name in reader.manifest["files"] if name.startswith(prefix + "factory-v1-")}
    require(actual == set(names), "factory_file_coverage")
    summary, checkpoint = (diagnostic(name) for name in names)
    config = reader.read(f"tree/etc/openswarm/deployments/{args.run_id}/helper.json")
    result = factory_profile(summary, checkpoint, final, preparation["record"]["interval"], inventory(config, args.run_id))
    require(all(modes["Reused"]["attempted"] == 0 for modes in summary["record"]["classes"].values()),
            "pilot_factory_reused")
    reader.finish()
    result.update(schema="openswarm.helper-factory.analysis.v1", status="extracted", performance_acceptance=False,
                  run_id=args.run_id, manifest_sha256=args.manifest_sha256,
                  controller=current["controller"], process=final["process"], incarnation=final["incarnation"],
                  config=final["config"], sources=reader.sources,
                  limitations="One pilot, no speed claim. Private helper-local Instant diagnostics; no clock alignment. "
                    "Operation totals are nested in artifact and worker spans, never additive with them. "
                    "Copy bytes are observed size, not independent integrity proof. Artifact spans exclude source "
                    "validation/cache lookup; worker remainder includes these, provider setup and overhead. "
                    "The factory checkpoint is a live prefix; the unchanged startup v1 final proves delivery closure.")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("startup", "factory"))
    for name in ("export", "analysis", "host-receipts", "controller", "output"):
        parser.add_argument("--" + name, type=Path, required=True)
    for name in ("manifest-sha256", "run-id", "boot-id"):
        parser.add_argument("--" + name, required=True)
    parser.add_argument("--startup-analysis", type=Path)
    parser.add_argument("--startup-sha256")
    args = parser.parse_args()
    os.umask(0o077)
    try:
        if args.mode == "factory":
            require(args.startup_analysis is not None and args.startup_sha256 is not None, "startup_pin_missing")
        result = startup_analysis(args) if args.mode == "startup" else factory_analysis(args)
    except (shared.driver.old.Refused, ValueError, KeyError, TypeError, OSError, IndexError, AttributeError) as error:
        result = {"schema": "openswarm.helper-factory.failure.v1", "ok": False,
                  "error": str(error) if isinstance(error, (startup.base.EvidenceError, shared.driver.old.Refused))
                  else type(error).__name__}
        with args.output.open("x") as stream:
            json.dump(result, stream, indent=2)
        raise SystemExit(1) from None
    with args.output.open("x") as stream:
        json.dump(result, stream, indent=2)
        stream.write("\n")


if __name__ == "__main__":
    main()
