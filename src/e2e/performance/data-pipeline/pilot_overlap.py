"""Exploratory association of retained native requests and observer intervals.

This cannot qualify instrumentation or infer causality. All twelve instrumented
arms are used; original comparison outcomes remain unchanged. Observer spans
include waits, not continuous CPU activity. Guest timings remain advisory.
"""

import argparse
import hashlib
import json
import math
from pathlib import Path
import statistics


def digest(raw):
    return hashlib.sha256(raw).hexdigest()


def summary(values):
    if not values:
        return {"n": 0, "median_ns": None, "p95_ns": None}
    return {
        "n": len(values),
        "median_ns": statistics.median(values),
        "p95_ns": sorted(values)[math.ceil(len(values) * 0.95) - 1],
    }


def overlaps(start, end, intervals, padding=0):
    return any(start <= high + padding and end >= low - padding for low, high in intervals)


def union_length(intervals, start, end):
    merged = []
    for low, high in sorted((max(start, lo), min(end, hi)) for lo, hi in intervals):
        if high <= low:
            continue
        if merged and low <= merged[-1][1]:
            merged[-1][1] = max(merged[-1][1], high)
        else:
            merged.append([low, high])
    return sum(high - low for low, high in merged)


def analyze(base, pilot_sha):
    pins = {}

    def read(path, expected=None, lines=False):
        raw = path.read_bytes()
        if len(raw) > 64 << 20 or (expected is not None and digest(raw) != expected):
            raise ValueError("input bound or hash mismatch: " + str(path))
        pins[str(path)] = digest(raw)
        return [json.loads(line) for line in raw.splitlines()] if lines else json.loads(raw)

    pilot = read(base / "pilot-result.json", pilot_sha)
    arms = []
    for pair in range(1, 13):
        run = f"metricstrace-p{pair}-on"
        folder = base / "native-comparison" / run
        accepted = read(folder / "accepted.json", pilot["source_receipts"][run]["accepted"])
        if not accepted["accepted"] or accepted["run"] != run or accepted["mode"] != "on":
            raise ValueError("wrong accepted arm")

        def evidence(name, lines=False):
            return read(folder / name, accepted["evidence_sha256"][name], lines)

        render = evidence("diagnostics/render/trace.json")["intervals"]["records"]
        sender = evidence("diagnostics/sender/trace.json")["records"]
        samples = evidence("diagnostics/observer/samples.jsonl", lines=True)
        offsets = [row["at_ns"] - row["mono_ns"] for row in samples]
        if max(offsets) - min(offsets) >= 10_000_000:
            raise ValueError("unstable clock")
        # Millisecond edge timestamps/durations need rounding bounds. Expand the
        # observer envelope by the full observed clock-offset range as well.
        margin = max(row["clock_bracket_ns"] for row in samples) + 1_000_000
        lo, hi = min(offsets) - margin, max(offsets) + margin
        start, end = [round(x * 1e9) for x in accepted["common_window"]]
        sources = {
            "render": (render, "start_ns", "end_ns"),
            "sender": (sender, "started_ns", "ended_ns"),
        }
        intervals = {
            name: [(row[first] + lo, row[last] + hi) for row in rows]
            for name, (rows, first, last) in sources.items()
        }
        costs = {}
        for name, (rows, first, last) in sources.items():
            inner = [r for r in rows if r[first] + lo >= start and r[last] + hi <= end]
            cpu = (
                sum(r["cpu_end_ns"] - r["cpu_acquired_ns"] for r in inner)
                if name == "render"
                else sum(r["user_ns"] + r["system_ns"] for r in inner)
            )
            costs[name] = {
                "fully_contained_intervals": len(inner),
                "cpu_ns": cpu,
                "window_fraction_one_cpu": cpu / (end - start),
                "span_union_fraction": union_length(intervals[name], start, end) / (end - start),
            }
        export = base / "native-host-runs" / run / "export"
        manifest = read(export / "manifest.json", accepted["export_manifest_sha256"])
        tree = f"tree/var/lib/openswarm/{run}/"
        inputs = read(
            export / (tree + "witness/inputs.jsonl"),
            manifest["files"][tree + "witness/inputs.jsonl"],
            True,
        )
        access = read(
            export / (tree + "edge/access.jsonl"),
            manifest["files"][tree + "edge/access.jsonl"],
            True,
        )
        edge = {r["request"]: r for r in access if r.get("path") == "/world/act"}
        timings = {r["agent"]: r["scheduled_response_ns"] for r in accepted["work"]["agents"]}
        groups = {
            f"{name}-{padding}": {"near": [], "far": []}
            for name in intervals
            for padding in (0, 100_000_000)
        }
        calls = []
        for row in inputs:
            if row.get("k") != "act" or row["body"].get("a") != "ping":
                continue
            arrival = edge[row["req"]]
            low, high = (
                arrival["at_ms"] * 1_000_000,
                (arrival["at_ms"] + arrival["ms"] + 2) * 1_000_000,
            )
            if low < start or high > end:
                continue
            latency = timings[row["agent"]][row["body"]["x"]]
            calls.append(latency)
            for name in intervals:
                for padding in (0, 100_000_000):
                    group = "near" if overlaps(low, high, intervals[name], padding) else "far"
                    groups[f"{name}-{padding}"][group].append(latency)
        arms.append(
            {
                "run": run,
                "pair": pair,
                "window_seconds": (end - start) / 1e9,
                "request_summary": summary(calls),
                "observer_cost": costs,
                "associations": {
                    key: {side: summary(values) for side, values in group.items()}
                    for key, group in groups.items()
                },
            }
        )
    return {
        "schema": "openswarm.pilot-overlap-exploration.v1",
        "arms": arms,
        "input_sha256": pins,
        "pilot_result_sha256": pilot_sha,
        "instrumentation_qualified": False,
        "publication_qualified": False,
        "scope": "Exploratory associations in all twelve instrumented arms; no causal attribution",
        "limitations": [
            "Instrumentation validity gate failed; these are not uninstrumented-run timings",
            "Sender spans include network waits and exclude SSH CPU and wrapper startup",
            "Render CPU is request-thread CPU, excludes child processes and other threads",
            "Association uses root edge intervals, not complete guest scheduling/response intervals",
            "Zero and 100ms padding are exploratory sensitivity views, not acceptance tests",
            "Requests and intervals within an arm are not independent replicates",
        ],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", required=True, type=Path)
    parser.add_argument("--pilot-sha256", required=True)
    parser.add_argument("--out", required=True, type=Path)
    args = parser.parse_args()
    result = analyze(args.base, args.pilot_sha256)
    result["analyzer_sha256"] = digest(Path(__file__).read_bytes())
    with args.out.open("x") as stream:
        json.dump(result, stream, indent=2, allow_nan=False)
        stream.write("\n")


if __name__ == "__main__":
    main()
