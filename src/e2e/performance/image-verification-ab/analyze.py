"""Extract native A/B diagnostics without reading model bodies or secret files."""
from __future__ import annotations

import argparse
from collections import Counter, defaultdict
import hashlib
import json
from pathlib import Path
import re
import statistics


class EvidenceError(ValueError):
    """Only bounded codes are emitted on failure."""


def require(ok, code):
    if not ok:
        raise EvidenceError(code)


def decode(raw):
    def pairs(items):
        result = {}
        for key, value in items:
            require(key not in result, "duplicate_json_key")
            result[key] = value
        return result
    def constant(_):
        raise EvidenceError("nonfinite_json")
    return json.loads(raw, object_pairs_hook=pairs, parse_constant=constant)


class Reader:
    def __init__(self, export, pin):
        self.root = export.resolve()
        self.sources = {}
        self.manifest = self.read("manifest.json", expected=pin)
        require(self.manifest.get("schema") == "openswarm.host.export.v1", "manifest_schema")

    def read(self, name, *, expected=None, lines=False, outside=False):
        path = Path(name).resolve() if outside else (self.root / name).resolve()
        require("bodies" not in path.name and "secrets" not in path.parts
                and path.suffix != ".key", "forbidden_input")
        if not outside:
            require(path.is_relative_to(self.root), "input_outside_export")
            if expected is None:
                expected = self.manifest["files"].get(str(path.relative_to(self.root)))
            require(type(expected) is str and re.fullmatch(r"[a-f0-9]{64}", expected), "missing_hash_pin")
        with path.open("rb") as stream:
            raw = stream.read((16 << 20) + 1)
        require(len(raw) <= 16 << 20, "input_bound")
        sha = hashlib.sha256(raw).hexdigest()
        if expected is not None:
            require(sha == expected, "input_digest_mismatch")
        self.sources[str(path)] = {"sha256": sha, "bytes": len(raw)}
        return [decode(row) for row in raw.splitlines()] if lines else decode(raw)

    def finish(self):
        """Reject inputs changed during extraction; retained pins describe one read."""
        for name, expected in self.sources.items():
            with Path(name).open("rb") as stream:
                raw = stream.read((16 << 20) + 1)
            require(len(raw) == expected["bytes"]
                    and hashlib.sha256(raw).hexdigest() == expected["sha256"], "input_changed")


def interval(start, end):
    if start is None or end is None:
        return None
    require(type(start) is int and type(end) is int, "noninteger_timestamp")
    return end - start


def usable(value):
    return value if value is not None and value >= 0 else None


def distribution(values):
    values = sorted(v for v in values if v is not None)
    if not values:
        return {"n": 0, "min_ms": None, "median_ms": None, "max_ms": None}
    return {"n": len(values), "min_ms": min(values),
            "median_ms": statistics.median(values), "max_ms": max(values)}


def startup_row(guest, start, ready):
    require(start["handle"] == ready["handle"] == guest["handle"], "timing_handle_mismatch")
    require(start["failure"] is None, "start_failed")
    marks = [("registered", start["registered_ms"]), ("permit", start["permit_ms"])]
    marks += start["stages"] + [("running", start["running_ms"])]
    require(len({m[0] for m in marks}) == len(marks), "duplicate_stage")
    raw = {label: interval(before, after)
           for (_, before), (label, after) in zip(marks, marks[1:])}
    sent, replied = guest.get("start_sent_ms"), guest.get("start_replied_ms")
    return {"participant": guest["participant"], "role": guest["role"], "handle": guest["handle"],
            "sent_ms": sent, "replied_ms": replied, "ready_ms": ready["ready_ms"],
            "registered_ms": start["registered_ms"],
            "sent_to_ready_ms": usable(interval(sent, ready["ready_ms"])),
            "sent_to_reply_ms": usable(interval(sent, replied)),
            "registered_to_ready_ms": usable(interval(start["registered_ms"], ready["ready_ms"])),
            "raw_stage_ms": raw, "usable_stage_ms": {k: usable(v) for k, v in raw.items()}}


def startup_summary(rows):
    agents = [r for r in rows if r["role"] == "agent"]
    require(len(agents) == 10, "agent_count")
    require(all(type(r[k]) is int for r in agents for k in ("sent_ms", "replied_ms", "ready_ms")),
            "missing_agent_timestamp")
    first = min(r["sent_ms"] for r in agents)
    ready = max(r["ready_ms"] for r in agents) - first
    replied = max(r["replied_ms"] for r in agents) - first
    require(ready >= 0 and replied >= 0, "negative_primary_interval")
    live = [r for r in rows if r["role"] == "world-live"]
    wider = (usable(interval(live[0]["sent_ms"], max(r["ready_ms"] for r in agents)))
             if len(live) == 1 else None)
    stages = defaultdict(list)
    for row in agents:
        for stage, value in row["usable_stage_ms"].items():
            stages[stage].append(value)
    return {"first_start_to_last_retained_ready_ms": ready,
            "live_world_start_to_last_agent_retained_ready_ms": wider,
            "first_start_to_last_reply_ms": replied,
            "stage_distributions": {k: distribution(v) for k, v in sorted(stages.items())}}


def extract(args):
    reader = Reader(args.export, args.manifest_sha256)
    manifest = reader.manifest
    require(manifest["run_id"] == args.run_id, "run_binding")
    require(manifest.get("missing_paths") == [] and manifest["execution"]["ok"] is True
            and manifest.get("host_cleanup_ok") is True
            and manifest.get("host_cleanup_exit") == 0 and manifest.get("service_stop_exit") == 0,
            "export_failed")
    base = f"tree/var/lib/openswarm/{args.run_id}"
    controller_names = sorted(n for n in manifest["files"]
                              if n.startswith(base + "/controller/evidence/") and n.endswith("/controller.json"))
    require(len(controller_names) == 1, "controller_not_unique")
    controller = reader.read(controller_names[0])
    require(controller["outcome"] == "completed", "controller_failed")
    guests = controller["drive"]["guests"]
    require(len(guests) == 12 and len({g["handle"] for g in guests}) == 12, "guest_cohort")
    by_handle = {g["handle"]: g for g in guests}
    require({g["participant"] for g in guests if g["role"] == "agent"}
            == {f"local/agent-{i}" for i in range(1, 11)}, "agent_identities")
    ready_handles, terminal, episodes = set(), {}, Counter()
    receipt_names = sorted(n for n in manifest["files"]
                           if n.startswith(base + "/evidence/receipts/event-") and n.endswith(".json"))
    for name in receipt_names:
        receipt = reader.read(name)
        require(receipt["run"] == args.run_id, "receipt_run_binding")
        status, fact = receipt["status"], receipt.get("fact") or {}
        handle = status["handle"]
        require(handle in by_handle and status["failure"] is None, "receipt_guest_failure")
        terminal[handle] = status
        if fact.get("k") == "ready":
            require(handle not in ready_handles, "duplicate_ready")
            ready_handles.add(handle)
        if fact.get("k") == "episode" and by_handle[handle]["role"] == "agent":
            require(fact["state"] == "exited" and fact["exit_code"] == 0, "episode_failed")
            episodes[(handle, fact["n"])] += 1
    require(ready_handles == set(by_handle), "ready_fact_missing")
    stop_keys = {"vmm_gone", "cgroup_removed", "jail_removed", "namespace_removed",
                 "uid_claim_released", "uid_processes_gone", "tasks_drained", "transient_files_removed"}
    require(set(terminal) == set(by_handle) and all(s["state"] == "stopped" and s["facts"] == "complete"
            and set(s["readback"] or {}) == stop_keys and all(v is True for v in s["readback"].values())
            for s in terminal.values()), "stop_readback_missing")
    require(episodes == Counter({(g["handle"], n): 1 for g in guests if g["role"] == "agent"
                                 for n in (1, 2, 3)}), "episode_census")
    rows = [startup_row(g, reader.read(f"{base}/evidence/timings/start-{g['handle']}.json"),
                        reader.read(f"{base}/evidence/timings/ready-{g['handle']}.json")) for g in guests]
    startup = startup_summary(rows)
    deployment = reader.read(f"tree/etc/openswarm/deployments/{args.run_id}/deployment.json")
    require(deployment["start_parallel"] == 8, "parallelism_changed")
    replay = reader.read(base + "/witness/replay.json")
    require(replay["match"] is True, "replay_failed")
    inputs = reader.read(base + "/witness/inputs.jsonl", lines=True)
    opened = [r["t"] for r in inputs if r["k"] == "open"]
    closed = [r["t"] for r in inputs if r["k"] == "close"]
    require(len(opened) == len(closed) == 1, "world_interval_missing")
    actions = Counter((r["body"]["a"] for r in inputs if r["k"] == "act"))
    require(actions == {"ping": 3000, "say": 120}, "work_count_mismatch")
    spend = reader.read(base + "/gateway/spend.jsonl", lines=True)
    calls = [r for r in spend if r.get("call") is not None]
    require(300 <= len(calls) <= 360 and len({r["call"] for r in calls}) == len(calls)
            and all(r["model"] == "gpt-6-luna" and r["status"] == 200 for r in calls), "model_census")
    validation = None
    if args.smoke_report:
        report = reader.read(args.smoke_report, outside=True)
        require(report["manifestSha256"] == args.manifest_sha256
                and report["archiveSha256"] == manifest["archive_sha256"] and report["runId"] == args.run_id,
                "smoke_report_binding")
        require(report["native"]["exactAgentEpisodes"] == 30 and report["native"]["stoppedVMs"] == 12
                and all(report["workload"][k] is True for k in ("exactWork", "modelOrderProven", "replayMatch")),
                "smoke_report_failed")
        validation = {"native": {k: report["native"][k] for k in ("exactAgentEpisodes", "stoppedVMs")},
                      "workload": report["workload"]}
    phases = []
    if args.host_receipts:
        for path in sorted(args.host_receipts.glob("*.json")):
            value = reader.read(path, outside=True)
            require(value["run_id"] == args.run_id and value["ok"] is True, "workflow_phase_failed")
            phases.append({"step": value["step"],
                           "elapsed_ms": (value["finished_at"] - value["started_at"]) * 1000})
    invocation = None
    if args.run_record:
        run = reader.read(args.run_record, outside=True)
        require(run["id"] == args.run_id and run["state"] == "completed", "run_record_failed")
        invocation = (run["finished_at"] - run["started_at"]) * 1000
    reader.finish()
    return {"schema": "openswarm.image-verification-ab.trial.v1", "status": "extracted",
            "arm": args.arm, "pair": args.pair, "order": args.order, "run_id": args.run_id,
            "clock": "host Unix milliseconds; Ready diagnostic sampled after durable fact retention",
            "performance_acceptance": False, "manifest_sha256": args.manifest_sha256,
            "pins": {"spec": deployment["spec_digest"], "start_parallel": deployment["start_parallel"],
                     "artifacts": {k: v["sha256"] for k, v in deployment["artifacts"].items()}},
            "startup": startup, "guests": rows,
            "world_open_to_close_ms": usable(interval(opened[0], closed[0])),
            "invocation_ms": invocation, "workflow_phases": phases,
            "model_calls": len(calls), "gateway_handler_ms": distribution([r["ms"] for r in calls]),
            "validation": validation, "sources": reader.sources}


def compare_rows(rows):
    require(len(rows) == 6, "six_trials_required")
    require(all(r["schema"] == "openswarm.image-verification-ab.trial.v1" and r["status"] == "extracted"
                and r["validation"] is not None for r in rows), "unverified_trial")
    require(len({r["run_id"] for r in rows}) == 6, "duplicate_run")
    expected = [(1, "A"), (1, "B"), (2, "B"), (2, "A"), (3, "A"), (3, "B")]
    ordered = sorted(rows, key=lambda r: r["order"])
    require([r["order"] for r in ordered] == list(range(1, 7))
            and [(r["pair"], r["arm"]) for r in ordered] == expected, "allocation_mismatch")
    # Helper and host CLI can differ by treatment. Guest/workload and VM inputs cannot.
    invariant_artifacts = ("kernel", "guest-image", "world-image", "firecracker", "jailer", "ip", "nanocodex", "witness")
    first = rows[0]["pins"]
    for row in rows:
        pins = row["pins"]
        require(pins["spec"] == first["spec"] and pins["start_parallel"] == 8, "spec_mismatch")
        require(all(pins["artifacts"].get(k) == first["artifacts"].get(k) is not None
                    for k in invariant_artifacts), "image_or_runtime_mismatch")
        require(row["clock"] == rows[0]["clock"], "clock_mismatch")
    key = "first_start_to_last_retained_ready_ms"
    pairs = []
    for pair in (1, 2, 3):
        arms = {r["arm"]: r for r in rows if r["pair"] == pair}
        a, b = arms["A"]["startup"][key], arms["B"]["startup"][key]
        require(a > 0 and b >= 0, "invalid_primary")
        pairs.append({"pair": pair, "A_ms": a, "B_ms": b,
                      "saved_ms": a - b, "reduction_percent": (a - b) * 100 / a})
    wider = "live_world_start_to_last_agent_retained_ready_ms"
    wider_pairs = []
    for pair in (1, 2, 3):
        arms = {r["arm"]: r for r in rows if r["pair"] == pair}
        a, b = arms["A"]["startup"].get(wider), arms["B"]["startup"].get(wider)
        wider_pairs.append({"pair": pair, "A_ms": a, "B_ms": b,
                            "saved_ms": a - b if a is not None and b is not None else None})
    return {"schema": "openswarm.image-verification-ab.comparison.v1", "pairs": pairs,
            "wider_startup_pairs": wider_pairs,
            "primary": key, "median_paired_saving_ms": statistics.median(p["saved_ms"] for p in pairs),
            "median_paired_reduction_percent": statistics.median(p["reduction_percent"] for p in pairs),
            "interpretation": "Three paired diagnostic observations; no confidence interval or full performance acceptance",
            "trials": [{k: r[k] for k in ("run_id", "pair", "arm", "order", "manifest_sha256", "startup",
                                          "world_open_to_close_ms", "invocation_ms", "workflow_phases", "model_calls")}
                       for r in ordered]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    one = commands.add_parser("extract")
    one.add_argument("--export", type=Path, required=True)
    one.add_argument("--manifest-sha256", required=True)
    one.add_argument("--run-id", required=True)
    one.add_argument("--arm", choices=("A", "B"), required=True)
    one.add_argument("--pair", type=int, choices=(1, 2, 3), required=True)
    one.add_argument("--order", type=int, choices=range(1, 7), required=True)
    for name in ("smoke-report", "run-record", "host-receipts"):
        one.add_argument("--" + name, type=Path)
    many = commands.add_parser("compare")
    many.add_argument("trials", type=Path, nargs="+")
    for command in (one, many):
        command.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    # Reserve the output before reading so neither success nor failure overwrites evidence.
    with args.output.open("x") as output:
        try:
            result = extract(args) if args.command == "extract" else compare_rows(
                [decode(p.read_bytes()) for p in args.trials])
        except (OSError, ValueError, KeyError, TypeError, RecursionError) as error:
            result = {"status": "failed", "error_type": type(error).__name__,
                      "code": str(error) if isinstance(error, EvidenceError) else "evidence_rejected"}
            json.dump(result, output, indent=2)
            output.write("\n")
            raise SystemExit(1) from None
        json.dump(result, output, indent=2)
        output.write("\n")


if __name__ == "__main__":
    main()
