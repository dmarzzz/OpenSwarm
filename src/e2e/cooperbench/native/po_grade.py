#!/usr/bin/env python3
"""Grade Power Outage (po-grid) hand-ins: every area's controller from its holder, played on the hidden scenarios.

    po_grade.py RUN_DIR [--at-min 15,30,45,60] [--workers 4]     final hand-in, and checkpoints from snapshots
    po_grade.py --tree DIR                                       one assembled tree (areas/AXX/controller.py ...)

For each graded point the areas/<area>/ folder of every area is taken from the hand-in of the agent that holds it
(po_guest.holdings), applied to that agent's starting workspace. Nothing else from a hand-in is used. The 16
controllers are then played on the hidden scenarios by the same grid/run.py the agents study with, each in its own
process with only its own area's true private data, inside an Apple container with no network (the hand-ins are
untrusted code). Checkpoints use the snapshot that each agent's workspace stood at when that many minutes of
coding time had passed (snapshots.py; cell keys every_s= or keep_s=).

Output: RUN_DIR/po-grade.json (one row per point: mean score, per-scenario results) and RUN_DIR/po-points/.
"""
from __future__ import annotations

import argparse
import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from uuid import uuid4

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import po_guest  # noqa: E402

REPO = HERE.parents[3]
LAYER = REPO / "src/native/cooperbench-task"
GRADER = Path.home() / "osw-projects/power-outage/grader"
IMAGE = "docker.io/library/python:3.13-slim"


def patch_text(path: Path) -> str:
    return po_guest.decode(path.read_text()) if path.exists() else ""


def assemble(holdings: dict, patches: dict, out: Path) -> dict:
    """areas/ of every area from its holder's hand-in into `out`. Returns, per agent, how its patch applied."""
    status = {}
    (out / "areas").mkdir(parents=True)
    for agent, areas in holdings.items():
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / "w"
            po_guest.lay_out("po-grid", areas, work, root=LAYER)
            git = lambda *a, **k: subprocess.run(["git", "-c", "user.name=g", "-c", "user.email=g@l", *a], cwd=work,  # noqa: E731
                                                 capture_output=True, text=True, **k)
            git("init", "-q"); git("add", "-A"); git("commit", "-qm", "base")
            text = patches.get(agent, "")
            if not text.strip():
                status[agent] = "empty"
            else:
                r = git("apply", "--include=areas/*", "--whitespace=nowarn", "-", input=text)
                if r.returncode:
                    r2 = git("apply", "--include=areas/*", "--reject", "--whitespace=nowarn", "-", input=text)
                    status[agent] = "partial" if r2.returncode else "applied"
                else:
                    status[agent] = "applied"
            for a in areas:
                src = work / "areas" / a
                if src.is_dir():
                    shutil.copytree(src, out / "areas" / a, ignore=shutil.ignore_patterns("__pycache__", "*.pyc", "*.rej", "*.orig"))
    return status


INSIDE = r'''
import json, sys, tempfile, concurrent.futures as cf
from pathlib import Path
sys.path.insert(0, "/g")
import run, engine, scenario
G, T = Path("/g"), Path("/t")
public = json.loads((G / "public.json").read_text())
private = {a: json.loads((G / "private" / f"{a}.json").read_text()) for a in public["areas"]}
seeds = json.loads((G / "hidden.json").read_text())["seeds"]
def one(seed):
    sc = scenario.draw(public, private, seed)
    ctl = {a: ("process", T / "areas" / a) for a in public["areas"]}
    with tempfile.TemporaryDirectory() as tmp:
        r = run.play(public, private, sc, ctl, Path(tmp))
    r.pop("trace", None)
    return {"seed": seed, **r}
with cf.ProcessPoolExecutor(int(sys.argv[1])) as ex:
    rows = list(ex.map(one, seeds))
print("PO_RESULT " + json.dumps({"mean": sum(r["score"] for r in rows) / len(rows), "scenarios": rows}))
'''


def play_tree(tree: Path, workers: int) -> dict:
    """Play an assembled tree on the hidden scenarios in a container with no network."""
    for a in po_guest.AREAS:  # an area nobody handed in runs the empty skeleton
        d = tree / "areas" / a
        if not (d / "controller.py").exists():
            d.mkdir(parents=True, exist_ok=True)
            (d / "controller.py").write_text("class Controller:\n    def __init__(self, *a):\n        pass\n\n"
                                             "    def step(self, obs):\n        return {}\n")
    (tree / "inside.py").write_text(INSIDE)
    name = f"po-grade-{uuid4().hex[:10]}"
    argv = ["container", "run", "--rm", "--name", name, "--network", "none", "--cpus", str(workers),
            "--memory", f"{2 * workers}G", "--volume", f"{GRADER}:/g", "--volume", f"{tree}:/t", "--entrypoint",
            "python3", IMAGE, "-I", "-B", "/t/inside.py", str(workers)]
    done = subprocess.run(argv, capture_output=True, text=True, timeout=3600)
    for line in done.stdout.splitlines():
        if line.startswith("PO_RESULT "):
            return json.loads(line[len("PO_RESULT "):])
    return {"error": f"exit {done.returncode}: {(done.stderr or done.stdout)[-600:]}"}


def snapshot_points(run_dir: Path, minutes: list, agents: list) -> dict:
    """minute -> agent -> patch text, from the snapshot each agent's workspace stood at then."""
    import snapshots
    index = snapshots.extract(run_dir)
    out = {}
    for m in minutes:
        out[m] = {}
        for agent in agents:
            rows = [r for r in index["agents"].get(agent, []) if r["complete"] and r["seconds"] <= m * 60]
            if rows:
                k = rows[-1]["k"]
                p = run_dir / "snapshots" / "patches" / f"{agent}-{k}.patch"
                out[m][agent] = p.read_text() if p.exists() else ""
            else:
                out[m][agent] = ""
    return out


def grade_run(run_dir: Path, minutes: list, workers: int) -> dict:
    cell = json.loads((run_dir / "cell.json").read_text())
    team = 1 if cell["arm"] == "solo" else int(cell.get("agents", 8))
    hold = po_guest.holdings(team)
    result = {"run": run_dir.name, "arm": cell["arm"], "agents": team, "model": cell.get("model"), "points": []}
    finals = {a: patch_text(run_dir / "submissions" / f"{a}.patch") for a in hold}
    points = [("final", finals)]
    if minutes:
        try:
            points += [(f"m{m}", p) for m, p in snapshot_points(run_dir, minutes, list(hold)).items()]
        except Exception as e:  # a run without snapshots is graded at its end only
            result["snapshot_error"] = f"{type(e).__name__}: {e}"[:300]
    base = run_dir / "po-points"
    for label, patches in points:
        tree = base / label
        if tree.exists():
            shutil.rmtree(tree)
        status = assemble(hold, patches, tree)
        g = play_tree(tree, workers)
        row = {"point": label, "apply": status, **({"mean": g["mean"]} if "mean" in g else {"error": g.get("error")})}
        row["scenarios"] = g.get("scenarios", [])
        result["points"].append(row)
        print(f"{run_dir.name} {label}: {row.get('mean', row.get('error'))} {status}", flush=True)
    (run_dir / "po-grade.json").write_text(json.dumps(result, indent=1) + "\n")
    return result


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("run", nargs="?", type=Path)
    p.add_argument("--tree", type=Path)
    p.add_argument("--at-min", default="")
    p.add_argument("--workers", type=int, default=4)
    a = p.parse_args()
    if a.tree:
        g = play_tree(a.tree, a.workers)
        print(json.dumps({"mean": g.get("mean"), "error": g.get("error"),
                          "scores": [r["score"] for r in g.get("scenarios", [])]}))
    else:
        grade_run(a.run, [int(m) for m in a.at_min.split(",") if m], a.workers)
