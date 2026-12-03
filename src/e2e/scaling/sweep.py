#!/usr/bin/env python3
"""Run one lane of the jobs-world scaling sweep on one leased host.

One lane is one arm and one seed, run at every team size in turn on the same host, so team size is the only
thing that changes inside a lane. The host is sized by the first cell, which is therefore the largest team.

Arms:
  ample  20 jobs per agent, all open at the start. Work never runs out, so time is the only limit.
  fixed  96 jobs in total whatever the team size. Work runs out for large teams.
  deep   60 jobs per agent. Added after the first sweep, where every team of two or more emptied the ample board.
  b16    60 jobs per agent on a copy of the jobs world that schedules its post timers in batches (the built-in
         world is refused above 1,000 jobs). Lane starts at 32 agents, so the host is the 16-vCPU size.
  b32    The same, lane starts at 64 agents, so the host is the 32-vCPU size. Needs --base with the world copy.

Usage: python3 -I sweep.py PROJECT_DIR LANE ARM SEED [--sizes 32,1,16,2,8,4] [--duration 300] [--model gpt-6-luna]
"""
from __future__ import annotations

import argparse
import json
import re
import shutil
import subprocess
import time
from pathlib import Path

FIXED_JOBS = 96
AMPLE_PER_AGENT = 20
DEEP_PER_AGENT = 60


def spec(base: str, name: str, n: int, seed: int, arm: str, duration: int, model: str) -> str:
    per_agent = {"ample": AMPLE_PER_AGENT, "deep": DEEP_PER_AGENT, "b16": DEEP_PER_AGENT, "b32": DEEP_PER_AGENT}.get(arm, FIXED_JOBS / n)
    s = base
    s = re.sub(r'^name = ".*"$', f'name = "{name}"', s, count=1, flags=re.M)
    s = re.sub(r"^seed = \d+$", f"seed = {seed}", s, count=1, flags=re.M)
    s = re.sub(r"^duration_s = \d+$", f"duration_s = {duration}", s, count=1, flags=re.M)
    s = re.sub(r"^count = \d+$", f"count = {n}", s, count=1, flags=re.M)
    s = re.sub(r"jobsPerAgent = [0-9.]+", f"jobsPerAgent = {per_agent}", s, count=1)
    s = s.replace("gpt-6-luna", model)
    return s


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("project")
    ap.add_argument("lane")
    ap.add_argument("arm", choices=["ample", "fixed", "deep", "b16", "b32"])
    ap.add_argument("seed", type=int)
    ap.add_argument("--sizes", default="32,1,16,2,8,4")
    ap.add_argument("--duration", type=int, default=180)
    ap.add_argument("--model", default="gpt-6-luna")
    ap.add_argument("--ttl", default="6h")
    ap.add_argument("--keep-host", action="store_true")
    ap.add_argument("--base", default="base", help="directory under PROJECT with openswarm.toml, openswarm.lock and any world/")
    a = ap.parse_args()

    project = Path(a.project).expanduser()
    lane = project / "lanes" / a.lane
    lane.mkdir(parents=True, exist_ok=True)
    base = (project / a.base / "openswarm.toml").read_text()
    if not (lane / "openswarm.lock").exists():
        shutil.copy(project / a.base / "openswarm.lock", lane / "openswarm.lock")
    if (project / a.base / "world").is_dir() and not (lane / "world").exists():
        shutil.copytree(project / a.base / "world", lane / "world", ignore=shutil.ignore_patterns("__pycache__"))
    log = (lane / "lane.log").open("a")

    def say(msg: str) -> None:
        line = f"{time.strftime('%H:%M:%S')} {a.lane} {msg}"
        print(line, flush=True)
        log.write(line + "\n")
        log.flush()

    try:
        for order, n in enumerate(int(x) for x in a.sizes.split(",")):
            cell = f"{a.arm}-n{n}-s{a.seed}"
            done = project / "runs" / cell
            if (done / "cell.json").exists():
                say(f"{cell}: already ran")
                continue
            (lane / "openswarm.toml").write_text(spec(base, f"sc-{cell}", n, a.seed, a.arm, a.duration, a.model))
            for attempt in (1, 2, 3):
                t0 = time.time()
                out = lane / f"{cell}.try{attempt}.log"
                with out.open("w") as f:
                    rc = subprocess.run(["openswarm", "run", "--on", "do", "--ttl", a.ttl], cwd=lane, stdout=f, stderr=subprocess.STDOUT).returncode
                text = out.read_text()
                ids = re.findall(r'"run_id": "([^"]+)"', text) or re.findall(r"\b(r\d{4}-\d{6})\b", text)
                run_dir = lane / "runs" / ids[-1] if ids else None
                if rc == 0 and run_dir and run_dir.exists():
                    done.parent.mkdir(parents=True, exist_ok=True)
                    shutil.move(str(run_dir), str(done))
                    (done / "cell.json").write_text(json.dumps({
                        "arm": a.arm, "n": n, "seed": a.seed, "order": order, "lane": a.lane, "run_id": ids[-1],
                        "attempt": attempt, "wall_s": round(time.time() - t0), "model": a.model, "duration_s": a.duration,
                    }, indent=1))
                    say(f"{cell}: ok {ids[-1]} in {time.time() - t0:.0f} s (attempt {attempt})")
                    break
                tail = " | ".join(x.strip()[:160] for x in text.strip().splitlines()[-3:])
                say(f"{cell}: attempt {attempt} failed rc={rc}: {tail}")
                if run_dir and run_dir.exists():
                    failed = project / "failed" / f"{cell}.try{attempt}"
                    failed.parent.mkdir(parents=True, exist_ok=True)
                    shutil.move(str(run_dir), str(failed))
            else:
                say(f"{cell}: gave up after 3 attempts")
    finally:
        if not a.keep_host:
            with (lane / "down.log").open("a") as f:
                subprocess.run(["openswarm", "down", "--on", "do"], cwd=lane, stdout=f, stderr=subprocess.STDOUT)
            say("host released: " + ((lane / "down.log").read_text().strip().splitlines() or ["?"])[-1][:200])


if __name__ == "__main__":
    main()
