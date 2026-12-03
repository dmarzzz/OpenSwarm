#!/usr/bin/env python3
"""Write the task layer for five large Commit0-lite libraries (arXiv:2412.01769) in the form `mktasks.py` writes.

    mktasks_commit0.py [--only babel,jinja,...] [--out DIR]

Commit0 gives an agent a library with every function body removed, and scores the share of the
library's own unit tests that pass. The tests ship in the repository and the agent can read and run
them; that is kept. Each library becomes one task with one feature:

    /opt/cooperbench/tasks/commit0_<lib>-0/repo        the benchmark's base commit (bodies removed, tests present)
                                          /features/1.md  the instruction
                                          /venv           the library's test dependencies, without the library
                                          /check.json     how the client scores a snapshot (guest_client.run_check)
                                          /reference.txt  ids of the tests that pass on the reference commit

Nothing is downloaded to this machine. The Dockerfile fetches both commits of each library from
github.com/commit-0 on the kit build host, in a separate build stage per library: that stage
installs the dependencies, runs the reference commit's tests once to list the tests that count, and
is thrown away, so the reference source is never in the guest image. Rows are from the dataset
wentingzhao/commit0_combined (read 2026-11-16).

Differences from the benchmark, all stated in the lane notes: no internet in the guest (the paper's
agents could search the web); the published source of all five libraries is uninstalled from every
venv, since several are dependencies of the others' documentation tools; minitorch is installed
without requirements.extra.txt (torch, streamlit and other packages its tests do not import);
pytest-timeout is added so one hanging test cannot hold a check.
"""
from __future__ import annotations

import argparse
import json
import shutil
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[3]
ROOT = "/opt/cooperbench"
GITHUB = "https://codeload.github.com/commit-0"
DISTS = "Babel babel Jinja2 jinja2 marshmallow chardet minitorch"  # never left installed from the package index

LIBS = {
    "babel": {"python": "3.10", "base": "18c7b9ba45304f654c2e5866c624dc229a18fccf", "reference": "d420ee38d0e5d765478482d077f8aee060db8511",
              "pre": "python scripts/download_import_cldr.py", "deps": "pip install -e '.[dev]'", "tests": "tests/", "tests_published": 5663,
              "generated": ["babel/locale-data", "babel/global.dat"]},
    "jinja": {"python": "3.10", "base": "264454b5141372a2511aafe9d4c5b3d07f913f0b", "reference": "2fc6e52a298ddeef8245098ccee00c3700184d40",
              "deps": "pip install -r requirements/dev.txt -r requirements/tests.txt && pip install -e .", "tests": "tests/", "tests_published": 851},
    "marshmallow": {"python": "3.10", "base": "bd290d2b49f5030a2369aedc5538cffa4815982d", "reference": "b9646e326c511c11fc07aef4aa0004c14a5d454c",
                    "deps": "pip install -e '.[dev]'", "tests": "tests/", "tests_published": 1229},
    "chardet": {"python": "3.12", "base": "5539fa54d17ec61bacb4d3bb29ec6fba9dfcb882", "reference": "ff5dcb25a59990e43683b8e9057f6f746bfb2658",
                "deps": "pip install 'hypothesis>=6.0.0,<7.0.0' 'pytest>=8.3.2,<9.0.0' && pip install -e .", "tests": ".", "tests_published": 376,
                "restore": ["tests", "test.py"]},
    "minitorch": {"python": "3.10", "base": "1fc342c98ef62dec22a5b4c82d68f653320edc75", "reference": "7d35d597ad226e73289e6920fbc1e83ea6148c8b",
                  "deps": "pip install -r requirements.txt && pip install numba==0.60 && pip install -e .", "tests": "tests/", "tests_published": 230},
}
CONFIG = ["conftest.py", "setup.cfg", "pyproject.toml", "tox.ini", "pytest.ini"]  # restored with the tests before a check

FEATURE = """This repository is the Python library `{lib}` with the bodies of its functions and methods removed. \
You need to complete the implementations for all functions (i.e., those with pass statements) and pass the unit tests. \
Do not change the names of existing functions or classes, as they may be referenced from other code like unit tests, etc.

The library's own unit tests are in the repository and are the only measure of this work: the score is the share of \
those tests that pass. There are no hidden tests. Run them with `python -m pytest {tests}` (add `-x -q` or a path to \
run a part). The tests and the test configuration are put back to their original form before scoring, so editing them \
changes nothing.

There is no network. The published source of this library is not installed anywhere in this machine; the \
documentation sources in the repository are the specification.
"""

IDS = '''import sys, xml.etree.ElementTree as ET
for case in ET.parse(sys.argv[1]).iter("testcase"):
    if not any(child.tag in ("failure", "error", "skipped") for child in case):
        print(f"{case.get('classname', '')}::{case.get('name', '')}")
'''


def name_of(lib: str) -> str:
    return f"commit0_{lib}-0"


def write(out: Path, only: set[str] | None) -> dict:
    import mktasks  # the Docker Official Image digests and the shared head of the layer

    # minitorch is left out unless named: its reference commit passes 15 of its 230 tests (211 fail with
    # "NotImplementedError: Need to implement", kit build of 2026-11-17), so there is no list of tests that count.
    libs = {k: v for k, v in LIBS.items() if (k in only if only else k != "minitorch")}
    if not libs:
        raise SystemExit("no library selected")
    if out.exists():
        shutil.rmtree(out)
    (out / "tasks").mkdir(parents=True)
    minors = sorted({v["python"] for v in libs.values()})
    args = {f"PY{m.replace('.', '')}": mktasks.amd64("python", f"{m}-slim-trixie") for m in minors}
    client_python = f"/usr/local/bin/python{minors[-1]}"
    d = ["# Five Commit0-lite libraries on the kit's agent guest image (x86_64). Written by",
         "# src/e2e/cooperbench/native/mktasks_commit0.py; built on the kit build host by src/host/worker/build_kit.sh.",
         "ARG BASE", "".join(f"ARG {a}\n" for a in args).rstrip("\n")]
    (out / "ids.py").write_text(IDS)
    for lib, v in libs.items():
        name, py = name_of(lib), f"PY{v['python'].replace('.', '')}"
        t, venv = f"{ROOT}/tasks/{name}", f"{ROOT}/tasks/{name}/venv"
        test = f"python -m pytest {v['tests']} -q -p no:cacheprovider --timeout=300"
        others = " ".join(x for x in DISTS.split() if x.lower() not in (lib, {"jinja": "jinja2"}.get(lib, lib)))
        keep = " && ".join(f"cp -R /ref/{g} /base/{g}" for g in v.get("generated", [])) or "true"
        d.append(
            f"FROM ${{{py}}} AS ref_{lib}\n"
            f"ADD {GITHUB}/{lib}/tar.gz/{v['reference']} /tmp/ref.tar.gz\n"
            f"ADD {GITHUB}/{lib}/tar.gz/{v['base']} /tmp/base.tar.gz\n"
            "COPY ids.py /tmp/ids.py\n"
            "RUN apt-get update && apt-get install -y --no-install-recommends git && rm -rf /var/lib/apt/lists/*"
            " && mkdir /ref /base /out && tar xzf /tmp/ref.tar.gz -C /ref --strip-components=1"
            " && tar xzf /tmp/base.tar.gz -C /base --strip-components=1\n"
            # the same path in this stage and in the guest image, so the venv can be copied across
            # pip 23 and the wheel ensurepip bundles carry a copy of chardet: newer pip everywhere, bundle removed
            # the venv is made by python3.X itself: its bin/python then names /usr/local/bin/python3.X, which the
            # guest image keeps, and not /usr/local/bin/python, which the guest image takes from the last runtime copied
            f"RUN python -m pip install --no-cache-dir --upgrade pip && python{v['python']} -m venv {venv} && . {venv}/bin/activate"
            " && pip install --no-cache-dir --upgrade pip && rm -f /usr/local/lib/python3*/ensurepip/_bundled/pip-*.whl && cd /ref"
            f" && pip install --no-cache-dir --no-compile pytest-timeout && {v.get('pre', 'true')}"
            f" && {v['deps'].replace('pip install', 'pip install --no-cache-dir --no-compile')}\n"
            # the tests that count are the ones the reference commit passes, listed once here
            f"RUN . {venv}/bin/activate && cd /ref && ({test} --junitxml=/out/ref.xml > /out/ref.log 2>&1 || true)"
            " && python /tmp/ids.py /out/ref.xml > /out/reference.txt && wc -l /out/reference.txt && tail -3 /out/ref.log"
            f" && test $(wc -l < /out/reference.txt) -ge {v['tests_published'] // 2}\n"
            # leave the dependencies, drop every copy of the five libraries, keep this library's metadata only
            # The library's own install metadata stays (tests read it); it is an editable install whose path, /ref,
            # does not exist in the guest, so no source comes with it. The base commit cannot be installed instead:
            # babel's does not even import before the agent has worked on it.
            f"RUN . {venv}/bin/activate && {keep} && (pip uninstall -y {others} || true)"
            " && pip freeze --all > /out/freeze.txt"
            f" && ! find {venv}/lib/python3*/site-packages /usr/local/lib/python3*/site-packages -maxdepth 3 -type d"
            " \\( -path '*/site-packages/jinja2' -o -path '*/site-packages/babel' -o -path '*/site-packages/marshmallow'"
            " -o -path '*/site-packages/chardet' -o -path '*/site-packages/minitorch' -o -path '*/pip/_vendor/chardet' \\) | grep .")
    d.append("FROM ${BASE}\n"
             "RUN rm -f /etc/apt/sources.list.d/debian.sources /etc/apt/sources.list \\\n"
             " && printf 'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/20261026T000000Z trixie main\\n'"
             " > /etc/apt/sources.list.d/cooperbench.list \\\n"
             " && apt-get -o Acquire::Check-Valid-Until=false update \\\n"
             f" && apt-get install -y --no-install-recommends python3 git {mktasks.BASE_PACKAGES} \\\n"
             " && rm -rf /var/lib/apt/lists/* /var/cache/apt/* /var/log/* /tmp/*")
    d += [f"COPY --from=ref_{next(l for l, v in libs.items() if v['python'] == m)} /usr/local/ /usr/local/" for m in minors]
    d.append("RUN ldconfig && " + " && ".join(f"python{m} --version" for m in minors))
    shutil.copy(HERE.parent / "guest_client.py", out / "guest_client.py")
    shutil.copy(HERE / "prompt-pair.txt", out / "prompt-pair.txt")
    (out / "profile.sh").write_text(
        'case "${COOPERBENCH_TASK:-}" in *[!a-z0-9_-]*|"") ;; *) . "' + ROOT + '/tasks/$COOPERBENCH_TASK/env.sh" ;; esac\n')
    d.append(f"COPY --chmod=0444 guest_client.py prompt-pair.txt {ROOT}/\n"
             "COPY --chmod=0444 profile.sh /etc/profile.d/cooperbench.sh")
    freeze = []
    for lib, v in libs.items():
        name = name_of(lib)
        ctx, t = out / "tasks" / name, f"{ROOT}/tasks/{name}"
        (ctx / "features").mkdir(parents=True)
        (ctx / "features/1.md").write_text(FEATURE.format(lib=lib, tests=v["tests"]))
        (ctx / "env.sh").write_text(f"export PATH={t}/venv/bin:$PATH\nexport NUMBA_CACHE_DIR=/work/.numba\n")
        (ctx / "check.json").write_text(json.dumps({
            "restore": v.get("restore", [v["tests"].rstrip("/")]) + CONFIG, "reference": "reference.txt", "timeout": 1800,
            "command": f"python -m pytest {v['tests']} -q -p no:cacheprovider --timeout=300 --junitxml=$JUNIT"}, indent=1) + "\n")
        d.append(f"COPY --from=ref_{lib} {t}/venv/ {t}/venv/\nCOPY --from=ref_{lib} /base/ {t}/repo/\n"
                 f"COPY --from=ref_{lib} /out/reference.txt /out/freeze.txt {t}/\n"
                 f"COPY tasks/{name}/features/ {t}/features/\nCOPY --chmod=0444 tasks/{name}/env.sh tasks/{name}/check.json {t}/")
        freeze.append(f"echo {name} && wc -l < {t}/reference.txt && cat {t}/freeze.txt")
        # each venv must run its own Python and its pytest in the guest image, not only in its build stage
        d.append(f"RUN {t}/venv/bin/python -c 'import sys, pytest; assert sys.version_info[:2] == ({v['python'].replace('.', ', ')}), sys.version'")
    d.append(f"RUN chmod 0755 {ROOT} && chmod -R go-w {ROOT} \\\n"
             f" && /usr/local/lib/openswarm/write-manifest.sh swarm=/usr/local/bin/swarm sh=/bin/sh python={client_python} \\\n"
             " && (dpkg-query -W" + "".join(f" && {c}" for c in freeze) + ") > /etc/openswarm/cooperbench-packages.txt")
    (out / "Dockerfile").write_text("\n".join(d) + "\n")
    (out / "build-args").write_text("".join(f"{k}={v}\n" for k, v in sorted(args.items())))
    listing = {"schema": "cooperbench-native-tasks/1", "client_python": client_python, "runtime_images": args,
               "grading": "in-guest",  # cb.py: scored by each task's check.json at every snapshot, not by the pair grader
               "tasks": {name_of(lib): {"repo": f"commit-0/{lib}", "task": 0, "base": v["base"], "reference": v["reference"],
                                        "profile": f"commit0-python{v['python'].replace('.', '')}", "features": [1],
                                        "tests_published": v["tests_published"]} for lib, v in libs.items()}}
    (out / "tasks.json").write_text(json.dumps(listing, indent=1) + "\n")
    return listing


if __name__ == "__main__":
    import sys
    sys.path.insert(0, str(HERE))
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--only", default="", help="comma-separated library names; default all five")
    p.add_argument("--out", type=Path, default=REPO / "src/native/cooperbench-task")
    a = p.parse_args()
    made = write(a.out, set(filter(None, a.only.split(","))) or None)
    for n, t in made["tasks"].items():
        print(f"{n:28} {t['profile']:20} tests published {t['tests_published']}")
    print("client python", made["client_python"], "| context", a.out)
