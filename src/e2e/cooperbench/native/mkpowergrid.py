#!/usr/bin/env python3
"""Write the task layer for Power Outage (`po-grid`), a port of the MAC Bench task of that name (Bespoke Labs,
benchmarks.bespokelabs.ai/multi-agent-coordination-bench, read 2026-11-19), and the grader's data.

    mkpowergrid.py [--out DIR] [--project DIR]

Agents' kit (`src/native/cooperbench-task/`, built by build_kit.sh on the kit build host): the kit's agent image
with Debian trixie's python3 and git, the guest programs, and under /opt/cooperbench/tasks/po-grid/ the common
workspace (README template, powergrid/grid/ code, the public map, a skeleton controller) and each area's sealed
private data (po_guest.py). Grader (`PROJECT/grader/`, never in the image): public map, the true private data of
every area and the hidden scenarios' seeds; po_grade.py reads it.

The grid comes from gen.make(GRID_SEED). GRID_SEED and HIDDEN are in this file only, never in the image.
"""
from __future__ import annotations

import argparse
import json
import shutil
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[3]
SRC = HERE / "powergrid"
sys.path.insert(0, str(SRC / "grid"))
sys.path.insert(0, str(HERE.parent))
import gen  # noqa: E402
import po_guest  # noqa: E402
from mktasks import BASE_PACKAGES, ROOT  # noqa: E402

GRID_SEED = 7340987712935501163
HIDDEN = list(range(900001, 900025))  # 24 hidden scenarios
PROJECT = Path.home() / "osw-projects/power-outage"
PYTHON = "/usr/bin/python3.13"
NAME = "po-grid"
CODE = ["engine.py", "run.py", "host.py", "scenario.py", "gen.py", "standin.py", "study.py"]

SKELETON = '''"""Controller of one area. See README.md for the interface and grid/standin.py for a working example."""


class Controller:
    def __init__(self, area, public, private):
        self.area, self.public, self.private = area, public, private

    def step(self, obs):
        return {}
'''


def write(out: Path, project: Path) -> dict:
    public, private = gen.make(GRID_SEED)
    for d in (out, project / "grader"):
        if d.exists():
            shutil.rmtree(d)
    ctx = out / "tasks" / NAME
    common = ctx / "common"
    (common / "grid").mkdir(parents=True)
    (common / "areas").mkdir()
    for f in CODE:
        shutil.copy(SRC / "grid" / f, common / "grid" / f)
    (common / "grid" / "public.json").write_text(json.dumps(public, indent=1) + "\n")
    (common / "areas" / "skeleton.py").write_text(SKELETON)
    n_units = sum(len(p["units"]) for p in private.values())
    n_feeders = sum(len(p["feeders"]) for p in private.values())
    readme = (SRC / "README.md").read_text()
    readme = readme.replace("36 tie lines", f"{len(public['ties'])} tie lines").replace(
        "about 90 generating units", f"{n_units} generating units").replace("about 650\nfeeders", f"{n_feeders}\nfeeders")
    (common / "README.md").write_text(readme)
    (common / ".gitignore").write_text("__pycache__/\n*.pyc\nlogs/\n")
    (ctx / "sealed").mkdir()
    for a, p in private.items():
        (ctx / "sealed" / a).write_bytes(po_guest.seal(a, p))
    g = project / "grader"
    (g / "private").mkdir(parents=True)
    (g / "public.json").write_text(json.dumps(public, indent=1) + "\n")
    for a, p in private.items():
        (g / "private" / f"{a}.json").write_text(json.dumps(p, indent=1) + "\n")
    (g / "hidden.json").write_text(json.dumps({"seeds": HIDDEN}) + "\n")
    for f in CODE:
        shutil.copy(SRC / "grid" / f, g / f)
    shutil.copy(HERE.parent / "guest_client.py", out / "guest_client.py")
    shutil.copy(HERE.parent / "po_guest.py", out / "po_guest.py")
    shutil.copy(HERE / "prompt-pair.txt", out / "prompt-pair.txt")
    d = [
        "# Power Outage (po-grid) on the kit's agent guest image (x86_64). Written by",
        "# src/e2e/cooperbench/native/mkpowergrid.py; built on the kit build host by src/host/worker/build_kit.sh.",
        "ARG BASE", "FROM ${BASE}",
        "RUN rm -f /etc/apt/sources.list.d/debian.sources /etc/apt/sources.list \\\n"
        " && printf 'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/20261026T000000Z trixie main\\n'"
        " > /etc/apt/sources.list.d/cooperbench.list \\\n"
        " && apt-get -o Acquire::Check-Valid-Until=false update \\\n"
        f" && apt-get install -y --no-install-recommends python3 git {BASE_PACKAGES} \\\n"
        " && rm -rf /var/lib/apt/lists/* /var/cache/apt/* /var/log/* /tmp/*",
        f"RUN {PYTHON} --version",
        f"COPY --chmod=0444 guest_client.py po_guest.py prompt-pair.txt {ROOT}/",
        f"COPY tasks/{NAME}/ {ROOT}/tasks/{NAME}/",
        f"RUN chmod -R a+rX {ROOT} && chmod 0755 {ROOT} && chmod -R go-w {ROOT} \\\n"
        f" && /usr/local/lib/openswarm/write-manifest.sh swarm=/usr/local/bin/swarm sh=/bin/sh python={PYTHON} \\\n"
        " && dpkg-query -W > /etc/openswarm/cooperbench-packages.txt",
    ]
    (out / "Dockerfile").write_text("\n".join(d) + "\n")
    (out / "build-args").write_text("")
    listing = {"schema": "cooperbench-native-tasks/1", "client_python": PYTHON, "runtime_images": {},
               "source": {"benchmark": "MAC Bench (Bespoke Labs), task Power Outage", "read": "2026-11-19"},
               "tasks": {NAME: {"repo": "powergrid", "task": NAME, "features": [1], "profile": "po-python313"}}}
    (out / "tasks.json").write_text(json.dumps(listing, indent=1) + "\n")
    return {"ties": len(public["ties"]), "units": n_units, "feeders": n_feeders}


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--out", type=Path, default=REPO / "src/native/cooperbench-task")
    p.add_argument("--project", type=Path, default=PROJECT)
    a = p.parse_args()
    print(write(a.out, a.project), "| context", a.out, "| grader", a.project / "grader")
