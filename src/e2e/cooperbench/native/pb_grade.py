#!/usr/bin/env python3
"""Grade ProgramBench hand-ins with the benchmark's own hidden tests, on a rented host, never on this machine.

    pb_grade.py collect OUT RUN [RUN ...] [--reference]   lay out the hand-ins of finished runs as a grading batch
    pb_grade.py score GRADE_RUN                           read the grading run's record, write one receipt per hand-in
    pb_grade.py table                                     one line per graded run

The loop: `collect`, then `mkprogrambench.py --grade OUT` and `build.sh BIN` make the grading kit (the agents'
image plus the hidden tests and these hand-ins), then one cell `pb-grade 1 no-comm` run with CB_BIN_DIR=BIN:
guest K builds hand-in K with its `compile.sh` and runs every test branch (pb_guest.py, GRADE). Each guest
submits its results the way an agent submits a patch, so they arrive in the run's sealed record and `score`
reads them with submissions_native.py like any hand-in.

Scoring is the benchmark's rule (eval_batch.py at 895f6591): over the active branches of the task's
tests.json, every listed test that is not on the branch's ignore list counts once; a test counts as passed only
if the test run reported it passed; a listed test with no report (the build failed, the branch did not run)
counts as not passed. `--reference` adds one entry per task that tests the reference program itself. A test the
reference does not pass in the guest cannot be passed by any hand-in there, so the receipt also gives the
count over the tests the reference passes (`calibrated`), and `valid` is false until a reference result
exists for the task.

Receipts: runs/RUN/pb-grade.json for a hand-in, pb-reference/TASK.json for a reference entry.
"""
from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(HERE.parent))
import cb  # noqa: E402
import pb_guest  # noqa: E402

DATA = HERE / "programbench"


def scored(task: str) -> dict[str, list[str]]:
    """branch -> the tests that count, from the benchmark's tests.json for the task."""
    branches = json.loads((DATA / "tests" / f"{task}.json").read_text())["branches"]
    out = {}
    for name, info in branches.items():
        if info.get("ignored"):
            continue
        ignored = {t["name"] for t in info.get("ignored_tests") or []}
        out[name] = [t for t in info["tests"] if t not in ignored]
    return out


def tally(task: str, result: dict, reference: dict | None) -> dict:
    """Counts for one grading result. `reference` is the task's reference result, or None."""
    wanted = scored(task)
    passed = total = cal_passed = cal_total = missing = 0
    rows = {}
    for branch, tests in wanted.items():
        got = ((result.get("branches") or {}).get(branch) or {}).get("tests") or {}
        ref = (((reference or {}).get("branches") or {}).get(branch) or {}).get("tests") or {}
        ok = [t for t in tests if got.get(t) == "p"]
        can = [t for t in tests if ref.get(t) == "p"]
        rows[branch] = {"passed": len(ok), "total": len(tests), "not_reported": sum(t not in got for t in tests),
                        "error": ((result.get("branches") or {}).get(branch) or {}).get("error")}
        passed, total, missing = passed + len(ok), total + len(tests), missing + rows[branch]["not_reported"]
        cal_passed, cal_total = cal_passed + len(set(ok) & set(can)), cal_total + len(can)
    return {"passed": passed, "total": total, "not_reported": missing, "branches": rows,
            "calibrated": {"passed": cal_passed, "total": cal_total} if reference else None}


def collect(out: Path, runs: list[str], reference: bool) -> dict:
    if out.exists():
        raise SystemExit(f"{out} exists; a grading batch is written once")
    pins = json.loads((DATA / "pins.json").read_text())["tasks"]
    (out / "submissions").mkdir(parents=True)
    entries = []
    for run in runs:
        r = cb.P / "runs" / run
        cell = json.loads((r / "cell.json").read_text())
        agents = range(1, cell["agents"] + 1)
        if cell.get("integrator") and cell["arm"] != "solo":  # the integrator's workspace is the product
            agents = [cell["agents"]]
        names = []
        for k in agents:
            src = r / "submissions" / f"agent-{k}.patch"
            name = f"{run}-agent-{k}.pbz"
            (out / "submissions" / name).write_text(src.read_text() if src.exists() else "")
            names.append(name)
        entries.append({"id": run, "task": cell["task"], "kind": "patches", "patches": names,
                        "branches": list(pins[cell["task"]]["branches"])})
    if reference:
        for task in pins:  # every pinned task: a reference result is needed before any hand-in of the task counts
            entries.append({"id": f"reference:{task}", "task": task, "kind": "reference", "patches": [],
                            "branches": list(pins[task]["branches"])})
    index = {"schema": "programbench-native-grade-batch/1", "entries": entries}
    (out / "index.json").write_text(json.dumps(index, indent=1) + "\n")
    return index


def score(grade_run: str) -> list[dict]:
    r = cb.P / "runs" / grade_run
    if not (r / "submissions").is_dir():
        got = cb.sh([sys.executable, "-B", HERE.parent / "submissions_native.py", r / "export", r / "submissions"], cwd=HERE.parent)
        if got.returncode:
            raise SystemExit("no grading record: " + got.stderr.strip().splitlines()[-1][:300])
    results = []
    for path in sorted((r / "submissions").glob("agent-*.patch"), key=lambda p: int(p.stem.split("-")[1])):
        result = json.loads(pb_guest.decode(path.read_text()))
        if result.get("id"):
            results.append(result)
    refdir = cb.P / "pb-reference"
    refdir.mkdir(exist_ok=True)
    for result in results:
        if result["kind"] == "reference":
            row = {"schema": "programbench-native-receipt/1", "grade_run": grade_run, **tally(result["task"], result, None), "result": result}
            # a reference check the grader could not finish is kept as evidence and never used for calibration
            ok = not result.get("error") and not any(v["error"] for v in row["branches"].values())
            name = f"{result['task']}.json" if ok else f"{result['task']}.failed-{grade_run}.json"
            (refdir / name).write_text(json.dumps(row, indent=1) + "\n")
    rows = []
    for result in results:
        if result["kind"] == "reference":
            continue
        ref = refdir / f"{result['task']}.json"
        reference = json.loads(ref.read_text())["result"] if ref.exists() else None
        counts = tally(result["task"], result, reference)
        # a build that failed is a result of the hand-in; a branch the grader could not prepare or read is not
        broken = [b for b, v in counts["branches"].items() if v["error"]]
        row = {"schema": "programbench-native-receipt/1", "run": result["id"], "task": result["task"], "grade_run": grade_run,
               "valid": reference is not None and not broken and result.get("error") in (None, "compile_failed", "no_submission", "copy_executable_failed"),
               "error": result.get("error"), "grader_errors": broken, **counts,
               "merge": result.get("merge"), "executable_sha256": result.get("executable_sha256"),
               "steps": result.get("steps")}
        (cb.P / "runs" / result["id"] / "pb-grade.json").write_text(json.dumps(row, indent=1) + "\n")
        rows.append(row)
    return rows


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    c = sub.add_parser("collect"); c.add_argument("out", type=Path); c.add_argument("runs", nargs="*"); c.add_argument("--reference", action="store_true")
    s = sub.add_parser("score"); s.add_argument("run")
    sub.add_parser("table")
    a = p.parse_args()
    if a.cmd == "collect":
        index = collect(a.out, a.runs, a.reference)
        print(f"{len(index['entries'])} entries in {a.out}")
    elif a.cmd == "score":
        for row in score(a.run):
            cal = row["calibrated"] or {}
            print(json.dumps({"run": row["run"], "task": row["task"], "valid": row["valid"], "error": row["error"],
                              "passed": row["passed"], "total": row["total"], "calibrated": [cal.get("passed"), cal.get("total")]}))
    else:
        for path in sorted((cb.P / "runs").glob("*/pb-grade.json")):
            row = json.loads(path.read_text())
            cell = json.loads((path.parent / "cell.json").read_text())
            print(json.dumps({"run": row["run"], "task": row["task"], "tag": cell.get("tag"), "arm": cell["arm"], "agents": cell["agents"],
                              "valid": row["valid"], "error": row["error"], "passed": row["passed"], "total": row["total"],
                              "calibrated": row["calibrated"]}))


if __name__ == "__main__":
    main()
