#!/usr/bin/env python3
"""Write the CodeProjectEval task layer for the native kit, the way mktasks.py writes the CooperBench one.

    mkcpe.py [--only NAME,...] [--out DIR] [--project DIR]

CodeProjectEval is the 18-project set shipped in the Co-Coder repository (github.com/Flitternie/CoCoder,
Apache-2.0, arXiv:2606.00953; the set itself is from arXiv:2511.03404). One task is one whole Python project
written from its requirement documents. Six are ported: the six largest by rank of reference lines plus rank of
reference files (see SIX). The task set replaces the CooperBench layer in `src/native/cooperbench-task/`, so the
runner, the kit build and the guest client are the ones CooperBench uses:

    /opt/cooperbench/tasks/cpe_<project>-1/repo           the starting workspace, exactly what Co-Coder's
                                                          workspace_builder.build_workspace gives its agents
                                          /features/1.md  the task statement (see statement())
                                          /exclude        git exclude patterns for test-run by-products
                                          /env.sh, /venv  Python 3.10 and the project's requirements, pinned
    /opt/cooperbench/guest_client.py, prompt-pair.txt

Visible and hidden, as in the original: `check_tests/` is in the workspace; `unit_tests/` (the tests that grade)
never enters this layer. They are written to PROJECT/hidden/ on the controller together with a grading image
context (PROJECT/grader/), built and used by cpe_grade.py.

The environment is the benchmark's evaluation environment (code_team/run_unit_tests.py): Python 3.10, the
project's requirements.txt, then the runner's five pinned test packages, and `pip install -e .` where the project
ships a pyproject.toml. Versions are resolved once (`uv pip compile`, locks under native/cpe-locks/) because the
guest has no internet. The editable install is made at image build against /work/repo, the path the agent works in.
"""
from __future__ import annotations

import argparse
import fnmatch
import glob
import json
import os
import re
import shutil
import subprocess
from pathlib import Path

import mktasks

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[3]
PROJECT = Path.home() / "osw-projects/ta-faster"
PIN = "64fddee20db2b7ec992fa7e0f5b088fb9147a0fa"  # Flitternie/CoCoder, read 2026-11-16
ROOT = mktasks.ROOT
# task name -> dataset directory. Chosen 2026-11-16 by rank of reference lines + rank of reference .py files over the
# 18 projects: flask 9308/24, imapclient 3531/17, cookiecutter 2811/19, rsa 2949/14,
# djangorestframework-simplejwt 2014/31, pyjwt 2690/12. Next would be python-hl7 2434/11 and simpy 2137/12.
SIX = {
    "cpe_flask-1": "flask", "cpe_imapclient-1": "imapclient", "cpe_cookiecutter-1": "cookiecutter",
    "cpe_rsa-1": "rsa", "cpe_simplejwt-1": "djangorestframework-simplejwt", "cpe_pyjwt-1": "pyjwt",
}
# code_team/common/copy_py_overrides.yaml at PIN: .py files that are data, copied instead of written by the agent
OVERRIDES = {"djangorestframework-simplejwt": ["rest_framework_simplejwt/token_blacklist/migrations/*.py"],
             "zxcvbn": ["zxcvbn/frequency_lists.py", "zxcvbn/adjacency_graphs.py"]}
# code_team/run_unit_tests.py TEST_INFRA_PACKAGES at PIN
INFRA = ["pytest==8.4.2", "pytest-timeout==2.4.0", "pytest-json-report==1.5.0", "pytest-cov==4.1.0", "pytest-forked==1.6.0"]
EXCLUDE = ["*_cov.json", "*_report.json", ".coverage", ".coverage.*", "__pycache__/", "*.pyc", ".pytest_cache/",
           ".test_venv/", "*.egg-info/"]
SKIP_DIRS = ("__pycache__", ".pytest_cache", "unit_tests", "acceptance_tests")


def dataset(project: Path) -> Path:
    d = project / "CoCoder"
    if (d / "COMMIT").read_text().strip() != PIN:
        raise SystemExit(f"{d} is not the pinned Co-Coder checkout {PIN}")
    return d / "datasets/CodeProjectEval"


def copy(src: Path, dst: Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    if src.is_dir():
        if dst.exists():
            shutil.rmtree(dst)
        shutil.copytree(src, dst, ignore=shutil.ignore_patterns("__pycache__", ".pytest_cache", ".coverage"))
    else:
        shutil.copy2(src, dst)


def build_workspace(repo: Path, cfg: dict, out: Path) -> None:
    """The same files, by the same rules and in the same order, as Co-Coder's build_workspace followed by
    copy_tests_for_final_eval(check_tests): the allowlisted paths, the requirement documents, every non-.py file
    outside the hidden test directories, and the .py files named as data. The reference source is never copied."""
    usage = cfg.get("usage_examples")
    allow = [cfg.get("check_tests"), cfg.get("dependencies"), cfg.get("setup_shell_script")]
    allow += usage if isinstance(usage, list) else [usage] if isinstance(usage, str) and usage.strip() else []
    for rel in allow:
        if rel and (repo / rel).exists():
            copy(repo / rel, out / rel)
    for pattern in cfg.get("required_files") or []:
        for m in glob.glob(str(repo / pattern)):
            copy(Path(m), out / Path(m).relative_to(repo))
    for rel in [cfg.get("PRD"), cfg.get("architecture_design"), cfg.get("UML_class"), cfg.get("UML_sequence"), *(cfg.get("UML") or [])]:
        if rel and (repo / rel).exists():
            copy(repo / rel, out / rel)
    (out / cfg["source_code"]).mkdir(parents=True, exist_ok=True)
    patterns = OVERRIDES.get(repo.name, [])
    for root, dirs, files in os.walk(repo):
        dirs[:] = [d for d in dirs if d not in SKIP_DIRS]
        for name in files:
            src = Path(root) / name
            rel = str(src.relative_to(repo))
            if name == ".coverage" or name.startswith(".coverage."):
                continue
            if src.suffix in (".py", ".pyc") and not any(fnmatch.fnmatch(rel, p) for p in patterns):
                continue
            if not (out / rel).exists():
                copy(src, out / rel)
    copy(repo / cfg["check_tests"], out / cfg["check_tests"])
    for p in out.rglob("*"):
        if p.is_symlink():
            raise SystemExit(f"symlink in workspace: {p}")


def uml(cfg: dict) -> str:
    """The class diagram Co-Coder's prompt names: the pyreverse one when there is one."""
    rows = cfg.get("UML") or []
    return next((r for r in rows if "pyreverse" in r), rows[0] if rows else "")


def statement(project: str, cfg: dict, repo: Path) -> str:
    """The task as the benchmark states it to its single agent (codebase/pipeline.py _build_initial_prompt and the
    file rules of codebase/system_prompt.py), without the parts that describe Co-Coder's own tools and workflow.
    The requirement documents themselves are files in the workspace, byte for byte."""
    rules = (repo / "docs/implementation_integrity.md").read_text().strip()
    return f"""# Project Generation Task

Dataset: CodeProjectEval, Repository: {project}

## Requirement Documents

Read these files to understand the project:

- PRD: `{cfg['PRD']}`
- UML Class Diagram: `{uml(cfg)}`
- Architecture Design: `{cfg['architecture_design']}`

## Testing

- Test directory: `{cfg['check_tests']}/` (READ-ONLY, do not modify)
- Test command: `{cfg['check_test_script']}`
- The packages in `{cfg['dependencies']}` and the test tools are already installed. There is no internet and no
  package can be installed.

## File Protection & Boundary Rules

- The source code of the project goes in `{cfg['source_code']}/`.
- The `{cfg['check_tests']}/` directory is read-only. When test failures point to test files, examine your own
  implementation.
- The workspace is pre-populated with non-Python runtime dependencies. You MUST NOT overwrite, delete, or recreate
  any pre-existing file. Only create or modify `.py` source files that you wrote.

{rules}

## Goal

Generate a complete, working Python project that passes all tests.
"""


def lock(project: str, repo: Path, cfg: dict, refresh: bool) -> str:
    """Pinned versions for linux x86-64, Python 3.10: requirements.txt, then the benchmark's test packages."""
    path = HERE / "cpe-locks" / f"{project}.txt"
    if refresh or not path.exists():
        path.parent.mkdir(exist_ok=True)
        source = (repo / cfg["dependencies"]).read_text() + "\n" + "\n".join(INFRA) + "\n"
        made = subprocess.run(["uv", "pip", "compile", "-q", "--python-version", "3.10", "--python-platform",
                               "x86_64-manylinux_2_28", "--no-header", "--no-annotate", "-"],
                              input=source, capture_output=True, text=True, check=True).stdout
        path.write_text(made)
    text = path.read_text()
    names = {re.split(r"[=<>\[ ]", l)[0].lower().replace("_", "-") for l in text.splitlines() if l.strip()}
    target = {project.lower(), cfg["source_code"].lower().replace("_", "-")}
    if project == "pyjwt":
        target |= {"pyjwt", "jwt"}
    if names & target:  # implementation_integrity.md: the target package must not be installed
        raise SystemExit(f"{project}: the lock installs the target package {names & target}")
    return text


def write(out: Path, project_dir: Path, only: set[str] | None, refresh: bool) -> dict:
    data = dataset(project_dir)
    chosen = {n: p for n, p in SIX.items() if not only or n in only}
    if not chosen:
        raise SystemExit("no task selected")
    for d in (out, project_dir / "hidden", project_dir / "grader"):
        if d.exists():
            shutil.rmtree(d)
    (out / "tasks").mkdir(parents=True)
    (project_dir / "grader/tasks").mkdir(parents=True)
    py310 = mktasks.amd64("python", "3.10-slim-trixie")
    python = "/usr/local/bin/python3.10"
    apt = ("RUN rm -f /etc/apt/sources.list.d/debian.sources /etc/apt/sources.list \\\n"
           " && printf 'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/20261026T000000Z trixie main\\n'"
           " > /etc/apt/sources.list.d/cooperbench.list \\\n"
           " && apt-get -o Acquire::Check-Valid-Until=false update \\\n"
           " && apt-get install -y --no-install-recommends {pkgs} \\\n"
           " && rm -rf /var/lib/apt/lists/* /var/cache/apt/* /var/log/* /tmp/*")
    kit = [
        "# The six ported CodeProjectEval projects on the kit's agent guest image (x86_64). Written by",
        "# src/e2e/cooperbench/native/mkcpe.py; built on the kit build host by src/host/worker/build_kit.sh.",
        "# The grading tests (unit_tests/) and the reference source are not in this context.",
        "ARG BASE", "ARG PY310\nFROM ${PY310} AS py310\nFROM ${BASE}",
        apt.format(pkgs="python3 git " + mktasks.BASE_PACKAGES),
        "COPY --from=py310 /usr/local/ /usr/local/",
        "RUN ldconfig && python3.10 --version",
    ]
    grader = [
        "# Grading image for the ported CodeProjectEval projects: the same interpreter image and the same pinned",
        "# packages as the agent guest, nothing else. Written by mkcpe.py; built and used by cpe_grade.py.",
        f"FROM {py310}",
        "RUN apt-get update && apt-get install -y --no-install-recommends git && rm -rf /var/lib/apt/lists/*",
    ]
    shutil.copy(HERE.parent / "guest_client.py", out / "guest_client.py")
    shutil.copy(HERE / "prompt-pair.txt", out / "prompt-pair.txt")
    (out / "profile.sh").write_text(
        'case "${COOPERBENCH_TASK:-}" in *[!a-z0-9_-]*|"") ;; *) . "' + ROOT + '/tasks/$COOPERBENCH_TASK/env.sh" ;; esac\n')
    kit.append(f"COPY --chmod=0444 guest_client.py prompt-pair.txt {ROOT}/\n"
               "COPY --chmod=0444 profile.sh /etc/profile.d/cooperbench.sh")
    listing, freeze = {}, []
    for name, project in chosen.items():
        repo = data / project
        cfg = json.loads((repo / "config.json").read_text())
        ctx, dst = out / "tasks" / name, f"{ROOT}/tasks/{name}"
        build_workspace(repo, cfg, ctx / "repo")
        (ctx / "features").mkdir()
        (ctx / "features/1.md").write_text(statement(project, cfg, repo))
        (ctx / "exclude").write_text("\n".join(EXCLUDE) + "\n")
        (ctx / "env.sh").write_text(f"export PATH={dst}/venv/bin:$PATH\n")
        pins = lock(project, repo, cfg, refresh)
        (ctx / "requirements.txt").write_text(pins)
        gctx = project_dir / "grader/tasks" / name
        gctx.mkdir()
        (gctx / "requirements.txt").write_text(pins)
        editable = (repo / "pyproject.toml").exists() or (repo / "setup.py").exists()
        for rows, base in ((kit, f"tasks/{name}"), (grader, f"tasks/{name}")):
            rows.append(f"COPY {base}/requirements.txt {dst}/requirements.txt\n"
                        f"RUN python3.10 -m venv {dst}/venv"
                        f" && {dst}/venv/bin/python -m pip install --no-cache-dir --no-compile -r {dst}/requirements.txt")
            if editable:
                # run_unit_tests.py runs `pip install -e .` in the workspace; with no internet in the guest the
                # link (a .pth entry and the distribution metadata) is made here, against the path the agent uses.
                module = cfg["source_code"]
                for f in ("pyproject.toml", "setup.py", "README.md", "README.rst"):
                    if (repo / f).exists():
                        shutil.copy(repo / f, gctx / f)
                        shutil.copy(repo / f, ctx / f".editable-{f}")
                src = f"{base}/" if rows is grader else f"{base}/.editable-"
                files = [f for f in ("pyproject.toml", "setup.py", "README.md", "README.rst") if (repo / f).exists()]
                rows.append("".join(f"COPY {src}{f} /work/repo/{f}\n" for f in files)
                            + f"RUN mkdir -p /work/repo/{module} && printf '\"\"\"placeholder\"\"\"\\n' > /work/repo/{module}/__init__.py"
                            f" && {dst}/venv/bin/python -m pip install --no-cache-dir --no-deps -e /work/repo"
                            f" && rm -rf /work/repo")
        kit.append(f"COPY tasks/{name}/repo/ {dst}/repo/\nCOPY tasks/{name}/features/ {dst}/features/\n"
                   f"COPY --chmod=0444 tasks/{name}/env.sh tasks/{name}/exclude {dst}/")
        freeze.append(f"echo {name} && {dst}/venv/bin/python -m pip freeze --all")
        copy(repo / cfg["unit_tests"], project_dir / "hidden" / name / cfg["unit_tests"])
        listing[name] = {"repo": "CodeProjectEval", "task": project, "base": PIN, "profile": "cpe-python310", "features": [1],
                         "source_code": cfg["source_code"], "unit_tests": cfg["unit_tests"], "check_tests": cfg["check_tests"],
                         "unit_test_script": cfg["unit_test_script"], "check_test_script": cfg["check_test_script"]}
    kit.append(f"RUN chmod 0755 {ROOT} && chmod -R go-w {ROOT} \\\n"
               f" && /usr/local/lib/openswarm/write-manifest.sh swarm=/usr/local/bin/swarm sh=/bin/sh python={python} \\\n"
               " && (dpkg-query -W" + "".join(f" && {c}" for c in freeze) + ") > /etc/openswarm/cooperbench-packages.txt")
    (out / "Dockerfile").write_text("\n".join(kit) + "\n")
    (out / "build-args").write_text(f"PY310={py310}\n")
    (project_dir / "grader/Dockerfile").write_text("\n".join(grader) + "\n")
    made = {"schema": "cooperbench-native-tasks/1", "client_python": python, "runtime_images": {"PY310": py310},
            "source": {"repository": "github.com/Flitternie/CoCoder", "commit": PIN, "licence": "Apache-2.0"}, "tasks": listing}
    (out / "tasks.json").write_text(json.dumps(made, indent=1) + "\n")
    (project_dir / "grader/tasks.json").write_text(json.dumps(made, indent=1) + "\n")
    return made


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--only", default="", help="comma-separated task names; default all six")
    p.add_argument("--out", type=Path, default=REPO / "src/native/cooperbench-task")
    p.add_argument("--project", type=Path, default=PROJECT, help="holds CoCoder/ (the pinned checkout); receives hidden/ and grader/")
    p.add_argument("--refresh-locks", action="store_true", help="resolve the requirement pins again")
    a = p.parse_args()
    made = write(a.out, a.project, set(filter(None, a.only.split(","))) or None, a.refresh_locks)
    for n, t in made["tasks"].items():
        files = sum(1 for f in (a.out / "tasks" / n / "repo").rglob("*") if f.is_file())
        print(f"{n:22} {t['task']:32} workspace files {files}")
    print("client python", made["client_python"], "| context", a.out, "| grader", a.project / "grader")
