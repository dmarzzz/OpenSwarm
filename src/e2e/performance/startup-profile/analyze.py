"""Read pinned private startup diagnostics; never infer missing intervals as zero."""
from __future__ import annotations

import argparse
import importlib.util
import json
from pathlib import Path
import re
import statistics

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("startup_legacy_analysis", HERE.parent / "image-verification-ab/analyze.py")
base = importlib.util.module_from_spec(spec)
spec.loader.exec_module(base)
require = base.require
setup_spec = importlib.util.spec_from_file_location("startup_setup_schema", HERE.parents[2] / "host/oswhost/setup_profile.py")
setup_schema = importlib.util.module_from_spec(setup_spec)
setup_spec.loader.exec_module(setup_schema)

RPC_STAGES = {"prepare", "begin", "encode", "send", "receive", "validate", "complete", "return", "cleanup"}
PREPARATIONS = {"ConfigurationLoad", "StoreOpen", "OwnershipReadback", "NativeFactoryLoad", "Templates", "ServiceAdmission"}
START_STAGES = {"Ownership", "PermitWait", "Starting", "MachineStart", "Running", "TimingWrite",
                "NativeSetup", "NativeReadback", "NativeFacts"}
PROVIDER_STAGES = {"Preflight", "PermitWait", "Claim", "Namespace", "Assets", "ConfigRelay", "PitAcquire", "Spawn", "Verify"}
ROLE = {"agent": "agent", "world-live": "live_world", "world-replay": "replay_world"}
BOOT_ID = r"[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}"


def spelling(value, pattern, code):
    require(type(value) is str and re.fullmatch(pattern, value) is not None, code)
    return value


def ns(value):
    require(type(value) is int and 0 <= value <= 2**64 - 1, "invalid_monotonic_duration")
    return value


def interval(record, end=None):
    require(record["complete"] is True, "incomplete_interval")
    offset, elapsed = ns(record["offset_ns"]), ns(record["elapsed_ns"])
    require(end is None or offset + elapsed <= end, "interval_outside_record")
    return elapsed


def world_profile(record):
    require(record["schema"] == "openswarm.world-startup-profile.v1", "world_schema")
    require(record["startup_complete"] is True and record["startup_failed"] is False
            and record["engine_build_returned"] is True and record["rpc_capture_complete"] is True,
            "world_profile_incomplete")
    require(record["identity_complete"] is True, "world_identity_unavailable")
    process = record["process"]
    require(0 < ns(process["pid"]) <= 2**32 - 1, "world_pid")
    spelling(process["incarnation"], r"[a-f0-9]{32}", "world_incarnation")
    require(record["bounds"] == {"rpc_records": 32, "file_bytes": 32768}
            and 2 <= len(record["rpc"]) <= 32, "world_bounds")
    counts = record["rpc_counts"]
    for value in counts.values():
        ns(value)
    require(counts["full"] == counts["disconnected"] == 0
            and counts["offered"] == counts["queued"] == counts["retained"] == len(record["rpc"]),
            "world_rpc_loss")
    marks = record["markers_ns"]
    order = ["service_entered", "listeners_bound", "guest_slot_bound", "guest_stream_accepted",
             "engine_build_start", "engine_build_end", "api_accept_tasks_spawned"]
    values = [ns(marks[k]) for k in order]
    require(set(marks) == set(order) and values[0] == 0 and values == sorted(values), "world_marker_order")
    durations = {f"{a}_to_{b}": marks[b] - marks[a] for a, b in zip(order, order[1:])}
    rpc = []
    calls = []
    for row in record["rpc"]:
        require(row["outcome"] == "Validated", "startup_rpc_not_validated")
        require(row["operation"] in {"Hello", "Setup", "State", "Scores"}, "unexpected_startup_rpc")
        calls.append(ns(row["call"]))
        stages = row["stages_ns"]
        require(set(stages) == RPC_STAGES and stages["cleanup"] is None
                and all(stages[k] is not None for k in RPC_STAGES - {"cleanup"}), "startup_rpc_stage_missing")
        elapsed = ns(row["elapsed_ns"])
        require(sum(ns(v) for v in stages.values() if v is not None) == elapsed, "startup_rpc_duration_mismatch")
        rpc.append({"call": row["call"], "operation": row["operation"], "elapsed_ns": elapsed, "stages_ns": stages})
    require(calls == sorted(set(calls)), "startup_rpc_call_order")
    require(sum(r["operation"] == "Hello" for r in rpc) == 1
            and sum(r["operation"] == "Setup" for r in rpc) == 1
            and rpc[0]["operation"] == "Hello", "initialization_rpc_missing")
    require(sum(r["elapsed_ns"] for r in rpc) <= marks["engine_build_end"] - marks["engine_build_start"],
            "startup_rpc_outside_build")
    return {"durations_ns": durations, "rpc": rpc, "identity": process, "process": process}


def helper_profile(records, guests, *, run_id, config_digest, boot_id):
    require(0 < len(records) <= 4096 + 8 + 256 + 1, "helper_profile_missing_or_bound")
    spelling(config_digest, r"[a-f0-9]{64}", "helper_config_digest")
    spelling(boot_id, BOOT_ID, "host_boot_id")
    require(len({(r["run"], r["config"], r["incarnation"]) for r in records}) == 1, "helper_incarnation_mismatch")
    for row in records:
        require(row["schema"] == "openswarm.lifecycle.startup-profile.v1" and row["identity_available"] is True,
                "helper_schema_or_identity")
        require(row["process"] == records[0]["process"], "helper_process_changed")
        require(row["run"] == run_id and row["config"] == config_digest, "helper_run_or_config_mismatch")
        require(row["clock"] == "process_local_instant", "helper_clock")
        spelling(row["incarnation"], r"[a-f0-9]{32}", "helper_incarnation")
        ns(row["checkpoint_offset_ns"])
        require(row["limits"] == {"queue": 256, "observations": 4096, "preparations": 8,
                                  "checkpoints": 256, "file_bytes": 16384}, "helper_bounds")
    process = records[0]["process"]
    require(process["boot_id"] == boot_id and 0 < ns(process["pid"]) <= 2**32 - 1
            and ns(process["start_ticks"]) > 0, "helper_process_binding")
    finals = [r for r in records if r["record"]["type"] == "final"]
    require(len(finals) == 1, "helper_final_missing")
    final = finals[0]
    require(final["record"]["producers_closed"] is True and final["record"]["delivery_complete"] is True,
            "helper_delivery_incomplete")
    require(final["record"]["daemon"] == "returned", "helper_daemon_failed")
    require(all(row["checkpoint_offset_ns"] <= final["checkpoint_offset_ns"] for row in records),
            "helper_record_after_final")
    for kind in ("Start", "Ready"):
        counts = final["queue"][kind]
        for value in counts.values():
            ns(value)
        require(counts["offered"] == counts["queued"] == len(guests)
                and counts["full"] == counts["disconnected"] == 0, "helper_queue_loss")
    writer = final["writer"]
    require(writer["kind_order"] == ["Start", "Ready"]
            and writer["retained"] == writer["received"] == [len(guests), len(guests)]
            and writer["failed"] == writer["capped"] == [0, 0]
            and writer["publication_failures"] == writer["preparations_failed"]
            == writer["preparations_queue_lost"] == 0, "helper_writer_loss")
    require(writer["preparations_received"] == writer["preparations_retained"] == len(PREPARATIONS),
            "helper_preparation_loss")
    require(writer["checkpoint_limit_reached"] is False
            and writer["checkpoints_attempted"] == writer["checkpoints_retained_before_this_file"]
            == sum(r["record"]["type"] == "checkpoint" for r in records), "helper_checkpoint_loss")
    seen = {}
    preparations = {}
    expected = {g["handle"]: g for g in guests}
    require(len(expected) == len(guests) == 12, "unexpected_cohort")
    for handle in expected:
        spelling(handle, r"[a-f0-9]{32}", "guest_handle")
    for item in records:
        row = item["record"]
        require(row["type"] in {"preparation", "observation", "checkpoint", "final"}, "helper_record_type")
        if row["type"] == "preparation":
            require(row["stage"] not in preparations, "duplicate_preparation")
            require(row["origin"] == "helper_entry", "preparation_origin")
            preparations[row["stage"]] = interval(row["interval"], item["checkpoint_offset_ns"])
        if row["type"] != "observation":
            continue
        handle, kind = row["handle"], row["kind"]
        require(handle in expected and kind in ("Start", "Ready") and (handle, kind) not in seen,
                "helper_handle_or_duplicate")
        require(row["outcome"] == {"Start": "Running", "Ready": "ReadyRetained"}[kind], "helper_startup_failed")
        require(row["role"] == ROLE[expected[handle]["role"]] and row["warm"] is False
                and row["cancellation_requested"] is False, "helper_guest_binding")
        require(row["origin"] == "handle_registration" and row["cleanup"] == "NotEntered"
                and row["cleanup_retained"] is None, "helper_observation_disposition")
        origin, end = ns(row["registration_offset_ns"]), ns(row["end_offset_ns"])
        require(origin + end <= item["checkpoint_offset_ns"], "helper_observation_after_publication")
        require(set(row["helper"]) == (START_STAGES if kind == "Start" else {"ReadyValidation", "ReadyRetention"}),
                "helper_stage_coverage")
        for value in row["helper"].values():
            interval(value, end)
        provider = row["provider"]
        require(provider["cleanup"] == "NotEntered" and provider["coverage"] == ("Cold" if kind == "Start" else None)
                and set(provider["stages"]) == (PROVIDER_STAGES if kind == "Start" else set()),
                "provider_stage_coverage")
        for value in provider["stages"].values():
            interval(value, end)
        seen[handle, kind] = row
    require(set(seen) == {(h, k) for h in expected for k in ("Start", "Ready")}, "helper_cohort_incomplete")
    require(set(preparations) == PREPARATIONS, "helper_preparation_incomplete")
    rows = []
    for handle, guest in expected.items():
        start, ready = seen[handle, "Start"], seen[handle, "Ready"]
        origin = ns(start["registration_offset_ns"])
        require(ready["registration_offset_ns"] == origin, "handle_origin_changed")
        retention = ready["helper"]["ReadyRetention"]
        retained = origin + ns(retention["offset_ns"]) + interval(retention)
        rows.append({"handle": handle, "role": guest["role"], "registered_ns": origin,
                     "retained_ready_ns": retained,
                     "ready_validation_ns": interval(ready["helper"]["ReadyValidation"]),
                     "ready_retention_ns": interval(retention),
                     "start_stages_ns": {k: interval(v) for k, v in start["helper"].items()},
                     "provider_stages_ns": {k: interval(v) for k, v in start["provider"]["stages"].items()}})
    agents = [r for r in rows if r["role"] == "agent"]
    live = [r for r in rows if r["role"] == "world-live"]
    require(len(agents) == 10 and len(live) == 1
            and sum(r["role"] == "world-replay" for r in rows) == 1, "unexpected_cohort")
    return {"preparation_ns": preparations, "guests": rows, "process": final["process"],
            "agent_registration_to_last_retained_ready_ns": max(r["retained_ready_ns"] for r in agents)
                - min(r["registered_ns"] for r in agents),
            "live_world_registration_to_last_agent_ready_ns": max(r["retained_ready_ns"] for r in agents)
                - live[0]["registered_ns"],
            "median_ready_retention_ns": statistics.median(r["ready_retention_ns"] for r in agents)}


def setup_profiles(reader, root, run_id):
    result = {}
    exported = reader.read("setup-profile.json")
    require(exported["schema"] == setup_schema.SCHEMA and exported["source"] == "controller-receipts"
            and exported["sealed"] is False, "setup_export_schema")
    required_remote = {"transfer": {"kit.verify"}, "prepare": {"kit.prepare"},
                       "register": setup_schema.REMOTE_OPERATIONS - {"kit.prepare"}}
    expected_failed = {"prepare.incomplete", "prepare.exists", "register.exists"}
    for name, step in (("05-transfer.json", "transfer"), ("06-prepare.json", "prepare"), ("07-register.json", "register")):
        receipt = reader.read(root / name, outside=True)
        require(receipt["ok"] is True and receipt["run_id"] == run_id and receipt["step"] == step, "setup_failed_or_mismatch")
        profile = receipt.get("setup_profile")
        require(profile and profile["schema"] == "openswarm.host.setup-profile.v1", "setup_profile_missing")
        require(profile["diagnostic_errors"] == profile["dropped_records"] == profile["stderr_at_limit"] == 0
                and profile["remote_coverage"] == "observed", "setup_profile_loss")
        phase = exported["phases"][step]
        require(phase["ok"] is True and phase["coverage"] == "observed" and phase["profile"] == profile,
                "setup_export_mismatch")
        require(profile["source"] == "controller-diagnostics" and profile["sealed"] is False
                and profile["clock"] == "monotonic", "setup_profile_scope")
        elapsed = ns(profile["elapsed_ns"])
        require(elapsed <= setup_schema.MAX_NS and 0 < len(profile["client_actions"]) <= setup_schema.LIMIT
                and 0 < len(profile["remote_operations"]) <= setup_schema.LIMIT, "setup_profile_bounds")
        for sequence, row in enumerate(profile["client_actions"]):
            require(type(row["sequence"]) is int and row["sequence"] == sequence
                    and row["operation"] in setup_schema.CLIENT_OPERATIONS and row["operation"].startswith(step + ".")
                    and row["transport"] in {"ssh", "local", "simulated"}, "setup_action_binding")
            require(row["outcome"] == "ok" or row["outcome"] == "failed" and row["operation"] in expected_failed,
                    "setup_operation_failed")
            require(ns(row["start_offset_ns"]) + ns(row["elapsed_ns"]) <= elapsed, "setup_action_outside_phase")
        for row in profile["remote_operations"]:
            require(row["outcome"] == "ok", "setup_operation_failed")
            sequence = row["client_sequence"]
            require(type(sequence) is int and 0 <= sequence < len(profile["client_actions"])
                    and row["operation"] in setup_schema.REMOTE_OPERATIONS, "setup_remote_binding")
            parent = profile["client_actions"][sequence]
            expected_parent = (step + ".verify" if row["operation"] == "kit.verify"
                               else "prepare.native" if row["operation"] == "kit.prepare" else "register.bootstrap")
            require(parent["operation"] == expected_parent and parent["outcome"] == "ok", "setup_remote_parent")
            require(ns(row["elapsed_ns"]) <= parent["elapsed_ns"], "setup_remote_duration")
        require(required_remote[step] <= {r["operation"] for r in profile["remote_operations"]}, "remote_profile_missing")
        result[step] = profile
    return result


def analyze(args):
    reader = base.Reader(args.export, args.manifest_sha256)
    require(reader.manifest["run_id"] == args.run_id, "export_run_mismatch")
    require(reader.manifest.get("missing_paths") == [] and reader.manifest["execution"]["ok"] is True
            and reader.manifest.get("host_cleanup_ok") is True
            and reader.manifest.get("host_cleanup_exit") == 0 and reader.manifest.get("service_stop_exit") == 0,
            "export_failed")
    prior = reader.read(args.analysis, outside=True)
    require(prior["run_id"] == args.run_id and prior["manifest_sha256"] == args.manifest_sha256,
            "analysis_export_mismatch")
    require(prior["schema"] == "openswarm.image-verification-ab.trial.v1" and prior["status"] == "extracted"
            and prior["validation"] is not None, "prior_analysis_unverified")
    prefix = f"tree/var/lib/openswarm/{args.run_id}/"
    def diagnostic(name, bound):
        value = reader.read(name)
        require(reader.sources[str((reader.root / name).resolve())]["bytes"] <= bound, "diagnostic_file_bound")
        return value
    world = diagnostic(prefix + "world/startup-profile.json", 32768)
    names = [name for name in sorted(reader.manifest["files"])
             if name.startswith(prefix + "evidence/timings/startup-v1-") and name.endswith(".json")]
    require(0 < len(names) <= 4096 + 8 + 256 + 1, "helper_file_bound")
    records = [diagnostic(name, 16384) for name in names]
    receipt_names = sorted(name for name in reader.manifest["files"]
                           if name.startswith(prefix + "evidence/receipts/event-") and name.endswith(".json"))
    require(receipt_names, "lifecycle_receipt_missing")
    receipt = reader.read(receipt_names[0])
    require(receipt["run"] == args.run_id, "receipt_run_mismatch")
    result = {"schema": "openswarm.startup-profile.analysis.v1", "run_id": args.run_id,
              "status": "extracted", "performance_acceptance": False,
              "manifest_sha256": args.manifest_sha256, "world": world_profile(world),
              "helper": helper_profile(records, prior["guests"], run_id=args.run_id,
                                       config_digest=receipt["config"], boot_id=args.boot_id),
              "setup": setup_profiles(reader, args.host_receipts, args.run_id),
              "legacy_startup": prior["startup"],
              "limitations": "Private diagnostics, not PERF_DATA acceptance. Nested intervals overlap; clocks are not aligned. "
                  "World process identity is PID plus random incarnation, bound to the run by export provenance. "
                  "API marker means tasks spawned, not first accept. Helper timing begins after handle allocation. "
                  "Shell spans include clock-helper overhead; SSH client spans include remote work."}
    reader.finish()
    result["sources"] = reader.sources
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("export", "analysis", "host-receipts", "output"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--manifest-sha256", required=True)
    parser.add_argument("--run-id", required=True)
    parser.add_argument("--boot-id", required=True)
    args = parser.parse_args()
    try:
        result = analyze(args)
    except (ValueError, KeyError, TypeError, OSError, IndexError, AttributeError) as error:
        result = {"schema": "openswarm.startup-profile.failure.v1", "ok": False,
                  "error": str(error) if isinstance(error, base.EvidenceError) else type(error).__name__}
        with args.output.open("x") as stream:
            json.dump(result, stream, indent=2)
        raise SystemExit(1) from None
    with args.output.open("x") as stream:
        json.dump(result, stream, indent=2)
        stream.write("\n")


if __name__ == "__main__":
    main()
