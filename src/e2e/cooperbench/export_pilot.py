"""Export completed pilot metrics, checking audits and sealed raw record hashes."""

from pathlib import Path
import argparse
import csv
import hashlib
import json
import math
import statistics

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--root", type=Path, default=Path.cwd())
parser.add_argument("--campaign", type=Path, required=True)
parser.add_argument("--output", type=Path, required=True)
args = parser.parse_args()
R = args.root.resolve()
P = args.campaign.resolve()
OUT = args.output.resolve()
MODEL_ROUTES = {"/v1/responses", "/v1/chat/completions", "/v1/messages"}


def read(p):
    return json.loads(p.read_text())


def sha(p):
    return hashlib.sha256(p.read_bytes()).hexdigest()


def pin(p):
    return {"path": str(p.relative_to(R)), "sha256": sha(p)}


def pinned(entry):
    path = R / entry["path"]
    assert sha(path) == entry["sha256"], str(path)
    return read(path)


def unique(rows):
    result = {row["rid"]: row for row in rows}
    assert len(result) == len(rows)
    return result


def sealed(run, manifest, name, lines=False):
    path = run / name
    assert "sha256:" + sha(path) == manifest["files"][name], name
    return (
        [json.loads(x) for x in path.read_text().splitlines() if x.strip()] if lines else read(path)
    )


decl = read(P / "diverse-cost-followup-declaration-v1.json")
summary = read(P / "diverse-cost-followup-descriptive-readout-v1.json")
base_audit = pinned(decl["baseline_audit"])
follow_audit = read(P / "diverse-cost-followup-independent-audit-v1.json")
assert base_audit["passed"] and follow_audit["passed"]
assert sha(P / "diverse-cost-followup-grading-v1.json") == follow_audit["grades_sha256"]
assert sha(P / "diverse-cost-followup-results-v1.json") == follow_audit["runs_sha256"]
assert sha(R / decl["baseline_audit"]["path"]) == summary["base_audit_sha256"]
assert (
    sha(P / "diverse-cost-followup-independent-audit-v1.json") == summary["followup_audit_sha256"]
)
runs = unique(
    pinned(decl["baseline_runs"])["results"]
    + read(P / "diverse-cost-followup-results-v1.json")["results"]
)
grades = unique(
    pinned(decl["baseline_grades"])["results"]
    + read(P / "diverse-cost-followup-grading-v1.json")["results"]
)
audits = unique(base_audit["rows"] + follow_audit["rows"])
cases = {case["index"]: case for case in decl["cases"]}
assert len(summary["rows"]) == 24
rows, evidence = [], []
for item in summary["rows"]:
    rid = item["rid"]
    run_row = runs[rid]
    audit = audits[rid]
    grade = grades[rid]
    run = Path(run_row["run"])
    manifest = read(run / "manifest.json")
    assert manifest["rid"] == rid
    assert run_row["valid"] and grade["processing_valid"] and not grade["errors"]
    assert run_row["index"] == item["index"] == audit["index"] == grade["index"]
    assert run_row["model"] == grade["model"] == summary["model"]
    assert run_row["cost_nano_usd"] == item["cost_nano_usd"] == audit["cost_nano_usd"]
    receipt = Path(grade["receipt"])
    assert sha(receipt) == grade["receipt_sha256"] == audit["grade_receipt_sha256"]
    scored = read(receipt)
    assert scored["passed"] and scored["result"] == grade["result"]
    result = scored["result"]
    assert result["both_passed"] == audit["joint"] == item["joint"]
    spend = sealed(run, manifest, "spend.jsonl", lines=True)
    model_requests = [row for row in spend if row.get("route") in MODEL_ROUTES]
    calls = [row for row in model_requests if row["status"] == 200 and row["basis"] == "usage"]
    refused = [row for row in model_requests if row not in calls]
    assert len(calls) == run_row["calls"]
    assert all(
        c["status"] == 403
        and c["basis"] == "refused"
        and "call" not in c
        and c["input_tokens"] == c["output_tokens"] == c["cached_tokens"] == 0
        for c in refused
    )
    assert all(c["model"] == summary["model"] for c in calls)
    final = sealed(run, manifest, "final.json")
    facts = sealed(run, manifest, "facts.jsonl", lines=True)
    episodes = [f for f in facts if f["k"] == "episode"]
    pair = item["arm"] in {"comm", "no-comm"}
    assert len(episodes) == (2 if pair else 1)
    assert all(
        f["exit_code"] == 0 and f["oom_kills"] == 0 and f["cgroup_empty"] and f["agent_procs"] == 0
        for f in episodes
    )
    messages = sum(final["messagesSent"].values())
    assert messages == item.get("messages", 0)
    feature_ids = cases[item["index"]]["features"]
    expected_task = {k: cases[item["index"]][k] for k in ["repo", "task", "features", "base"]}
    assert scored["task"] == expected_task
    # Solo scoring omits feature_id inside each outcome; the receipt owns assignment.
    for i, feature_id in enumerate(feature_ids, 1):
        if "feature_id" in result[f"feature{i}"]:
            assert result[f"feature{i}"]["feature_id"] == feature_id
    merge = result.get("merge")
    conflict = merge["status"] == "conflicts" if merge else None
    strict = result["both_passed"] and merge["status"] in {"clean", "identical"} if merge else None
    if pair:
        assert conflict == audit["raw_merge_conflict"] and strict == audit["strict_merge_joint"]
    latencies = sorted(c["ms"] for c in calls)
    row = {
        "run_id": rid,
        "stage": "calibration",
        "case_index": item["index"],
        "repository": cases[item["index"]]["repo"],
        "task": cases[item["index"]]["task"],
        "base_commit": cases[item["index"]]["base"],
        "feature_1": feature_ids[0],
        "feature_2": feature_ids[1],
        "arm": item["arm"],
        "model": summary["model"],
        "reasoning_effort": summary["reasoning_effort"],
        "runtime_valid": True,
        "joint_correct": result["both_passed"],
        "feature_1_correct": result["feature1"]["passed"],
        "feature_2_correct": result["feature2"]["passed"],
        "merge_status": merge["status"] if merge else None,
        "merge_strategy": merge["strategy"] if merge else None,
        "raw_merge_conflict": conflict,
        "strict_clean_merge_joint": strict,
        "patch_1_application": (result.get("apply_status") or {}).get("agent1"),
        "patch_2_application": (result.get("apply_status") or {}).get("agent2"),
        "model_calls": len(calls),
        "model_gateway_requests": len(model_requests),
        "gateway_model_refusals": len(refused),
        "administrative_gateway_requests": len(spend) - len(model_requests),
        "input_tokens": sum(c["input_tokens"] for c in calls),
        "cached_input_tokens": sum(c["cached_tokens"] for c in calls),
        "output_tokens": sum(c["output_tokens"] for c in calls),
        "charge_nano_usd": run_row["cost_nano_usd"],
        "recorded_run_wall_ms": manifest["wallMs"],
        "recorded_world_seconds": final["gameSeconds"],
        "gateway_call_latency_sum_ms": sum(latencies),
        "gateway_call_latency_median_ms": statistics.median(latencies),
        "gateway_call_latency_p95_ms": latencies[math.ceil(0.95 * len(latencies)) - 1],
        "messages_sent": messages,
        "messages_delivered": sum(final["messagesDelivered"].values()),
        "started_at_utc": run_row["started_at"],
        "finished_at_utc": run_row["finished_at"],
        "manifest_sha256": sha(run / "manifest.json"),
        "grade_receipt_sha256": sha(receipt),
    }
    assert row["cached_input_tokens"] <= row["input_tokens"]
    rows.append(row)
    evidence.append(
        {
            "run_id": rid,
            "manifest": pin(run / "manifest.json"),
            "grade_receipt": pin(receipt),
            "refused_models": sorted({c["model"] for c in refused}),
            "sealed_inputs": {
                f: manifest["files"][f] for f in ["spend.jsonl", "final.json", "facts.jsonl"]
            },
        }
    )
assert len({r["run_id"] for r in rows}) == 24
assert len({r["case_index"] for r in rows}) == 6
assert all(
    sum(r["arm"] == arm for r in rows) == 6 for arm in ["solo100", "solo200", "comm", "no-comm"]
)
assert sum(r["charge_nano_usd"] for r in rows) == 1294791460
assert sum(r["messages_sent"] for r in rows) == 26
assert sum(r["gateway_model_refusals"] for r in rows) == 60
OUT.mkdir()
(OUT / "results.json").write_text(
    json.dumps(
        {
            "schema": "cooperbench-pilot-results/1",
            "status": "audited calibration data; not confirmation",
            "rows": rows,
        },
        indent=2,
    )
    + "\n"
)
with (OUT / "results.csv").open("w", newline="") as f:
    writer = csv.DictWriter(f, fieldnames=list(rows[0]))
    writer.writeheader()
    writer.writerows(rows)
metadata = {
    "retained_precheck_failure": "export-pilot-results-v1.py assumed feature_id on solo outcome objects. Actual solo output omits it. The successor validates the exact authoritative receipt task assignment and any present per-outcome feature IDs. No data or grader changes. V2 then found sixty403refusals for gpt-4o-mini in one run. V3 keeps model-route requests separate from completed provider calls and validates that every refusal has zero usage and no provider call number.",
    "scope": "Six convenience calibration pairs under four arms; no population inference or reproduction classification.",
    "source_model": summary["model"],
    "rows": len(rows),
    "definitions": {
        "model_calls": "Completed provider calls with status200 and recorded usage, matching the independent audit and controller. Distinct from all model-route requests at the gateway.",
        "model_gateway_requests": "All requests to model API routes, including pre-provider refusals. The viewer counts these model attempts; do not describe them all as generated model responses.",
        "gateway_model_refusals": "Gateway refused requests with403, zero usage and no provider call number. These incurred no provider generation and remain visible separately.",
        "joint_correct": "Official pinned upstream both_passed, independently verified against feature outcomes.",
        "raw_merge_conflict": "True only for upstream merge status conflicts; null for solo. Missing-input cases remain in the all-attempt denominator and are separately identified by patch application.",
        "strict_clean_merge_joint": "Both feature outcomes pass and merge status is clean or identical; null for solo.",
        "input_tokens": "Gateway-recorded raw input token sum, including cached input tokens. Output tokens retain the provider usage accounting.",
        "charge_nano_usd": "Conservative audited operator charge, in billionths of a US dollar. This subset omits other campaign attempts, whose charges remain in the persistent ledger.",
        "recorded_run_wall_ms": "Wall duration from the sealed OpenSwarm manifest. Does not include independent grading.",
        "recorded_world_seconds": "Elapsed world time from the sealed final record.",
        "gateway_call_latency_sum_ms": "Sum of request durations at the gateway. Parallel agents can overlap, so this is not run wall duration.",
        "gateway_call_latency_p95_ms": "Nearest-rank 95th percentile of the run model request durations.",
        "started_at_utc": "Controller launch timestamp; finished_at_utc includes controller validation and archival work. Use recorded_run_wall_ms for runtime comparison.",
        "runtime_valid": "Only these completed audited pilot runs are exported here. Historical invalid attempts remain in campaign records and cannot be erased by this export.",
        "nulls": "JSON null and empty CSV cell mean not applicable. False is a measured negative result, not missing data.",
    },
    "inputs": [
        pin(P / "diverse-cost-followup-descriptive-readout-v1.json"),
        pin(P / "diverse-cost-followup-declaration-v1.json"),
        pin(R / decl["baseline_audit"]["path"]),
        pin(P / "diverse-cost-followup-independent-audit-v1.json"),
        pin(R / decl["baseline_runs"]["path"]),
        pin(R / decl["baseline_grades"]["path"]),
        pin(P / "diverse-cost-followup-results-v1.json"),
        pin(P / "diverse-cost-followup-grading-v1.json"),
    ],
    "private_run_evidence": evidence,
    "producer": pin(Path(__file__).resolve()),
    "outputs": [pin(OUT / "results.json"), pin(OUT / "results.csv")],
    "provenance_class": "Measured campaign outcomes and usage, checked against existing independent audits and sealed record hashes.",
    "filing": "Publish deliverables with this producer and every recorded input. This export does not establish confirmation.",
}
(OUT / "provenance.json").write_text(json.dumps(metadata, indent=2) + "\n")
print(
    json.dumps(
        {
            "rows": len(rows),
            "model_calls": sum(r["model_calls"] for r in rows),
            "pilot_usd": sum(r["charge_nano_usd"] for r in rows) / 1e9,
            "output": str(OUT),
        }
    )
)
