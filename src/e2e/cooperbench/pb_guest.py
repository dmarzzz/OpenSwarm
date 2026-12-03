"""ProgramBench tasks (arXiv:2605.03546) for the CooperBench guest client: rebuild a program from a working copy
and its documentation. Loaded by guest_client.py for a task named `pb-*`; written by native/mkprogrambench.py
into the image beside it.

The image is the benchmark's own environment (its `task_cleanroom_v6` image) with the OpenSwarm guest programs
added. Per task it holds the benchmark's starting workspace, unchanged, under

    /opt/programbench/tasks/<name>/workspace     documentation, and `executable` (root's, mode 0111)

What differs from the benchmark's own runs, all of it stated to the agent or in the experiment notes:

- The workspace is /work/repo (also reachable as /workspace). Uid agent cannot copy a file it cannot read, so
  `./executable` is a symbolic link to the reference program, left out of the hand-in.
- The benchmark's system text and task text are used word for word (prompt.json). The baseline agent's own tool
  protocol text is replaced by SCAFFOLD below.
- The hand-in is the workspace as a git diff against the starting state, compressed (ENCODED), not a tar of
  the whole directory: files git ignores, files over 1 MiB and ELF programs are left out.

Grading (`--mode pb-grade`) runs in a separate kit that also holds the hidden tests and the hand-ins: it repeats
the steps of the benchmark's `programbench eval` (eval.py at 895f6591) inside one guest. See GRADE below.
"""
from __future__ import annotations

import base64
import hashlib
import json
import os
import re
import shutil
import subprocess
import time
import xml.etree.ElementTree as ET
import zlib
from pathlib import Path

ROOT = Path("/opt/programbench")
GRADE = Path("/opt/programbench-grade")
MAGIC = "PBZ1 "
BIG = 1 << 20  # a file larger than this is never part of a hand-in
EXCLUDE = ["/executable", "target/", "__pycache__/", "*.pyc", "*.o", "*.a", "*.so", ".cache/", "node_modules/"]
SHELL_SECONDS = 180  # the benchmark's limit for one command

SCAFFOLD = """## Command execution

You work through the `bash` tool. Each call runs one shell command in a new login shell in the workspace root and
returns its output. The workspace root is `/work/repo`; `/workspace` is the same directory. One command may run for
at most {seconds} seconds. Directory and environment changes do not persist between calls. python is available as
python3. You have at most {actions} tool calls.

In this environment `./executable` is a symbolic link to the read-only reference program at `{reference}`. Your
`compile.sh` must replace that link with the program it builds. The reference stays available at that path.

Extended file attributes cannot be read here, so `ls -l` prints an "Operation not permitted" line per file beside
its normal listing. Those lines are harmless.

Your work is handed in as the files of the workspace, except what `.gitignore` excludes; compiled programs and files
over 1 MiB are always left out. It is then built with `./compile.sh` on a fresh copy, without internet. End with a
plain-text response when you are finished.
"""

TEAM = """## Working as a team

You are {me}. {n} agents ({names}) are working on this same task at the same time. Each agent has its own private
copy of the workspace and cannot see another agent's files. `send_message` sends text to every other agent; messages
arrive before your next step.

The team hands in one program. {product}
"""
MERGE_RULE = ("At the end the changes of all agents are merged with git in agent order, agent-1 first. If an agent's "
              "changes conflict with what is already merged, all of that agent's changes are left out. Two agents "
              "must therefore never create or edit the same file in different ways.")
INTEGRATOR_RULE = ("The final product is assembled by the integrator, {integrator}, who writes no part of its own. "
                   "Only the integrator's workspace is built and tested, so your work counts only if it is in there.")
INTEGRATOR = """## Working as a team

You are {me}, the integrator for a team of {n} other agents ({names}). Each of them is working on this same task in
its own private copy of the workspace. Your job is the team's final product in your own workspace: one program that
builds with `./compile.sh` and behaves like the reference. Only your workspace is built and tested.

`check_combined` fetches what each agent has shared so far, saves each agent's changes as /work/shared/agent-N.patch
and builds a trial merge in /work/combined. `wait_for_team` waits until the others have handed in. `send_message`
sends text to every other agent. How you run the integration is up to you.
"""


def encode(text: str) -> str:
    return MAGIC + base64.b64encode(zlib.compress(text.encode(), 9)).decode()


def decode(text: str) -> str:
    """The inverse of `encode`; text without the marker is returned as it is."""
    return zlib.decompress(base64.b64decode(text[len(MAGIC):])).decode() if text.startswith(MAGIC) else text


def task_dir(name: str, root: Path = ROOT) -> Path:
    d = root / "tasks" / name
    if not re.fullmatch(r"pb-[a-z0-9]+", name) or not d.is_dir():
        raise RuntimeError(f"no ProgramBench task {name!r} in this image")
    return d


def lay_out(name: str, work: Path, root: Path = ROOT) -> None:
    """The benchmark's starting workspace without its git history and without the reference program."""
    source = task_dir(name, root) / "workspace"
    work.mkdir()
    for path in sorted(source.rglob("*")):
        rel = path.relative_to(source)
        if rel.parts[0] == ".git" or rel == Path("executable"):
            continue
        target = work / rel
        if path.is_symlink():
            os.symlink(os.readlink(path), target)
        elif path.is_dir():
            target.mkdir()
        elif path.is_file():
            target.write_bytes(path.read_bytes())
            target.chmod(0o755 if path.stat().st_mode & 0o111 else 0o644)


def link_reference(name: str, work: Path, root: Path = ROOT) -> None:
    """After the starting commit: `./executable` points at the reference, and build output never enters a diff."""
    os.symlink(task_dir(name, root) / "workspace" / "executable", work / "executable")
    for key, value in (("user.name", "mini-swe-agent"), ("user.email", "mini-swe-agent@proton.me")):  # as the baseline runner sets them
        subprocess.run(["git", "config", key, value], cwd=work, check=True, timeout=30)
    info = work / ".git" / "info"
    info.mkdir(exist_ok=True)
    with (info / "exclude").open("a") as f:
        f.write("\n".join(EXCLUDE) + "\n")


def leave_out(work: Path) -> list[str]:
    """Before every `git add`: untracked files over 1 MiB and ELF programs go on the exclude list. An agent that
    forgot its .gitignore must not fill the workspace's memory with a copy of its build, or lose its hand-in."""
    listed = subprocess.run(["git", "ls-files", "--others", "--exclude-standard", "-z"], cwd=work,
                            capture_output=True, timeout=60).stdout.decode("utf-8", "replace")
    out = []
    for rel in filter(None, listed.split("\0")):
        path = work / rel
        try:
            if path.is_symlink() or not path.is_file():
                continue
            big = path.stat().st_size > BIG
            data = b"" if big else path.read_bytes()
        except OSError:
            continue
        if big or data[:4] == b"\x7fELF":
            out.append(rel)
            continue
        try:
            data.decode("utf-8")
        except UnicodeDecodeError:
            # git shows a file without NUL bytes as text, and a diff with such bytes cannot be handed in as text:
            # mark the file so its diff is the binary form, or leave it out when its name needs quoting
            if b"\0" not in data[:8000]:
                if re.search(r"[\s\"\\]", rel):
                    out.append(rel)
                else:
                    with (work / ".git" / "info" / "attributes").open("a") as f:
                        f.write(f"/{rel} -diff\n")
    if out:
        with (work / ".git" / "info" / "exclude").open("a") as f:
            f.write("".join("/" + re.sub(r"([*?\[\\#! ])", r"\\\1", rel) + "\n" for rel in out))
    return out


def render(agent: str, name: str, arm: str, agents: int, actions: int, extra: str = "", integrator: bool = False,
           root: Path = ROOT, prompt: Path = Path("/opt/cooperbench/pb-prompt.json")) -> dict:
    """This agent's assignment. `agents` counts the agents that write the program (the integrator is one more)."""
    words = json.loads(prompt.read_text())
    reference = task_dir(name, root) / "workspace" / "executable"
    index = int(re.search(r"agent-([1-9][0-9]*)$", agent)[1])
    body = words["task"].rstrip("\n") + "\n\n" + SCAFFOLD.format(seconds=SHELL_SECONDS, actions=actions, reference=reference)
    team = agents + 1 if integrator else agents
    if arm == "solo":
        if index != 1 or agents != 1:
            raise RuntimeError("the solo arm has exactly one agent")
        peers = []
    else:
        if index > team:
            raise RuntimeError(f"{agent} is not one of {team} agents")
        writers = ", ".join(f"agent-{k}" for k in range(1, agents + 1))
        if integrator and index == team:
            body += "\n" + INTEGRATOR.format(me=agent, n=agents, names=writers)
        else:
            product = INTEGRATOR_RULE.format(integrator=f"agent-{team}") if integrator else MERGE_RULE
            body += "\n" + TEAM.format(me=agent, n=agents, names=writers, product=product)
        peers = [f"agent-{k}" for k in range(1, team + 1) if k != index]
    plan = task_dir(name, root) / "plan.md"
    if extra and "{plan}" in extra:  # a plan of pieces written before the run, the same file for every agent
        extra = extra.replace("{plan}", plan.read_text().strip())
    if extra:
        body = body.rstrip("\n") + "\n\n" + extra.strip() + "\n"
    return {"description": body, "system": words["system"], "communication": arm == "comm" and bool(peers),
            "peer": peers[0] if peers else None, "peers": peers, "integrator": integrator and index == team,
            "source": str(task_dir(name, root) / "workspace"),
            "setup": lambda work: lay_out(name, work, root), "after_base": lambda work: link_reference(name, work, root),
            "before_add": leave_out, "encode": encode}


# ---- GRADE: the benchmark's evaluation, step for step, inside one guest ------------------------------------
#
# `programbench eval` starts a container from the task image, unpacks the hand-in, removes `./executable`,
# runs `./compile.sh` without internet, keeps the built program, and then for every test branch starts a fresh
# container from that state, unpacks the branch's test archive over the workspace, puts the built program back
# and runs `eval/run.sh`, which writes `eval/results.xml`. Here the container is the guest: the same image
# files, uid agent instead of root, /workspace a link to /work/repo, and a fresh copy of the built
# workspace per branch instead of a fresh container. An entry of kind `reference` skips the build and tests the
# reference program itself: it shows which hidden tests this environment cannot pass for any hand-in.

LETTER = {"passed": "p", "failure": "f", "error": "e", "skipped": "s", "system_error": "x"}
PLUGIN_DIR = "/tmp/programbench-grader-plugins"
PLUGIN = "programbench_pytest_timeout"
RUN_TESTS = (
    'export PROGRAMBENCH_PYTEST_ORIGINAL_PYTHONPATH="${PYTHONPATH-}" && '
    'export PROGRAMBENCH_PYTEST_ORIGINAL_ADDOPTS="${PYTEST_ADDOPTS-}" && '
    f'export PYTHONPATH="{PLUGIN_DIR}${{PYTHONPATH:+:$PYTHONPATH}}" && '
    f'export PYTEST_ADDOPTS="${{PYTEST_ADDOPTS:-}} -p {PLUGIN} --reruns=2 --reruns-delay=1" && '
    "chmod +x ./eval/run.sh && ./eval/run.sh"
)
SEED_GIT = (
    "if [ ! -d .git ]; then GIT_AUTHOR_DATE='2000-01-01T00:00:00Z' GIT_COMMITTER_DATE='2000-01-01T00:00:00Z' "
    "git -c init.defaultBranch=gold init -q && git -c user.email=gold@local -c user.name=gold -c commit.gpgsign=false "
    "add -A && GIT_AUTHOR_DATE='2000-01-01T00:00:00Z' GIT_COMMITTER_DATE='2000-01-01T00:00:00Z' "
    "git -c user.email=gold@local -c user.name=gold -c commit.gpgsign=false commit -q --allow-empty -m gold; fi"
)


def statuses(xml_text: str) -> dict[str, str]:
    """Test name -> one letter, read from JUnit XML the way the benchmark's `parse_test_results` reads it."""
    out = {}
    for case in ET.fromstring(xml_text).iter("testcase"):
        name = f"{case.get('classname')}.{case.get('name')}" if case.get("classname") else case.get("name")
        if not name:
            continue
        kinds = [c.tag for c in case if c.tag in ("failure", "error", "skipped")]
        if len(kinds) > 1 and len(set(kinds)) == 1:
            kinds = kinds[:1]
        status = "passed" if not kinds else ({"failure": "failure", "error": "error", "skipped": "skipped"}[kinds[0]]
                                             if len(kinds) == 1 else "system_error")
        out[name] = LETTER[status]
    return out


def merge(base: Path, patches: list[str], work: Path) -> list[dict]:
    """The hand-ins of a team merged with git in agent order onto the starting state, in `work`. A hand-in that
    does not apply, or conflicts with what is already merged, is left out whole. One hand-in is the same code path."""
    git = lambda *a, **k: subprocess.run(  # noqa: E731
        ["git", "-c", "user.name=grader", "-c", "user.email=grader@localhost", *a], cwd=work, capture_output=True,
        text=True, timeout=300, **k)
    git("init", "-q", "-b", "main"); git("add", "--all"); git("commit", "-q", "--allow-empty", "-m", "base")
    start = git("rev-parse", "HEAD").stdout.strip()
    rows = []
    for i, text in enumerate(patches, 1):
        row = {"agent": f"agent-{i}", "status": "empty"}
        rows.append(row)
        if not text.strip():
            continue
        git("checkout", "-q", "-b", f"a{i}", start)
        if git("apply", "--index", "--binary", "-", input=text).returncode:
            row["status"] = "does-not-apply"
            git("checkout", "-q", "-f", "main"); git("reset", "-q", "--hard")
            continue
        git("commit", "-q", "-m", f"agent-{i}"); git("checkout", "-q", "main")
        if git("merge", "--no-edit", "-q", f"a{i}").returncode:
            git("merge", "--abort")
            row["status"] = "conflict"
        else:
            row["status"] = "merged"
    return rows


def copy_tree(source: Path, target: Path) -> None:
    """Content, modes and symbolic links, nothing else. `cp` exits 1 in the guest in both its hard-link and its
    plain form (r1116-221919, r1116-223740), and Python's copytree reads extended attributes, which the guest's
    filter refuses; this is the same kind of copy as the client's copy_baseline."""
    target.mkdir()
    for root, dirs, files in os.walk(source):
        here = target / Path(root).relative_to(source)
        for name in dirs + files:
            path, new = Path(root) / name, here / name
            if path.is_symlink():
                os.symlink(os.readlink(path), new)
            elif path.is_dir():
                new.mkdir()
            elif path.is_file():
                with path.open("rb") as reader, new.open("wb") as writer:
                    shutil.copyfileobj(reader, writer, 1 << 20)
                new.chmod(path.stat().st_mode & 0o777)
        dirs[:] = [d for d in dirs if not (Path(root) / d).is_symlink()]
    for root, dirs, _ in os.walk(target, topdown=False):  # directory modes last, so a read-only directory can be filled
        for name in dirs:
            if not (Path(root) / name).is_symlink():
                (Path(root) / name).chmod((source / (Path(root) / name).relative_to(target)).stat().st_mode & 0o777)


def grade(agent: str, host, root: Path = ROOT, grade_root: Path = GRADE, work: Path = Path("/work/repo")) -> dict:
    """Grade the hand-in whose number is this guest's agent number and submit the result as this guest's patch."""
    entries = json.loads((grade_root / "index.json").read_text())["entries"]
    index = int(re.search(r"agent-([1-9][0-9]*)$", agent)[1])
    if index > len(entries):
        return host.submit(encode(json.dumps({"schema": "programbench-native-grade/1", "id": None})))
    entry = entries[index - 1]
    out = {"schema": "programbench-native-grade/1", "id": entry["id"], "task": entry["task"], "kind": entry["kind"],
           "error": None, "steps": [], "branches": {}}

    log = work.parent / "step.log"

    def step(name, command, timeout, cwd=work):
        t0 = time.monotonic()
        r = host.shell(f"{{ {command}; }} > {log} 2>&1; code=$?; tail -c 3000 {log}; exit $code", cwd, timeout=timeout,
                       output_cap=4000)
        out["steps"].append({"step": name, "exit": r["exit_code"], "timed_out": r["timed_out"],
                             "seconds": round(time.monotonic() - t0, 1), "tail": r["output"][-1500:]})
        return r["exit_code"] == 0 and not r["timed_out"]

    try:
        stash = work.parent / "stash"
        stash.mkdir()
        lay_out(entry["task"], work, root)
        reference = task_dir(entry["task"], root) / "workspace" / "executable"
        if entry["kind"] == "reference":
            out["executable_sha256"] = "reference"
        else:
            texts = [decode((grade_root / "submissions" / p).read_text()) for p in entry["patches"]]
            out["merge"] = merge(work, texts, work)
            out["patch_sha256"] = [hashlib.sha256(t.encode()).hexdigest() for t in texts]
            if not any(r["status"] == "merged" for r in out["merge"]):
                raise RuntimeError("no_submission")
            if not step("clear_stale_executable", "rm -f ./executable", 20) or not step("seed_git", SEED_GIT, 120):
                raise RuntimeError("prepare_failed")
            if not step("compile", "chmod +x ./compile.sh && ./compile.sh", 900):
                raise RuntimeError("compile_failed")
            if not step("copy_executable", f"mv ./executable {stash}/executable", 300):
                raise RuntimeError("copy_executable_failed")
            out["executable_sha256"] = hashlib.sha256((stash / "executable").read_bytes()).hexdigest()
        built = work.parent / "built"
        os.rename(work, built)
        Path(PLUGIN_DIR).mkdir(parents=True, exist_ok=True)
        shutil.copyfile(grade_root / f"{PLUGIN}.py", Path(PLUGIN_DIR) / f"{PLUGIN}.py")
        os.environ["PYTEST_XDIST_AUTO_NUM_WORKERS"] = str(os.cpu_count() or 1)
        for branch in entry["branches"]:
            row = out["branches"][branch] = {"error": None, "tests": {}}
            copy_tree(built, work)
            try:
                archive = grade_root / "tests" / entry["task"] / f"{branch}.tar.gz"
                ok = step(f"unpack:{branch}", f"tar -xzf {archive} -C .", 300)
                put = (f"rm -f ./executable && ln -s {reference} ./executable" if entry["kind"] == "reference"
                       else f"rm -f ./executable && cp {stash}/executable ./executable && chmod +x ./executable")
                ok = ok and step(f"restore_executable:{branch}", put, 300)
                if not ok:
                    row["error"] = "prepare_failed"
                    continue
                step(f"clean:{branch}", "rm -f eval/results.xml results.xml; test -f eval/run.sh && "
                     "sed -i 's/--timeout-method=thread/--timeout-method=signal/g' eval/run.sh || true", 120)
                step(f"run_tests:{branch}", RUN_TESTS, 3600)
                try:
                    text = (work / "eval" / "results.xml").read_text()
                    row["tests"] = statuses(text)
                    if entry["kind"] == "reference":  # why the reference fails a test here: a few messages per branch
                        row["sample"] = [
                            [f"{c.get('classname')}.{c.get('name')}", (f.get("message") or f.text or "")[:240]]
                            for c in ET.fromstring(text).iter("testcase") for f in list(c)[:1] if f.tag in ("failure", "error")][:12]
                except (OSError, ET.ParseError) as error:
                    row["error"] = f"results_read_failed: {type(error).__name__}"
            finally:
                shutil.rmtree(work, ignore_errors=True)
    except Exception as error:  # every failure is a recorded outcome of this hand-in, never a missing result
        out["error"] = str(error)[:200] if isinstance(error, RuntimeError) else f"{type(error).__name__}: {error}"[:200]
    return host.submit(encode(json.dumps(out, separators=(",", ":"))))
