#!/usr/bin/env python3
"""Grade one CodeProjectEval workspace with the benchmark's hidden unit tests, in an owned guest on this Mac.

    cpe_grade.py build                               build the grading image (PROJECT/grader, written by mkcpe.py)
    cpe_grade.py grade TASK PATCH OUT [--tests unit|check]
    cpe_grade.py reference TASK OUT [--tests unit|check]    the dataset's own source, to prove the port

What is graded is the starting workspace with the patch applied by git on this Mac (no code runs here). Then, as
code_team/run_unit_tests.py of the pinned Co-Coder checkout does: the hidden `unit_tests/` directory replaces
whatever is at that path, and the project's `unit_test_script` runs as `PYTHONPATH=. python -m pytest ...
--continue-on-collection-errors -s --color=yes --timeout=20`. The result is passed / total, where total is the larger of
pytest's collected count and the number of `def test_` in the test files, as in that script. The guest is an Apple
container with no network, 2 CPUs and 2 GiB, from the image whose packages are the agent guest's pins.

A receipt is written for every attempt. `valid` is false when the guest or pytest did not produce a summary; such
a run has no score, it is not a zero.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from uuid import uuid4

HERE = Path(__file__).resolve().parent
PROJECT = Path.home() / "osw-projects/ta-faster"
IMAGE = "cpe-grade:1"
TEST_TIMEOUT = 20  # seconds per test (the reference suites take 5 to 22 s in all)
ROOT = "/opt/cooperbench"
# task -> (hidden tests the dataset's own source passes, hidden tests collected on it), this image, 2026-11-16.
# The second number is the fixed denominator of every result: the benchmark's own total shrinks when a test file
# fails to import, which would make results of different runs incomparable.
REFERENCE = {"cpe_flask-1": (481, 490), "cpe_imapclient-1": (267, 267), "cpe_cookiecutter-1": (368, 375),
             "cpe_rsa-1": (99, 100), "cpe_simplejwt-1": (185, 191), "cpe_pyjwt-1": (290, 294)}


def sh(argv, **kw):
    return subprocess.run([str(a) for a in argv], capture_output=True, text=True, **kw)


def tasks(project: Path) -> dict:
    return json.loads((project / "grader/tasks.json").read_text())["tasks"]


def image_digest() -> str:
    rows = json.loads(sh(["container", "image", "inspect", IMAGE]).stdout or "[]")
    text = json.dumps(rows)
    found = re.search(r"sha256:[0-9a-f]{64}", text)
    return found[0] if found else ""


def apply(base: Path, patch: Path | None, tree: Path) -> dict:
    """Starting workspace plus the patch, applied by git with no hooks and no code execution."""
    shutil.copytree(base, tree, symlinks=True)
    if patch is None:
        return {"status": "none"}
    text = patch.read_bytes()
    if not text.strip():
        return {"status": "empty"}
    git = ["git", "-c", "core.hooksPath=/dev/null", "-C", tree]
    sh([*git, "init", "-q"])
    done = sh([*git, "apply", "--binary", "--whitespace=nowarn", patch.resolve()])
    shutil.rmtree(tree / ".git", ignore_errors=True)
    return {"status": "applied" if done.returncode == 0 else "does-not-apply", "stderr": done.stderr[-2000:]}


def parse(output: str, tree: Path) -> dict:
    """run_unit_tests.py's own reading of pytest's output."""
    stripped = re.sub(r"\x1b\[[0-9;]*m", "", output)
    info: dict = {}
    got = re.search(r"collected\s+(\d+)\s+items?", stripped)
    if got:
        info["collected"] = int(got[1])
    m = None
    for m in re.finditer(r"=+\s+([\d\w\s,]+?)\s+in\s+[\d.]+s?(?:\s*\([^)]*\))?\s*=+", stripped):
        pass  # the last summary line: test output printed with -s can contain look-alikes earlier
    if m:
        for part in m[1].split(","):
            n = re.match(r"(\d+)\s+(\w+)", part.strip())
            if n:
                info[n[2]] = int(n[1])
    source = 0
    for d in ("unit_tests", "tests", "test"):
        if (tree / d).is_dir():
            for f in sorted((tree / d).rglob("test_*.py")):
                source += len(re.findall(r"(?m)^\s*(?:async\s+)?def\s+test_", f.read_text(errors="replace")))
    collected = info.get("collected", 0)
    info["source_count"] = source
    info["total"] = max(collected, source) if source > 0 else collected
    info["summary_found"] = bool(m)
    return info


def grade(task: str, patch: Path | None, out: Path, which: str = "unit", project: Path = PROJECT,
          reference: bool = False, timeout: int = 1200) -> dict:
    t = tasks(project)[task]
    if out.exists():
        raise SystemExit(f"{out} exists; every attempt keeps its own directory")
    out.mkdir(parents=True)
    base = HERE.parents[3] / "src/native/cooperbench-task/tasks" / task / "repo"
    if not base.is_dir():
        raise SystemExit("run mkcpe.py first")
    work = Path(tempfile.mkdtemp(prefix="cpe-grade-", dir=project / "tmp" if (project / "tmp").is_dir() else None))
    tree = work / "repo"
    receipt = {"schema": "cpe-grade/1", "task": task, "tests": which, "image": IMAGE, "image_digest": image_digest(),
               "patch_sha256": hashlib.sha256(patch.read_bytes()).hexdigest() if patch else None, "valid": False}
    try:
        receipt["apply"] = apply(base, patch, tree)
        if reference:
            src = project / "CoCoder/datasets/CodeProjectEval" / t["task"]
            for f in src.rglob("*.py"):
                rel = f.relative_to(src)
                if rel.parts[0] in (t["unit_tests"], t["check_tests"], "acceptance_tests") or "__pycache__" in rel.parts:
                    continue
                if not (tree / rel).exists():
                    (tree / rel).parent.mkdir(parents=True, exist_ok=True)
                    shutil.copy(f, tree / rel)
            receipt["apply"] = {"status": "reference"}
        if receipt["apply"]["status"] == "does-not-apply":
            receipt["error"] = "the patch does not apply to the starting workspace"
        else:
            if which == "unit":
                shutil.rmtree(tree / t["unit_tests"], ignore_errors=True)
                shutil.copytree(project / "hidden" / task / t["unit_tests"], tree / t["unit_tests"])
            script = t["unit_test_script" if which == "unit" else "check_test_script"].split()
            if script[0] in ("pytest", "py.test"):
                script[0] = "python -m pytest"
            # --timeout is run_unit_tests.py's own option (pytest-timeout, signal method), which it leaves off by
            # default. Here it is always on: code that hangs in one test would otherwise hold the guest for the
            # whole 30-minute ceiling at every graded point. A test that times out counts as failed.
            cmd = "PYTHONPATH=. " + " ".join(script) + f" --continue-on-collection-errors -s --color=yes --timeout={TEST_TIMEOUT}"
            name = f"cpe-grade-{uuid4().hex[:12]}"
            argv = ["container", "run", "--rm", "--name", name, "--arch", "amd64", "--rosetta", "--network", "none",
                    "--cpus", "2", "--memory", "2048M", "--volume", f"{tree}:/work/repo", "--workdir", "/work/repo",
                    "--entrypoint", "/bin/bash", IMAGE, "-c",
                    f"export PATH={ROOT}/tasks/{task}/venv/bin:$PATH PYTHONDONTWRITEBYTECODE=1; {cmd}; echo CPE_EXIT=$?"]
            receipt["command"] = cmd
            started = time.monotonic()
            try:
                done = subprocess.run(argv, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout)
                text = done.stdout.decode("utf-8", "replace")
                receipt["container_exit"] = done.returncode
            except subprocess.TimeoutExpired as late:
                text = (late.stdout or b"").decode("utf-8", "replace")
                receipt["overall_timed_out"] = timeout
                sh(["container", "delete", "--force", name])
            receipt["seconds"] = round(time.monotonic() - started, 1)
            (out / "output.txt").write_text(text)
            code = re.search(r"CPE_EXIT=(\d+)", text)
            receipt["pytest_exit"] = int(code[1]) if code else None
            info = parse(text, tree)
            receipt["result"] = info
            # A score needs pytest to have run to its own exit inside the guest. Exit 0 or 1 with a summary is the
            # normal case. When the handed-in code breaks the hidden suite's conftest, pytest stops before any test
            # (exit 4, no summary): that is the code's result, zero passed, as the benchmark's script counts it.
            # A missing exit line, a timeout or an internal pytest error (3) is not a score.
            broke = receipt["pytest_exit"] in (2, 4, 5) and bool(re.search(r"while loading conftest|errors? during collection|no tests ran", text))
            receipt["valid"] = bool("overall_timed_out" not in receipt and info["total"] > 0
                                    and ((info["summary_found"] and receipt["pytest_exit"] in (0, 1, 2)) or broke))
            if receipt["valid"]:
                receipt["passed"], receipt["total"] = info.get("passed", 0), info["total"]
                receipt["reference_total"] = REFERENCE[task][1] if task in REFERENCE else None
                if broke and not info["summary_found"]:
                    receipt["note"] = "the hidden suite could not start on this code; zero tests passed"
    finally:
        shutil.rmtree(work, ignore_errors=True)
        (out / "receipt.json").write_text(json.dumps(receipt, indent=1) + "\n")
    return receipt


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    sub.add_parser("build")
    g = sub.add_parser("grade"); g.add_argument("task"); g.add_argument("patch", type=Path); g.add_argument("out", type=Path)
    g.add_argument("--tests", choices=["unit", "check"], default="unit")
    r = sub.add_parser("reference"); r.add_argument("task"); r.add_argument("out", type=Path)
    r.add_argument("--tests", choices=["unit", "check"], default="unit")
    a = p.parse_args()
    if a.cmd == "build":
        sys.exit(subprocess.run(["container", "build", "--arch", "amd64", "-t", IMAGE, "."], cwd=PROJECT / "grader").returncode)
    x = grade(a.task, getattr(a, "patch", None), a.out, a.tests, reference=a.cmd == "reference")
    print(json.dumps({k: x.get(k) for k in ("task", "tests", "valid", "passed", "total", "seconds", "pytest_exit", "error")}))


if __name__ == "__main__":
    main()
