#!/usr/bin/env python3
"""Per-task scores of graded snapshots of jobs cells, for a result-against-budget table.

    budget_table.py RUN [RUN ...] [--never TASK:FEATURE ...]

One line per graded snapshot of each run: reason, tokens, minutes, features passing in total, with the
`--never` features left out, and per task, then the failing features by task. Reads the grade receipts
through `cb.summary`, so an ungraded or invalid snapshot is not shown as a score.
"""
import argparse
import json

import cb

p = argparse.ArgumentParser()
p.add_argument("runs", nargs="+")
p.add_argument("--never", nargs="*", default=[])
a = p.parse_args()
never = {(t, int(f)) for t, f in (x.rsplit(":", 1) for x in a.never)}
for run in a.runs:
    index = json.loads((cb.P / "runs" / run / "snapshots/index.json").read_text())
    for rows in index["agents"].values():
        for row in rows:
            rid = f"{run}/snapshots/{row['k']}"
            if not (cb.P / "runs" / rid / "cell.json").exists():
                continue
            got = cb.summary(rid)
            if not got.get("graded"):
                continue
            jobs, passed, i, per, fails = cb.jobs_of(json.loads((cb.P / "runs" / rid / "cell.json").read_text())), got["passed"], 0, {}, {}
            for name, feats in jobs:
                ok = dict(zip(feats, passed[i:i + len(feats)]))
                i += len(feats)
                per[name] = f"{sum(ok.values())}/{len(feats)}"
                if not all(ok.values()):
                    fails[name] = [f for f, v in ok.items() if not v]
            kept = sum(1 for (name, feats), _ in zip(jobs, jobs) for f in feats if (name, f) not in never)
            rest = sum(1 for name, feats in jobs for f in feats if (name, f) not in never and f not in fails.get(name, []))
            print(json.dumps({"run": run, "k": row["k"], "reason": row["reason"], "mark": row.get("mark"), "stops": row["stops"],
                              "tokens": row["tokens"], "minutes": round(row["seconds"] / 60, 1), "commands": row["commands"],
                              "passed": sum(passed), "of": len(passed), "passed_rest": rest, "of_rest": kept, "tasks": per, "fails": fails}))
