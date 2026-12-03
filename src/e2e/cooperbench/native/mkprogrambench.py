#!/usr/bin/env python3
"""Write the task layer for ProgramBench tasks (arXiv:2605.03546), the way mktasks.py writes the CooperBench one.

    mkprogrambench.py [--only NAME,...] [--out DIR]                      the agents' kit
    mkprogrambench.py --grade DIR [--only NAME,...] [--out DIR]          the grading kit for the hand-ins in DIR

Output: `src/native/cooperbench-task/` (the Docker context `build_kit.sh` builds on the kit build host; nothing
is pulled or built on this machine). The image is the benchmark's own `task_cleanroom_v6` image of the first
task, pinned by digest (Ubuntu 22.04, Rust 1.92, Go 1.21, the benchmark's offline package caches; the five
chosen images share every layer but their workspace), with the OpenSwarm guest programs copied in:

    /opt/programbench/tasks/<name>/workspace     the benchmark's starting workspace of each task, bytes, owners
                                                 and modes as shipped (`executable` is root's, mode 0111)
    /opt/programbench/tasks/<name>/plan.md       optional: a plan of pieces written before the run (plans/)
    /opt/cooperbench/guest_client.py, pb_guest.py, pb-prompt.json
    /workspace -> /work/repo                     the benchmark's workspace path
    /etc/profile.d/programbench.sh               the image's PATH and toolchain variables (swarm-init clears them)

The grading kit adds, under /opt/programbench-grade: the hidden test archives of every chosen task (from the
pinned Hugging Face revision, by sha256), pytest-timeout and pytest-rerunfailures (the benchmark installs them
from the internet while it tests; a guest has none), the benchmark's retry plugin and the hand-ins to grade.
The test archives contain the original source code: they exist only in the grading kit, never in the agents'.

Setuid bits are removed from the image by the guest's write-manifest.sh, so the benchmark's `sudo` for
package managers does not work. Without internet it has nothing to install from.
"""
from __future__ import annotations

import argparse
import json
import shutil
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[3]
DATA = HERE / "programbench"
PYTHON = "/usr/bin/python3.10"
PROFILE = """export PATH=/usr/local/go/bin:/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export DEBIAN_FRONTEND=noninteractive RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo
export GOMODCACHE=/usr/local/go/mod-cache HOME="${HOME:-/work}"
export PAGER=cat MANPAGER=cat LESS=-R PIP_PROGRESS_BAR=off TQDM_DISABLE=1
"""


def stage(name: str) -> str:
    return name.replace("-", "_")


def write(out: Path, only: set[str] | None, grade: Path | None) -> dict:
    pins = json.loads((DATA / "pins.json").read_text())
    tasks = {n: t for n, t in pins["tasks"].items() if not only or n in only}
    if not tasks:
        raise SystemExit("no task selected")
    if out.exists():
        shutil.rmtree(out)
    out.mkdir(parents=True)
    first = next(iter(tasks))
    d = ["# syntax=docker/dockerfile:1",
         "# ProgramBench task environments on the benchmark's own image, with the OpenSwarm guest programs added.",
         "# Written by src/e2e/cooperbench/native/mkprogrambench.py; built on the kit build host by build_kit.sh.",
         "ARG BASE"]
    d += [f"ARG {stage(n).upper()}" for n in tasks]
    d.append("FROM ${BASE} AS osw")
    d += [f"FROM ${{{stage(n).upper()}}} AS {stage(n)}" for n in tasks]
    d.append(f"FROM {stage(first)}")
    d.append("USER root\nWORKDIR /")
    # the identities and directories the agent stage of src/rust/guest/Dockerfile makes
    d.append('RUN set -eux; [ "$(id -u agent)" = 1000 ] && [ "$(id -g agent)" = 1000 ]; usermod -d /work agent; \\\n'
             "    groupadd --gid 1001 runner; \\\n"
             "    useradd --uid 1001 --gid 1001 --home-dir /run/runner --no-create-home --shell /usr/sbin/nologin runner; \\\n"
             "    install -d -m 0700 -o 1000 -g 1000 /work; install -d -m 0700 -o 0 -g 0 /run/openswarm /etc/openswarm; \\\n"
             "    install -d -m 0755 -o 0 -g 0 /etc/ssl/certs /usr/local/lib/openswarm /opt/programbench/tasks /opt/cooperbench; \\\n"
             "    chmod 0700 /root")  # the benchmark's image has /root at 0755; the guest's probe agent/no-root-files refuses that
    d.append("COPY --from=osw /usr/local/bin/swarm-init /usr/local/bin/swarm /usr/local/bin/\n"
             "COPY --from=osw /usr/local/lib/openswarm/write-manifest.sh /usr/local/lib/openswarm/write-manifest.sh\n"
             "COPY --from=osw /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt\n"
             "COPY --from=osw /etc/openswarm/ca-certificates.sha256 /etc/openswarm/image-role /etc/openswarm/")
    for n, t in tasks.items():
        dst = f"/opt/programbench/tasks/{n}"
        # a bind mount and `cp -a` as root: owners and modes exactly as the benchmark's image has them
        d.append(f"RUN --mount=type=bind,from={stage(n)},source=/workspace,target=/mnt/pb set -eux; mkdir {dst}; \\\n"
                 f"    cp -a /mnt/pb {dst}/workspace; \\\n"
                 f"    echo '{t['executable_sha256']}  {dst}/workspace/executable' | sha256sum -c -; \\\n"
                 f"    [ \"$(stat -c '%u %a' {dst}/workspace/executable)\" = '0 111' ]")
        plan = DATA / "plans" / f"{n}.md"
        if plan.exists():
            (out / "plans").mkdir(exist_ok=True)
            shutil.copyfile(plan, out / "plans" / f"{n}.md")
            d.append(f"COPY --chmod=0444 plans/{n}.md {dst}/plan.md")
    d.append("RUN rm -rf /workspace && ln -s /work/repo /workspace")
    shutil.copy(HERE.parent / "guest_client.py", out / "guest_client.py")
    shutil.copy(HERE.parent / "pb_guest.py", out / "pb_guest.py")
    shutil.copy(HERE / "prompt-pair.txt", out / "prompt-pair.txt")
    shutil.copy(DATA / "prompt.json", out / "pb-prompt.json")
    (out / "profile.sh").write_text(PROFILE)
    d.append("COPY --chmod=0444 guest_client.py pb_guest.py prompt-pair.txt pb-prompt.json /opt/cooperbench/\n"
             "COPY --chmod=0444 profile.sh /etc/profile.d/programbench.sh")
    if grade is not None:
        index = json.loads((grade / "index.json").read_text())
        g = "/opt/programbench-grade"
        plug = pins["retry_plugin"]
        d.append(f"RUN pip3 install --no-cache-dir pytest-timeout=={plug['pytest_timeout']} "
                 f"pytest-rerunfailures=={plug['pytest_rerunfailures']}")
        for n, t in tasks.items():
            for branch, blob in t["branches"].items():
                url = (f"https://huggingface.co/datasets/{pins['tests_dataset']}/resolve/{pins['tests_revision']}/"
                       f"{t['instance']}/tests/{branch}.tar.gz")
                d.append(f"ADD --chmod=0444 --checksum=sha256:{blob['sha256']} {url} {g}/tests/{n}/{branch}.tar.gz")
        shutil.copytree(grade, out / "grade")
        shutil.copy(DATA / "programbench_pytest_timeout.py", out / "grade" / "programbench_pytest_timeout.py")
        for entry in index["entries"]:
            if entry["task"] not in tasks:
                raise SystemExit(f"entry {entry['id']} needs task {entry['task']}")
        d.append(f"COPY grade/ {g}/\nRUN chmod -R a+rX,go-w {g}")
    d.append("RUN chmod 0755 /opt/programbench /opt/cooperbench && chmod -R go-w /opt/programbench /opt/cooperbench \\\n"
             f" && /usr/local/lib/openswarm/write-manifest.sh swarm=/usr/local/bin/swarm sh=/bin/sh python={PYTHON} \\\n"
             " && (dpkg-query -W && pip3 freeze --all) > /etc/openswarm/cooperbench-packages.txt")
    d.append('ENTRYPOINT ["/usr/local/bin/swarm-init"]')
    (out / "Dockerfile").write_text("\n".join(d) + "\n")
    (out / "build-args").write_text("".join(f"{stage(n).upper()}={t['image']}\n" for n, t in tasks.items()))
    listing = {"schema": "programbench-native-tasks/1", "client_python": PYTHON, "role": "grade" if grade else "agents",
               "programbench_commit": pins["programbench_commit"], "tests_revision": pins["tests_revision"],
               "tasks": {n: {"instance": t["instance"], "image": t["image"], "features": [1],
                             "scored_tests": t["scored_tests"]} for n, t in tasks.items()}}
    if grade is not None:
        listing["grade_entries"] = len(index["entries"])
    (out / "tasks.json").write_text(json.dumps(listing, indent=1) + "\n")
    return listing


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--only", default="", help="comma-separated task names; default all pinned tasks")
    p.add_argument("--grade", type=Path, help="a directory made by pb_grade.py collect: index.json and submissions/")
    p.add_argument("--out", type=Path, default=REPO / "src/native/cooperbench-task")
    a = p.parse_args()
    made = write(a.out, set(filter(None, a.only.split(","))) or None, a.grade)
    for n, t in made["tasks"].items():
        print(f"{n:12} {t['instance']:48} scored tests {t['scored_tests']}")
    print("role", made["role"], "| client python", made["client_python"], "| context", a.out)
