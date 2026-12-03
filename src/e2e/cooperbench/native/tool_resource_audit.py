#!/usr/bin/env python3
"""Read recorded tool results for resource signals; never execute submitted code.

Results are candidates for inspection, not judgments about experiment validity.
Repeated conversation history is deduplicated by agent and function call ID.
Only actual function outputs are searched, never prompts or generated commands.
"""
from __future__ import annotations

import argparse
import json
import re
from pathlib import Path

from evidence_io import open_text

RESOURCE_SIGNAL = re.compile(
    r"no space left|\benospc\b|out of diskspace|disk quota exceeded|disk full|"
    r"errno 28|out of memory|cannot allocate memory|\bMemoryError\b|"
    r"oom.kill|resource temporarily unavailable|too many open files",
    re.IGNORECASE,
)


def audit_run(run_path):
    """Return evidence coverage and visible resource-signal candidates."""
    run = Path(run_path).resolve()
    record = json.loads((run / "run.json").read_text())
    root = run / "export/tree/var/lib/openswarm" / run.name
    requests, outputs = {}, {}
    body_calls, body_truncations = set(), 0
    with open_text(root / "gateway/bodies.jsonl", allow_gzip=True) as stream:
        for line in stream:
            body = json.loads(line)
            if body["call"] in body_calls:
                raise ValueError("duplicate gateway call record")
            body_calls.add(body["call"])
            truncation = body.get("truncated") or {}
            body_truncations += any(truncation.get(k) is not False for k in ("request", "response"))
            request, response = body.get("requestBody"), body.get("responseBody")
            if not isinstance(request, dict):
                raise ValueError("unsupported request body; coverage is unknown")
            if not isinstance(request.get("input"), list):
                raise ValueError("unsupported request input; coverage is unknown")
            if isinstance(response, dict):
                for item in response.get("output") or []:
                    if item.get("type") == "function_call":
                        key = (body["agent"], item["call_id"])
                        requests[key] = item
            for item in request.get("input") or []:
                if not isinstance(item, dict) or item.get("type") != "function_call_output":
                    continue
                key = (body["agent"], item["call_id"])
                value = json.loads(item["output"])
                if not isinstance(value, dict) or not isinstance(value.get("output"), str):
                    raise ValueError("unsupported function output; coverage is unknown")
                if key in outputs and outputs[key][1] != value:
                    raise ValueError("repeated function output changed")
                outputs.setdefault(key, (body["call"], value))

    candidates, timeouts, truncated = [], 0, 0
    for (agent, call_id), (first_seen, output) in outputs.items():
        timeouts += output.get("timed_out") is True
        truncated += output.get("truncated") is True
        matches = [line for line in output["output"].splitlines() if RESOURCE_SIGNAL.search(line)]
        if not matches:
            continue
        function = requests.get((agent, call_id), {})
        arguments = json.loads(function.get("arguments", "{}"))
        candidates.append({
            "agent": agent,
            "call_id": call_id,
            "first_seen_gateway_call": first_seen,
            "command_prefix": arguments.get("command", "")[:180],
            "exit_code": output.get("exit_code"),
            "timed_out": output.get("timed_out"),
            "tool_output_truncated": output.get("truncated"),
            "visible_matching_lines": len(matches),
            "matching_line_samples": [line[:400] for line in matches[:5]],
        })

    episodes = []
    for path in sorted((root / "evidence/receipts").glob("*.json")):
        receipt = json.loads(path.read_text())
        fact = receipt.get("fact") or {}
        if receipt.get("status", {}).get("role") == "agent" and fact.get("k") == "episode":
            episodes.append({
                "receipt": path.name,
                **{k: fact.get(k) for k in (
                    "state", "exit_code", "signal", "peak_mem_bytes", "oom_kills", "pids_max_events",
                )},
            })
    missing = sorted(set(requests) - set(outputs))
    unmatched = sorted(set(outputs) - set(requests))
    expected = (record.get("results") or {}).get("calls")
    complete = (
        record.get("state") == "completed"
        and len(body_calls) == expected
        and not body_truncations
        and not missing
        and not unmatched
        and len(episodes) == record.get("agents")
    )
    return {
        "run": run.name,
        "path": str(run),
        "state": record.get("state"),
        "coverage_complete": complete,
        "gateway_records": len(body_calls),
        "expected_gateway_records": expected,
        "truncated_or_unmarked_gateway_records": body_truncations,
        "requested_tools": len(requests),
        "unique_observed_tool_outputs": len(outputs),
        "missing_tool_outputs": [{"agent": a, "call_id": c} for a, c in missing],
        "outputs_without_recorded_request": [{"agent": a, "call_id": c} for a, c in unmatched],
        "tool_timeouts": timeouts,
        "truncated_tool_outputs": truncated,
        "resource_signal_candidates": candidates,
        "agent_episodes": episodes,
        "limitations": [
            "Signals need contextual review; a source-file read can contain an error string.",
            "Truncated tool outputs can hide signals even when gateway coverage is complete.",
            "A tool timeout or signal 9 alone does not establish OOM; inspect episode receipts.",
            "No observed signal does not establish unlimited resources or explain score differences.",
        ],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("runs", nargs="+", type=Path)
    args = parser.parse_args()
    rows, failed = [], False
    for path in args.runs:
        try:
            rows.append(audit_run(path))
        except (OSError, ValueError, KeyError, TypeError, AttributeError) as error:
            rows.append({"run": path.name, "coverage_complete": False, "error": str(error)})
            failed = True
    print(json.dumps(rows, indent=2))
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
