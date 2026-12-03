#!/usr/bin/env python3
"""Capture the walkthrough's output by running it: every block in getting-started/walkthrough.md marked
`<!-- snippet: walkthrough/NAME -->` is the file this script writes.

    env -u OPENSWARM_DEV_ROOT python3 -I src/docs/snippets/walkthrough/capture.py BINARY

Run it with OPENSWARM_DEV_ROOT unset: the page shows the installed path, where the world runs from the SDK the
binary carries (`carried` in the report). With it set, the world runs from the checkout through uv (`dev`).

It copies openswarm.toml (beside this file) into a fresh directory, then runs exactly what the page shows:
`check`, `play`, `run` (four scripted agents as host processes for 30 s), a look inside the run directory,
`replay`, `collector --once` and the live API server with two requests, and a two-seed `sweep` with `compare`.
The directory is written as `~/walkthrough` and the home directory as `~`. A real run's timings and the
agents' moves differ every time, so unlike the quickstart there is no `--check`: the page says the output is
one recorded run, and `src/docs/check.py` keeps the page equal to these files. Rerun it after a change to
any of these commands and paste nothing by hand.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent


def main() -> int:
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    binary = sys.argv[1]
    home = os.path.expanduser("~")
    out: dict[str, str] = {}
    with tempfile.TemporaryDirectory(prefix="osw-walk-") as tmp:
        work = Path(tmp) / "walkthrough"
        work.mkdir()
        shutil.copy(HERE / "openswarm.toml", work / "openswarm.toml")

        checkout = str(Path(binary).resolve().parents[3])  # <checkout>/.build/target/release/openswarm
        hostname = os.uname().nodename

        def norm(text: str) -> str:
            text = text.replace(str(work.resolve()), "~/walkthrough").replace(str(work), "~/walkthrough")
            for root in {os.environ.get("OPENSWARM_DEV_ROOT", ""), checkout}:
                if root:
                    text = text.replace(str(Path(root).resolve()), "<checkout>").replace(root, "<checkout>")
            text = re.sub(r"<checkout>/src/rust(/src/rust)?", "<checkout>/src/rust", text)
            text = text.replace(hostname, "my-host")
            return text.replace(home, "~")

        def run(*args: str, timeout: int = 600, stderr: bool = True) -> str:
            p = subprocess.run([binary, *args], cwd=work, capture_output=True, text=True, timeout=timeout)
            text = (p.stderr if stderr else "") + p.stdout
            if p.returncode != 0:
                sys.exit(f"openswarm {' '.join(args)} exited {p.returncode}:\n{text}")
            return norm(text)

        out["check"] = run("check")
        out["play"] = run("play")
        out["run"] = run("run")
        rundir = sorted((work / "runs").glob("walkthrough-*"))[0]
        rid = rundir.name

        out["ls"] = "\n".join(sorted(p.name + ("/" if p.is_dir() else "") for p in rundir.iterdir())) + "\n"
        inputs = (rundir / "inputs.jsonl").read_text().splitlines()
        out["inputs"] = "\n".join(inputs[:4]) + "\n"
        events = [json.loads(l) for l in (rundir / "events.jsonl").read_text().splitlines()]
        picked = []
        for kind in ("task.post", "score", "task.refused"):
            for e in events:
                if e.get("kind") == kind:
                    picked.append(json.dumps(e, separators=(",", ":")))
                    break
        out["events"] = "\n".join(picked) + "\n"
        refused = next(e for e in events if e.get("kind") == "task.refused")
        out["refused-input"] = next(l for l in inputs if f'"seq":{refused["seq"]},' in l) + "\n"
        report = (rundir / "report.md").read_text().splitlines()
        out["report"] = norm("\n".join(report[:28])) + "\n"
        out["replay"] = run("replay", f"runs/{rid}")

        out["collector"] = run("collector", f"runs/{rid}", "--once")
        prov = subprocess.Popen([binary, "provider", "--runs", "runs", "--bind", "127.0.0.1:0"], cwd=work,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        try:
            ready = prov.stdout.readline()
            out["provider"] = norm(ready)
            m = re.search(r"(127\.0\.0\.1:\d+)", ready)
            if not m:
                sys.exit(f"no address in the provider's ready line: {ready!r}")
            base = f"http://{m.group(1)}"
            time.sleep(0.5)
            host = json.load(urllib.request.urlopen(f"{base}/v1/host", timeout=10))
            out["v1-host"] = norm(json.dumps(host, indent=2)) + "\n"
            row = json.load(urllib.request.urlopen(f"{base}/v1/runs/{rid}", timeout=10))
            row = {k: v for k, v in row.items() if k != "snapshot"}
            out["v1-run"] = norm(json.dumps(row, indent=2)) + "\n"
            evs = urllib.request.urlopen(f"{base}/v1/runs/{rid}/events?since=0", timeout=10).read().decode()
            out["v1-events"] = norm("\n".join(evs.splitlines()[:3])) + "\n"
        finally:
            prov.terminate()
            prov.wait(timeout=10)

        out["sweep"] = run("sweep", "--vary", "world.seed=[7, 8]", timeout=900, stderr=False)
        sweep = sorted((work / "runs" / "sweeps").iterdir())[0]
        out["compare"] = run("compare", f"runs/sweeps/{sweep.name}")
        out["rid"] = rid + "\n"

    for name, text in out.items():
        (HERE / f"{name}.txt").write_text(text if text.endswith("\n") else text + "\n")
        print(f"wrote {name}.txt")
    return 0


if __name__ == "__main__":
    sys.exit(main())
