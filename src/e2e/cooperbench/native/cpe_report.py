#!/usr/bin/env python3
"""Steps f1, f2 and the decision fg of the team-advantage "faster" line, from graded timelines.

    cpe_report.py [--timelines] [--json]

For every CodeProjectEval run in the project folder (CB_PROJECT) this reads runs/RUN/timeline.json, written by
cpe_team.py (`--timelines` writes the missing ones first; that grades and takes minutes per run).

One agent, kept going (tags TAFK*): final result r, and t = minutes of the first recorded point whose result is at
least r. Per project R = median r and T1 = median t over the repeats.
A team (tags TAFT*): minutes of the first point whose combined result is at least R (never, if none), the result
at the end, and tokens at both points.
A team run wins its project when it reached R in T1 / 2 minutes or less. The bar of fg: at least four of six
projects won in at least two of three repeats.

A run whose final point has no valid grading is listed as invalid and is in no median and no count.
"""
from __future__ import annotations

import argparse
import json
import statistics
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))


def share(p: dict) -> float:
    """Hidden tests passed over the fixed number the reference collects (cpe_grade.REFERENCE)."""
    return p["passed"] / p["ref_total"]


def load(make: bool) -> list[dict]:
    import cb
    rows = []
    for cell_path in sorted((cb.P / "runs").glob("*/cell.json")):
        cell = json.loads(cell_path.read_text())
        if not cb.cpe(cell):
            continue
        r = cell_path.parent
        if make and not (r / "timeline.json").exists():
            import cpe_team
            try:
                cpe_team.timeline(r.name, 180, None, False)
            except Exception as error:  # one unreadable run must not hide the others
                print(f"{r.name}: {error!r}", file=sys.stderr)
        row = {"run": r.name, "task": cell["task"], "tag": cell.get("tag", ""), "agents": cell["agents"],
               "kind": ("team" if int(cell["team"]) == 4 else f"team{cell['team']}") if cell.get("team") else "kept" if cell.get("keep_s") or cell.get("keep") else "as-is",
               "run_s": cell.get("run_s"), "valid": False}
        if (r / "timeline.json").exists():
            import cpe_grade
            points = [{**p, "ref_total": cpe_grade.REFERENCE[cell["task"]][1]} for p in json.loads((r / "timeline.json").read_text())["points"]]
            good = [p for p in points if p.get("valid")]
            if points and points[-1].get("valid"):
                end = points[-1]
                row.update(valid=True, points=good, final_passed=end["passed"], total=end["ref_total"], final=share(end),
                           end_minutes=end["minutes"], end_tokens=end["tokens"], end_input=end["input_tokens"],
                           end_output=end["output_tokens"], end_cached=end["cached_tokens"],
                           best=max(share(p) for p in good), combine_s=max((p.get("combine_s") or 0) for p in good))
        rows.append(row)
    return rows


def first_at_least(points: list[dict], level: float) -> dict | None:
    return next((p for p in points if share(p) >= level - 1e-12), None)


def report(rows: list[dict]) -> dict:
    out = {"projects": {}, "invalid": [r["run"] for r in rows if not r["valid"]]}
    for task in sorted({r["task"] for r in rows}):
        mine = [r for r in rows if r["task"] == task and r["valid"]]
        kept = [r for r in mine if r["kind"] == "kept"]
        for r in kept + [r for r in mine if r["kind"] == "as-is"]:
            hit = first_at_least(r["points"], r["final"])
            r["t_final"], r["tokens_at_final"] = hit["minutes"], hit["tokens"]
        p = {"as_is": [{k: r[k] for k in ("run", "final_passed", "total", "t_final", "end_minutes", "end_tokens")} for r in mine if r["kind"] == "as-is"],
             "kept": [{k: r[k] for k in ("run", "final_passed", "total", "t_final", "tokens_at_final", "end_minutes", "end_tokens", "best")} for r in kept]}
        if kept:
            p["R"] = statistics.median(r["final"] for r in kept)
            p["T1"] = statistics.median(r["t_final"] for r in kept)
            teams = []
            for r in [r for r in mine if r["kind"] == "team"]:
                hit = first_at_least(r["points"], p["R"])
                t = hit["minutes"] + (hit.get("combine_s") or 0) / 60 if hit else None
                teams.append({"run": r["run"], "final_passed": r["final_passed"], "total": r["total"], "t_reach_R": t,
                              "tokens_at_R": hit["tokens"] if hit else None, "end_minutes": r["end_minutes"],
                              "end_tokens": r["end_tokens"], "combine_s_max": r["combine_s"],
                              "win": bool(hit) and t <= p["T1"] / 2})
            p["team"] = teams
            p["team_wins"] = sum(t["win"] for t in teams)
        out["projects"][task] = p
    won = [t for t, p in out["projects"].items() if p.get("team_wins", 0) >= 2]
    out["bar"] = {"projects_won": won, "met": len(won) >= 4,
                  "complete": all(len(p.get("team", [])) >= 3 and len(p["kept"]) >= 3 for p in out["projects"].values())}
    return out


def main() -> None:
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("--timelines", action="store_true")
    a.add_argument("--json", action="store_true")
    args = a.parse_args()
    out = report(load(args.timelines))
    if args.json:
        print(json.dumps(out, indent=1))
        return
    for task, p in out["projects"].items():
        print(f"\n{task}" + (f"  R = {p['R']:.3f}  T1 = {p['T1']:.1f} min" if "R" in p else ""))
        for kind in ("as_is", "kept", "team"):
            for r in p.get(kind, []):
                print(f"  {kind:6} " + "  ".join(f"{k}={v:.3f}" if isinstance(v, float) else f"{k}={v}" for k, v in r.items()))
    print("\ninvalid:", out["invalid"], "\nbar:", out["bar"])


if __name__ == "__main__":
    main()
