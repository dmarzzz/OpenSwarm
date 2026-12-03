#!/usr/bin/env python3
"""Write the one CooperBench task layer for the native kit: every ported task environment side by side.

    mktasks.py [--only NAME,...] [--out DIR]

Output: `src/native/cooperbench-task/` (a Docker context `build_kit.sh` layers onto the agent image).
One image holds all tasks, so the pair, the arm and the number of agents are run arguments of
`guest_client.py` (`--task --features --arm`), not a reason to build a kit:

    /opt/cooperbench/tasks/<repo>-<task>/repo        clean baseline, no history
                                        /features/N.md  every feature description of the task
                                        /env.sh         PATH and caches, sourced by the login shell
                                        /venv           the task's Python packages (Python tasks)
    /opt/cooperbench/guest_client.py, prompt-pair.txt
    /etc/profile.d/cooperbench.sh                     sources tasks/$COOPERBENCH_TASK/env.sh

Inputs are the Mac harness's admitted baselines and requirement pins (campaign g55f) and the pinned
CooperBench dataset checkout. Differences from the per-pair images: packages live in a per-task venv
(`--system-site-packages`) instead of the interpreter's site-packages, and tasks of one Python or Go
minor share one runtime image. Not ported: tiktoken (Rust build) and react-hook-form (Node).
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[3]
MAC_HOME = "/path/to/OpenSwarm"
# CB_MAC names a copy of the Mac checkout's inputs on another machine (for example ~/osw/mac-inputs). The campaign
# file names some inputs by their absolute Mac path; catalog() reads those under CB_MAC as well.
MAC = Path(os.environ.get("CB_MAC") or Path.home() / "OpenSwarm")
DATASET = MAC / ".runs/cooperbench-verification-20261024/upstream/dataset"
CAMPAIGN = MAC / ".runs/cooperbench-phase3-20261111/confirmation-g55f.json"
PYTHON = {"jinja-python311": "3.11", "python311": "3.11", "pillow-python311": "3.11", "python312": "3.12", "llama-python310": "3.10"}
BASE_PACKAGES = "patch less libexpat1 libbz2-1.0 libffi8 liblzma5 libreadline8t64 libsqlite3-0 libssl3t64 zlib1g"
PILLOW_PACKAGES = ("build-essential libjpeg-dev zlib1g-dev libpng-dev libtiff-dev libfreetype6-dev liblcms2-dev"
                   " libopenjp2-7-dev libwebp-dev tcl8.6-dev tk8.6-dev python3-tk")
ROOT = "/opt/cooperbench"


def amd64(repo: str, tag: str) -> str:
    """The linux/amd64 manifest digest of a Docker Official Image tag, from Google's mirror of Docker Hub."""
    req = urllib.request.Request(f"https://mirror.gcr.io/v2/library/{repo}/manifests/{tag}", headers={
        "Accept": "application/vnd.oci.image.index.v1+json,application/vnd.docker.distribution.manifest.list.v2+json"})
    with urllib.request.urlopen(req, timeout=30) as r:
        index = json.load(r)
    digest = next(m["digest"] for m in index["manifests"]
                  if m.get("platform", {}).get("os") == "linux" and m["platform"]["architecture"] == "amd64")
    return f"docker.io/library/{repo}@{digest}"


def catalog() -> dict:
    """name -> task facts, one row per distinct (repo, task) of the campaign frame that has a ported profile."""
    tasks = {}
    for case in json.loads(CAMPAIGN.read_text())["cases"]:
        name = f"{case['repo'].removesuffix('_task')}-{case['task']}"
        if name in tasks or case["profile"] in ("node22", "tiktoken-python311"):
            continue
        argv = case["images"]["solo"]["args"]
        opt = lambda flag: argv[argv.index(flag) + 1].removeprefix(MAC_HOME + "/") if flag in argv else None  # noqa: E731
        fixture = DATASET / case["repo"] / f"task{case['task']}"
        tasks[name] = {
            "repo": case["repo"], "task": case["task"], "base": case["base"], "profile": case["profile"],
            "baseline": opt("--repo"), "requirements": opt("--python-requirements"),
            "pytest_compat": "--pytest-compat" in argv, "llama_cache": opt("--llama-cache"),
            "admission_receipt": case["admission_receipt"],
            "features": sorted(int(d.name[7:]) for d in fixture.glob("feature*")),
        }
    return tasks


def env_sh(name: str, t: dict) -> str:
    d, lines = f"{ROOT}/tasks/{name}", []
    if t["profile"] in PYTHON:
        lines.append(f"export PATH={d}/venv/bin:$PATH")
    if t["pytest_compat"]:
        lines.append("export PYTEST_ADDOPTS='-W ignore::pytest.PytestRemovedIn10Warning'")
    if t["profile"] == "pillow-python311":
        lines.append("if [ -d /work/repo/src/PIL ] && [ ! -e /work/.pillow-cache-ready ]; then\n"
                     f"  cp {d}/pillow-cache/*.so /work/repo/src/PIL/ && touch /work/.pillow-cache-ready\nfi")
    if t["profile"] == "llama-python310":
        lines += ["export PYTHONPATH=/work/repo/llama-index-core:/work/repo/src:/work/repo",
                  f"export NLTK_DATA={ROOT}/llama-cache/nltk", f"export TIKTOKEN_CACHE_DIR={ROOT}/llama-cache/tiktoken"]
    if t["profile"].startswith("go"):
        lines.append("export GOCACHE=/work/.cache/go-build\nif [ ! -d \"$GOCACHE\" ]; then\n"
                     f"  mkdir -p /work/.cache && cp -R {d}/go-cache \"$GOCACHE\"\nfi")
    return "\n".join(lines) + "\n"


def write(out: Path, only: set[str] | None) -> dict:
    tasks = {n: t for n, t in catalog().items() if not only or n in only}
    if not tasks:
        raise SystemExit("no task selected")
    if out.exists():
        shutil.rmtree(out)
    (out / "tasks").mkdir(parents=True)
    minors = sorted({PYTHON[t["profile"]] for t in tasks.values() if t["profile"] in PYTHON})
    go = any(t["profile"].startswith("go") for t in tasks.values())
    llama = [n for n, t in tasks.items() if t["profile"] == "llama-python310"]
    args = {f"PY{m.replace('.', '')}": amd64("python", f"{m}-slim-trixie") for m in minors}
    if go:
        args["GO122"] = amd64("golang", "1.22.12-bookworm")
    packages = BASE_PACKAGES + (" " + PILLOW_PACKAGES if any(t["profile"] == "pillow-python311" for t in tasks.values()) else "")
    stages = "".join(f"ARG {a}\n" for a in args) + "".join(f"FROM ${{{a}}} AS {a.lower()}\n" for a in args)
    # 3.11 last: /usr/local/bin/python3 and the launch row are 3.11 whenever a 3.11 task is present.
    order = [m for m in minors if m != "3.11"] + [m for m in minors if m == "3.11"]
    client_python = f"/usr/local/bin/python{order[-1]}" if order else "/usr/bin/python3"
    d = [
        "# Every ported CooperBench task environment on the kit's agent guest image (x86_64). Written by",
        "# src/e2e/cooperbench/native/mktasks.py; built on the kit build host by src/host/worker/build_kit.sh.",
        "# All feature descriptions ship readable: the client renders its own assignment from run arguments.",
        "ARG BASE", stages + "FROM ${BASE}",
        "RUN rm -f /etc/apt/sources.list.d/debian.sources /etc/apt/sources.list \\\n"
        " && printf 'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/20261026T000000Z trixie main\\n'"
        " > /etc/apt/sources.list.d/cooperbench.list \\\n"
        " && apt-get -o Acquire::Check-Valid-Until=false update \\\n"
        f" && apt-get install -y --no-install-recommends python3 git {packages} \\\n"
        " && rm -rf /var/lib/apt/lists/* /var/cache/apt/* /var/log/* /tmp/*",
    ]
    d += [f"COPY --from=py{m.replace('.', '')} /usr/local/ /usr/local/" for m in order]
    if go:
        d.append("COPY --from=go122 /usr/local/go/ /usr/local/go/\n"
                 "RUN ln -s /usr/local/go/bin/go /usr/local/bin/go && ln -s /usr/local/go/bin/gofmt /usr/local/bin/gofmt"
                 " && go version | grep -E '^go version go1[.]22[.][0-9]+ linux/amd64$'")
    if order:
        d.append("RUN ldconfig && " + " && ".join(f"python{m} --version" for m in order))
    shutil.copy(HERE.parent / "guest_client.py", out / "guest_client.py")
    shutil.copy(HERE / "prompt-pair.txt", out / "prompt-pair.txt")
    (out / "profile.sh").write_text(
        'case "${COOPERBENCH_TASK:-}" in *[!a-z0-9_-]*|"") ;; *) . "' + ROOT + '/tasks/$COOPERBENCH_TASK/env.sh" ;; esac\n')
    d.append(f"COPY --chmod=0444 guest_client.py prompt-pair.txt {ROOT}/\n"
             "COPY --chmod=0444 profile.sh /etc/profile.d/cooperbench.sh")
    if llama:
        cache = MAC / tasks[llama[0]]["llama_cache"]
        (out / "llama-inputs").mkdir()
        for name in ("receipt.json", "stopwords.zip", "punkt_tab.zip", "cl100k_base.tiktoken", "vocab.bpe", "encoder.json"):
            shutil.copyfile(cache / name, out / "llama-inputs" / name)
        shutil.copy(HERE.parent / "prepare_llama_cache.py", out / "prepare_llama_cache.py")
        d.append(f"COPY llama-inputs/ {ROOT}/llama-inputs/\nCOPY --chmod=0444 prepare_llama_cache.py {ROOT}/prepare_llama_cache.py")
    freeze = []
    for name, t in tasks.items():
        ctx, dst = out / "tasks" / name, f"{ROOT}/tasks/{name}"
        shutil.copytree(MAC / t["baseline"], ctx / "repo", symlinks=True)
        (ctx / "features").mkdir()
        fixture = DATASET / t["repo"] / f"task{t['task']}"
        for f in t["features"]:
            shutil.copyfile(fixture / f"feature{f}" / "feature.md", ctx / "features" / f"{f}.md")
        (ctx / "env.sh").write_text(env_sh(name, t))
        if t["profile"] in PYTHON:
            py = f"python{PYTHON[t['profile']]}"
            requirements = (MAC / t["requirements"]).read_text()
            (ctx / "requirements.txt").write_text(requirements)
            # requirements and venv before the repository: a baseline edit keeps the package layer
            d.append(f"COPY tasks/{name}/requirements.txt {dst}/requirements.txt\n"
                     f"RUN {py} -m venv --system-site-packages {dst}/venv"
                     f" && {dst}/venv/bin/python -m pip install --no-cache-dir --no-compile -r {dst}/requirements.txt")
            freeze.append(f"echo {name} && {dst}/venv/bin/python -m pip freeze --all")
        d.append(f"COPY tasks/{name}/repo/ {dst}/repo/\nCOPY tasks/{name}/features/ {dst}/features/\n"
                 f"COPY --chmod=0444 tasks/{name}/env.sh {dst}/env.sh")
        if t["profile"] == "pillow-python311":
            d.append(f"RUN cp -R {dst}/repo /tmp/pillow-build && cd /tmp/pillow-build"
                     f" && {dst}/venv/bin/python setup.py build_ext --inplace && mkdir {dst}/pillow-cache"
                     f" && cp src/PIL/*.so {dst}/pillow-cache/ && cd / && rm -rf /tmp/pillow-build")
        if t["profile"].startswith("go"):
            d.append(f"RUN cd {dst}/repo && GOCACHE={dst}/go-cache go test -run '^$' ./...")
        if llama and name == llama[0]:
            d.append(f"RUN {dst}/venv/bin/python {ROOT}/prepare_llama_cache.py {ROOT}/llama-inputs {ROOT}/llama-cache")
            freeze.append(f"cat {ROOT}/llama-cache/sha256.txt")
    d.append(f"RUN chmod 0755 {ROOT} && chmod -R go-w {ROOT} \\\n"
             f" && /usr/local/lib/openswarm/write-manifest.sh swarm=/usr/local/bin/swarm sh=/bin/sh python={client_python} \\\n"
             " && (dpkg-query -W" + "".join(f" && {c}" for c in freeze) + ") > /etc/openswarm/cooperbench-packages.txt")
    (out / "Dockerfile").write_text("\n".join(d) + "\n")
    (out / "build-args").write_text("".join(f"{k}={v}\n" for k, v in sorted(args.items())))
    listing = {"schema": "cooperbench-native-tasks/1", "client_python": client_python, "runtime_images": args,
               "tasks": {n: {k: t[k] for k in ("repo", "task", "base", "profile", "features", "admission_receipt")}
                         for n, t in tasks.items()}}
    (out / "tasks.json").write_text(json.dumps(listing, indent=1) + "\n")
    return listing


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--only", default="", help="comma-separated task names; default all ported tasks")
    p.add_argument("--out", type=Path, default=REPO / "src/native/cooperbench-task")
    a = p.parse_args()
    made = write(a.out, set(filter(None, a.only.split(","))) or None)
    for n, t in made["tasks"].items():
        print(f"{n:34} {t['profile']:18} features {t['features']}")
    print("client python", made["client_python"], "| context", a.out)
