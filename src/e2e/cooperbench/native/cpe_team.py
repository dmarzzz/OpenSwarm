#!/usr/bin/env python3
"""Result against minutes for a CodeProjectEval run, one agent or a team with files handed out.

    cpe_team.py RUN [--every 180] [--until SECONDS] [--only-end]

Reads the workspaces the agents recorded (snapshots.py). For each point on a grid of world-clock seconds it
builds the project as it stood then and grades it with the hidden tests (cpe_grade.py):

- one agent: the last recorded workspace at or before the point;
- a team (cell key team=N): the starting workspace plus, for every file, the version in its owner's last
  recorded workspace at or before the point. Owners are computed from the plan agent 1 recorded (reason
  "plan") with the same function the agents' clients used (guest_client.owners). A file with no owner is
  taken from the lowest-numbered agent whose workspace has it changed. No merge and no model: the pieces are
  files. Before the plan exists the combined project is agent 1's workspace.

The clock is the world's: milliseconds of the recording action since the world opened (the `open` row of the Witness's inputs), so one agent and a
team are timed the same way and a team's planning and waiting are inside its time. The seconds this tool
needs to combine the pieces are measured and written beside every point (`combine_s`).

Output: runs/RUN/timeline.json, one row per point; gradings under runs/RUN/timeline/T/. Points whose combined
project is byte-identical to the previous point reuse its grading.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent)]


def tree(base: Path, patch: str, root: Path) -> bool:
    shutil.copytree(base, root, symlinks=True)
    if not patch.strip():
        return True
    subprocess.run(["git", "-C", str(root), "init", "-q"], check=True)
    done = subprocess.run(["git", "-c", "core.hooksPath=/dev/null", "-C", str(root), "apply", "--binary", "--whitespace=nowarn", "-"],
                          input=patch.encode(), capture_output=True)
    shutil.rmtree(root / ".git", ignore_errors=True)
    return done.returncode == 0


def files(root: Path) -> dict[str, bytes]:
    return {p.relative_to(root).as_posix(): p.read_bytes() for p in sorted(root.rglob("*"))
            if p.is_file() and "__pycache__" not in p.parts}


def combine(base: Path, patches: dict[int, str], own: dict[str, int], out: Path) -> dict:
    """Write the combined project to `out`. `patches`: agent number -> its workspace diff at this point."""
    start = files(base)
    work = Path(tempfile.mkdtemp(prefix="cpe-combine-"))
    try:
        trees, bad = {}, []
        for k in sorted(patches):
            if tree(base, patches[k], work / str(k)):
                trees[k] = files(work / str(k))
            else:
                bad.append(k)
        result, taken = dict(start), {}
        for path in sorted({p for t in trees.values() for p in t} | set(start)):
            owner = own.get(path)
            if owner is not None:
                if owner in trees and path in trees[owner]:
                    result[path], taken[path] = trees[owner][path], owner
                elif owner in trees and path in start:
                    result.pop(path, None)  # its owner deleted it
                continue
            for k in sorted(trees):  # nobody's file: the lowest-numbered agent that created or changed it
                if path in trees[k] and trees[k][path] != start.get(path):
                    result[path], taken[path] = trees[k][path], k
                    break
        for path, data in result.items():
            (out / path).parent.mkdir(parents=True, exist_ok=True)
            (out / path).write_bytes(data)
        digest = hashlib.sha256(b"".join(p.encode() + b"\0" + hashlib.sha256(d).digest() for p, d in sorted(result.items()))).hexdigest()
        return {"sha256": digest, "does_not_apply": bad, "files_from": {str(k): sum(1 for v in taken.values() if v == k) for k in sorted(trees)}}
    finally:
        shutil.rmtree(work, ignore_errors=True)


def diff(base: Path, new: Path) -> str:
    """The combined project as one diff against the starting workspace, for the grader."""
    work = Path(tempfile.mkdtemp(prefix="cpe-diff-"))
    try:
        git = ["git", "-c", "user.name=cb", "-c", "user.email=cb@localhost", "-c", "core.hooksPath=/dev/null", "-C", str(work / "r")]
        shutil.copytree(base, work / "r", symlinks=True)
        for a in (["init", "-q"], ["add", "--all"], ["commit", "-qm", "base"]):
            subprocess.run([*git, *a], check=True, capture_output=True)
        for p in (work / "r").iterdir():
            if p.name != ".git":
                shutil.rmtree(p) if p.is_dir() else p.unlink()
        shutil.copytree(new, work / "r", dirs_exist_ok=True)
        subprocess.run([*git, "add", "--all"], check=True, capture_output=True)
        return subprocess.run([*git, "diff", "--cached", "--binary", "HEAD"], check=True, capture_output=True).stdout.decode()
    finally:
        shutil.rmtree(work, ignore_errors=True)


def timeline(run: str, every: int, until: int | None, only_end: bool) -> list[dict]:
    import cb
    import cpe_grade
    import guest_client
    import snapshots
    r = cb.P / "runs" / run
    cell = json.loads((r / "cell.json").read_text())
    base = HERE.parents[3] / "src/native/cooperbench-task/tasks" / cell["task"] / "repo"
    rows = snapshots.read(r / "export")
    if (r / "export/acceptance.json").exists():  # a run that failed has a record but no acceptance; it is read, never counted
        snapshots.extract(r)
    witness = next((r / "export/tree/var/lib/openswarm").glob("*/witness/inputs.jsonl"))
    opened = next(json.loads(line)["t"] for line in witness.read_text().splitlines() if '"k":"open"' in line.replace(" ", ""))
    for v in rows.values():  # the recording action's time since the world opened
        for x in v:
            x["t_ms"] -= opened
    series = {int(a.rsplit("-", 1)[1]): [x for x in v if x["complete"]] for a, v in rows.items()}
    team = int(cell.get("team", 0))
    own, plan_ms = {}, None
    if team:
        plan = next((x for x in series.get(1, []) if x["reason"] == "plan"), None)
        if plan:
            scratch = Path(tempfile.mkdtemp(prefix="cpe-plan-"))
            try:
                tree(base, plan["patch"], scratch / "p")
                own = guest_client.owners(guest_client.source_files(scratch / "p", base), team)
            finally:
                shutil.rmtree(scratch, ignore_errors=True)
            plan_ms = plan["t_ms"]
        (r / "owners.json").write_text(json.dumps({"plan_t_ms": plan_ms, "owners": own}, indent=1) + "\n")
    last = max((x["t_ms"] for v in series.values() for x in v), default=0)
    end = min(last, until * 1000) if until else last
    grid = [end] if only_end else sorted({*range(every * 1000, end, every * 1000), end})
    out, previous = [], None
    for t in grid:
        now = {k: [x for x in v if x["t_ms"] <= t] for k, v in series.items()}
        patches = {k: v[-1]["patch"] for k, v in now.items() if v}
        row = {"t_s": round(t / 1000, 1), "minutes": round(t / 60000, 2), "agents_recorded": sorted(patches),
               "tokens": sum(v[-1]["tokens"] for v in now.values() if v),
               "input_tokens": sum(v[-1]["input_tokens"] for v in now.values() if v),
               "output_tokens": sum(v[-1]["output_tokens"] for v in now.values() if v),
               "cached_tokens": sum(v[-1]["cached_tokens"] for v in now.values() if v)}
        if not patches:
            out.append({**row, "valid": False, "note": "nothing recorded yet"})
            continue
        scratch = Path(tempfile.mkdtemp(prefix="cpe-point-"))
        try:
            started = time.monotonic()
            active = own if plan_ms is not None and t >= plan_ms else {}
            made = combine(base, patches if team else {1: patches[min(patches)]}, active, scratch / "c")
            text = diff(base, scratch / "c")
            row["combine_s"] = round(time.monotonic() - started, 2)
            row.update(combined_sha256=made["sha256"], does_not_apply=made["does_not_apply"], files_from=made["files_from"])
            if previous and previous["combined_sha256"] == made["sha256"]:
                row.update({k: previous.get(k) for k in ("valid", "passed", "total")}, same_as_t_s=previous.get("same_as_t_s", previous["t_s"]))
            else:
                point = r / "timeline" / str(int(t / 1000))
                if not (point / "grade/receipt.json").exists():
                    shutil.rmtree(point, ignore_errors=True)
                    point.mkdir(parents=True)
                    (point / "combined.patch").write_text(text)
                    with cb.grade_slot():
                        cpe_grade.grade(cell["task"], point / "combined.patch", point / "grade")
                receipt = json.loads((point / "grade/receipt.json").read_text())
                row.update(valid=receipt["valid"], passed=receipt.get("passed"), total=receipt.get("total"))
        finally:
            shutil.rmtree(scratch, ignore_errors=True)
        out.append(row)
        previous = row
        print(json.dumps({k: row.get(k) for k in ("minutes", "passed", "total", "valid", "tokens", "combine_s", "files_from")}), flush=True)
    (r / "timeline.json").write_text(json.dumps({"run": run, "cell": cell, "every_s": every, "points": out}, indent=1) + "\n")
    return out


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("run"); p.add_argument("--every", type=int, default=180); p.add_argument("--until", type=int)
    p.add_argument("--only-end", action="store_true")
    a = p.parse_args()
    timeline(a.run, a.every, a.until, a.only_end)
