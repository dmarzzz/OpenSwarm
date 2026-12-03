"""Recompute descriptive pilot counts from the portable CSV using only Python."""

import argparse
import csv
import json
from pathlib import Path


def boolean(value):
    if value not in {"True", "False"}:
        raise ValueError(f"Expected a recorded boolean, got {value!r}")
    return value == "True"


def summarize(path):
    with path.open(newline="") as stream:
        rows = list(csv.DictReader(stream))
    arms = ("solo100", "no-comm", "comm", "solo200")
    if len({row["run_id"] for row in rows}) != len(rows):
        raise ValueError("Duplicate run IDs")
    blocks = {}
    for row in rows:
        if row["stage"] != "calibration" or not boolean(row["runtime_valid"]):
            raise ValueError("This analysis accepts completed calibration rows only")
        block = blocks.setdefault(row["case_index"], {})
        if row["arm"] in block:
            raise ValueError("Duplicate condition within a task pair")
        block[row["arm"]] = row
    if not blocks or any(set(block) != set(arms) for block in blocks.values()):
        raise ValueError("Incomplete paired blocks")
    counts = {}
    for arm in arms:
        selected = [block[arm] for block in blocks.values()]
        pair = arm in {"comm", "no-comm"}
        counts[arm] = {
            "runs": len(selected),
            "joint_successes": sum(boolean(row["joint_correct"]) for row in selected),
            "individual_feature_successes": sum(
                boolean(row["feature_1_correct"]) + boolean(row["feature_2_correct"])
                for row in selected
            ),
            "raw_merge_conflicts": sum(boolean(row["raw_merge_conflict"]) for row in selected)
            if pair
            else None,
            "both_patches_applied": sum(
                row["patch_1_application"] == row["patch_2_application"] == "applied"
                for row in selected
            )
            if pair
            else None,
            "strict_clean_merge_joint_successes": sum(
                boolean(row["strict_clean_merge_joint"]) for row in selected
            )
            if pair
            else None,
            "messages": sum(int(row["messages_sent"]) for row in selected),
            "model_responses": sum(int(row["model_calls"]) for row in selected),
            "charge_nano_usd": sum(int(row["charge_nano_usd"]) for row in selected),
        }
    differences = {}
    for name, left, right, field in (
        ("solo_minus_comm", "solo100", "comm", "joint_correct"),
        ("comm_minus_no_comm", "comm", "no-comm", "joint_correct"),
        ("no_comm_minus_comm_conflict", "no-comm", "comm", "raw_merge_conflict"),
    ):
        differences[name] = sum(
            int(boolean(block[left][field])) - int(boolean(block[right][field]))
            for block in blocks.values()
        ) / len(blocks)
    return {
        "scope": "Descriptive calibration only; no population confidence interval",
        "aggregate": counts,
        "paired_differences": differences,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--data", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    result = summarize(args.data)
    with args.output.open("x") as stream:
        stream.write(json.dumps(result, indent=2) + "\n")


if __name__ == "__main__":
    main()
