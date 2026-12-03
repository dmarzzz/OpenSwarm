"""Paired analysis of a CooperBench campaign export with cluster-aware uncertainty.

Reads one or more `results.csv` files written by `campaign.py report` (one row per
valid, graded execution) and computes, per model and pooled:

- arm counts: joint correctness, individual features, raw merge conflicts,
  strict clean-merge joint correctness, messages, cost;
- paired differences over complete blocks (case, repeat) for the declared
  contrasts, with a percentile bootstrap that resamples base pools
  (repository, base commit) with replacement, so repeats and feature pairs that
  share a pool move together;
- the exact two-sided McNemar test on block-level discordances, reported as an
  optimistic reference because it assumes independent blocks.

Only Python's standard library is used. Nothing here reads raw records.

    python3 -B analyze_campaign.py --results a/results.csv b/results.csv --output analysis.json
"""

from __future__ import annotations

import argparse
import csv
import json
import math
import random
from collections import defaultdict
from pathlib import Path

ARMS = ("solo100", "no-comm", "comm", "solo200")
CONTRASTS = (
    ("joint", "solo100", "comm"),
    ("joint", "solo100", "no-comm"),
    ("joint", "comm", "no-comm"),
    ("conflict", "comm", "no-comm"),
    ("strict_joint", "comm", "no-comm"),
    ("strict_joint", "solo100", "comm"),
)
OUTCOMES = {
    "joint": "joint_correct",
    "conflict": "raw_merge_conflict",
    "strict_joint": "strict_clean_merge_joint",
}
TRUE = {"true", "1", "yes", "pass", "passed"}


def flag(value) -> int | None:
    if value is None:
        return None
    text = str(value).strip().lower()
    if text in ("", "none", "null", "n/a", "not applicable"):
        return None
    return 1 if text in TRUE else 0


def load(paths):
    rows = []
    for path in paths:
        with Path(path).open(newline="") as handle:
            for row in csv.DictReader(handle):
                if flag(row.get("runtime_valid", "true")) == 0:
                    continue
                rows.append(row)
    for row in rows:
        row["_pool"] = f"{row['repository']}@{row['base_commit']}"
        row["_block"] = (row["model"], row["case_index"], row.get("repeat", "0"))
    return rows


def arm_counts(rows):
    out = {}
    for arm in ARMS:
        selected = [r for r in rows if r["arm"] == arm]
        if not selected:
            continue
        joint = sum(flag(r["joint_correct"]) or 0 for r in selected)
        features = sum(
            (flag(r["feature_1_correct"]) or 0) + (flag(r["feature_2_correct"]) or 0)
            for r in selected
        )
        conflicts = [flag(r["raw_merge_conflict"]) for r in selected]
        conflicts = [c for c in conflicts if c is not None]
        strict = [flag(r.get("strict_clean_merge_joint")) for r in selected]
        strict = [s for s in strict if s is not None]
        out[arm] = {
            "runs": len(selected),
            "joint_successes": joint,
            "individual_feature_successes": features,
            "raw_conflicts": sum(conflicts) if conflicts else None,
            "conflict_denominator": len(conflicts) if conflicts else None,
            "strict_clean_merge_joint": sum(strict) if strict else None,
            "messages_sent": sum(int(r.get("messages_sent") or 0) for r in selected),
            "model_calls": sum(int(r.get("model_calls") or 0) for r in selected),
            "charge_usd": round(sum(int(r.get("charge_nano_usd") or 0) for r in selected) / 1e9, 5),
            "pools": len({r["_pool"] for r in selected}),
        }
    return out


def blocks(rows, arms):
    """Complete blocks: one row per arm for the same (model, case, repeat)."""
    table = defaultdict(dict)
    for row in rows:
        if row["arm"] in arms:
            if row["arm"] in table[row["_block"]]:
                raise ValueError(f"duplicate execution for block {row['_block']} arm {row['arm']}")
            table[row["_block"]][row["arm"]] = row
    return {key: value for key, value in table.items() if set(value) == set(arms)}


def mcnemar_exact(b: int, c: int) -> float:
    """Two-sided exact McNemar p-value from discordant counts (b: first wins, c: second wins)."""
    n = b + c
    if n == 0:
        return 1.0
    k = min(b, c)
    tail = sum(math.comb(n, i) for i in range(k + 1)) / 2**n
    return min(1.0, 2 * tail)


def cluster_bootstrap(values_by_pool, reps, seed):
    """Percentile interval for the mean of block differences, resampling pools."""
    pools = sorted(values_by_pool)
    if not pools:
        return None
    rng = random.Random(seed)
    means = []
    for _ in range(reps):
        picked = [values_by_pool[pools[rng.randrange(len(pools))]] for _ in pools]
        flat = [v for group in picked for v in group]
        means.append(sum(flat) / len(flat))
    means.sort()
    lo = means[int(0.025 * (reps - 1))]
    hi = means[int(0.975 * (reps - 1))]
    return {"low": round(lo, 4), "high": round(hi, 4), "replicates": reps, "clusters": len(pools)}


def contrast(rows, outcome, first, second, reps, seed):
    complete = blocks(rows, (first, second))
    column = OUTCOMES[outcome]
    diffs = []
    by_pool = defaultdict(list)
    b = c = 0
    for key, pair in sorted(complete.items()):
        x, y = flag(pair[first][column]), flag(pair[second][column])
        if x is None or y is None:
            continue
        d = x - y
        diffs.append(d)
        by_pool[pair[first]["_pool"]].append(d)
        b += d == 1
        c += d == -1
    if not diffs:
        return {"outcome": outcome, "first": first, "second": second, "blocks": 0}
    mean = sum(diffs) / len(diffs)
    return {
        "outcome": outcome,
        "first": first,
        "second": second,
        "blocks": len(diffs),
        "first_wins": b,
        "second_wins": c,
        "ties": len(diffs) - b - c,
        "mean_difference_points": round(100 * mean, 2),
        "cluster_bootstrap_95": {
            k: (round(100 * v, 2) if isinstance(v, float) else v)
            for k, v in cluster_bootstrap(by_pool, reps, seed).items()
        },
        "mcnemar_exact_p_independent_blocks": round(mcnemar_exact(b, c), 5),
        "uncertainty_note": (
            "Bootstrap resamples base pools (repository + base commit) with replacement; "
            "the McNemar p assumes independent blocks and is an optimistic reference."
        ),
    }


def analyze(rows, reps=10000, seed=20261028):
    models = sorted({r["model"] for r in rows})
    result = {"schema": "cooperbench-campaign-analysis/1", "models": {}, "pooled": None}
    for model in models:
        selected = [r for r in rows if r["model"] == model]
        result["models"][model] = {
            "arms": arm_counts(selected),
            "contrasts": [contrast(selected, *c, reps, seed) for c in CONTRASTS],
            "pools": len({r["_pool"] for r in selected}),
            "cases": len({r["case_index"] for r in selected}),
        }
    if len(models) > 1:
        result["pooled"] = {
            "models": models,
            "arms": arm_counts(rows),
            "contrasts": [contrast(rows, *c, reps, seed) for c in CONTRASTS],
            "note": "Pooled over models; clusters are base pools shared across models.",
        }
    return result


def table(result):
    lines = []
    for name, block in list(result["models"].items()) + (
        [("pooled", result["pooled"])] if result["pooled"] else []
    ):
        lines.append(f"\n## {name}\n")
        lines.append(
            "| Arm | Runs | Joint | Features | Raw conflicts | Strict joint | Messages | Cost |"
        )
        lines.append("| --- | --- | --- | --- | --- | --- | --- | --- |")
        for arm, a in block["arms"].items():
            conflicts = (
                "n/a"
                if a["raw_conflicts"] is None
                else f"{a['raw_conflicts']}/{a['conflict_denominator']}"
            )
            strict = (
                "n/a" if a["strict_clean_merge_joint"] is None else a["strict_clean_merge_joint"]
            )
            lines.append(
                f"| {arm} | {a['runs']} | {a['joint_successes']} | {a['individual_feature_successes']}/{2 * a['runs']} | "
                f"{conflicts} | {strict} | {a['messages_sent']} | ${a['charge_usd']:.3f} |"
            )
        lines.append(
            "\n| Contrast | Blocks | Wins/losses | Mean diff (pts) | Cluster bootstrap 95% | McNemar p |"
        )
        lines.append("| --- | --- | --- | --- | --- | --- |")
        for c in block["contrasts"]:
            if not c.get("blocks"):
                continue
            ci = c["cluster_bootstrap_95"]
            lines.append(
                f"| {c['outcome']}: {c['first']} − {c['second']} | {c['blocks']} | {c['first_wins']}/{c['second_wins']} | "
                f"{c['mean_difference_points']:+.1f} | [{ci['low']:+.1f}, {ci['high']:+.1f}] over {ci['clusters']} pools | "
                f"{c['mcnemar_exact_p_independent_blocks']:.3f} |"
            )
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--results", nargs="+", required=True)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--replicates", type=int, default=10000)
    parser.add_argument("--seed", type=int, default=20261028)
    args = parser.parse_args()
    if args.output.exists():
        raise SystemExit("refusing to overwrite an existing analysis")
    rows = load(args.results)
    result = analyze(rows, args.replicates, args.seed)
    result["inputs"] = [str(p) for p in args.results]
    args.output.write_text(json.dumps(result, indent=2) + "\n")
    args.output.with_suffix(".md").write_text(table(result))
    print(table(result))


if __name__ == "__main__":
    main()
