#!/usr/bin/env python3
"""Run and grade CooperBench cells on the Firecracker path with one binary and one kit.

    cb.py run TASK FEATURES ARM [--lane L] [--model M] [--effort E] [--memory-mib N] [--tag T]
    cell key upstream=openrouter (or an https URL) sends model calls through an OpenAI-compatible proxy;
    the key is <config>/keys/upstream.key, e.g. model=deepseek/deepseek-v4-flash upstream=openrouter
    cb.py batch FILE [--lanes K]      lines: TASK FEATURES ARM [key=value ...]; a fresh host per cell
    cb.py grade RUN
    cb.py table                       one line per graded run
    cb.py down [--lane L]

TASK is a name from `bin/tasks.json` (`pallets_click-2068`), FEATURES a comma list (`2,9` or
`1,2,3,4`), ARM one of `comm` (one agent per feature, messages on), `no-comm` (one agent per
feature, no messages) or `solo` (one agent, all features). The agent count follows from the arm
and the feature list; nothing is rebuilt between cells. One lane is one project directory and one
leased host; lanes run in parallel, cells in a lane one after another.

Everything lives under ~/osw-projects/cb: bin/ (build.sh), lanes/L/, runs/RUN/{cell.json,
submissions/, merged.patch, grade/}. Grading runs on this Mac with the pinned upstream runner:
two features use the unchanged pair and solo scorers; any other count merges the agents' patches
with git in agent order (a patch that conflicts is left out and recorded) and runs each feature's
hidden tests on the result.
"""
from __future__ import annotations

import argparse
import base64
import zlib
import concurrent.futures
import contextlib
import fcntl
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import mktasks  # noqa: E402

P = Path(os.environ.get("CB_PROJECT") or Path.home() / "osw-projects/cb")  # another task set keeps its own project folder
FRESH = False  # batch --fresh: one run per host
MAC = mktasks.MAC
UPSTREAM = MAC / ".runs/cooperbench-verification-20261024/upstream"
BINDIR = Path(os.environ.get("CB_BIN_DIR") or P / "bin")  # a second build can live beside the first
BIN = BINDIR / "openswarm"


def bindir() -> Path:
    """Where tasks.json and the kit pin live: CB_BIN_DIR, else bin/ under the project (read at call time)."""
    return Path(os.environ.get("CB_BIN_DIR") or P / "bin")
LOCK = {"schema": "openswarm.lock/1", "note": "written by openswarm (new, init); edit openswarm.toml, never this file",
        "world": {"name": "cooperbench", "kind": "builtin", "knobs": 3}, "base": {"builtin": "cooperbench"},
        "lineage": {"from": "init"}}
SPEC = """# Written by src/e2e/cooperbench/native/cb.py for one cell; edit the cell, not this file.
name = "{name}"

[world]
name = "cooperbench"
seed = {seed}
duration_s = {duration}
channels = {{ topology = "{topology}", public = false, messageBudget = {budget}, maxChars = 1000, inbox = 100 }}
state = true
state_every = 1
{world_extra}
[agents]
count = {count}
client = "command"
model = "{model}"
command = ["{python}", "-IB", "/opt/cooperbench/guest_client.py", "--agent", "{{agent}}", "--model", "{{model}}", "--task", "{task}", "--features", "{features}", "--arm", "{arm}"{extra}{sharing}{jobsarg}{keeparg}, "--max-actions", "{actions}", "--max-output-tokens", "{output_tokens}"{effort}, "--api", "{api}"]
command_row = "python"
episodes = 1
episode_timeout_s = {timeout}

[sandbox]
kind = "firecracker"
cpus = {cpus}
memory_mib = {memory}
start_parallel = {parallel}

[gateway]
mode = "{gw_mode}"{gw_upstream}
models = ["{model}"]
record_bodies = true
max_output_tokens = {output_tokens}
"""


UPSTREAMS = {"openrouter": "https://openrouter.ai/api"}


def sh(argv, **kw):
    return subprocess.run([str(a) for a in argv], capture_output=True, text=True, **kw)


def lane_dir(lane: str) -> Path:
    d = P / "lanes" / lane
    d.mkdir(parents=True, exist_ok=True)
    if not (d / "openswarm.lock").exists():
        (d / "openswarm.lock").write_text(json.dumps(LOCK, indent=2) + "\n")
    return d


def native_records(directory: Path) -> Path:
    """Match the pinned native launcher's project-state location, without modifying it."""
    real = str(directory.resolve())
    name = re.sub(r"[^A-Za-z0-9_-]", "-", directory.resolve().name)[:40] or "project"
    root = Path(os.environ.get("OPENSWARM_STATE_DIR") or Path.home() / ".local/state/openswarm")
    return root / "projects" / f"{name}-{hashlib.sha256(real.encode()).hexdigest()[:16]}" / "runs"


def process_identity(pid: int) -> str:
    """The UTC start time and command recorded by the native host launcher."""
    return subprocess.run(["ps", "-p", str(pid), "-o", "lstart=", "-o", "command="],
                          capture_output=True, text=True,
                          env=dict(os.environ, TZ="UTC0", LC_ALL="C")).stdout.strip()


def launch_attempt(argv, *, cwd, stdout, mint_timeout_s=180):
    """Serialize only ID minting; the unchanged native CLI executes concurrently afterward.

    The native human ID has one-second precision and is minted after planning.
    Every new controller and retry must share this gate; older loaded controllers
    still require coordinated launches. No native ID or evidence is renamed.
    """
    records = native_records(Path(cwd))
    # One gate for every project folder of this state directory: run IDs are unique across all its projects
    # (the collision check below globs them all), so batches with different CB_PROJECT must share the gate.
    gate = records.parents[1] / "cb-launch.lock"
    gate.parent.mkdir(parents=True, exist_ok=True)
    with gate.open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        before = set(records.glob("*.json"))
        # Inherit the lock until explicitly unlocked: if this parent dies before
        # minting, its still-live native child cannot silently leave the gate open.
        child = subprocess.Popen(argv, cwd=cwd, stdout=stdout, stderr=subprocess.STDOUT,
                                 pass_fds=(lock.fileno(),))
        try:
            deadline = time.monotonic() + mint_timeout_s
            minted = None
            while child.poll() is None:
                for path in records.glob("*.json"):
                    try:
                        record = json.loads(path.read_text())
                    except (OSError, ValueError):
                        continue
                    if (record.get("pid") == child.pid and record.get("pid_identity_tz") == "UTC0"
                            and record.get("spec") == str(Path(cwd).resolve() / "openswarm.toml")
                            and record.get("id") == path.stem
                            and re.fullmatch(r"r\d{4}-\d{6}", path.stem)
                            and record.get("pid_identity")
                            and record.get("pid_identity") == process_identity(child.pid)):
                        if path in before:
                            raise FileExistsError(f"native run ID reused in lane: {path.stem}")
                        minted = path
                        break
                if minted:
                    break
                if time.monotonic() >= deadline:
                    raise TimeoutError(f"native PID {child.pid} did not publish a matching run record")
                time.sleep(0.05)
            # Even a child that exits before observation may have minted an ID.
            # Wait for the clock after observation, never a fixed delay after spawn.
            observed = time.time()
            settle = time.monotonic() + 1
            while int(time.time()) <= int(observed) or time.monotonic() < settle:
                time.sleep(0.05)
            if minted:
                conflicts = [p for p in records.parents[1].glob(f"*/runs/{minted.name}") if p != minted]
                target = P / "runs" / minted.stem
                if conflicts or target.exists() or target.is_symlink():
                    raise FileExistsError(f"native run ID collision: {minted.stem}; existing evidence preserved")
        except BaseException:
            if child.poll() is None:
                child.terminate()  # exact owned PID; native SIGTERM handler performs cleanup
            while child.poll() is None:
                try:
                    child.wait()
                except KeyboardInterrupt:
                    pass  # a second interrupt must not release an unknown live minter
            raise
        finally:
            fcntl.flock(lock, fcntl.LOCK_UN)
    return child.wait()


def jobs_of(cell: dict) -> list:
    """[(task, [features])] for a multi-project cell, else []."""
    return [(n, [int(f) for f in fs.split(",")]) for n, fs in (j.split(":") for j in cell["jobs"].split(";"))] if cell.get("jobs") else []


def same_cell(saved: dict, requested: dict) -> bool:
    """Only exact input metadata can reuse a run; a short display name is not identity."""
    metadata = {"agents", "name", "lane", "binary", "kit_build_s", "run_s", "again"}
    return ({k: v for k, v in saved.items() if k not in metadata}
            == {k: v for k, v in requested.items() if k not in metadata})


def job_patch(text: str, name: str) -> str:
    """The part of a multi-project diff under NAME/, with that directory stripped from its paths."""
    out = []
    for block in re.split(r"(?m)^(?=diff --git )", text):
        if not block.startswith(f"diff --git a/{name}/"):
            continue
        head, sep, rest = block.partition("\n@@")
        head = re.sub(rf"(?m)^(diff --git a/){re.escape(name)}/(\S+ b/){re.escape(name)}/", r"\1\2", head)
        head = re.sub(rf"(?m)^(--- a/|\+\+\+ b/|rename from |rename to |Binary files a/){re.escape(name)}/", r"\1", head)
        out.append(head + sep + rest)
    return "".join(out)


GRADE_SLOTS = 3  # grading guests at once on this Mac (2 CPUs and 2 GiB each); slot 0 is the old single lock file


@contextlib.contextmanager
def grade_slot():
    """Hold one of GRADE_SLOTS cross-process grading slots."""
    while True:
        for i in range(GRADE_SLOTS):
            lock = (P / ("grade.lock" if i == 0 else f"grade.lock.{i}")).open("w")
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                lock.close()
                continue
            try:
                yield
            finally:
                lock.close()
            return
        time.sleep(2)


def grade_jobs(r: Path, cell: dict) -> None:
    """Each job is graded on its own: the job's agent's patch (team) or the job's part of the one patch (solo)."""
    catalog, passed = mktasks.catalog(), []
    for k, (name, feats) in enumerate(jobs_of(cell), 1):
        t = catalog[name]
        src = r / "submissions" / ("agent-1.patch" if cell["arm"] == "solo" else f"agent-{k}.patch")
        text = src.read_text() if src.exists() else ""
        patch = r / f"job-{k}.patch"
        patch.write_text(job_patch(text, name) if cell["arm"] == "solo" else text)
        out = r / f"grade-{k}"
        if not (out / "receipt.json").exists():
            shutil.rmtree(out, ignore_errors=True)
            digest = json.loads((MAC / t["admission_receipt"]).read_text())["image"].rsplit("@", 1)[1]
            with grade_slot():
                with (r / f"grade-{k}.log").open("w") as log:
                    subprocess.run([str(UPSTREAM / ".venv/bin/python"), "-B", str(HERE.parent / "campaign_grader.py"),
                                    "--upstream", str(UPSTREAM), "--output", str(out), "--repo", t["repo"], "--task", str(t["task"]),
                                    "--features", *map(str, feats), "--image-digest", digest, "--mode", "multi", "--patch", str(patch)],
                                   cwd=MAC, stdout=log, stderr=subprocess.STDOUT)
        x = (json.loads((out / "receipt.json").read_text()).get("result") or {}) if (out / "receipt.json").exists() else {}
        passed += [bool((x.get("features") or {}).get(str(f), {}).get("passed")) for f in feats]
    (r / "multi.json").write_text(json.dumps({"passed": passed}) + "\n")


def run(cell: dict, lane: str) -> str | None:
    output_tokens = cell.get("output_tokens", 16384)
    if type(output_tokens) is not int or not 1 <= output_tokens <= (1 << 63) - 1:
        raise ValueError("output_tokens must be a positive integer within the gateway spec limit")
    tasks = json.loads((bindir() / "tasks.json").read_text())
    features = cell["features"]
    jobs = jobs_of(cell)
    for jt, jf in jobs or [(cell["task"], features)]:
        known = [1] if jt == "pb-grade" else tasks["tasks"][jt]["features"]
        if not set(jf) <= set(known) or len(set(jf)) != len(jf):
            raise SystemExit(f"{jt} has features {known}")
    solo = cell["arm"] == "solo"
    integ = bool(cell.get("integrator")) and not solo  # one extra agent combines the team's work; its copy is graded
    team = int(cell.get("team", 0))  # N agents inside one project, files handed out from a plan (guest_client.py Team)
    count = 1 if solo else team or (len(jobs) if jobs else len(features) + integ)
    # ProgramBench (mkprogrambench.py, pb_guest.py): a task is one program; agents=N agents write it together.
    # Task `pb-grade` is the grading kit's cell: guest K grades hand-in K of the kit (pb_grade.py).
    # Power Outage (mkpowergrid.py, po_guest.py) runs the same way: agents=N agents hold the grid's 16 areas.
    pb, pbgrade = cell["task"].startswith(("pb-", "po-")), cell["task"] == "pb-grade"
    writers = 1 if solo else int(cell.get("agents", 4))
    if pbgrade:
        # at least 8 guests: the target sizes a host by raw need, and six 8 GiB guests land on a 64 GB size that
        # admission then refuses; a guest beyond the batch reports that it has nothing to grade
        # guests=N asks for more: 14 entries need exactly 128.0 GiB, are sized to a 128 GB host and refused at
        # admission (r1119-071712); guests=16 lands on the next size up
        count = max(8, int(tasks["grade_entries"]), int(cell.get("guests", 0)))
    elif pb:
        count = writers + integ
    prompt = cell.get("prompt", "")  # native/prompts/NAME.txt appended to each team agent's instructions
    words = (HERE / "prompts" / f"{prompt}.txt").read_text() if prompt and (jobs or pb or not solo) else ""  # a jobs cell passes its prompt to every agent, the single agent included
    if words and cell.get("note"):  # iterate.py: what this agent's previous attempt at the same task chose to pass on
        words += f"* The note your previous attempt left you, word for word: {cell['note']}\n"
    extra = base64.b64encode(zlib.compress(words.encode(), 9)).decode() if words else ""
    share = (bool(cell.get("share")) or integ) and not solo  # agents can try the combining step during the run
    tag = cell.get("tag") or prompt or re.sub(r"[^a-z0-9]+", "", cell["model"].lower())[:10]
    # spec names are at most 48 characters: last word of the repository, task, feature list ("1.2.3.4"), arm
    if pb:
        short = cell["task"]
        name = f"{short}-{tag[:8]}" if pbgrade else f"{short}-{cell['arm']}{'' if solo else writers}{'i' if integ else ''}-{tag[:8]}"
    elif jobs:
        name = f"cb-multi-{len(jobs)}j{len(features)}f-{cell['arm']}-{tag[:6]}"
    else:
        short = cell["task"].rsplit("-", 1)[0].split("_")[-1]
        name = f"cb-{short}-{cell['task'].rsplit('-', 1)[1]}-f{'.'.join(map(str, features))}-{cell['arm']}-{tag[:6]}"
        if team:
            name += f"-t{team}"
    if not jobs and not pb and len(name) > 40:
        # Endpoints/count alone collide for distinct non-contiguous feature sets.
        feature_hash = hashlib.sha256(json.dumps(features, separators=(",", ":")).encode()).hexdigest()[:8]
        name = f"cb-{short}-{cell['task'].rsplit('-', 1)[1]}-f{feature_hash}-{cell['arm']}-{tag[:6]}"
    deadline = int(cell.get("deadline", 0))  # seconds of coding time per agent, then the workspace is handed in
    if deadline:
        name += f"-d{deadline}"
    if len(name) > 48:
        raise SystemExit(f"spec name too long: {name}")
    for done in (P / "runs").glob("*/cell.json"):  # a rerun of a batch skips finished cells
        saved = json.loads(done.read_text())
        if same_cell(saved, cell) and not cell.get("again"):
            print(f"[{lane}] {name}: have {done.parent.name}", flush=True)
            return done.parent.name
    # Keep-going loop and the record of result against tokens and time (guest_client.py, snapshots.py):
    # keep=TOKENS and/or keep_s=SECONDS keep the agent working after it says it is finished; fresh=1 makes every
    # continuation a new conversation with the workspace and a notes file; marks=A,B records the workspace at
    # those token counts as well; snapshots=1 records the end state of an agent that is not kept going.
    if cpe(cell):  # a whole project: its test command may run two minutes
        cell.setdefault("shell_timeout", 120)
    keep, keep_s = int(cell.get("keep", 0)), int(cell.get("keep_s", 0))
    record = bool(keep or keep_s or cell.get("marks") or cell.get("snapshots") or cell.get("check") or cell.get("every_s"))
    if record and (share or integ):
        raise SystemExit("snapshots use the draft record that check_combined uses; not both in one cell")
    keeparg = "".join(f', "{flag}", "{value}"' for flag, value in (
        ("--keep-tokens", keep), ("--keep-seconds", keep_s), ("--marks", cell.get("marks", "")),
        ("--context-tokens", int(cell.get("context", 200000 if keep or keep_s else 0))),
        ("--shell-timeout", int(cell.get("shell_timeout", 0))), ("--snapshot-seconds", int(cell.get("every_s", 0)))) if value)
    keeparg += (', "--fresh"' if cell.get("fresh") else "") + (', "--snapshots"' if cell.get("snapshots") else "")
    keeparg += ', "--check"' if cell.get("check") else ""  # tasks that ship a check.json are checked in the guest at every snapshot
    keeparg += ', "--parallel"' if cell.get("parallel") else ""  # several bash commands in one model turn, run in order
    keeparg += ', "--pack"' if cpe(cell) else ""  # a whole project's diff is handed in compressed
    if team:
        if solo or not record:
            raise SystemExit("team=N needs arm comm and a recorded cell (keep_s= or every_s=): the plan and the pieces travel as snapshots")
        keeparg += f', "--team", "{team}", "--plan-seconds", "{int(cell.get("plan_s", 900))}"'
    if pb:
        keeparg += ', "--mode", "pb-grade"' if pbgrade else f', "--agents", "{writers}"'
    d = lane_dir(lane)
    api = cell.get("api") or ("responses" if cell["model"].startswith("gpt-5.5") else "chat")
    effort = cell.get("effort", "")
    # upstream=openrouter (or an https URL): an OpenAI-compatible proxy; the key is <config>/keys/upstream.key
    up = cell.get("upstream", "")
    up = UPSTREAMS.get(up, up)
    if up and not up.startswith("https://"):
        raise SystemExit(f"upstream={up!r}: name one of {sorted(UPSTREAMS)} or give an https URL")
    (d / "openswarm.toml").write_text(SPEC.format(
        name=name, seed=cell.get("seed", 20261111), duration=cell.get("duration", 1800), count=count,
        parallel=min(count, 8),  # the native helper starts at most 8 guests at once
        budget=100 * max(1, count - 1),  # a message to N-1 peers is N-1 sends
        topology="all" if cell["arm"] == "comm" else "none", model=cell["model"], python=tasks["client_python"],
        task=cell["task"], features=",".join(map(str, features)), arm=cell["arm"],
        actions=cell.get("actions", 100000 if keep or keep_s else 1000 if pb else (150 if integ else 100) if not solo else max(100, 50 * len(features))),
        keeparg=keeparg,
        effort=f', "--reasoning-effort", "{effort}"' if effort else "", api=api,
        gw_mode="upstream" if up else "openai", gw_upstream=f'\nupstream = "{up}"' if up else "",
        extra=f', "--extra-b64", "{extra}"' if extra else "",
        jobsarg=f', "--jobs", "{cell["jobs"]}"' if jobs else "",
        sharing=(', "--sharing"' if share else "") + (', "--integrator"' if integ else "")
        + (f', "--deadline", "{deadline}"' if deadline else ""),
        world_extra=("budget = { actions = 200000, perSecond = 20, burst = 32 }\nparams = { sharing = "
                     f"{int(share or record)}, maxPatchBytes = 262144, chunkBytes = 2048 }}\n") if pb
        else "budget = { actions = 6000, perSecond = 20, burst = 32 }\nparams = { sharing = 1 }\n" if share
        else ("budget = { actions = 200000, perSecond = 20, burst = 32 }\nparams = { sharing = 1, maxPatchBytes = 262144, chunkBytes = 2048 }\n" if record
              else ("params = { maxPatchBytes = 262144, chunkBytes = 2048 }\n" if jobs or cpe(cell) else "")),
        timeout=cell.get("duration", 1800) + 600, memory=cell.get("memory_mib", 8192), cpus=cell.get("cpus", 1),
        output_tokens=output_tokens))
    log = P / "logs" / f"{lane}-{name}.log"
    log.parent.mkdir(exist_ok=True)
    for attempt in (1, 2, 3):
        with log.open("w") as out:
            code = launch_attempt([str(BIN), "run", "--on", "do", "--ttl", cell.get("ttl", "6h"), "--rekit"],
                                  cwd=d, stdout=out)
        if FRESH:  # one run per host: every attempt, finished or failed, gives its host back before the next is leased
            sh([BIN, "down", "--on", "do"], cwd=d)
        text = log.read_text()
        if '"accepted"' in text:
            break
        tail = " ".join(line for line in text.splitlines() if not line.startswith(("  ", "plan")))[-400:]
        print(f"[{lane}] {name} try {attempt} exit {code}: {tail}", flush=True)
        if "execute (" in text and "registration-failed" not in text:  # the agents ran and one failed: the host and its kit are fine, run again there
            time.sleep(10)
            continue
        sh([BIN, "down", "--on", "do"], cwd=d)
        time.sleep(15 + 10 * attempt + hash(lane) % 20)
    ids = re.findall(r'"run_id": "([^"]+)"', log.read_text())
    if not ids or not (d / "runs" / ids[-1]).is_dir():
        print(f"[{lane}] {name}: no completed run", flush=True)
        return None
    target = P / "runs" / ids[-1]
    target.parent.mkdir(exist_ok=True)
    if target.exists() or target.is_symlink():
        raise FileExistsError(f"refusing export collision at {target}; both evidence trees preserved")
    shutil.move(d / "runs" / ids[-1], target)
    kit = re.search(r"kit\s+(\S+) built in (\d+) s", log.read_text())
    done = re.search(r"completed in (\d+) s", log.read_text())
    (target / "cell.json").write_text(json.dumps(
        {**cell, "agents": count, "name": name, "lane": lane, "binary": (bindir() / "slim").read_text().strip(),
         "kit_build_s": int(kit[2]) if kit else 0, "run_s": int(done[1]) if done else None}, indent=1) + "\n")
    if tasks.get("grading") == "in-guest":  # a task set scored by its own check at every snapshot (snapshots.py lists the points)
        import snapshots
        rows = [r for agent in snapshots.extract(target)["agents"].values() for r in agent]
        result = json.dumps({"snapshots": len(rows), "end": {n: f"{c['passed']}/{c['total']}" for n, c in (rows[-1].get("check") or {}).items()} if rows else {}})
    elif sys.platform != "darwin":  # the grader runs in Apple containers: bring the record to the Mac and `cb.py grade` it there
        result = "not graded on this machine"
    else:
        result = grade(ids[-1])
    print(f"[{lane}] {name}: {ids[-1]} run {done[1] if done else '?'} s, kit build {kit[2] if kit else 0} s | {result}", flush=True)
    return ids[-1]


def cpe(cell: dict) -> bool:
    """A CodeProjectEval task (mkcpe.py): one whole project, graded by its share of hidden unit tests (cpe_grade.py)."""
    return str(cell.get("task", "")).startswith("cpe_")


def unpacked(patch: Path, out: Path) -> Path:
    """A hand-in as plain diff text: guest_client.py --pack sends a marker line and base64 of the zlib-compressed diff."""
    raw = patch.read_bytes() if patch.exists() else b""
    out.parent.mkdir(exist_ok=True)
    out.write_bytes(zlib.decompress(base64.b64decode(raw[6:])) if raw.startswith(b"OSWZ1\n") else raw)
    return out


def grade_cpe(r: Path, cell: dict) -> None:
    import cpe_grade
    if cell["agents"] != 1:
        return  # several agents' work is combined and graded over time by cpe_team.py
    if not (r / "grade/receipt.json").exists():
        shutil.rmtree(r / "grade", ignore_errors=True)
        patch = unpacked(r / "submissions/agent-1.patch", r / "plain/agent-1.patch")
        with grade_slot():
            cpe_grade.grade(cell["task"], patch, r / "grade")


def merge(base: Path, patches: list[Path], out: Path) -> dict:
    """Merge the agents' patches with git in agent order on a scratch copy of the baseline (no code runs).
    A patch that does not apply or conflicts is left out; the result is the diff of what merged."""
    work = Path(tempfile.mkdtemp(prefix="cb-merge-"))
    git = lambda *a: sh(["git", "-c", "user.name=cb", "-c", "user.email=cb@localhost", "-C", work / "r", *a])  # noqa: E731
    try:
        shutil.copytree(base, work / "r", symlinks=True)
        git("init", "-q", "-b", "main")
        git("add", "--all")
        git("commit", "-qm", "base")
        base_sha = git("rev-parse", "HEAD").stdout.strip()
        rows = []
        for i, patch in enumerate(patches, 1):
            row = {"agent": f"agent-{i}", "status": "missing"}
            rows.append(row)
            if not patch.exists() or not patch.read_text().strip():
                continue
            git("checkout", "-q", "-b", f"a{i}", base_sha)
            if git("apply", "--index", "--binary", patch).returncode:
                row["status"] = "does-not-apply"
                git("checkout", "-q", "-f", "main")
                git("reset", "-q", "--hard")
                continue
            git("commit", "-qm", f"agent-{i}")
            git("checkout", "-q", "main")
            if git("merge", "--no-edit", "-q", f"a{i}").returncode:
                git("merge", "--abort")
                row["status"] = "conflict"
            else:
                row["status"] = "merged"
        out.write_text(git("diff", "--binary", base_sha, "main").stdout)
        return {"status": "clean" if all(r["status"] == "merged" for r in rows) else "conflicts", "agents": rows}
    finally:
        shutil.rmtree(work, ignore_errors=True)


def grade(run_id: str) -> str:
    r = P / "runs" / run_id
    cell = json.loads((r / "cell.json").read_text())
    if not (r / "submissions").is_dir():
        got = sh([sys.executable, "-B", HERE.parent / "submissions_native.py", r / "export", r / "submissions"], cwd=HERE.parent)
        if got.returncode:
            return "no submissions: " + got.stderr.strip().splitlines()[-1][:200]
    if cell["task"].startswith("pb-"):  # graded on a rented host by the grading kit, never on this machine
        return json.dumps(summary(run_id))
    if cell["task"].startswith("po-"):  # hidden scenarios played in an Apple container on this Mac (po_grade.py)
        import po_grade
        if not (r / "po-grade.json").exists():
            po_grade.grade_run(r, [int(m) for m in str(cell.get("grade_min", "")).split(",") if m], 6)
        return json.dumps(summary(run_id))
    if cell.get("jobs"):
        grade_jobs(r, cell)
        return json.dumps(summary(run_id))
    if cpe(cell):
        grade_cpe(r, cell)
        return json.dumps(summary(run_id))
    t = mktasks.catalog()[cell["task"]]
    features, solo = cell["features"], cell["arm"] == "solo"
    patches = [r / "submissions" / f"agent-{i}.patch" for i in range(1, cell["agents"] + 1)]
    digest = json.loads((MAC / t["admission_receipt"]).read_text())["image"].rsplit("@", 1)[1]
    merged = None
    if len(features) == 2:
        mode = ["--mode", "solo" if solo else "pair"] + [x for p in patches for x in ("--patch", p)]
        if any(not p.exists() for p in patches):
            return "missing patch: " + ", ".join(p.name for p in patches if not p.exists())
    elif cell.get("integrator") and not solo:
        # the integrator's copy is the product; the scripted merge of the feature agents is kept for comparison only
        script = merge(MAC / t["baseline"], patches[:-1], r / "script-merged.patch")
        merged = {"status": "integrator", "agents": [], "script": script}
        if not patches[-1].exists():
            patches[-1].write_text("")
        mode = ["--mode", "multi", "--patch", patches[-1]]
        (r / "merge.json").write_text(json.dumps(merged, indent=1) + "\n")
    else:
        merged = {"status": "solo", "agents": []} if solo else merge(MAC / t["baseline"], patches, r / "merged.patch")
        mode = ["--mode", "multi", "--patch", patches[0] if solo else r / "merged.patch"]
        (r / "merge.json").write_text(json.dumps(merged, indent=1) + "\n")
    if not (r / "grade/receipt.json").exists():
        shutil.rmtree(r / "grade", ignore_errors=True)
        with grade_slot():
            with (r / "grade.log").open("w") as out:
                subprocess.run([str(UPSTREAM / ".venv/bin/python"), "-B", str(HERE.parent / "campaign_grader.py"),
                                "--upstream", str(UPSTREAM), "--output", str(r / "grade"), "--repo", t["repo"],
                                "--task", str(t["task"]), "--features", *map(str, features), "--image-digest", digest,
                                *map(str, mode)], cwd=MAC, stdout=out, stderr=subprocess.STDOUT)
    return json.dumps(summary(run_id))


def summary(run_id: str) -> dict:
    r = P / "runs" / run_id
    cell = json.loads((r / "cell.json").read_text())
    row = {"run": run_id, "task": cell["task"], "features": cell["features"], "arm": cell["arm"], "agents": cell["agents"],
           "model": cell["model"], "prompt": cell.get("prompt", ""), "share": cell.get("share", 0), "integrator": cell.get("integrator", 0), "deadline": int(cell.get("deadline", 0)), "graded": False}
    if cell["task"].startswith("po-"):
        if (r / "po-grade.json").exists():
            g = json.loads((r / "po-grade.json").read_text())
            row.update(graded=True, points={p["point"]: p.get("mean") for p in g["points"]})
        return row
    if cell["task"].startswith("pb-"):
        if (r / "pb-grade.json").exists():  # written by pb_grade.py score from the grading run's record
            g = json.loads((r / "pb-grade.json").read_text())
            row.update(graded=g.get("valid") is True, tests_passed=g.get("passed"), tests=g.get("total"), error=g.get("error"))
        return row
    if cell.get("jobs"):
        # The aggregate cache cannot establish grading validity: a missing receipt
        # used to become a false score and could manufacture a team advantage.
        passed, invalid = [], []
        for k, (_, feats) in enumerate(jobs_of(cell), 1):
            try:
                receipt = json.loads((r / f"grade-{k}/receipt.json").read_text())
                result = receipt.get("result") or {}
                rows = result.get("features") or {}
                valid = (receipt.get("passed") is True and not receipt.get("errors")
                         and result.get("error") is None
                         and all(isinstance(rows.get(str(f)), dict)
                                 and type(rows[str(f)].get("passed")) is bool for f in feats))
            except (OSError, ValueError, AttributeError, TypeError):
                valid = False
            if valid:
                passed.extend(rows[str(f)]["passed"] for f in feats)
            else:
                invalid.append(k)
        if invalid:
            row.update(grading_errors=invalid)
        else:
            row.update(graded=True, merge="jobs", dropped=[], passed=passed, features_passed=sum(passed), all_passed=bool(passed) and all(passed))
        return row
    if not (r / "grade/receipt.json").exists():
        return row
    receipt = json.loads((r / "grade/receipt.json").read_text())
    if cpe(cell):  # a share of hidden tests, never a feature count; an invalid grading has no score
        row.update(graded=bool(receipt.get("valid")), tests_passed=receipt.get("passed"), tests_total=receipt.get("total"),
                   run_s=cell.get("run_s"), grading_error=receipt.get("error"))
        return row
    x = receipt.get("result") or {}
    if "features" in x:
        passed = [bool(v["passed"]) for v in x["features"].values()]
        merged = json.loads((r / "merge.json").read_text())
        row.update(merge=merged["status"], dropped=[a["agent"] for a in merged["agents"] if a["status"] != "merged"])
    elif x:
        passed = [bool(x["feature1"]["passed"]), bool(x["feature2"]["passed"])]
        row.update(merge=(x.get("merge") or {}).get("status"))
    else:
        passed = []
    row.update(graded=bool(receipt["passed"]), passed=passed, features_passed=sum(passed), all_passed=bool(passed) and all(passed))
    return row


def parse(line: str) -> dict:
    task, features, arm, *rest = line.split()
    if task == "multi":  # multi taskA:1,2;taskB:3 ARM: independent jobs in different projects
        total = sum(len(j.split(":")[1].split(",")) for j in features.split(";"))
        cell = {"task": "multi", "jobs": features, "features": list(range(1, total + 1)), "arm": arm, "model": "gpt-5.5-2026-04-23", "effort": "medium"}
    else:
        cell = {"task": task, "features": [int(f) for f in features.split(",")], "arm": arm, "model": "gpt-5.5-2026-04-23", "effort": "medium"}
    for kv in rest:
        k, v = kv.split("=", 1)
        cell[k] = int(v) if v.isdigit() else v
    return cell


def main():
    global FRESH
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("cell", nargs="+")
    r.add_argument("--lane", default="a")
    b = sub.add_parser("batch")
    b.add_argument("file", type=Path)
    b.add_argument("--lanes", type=int, default=2)
    b.add_argument("--prefix", default="l")
    b.add_argument("--fresh", action="store_true",
                   help="a fresh host for every run: the lane's host is brought down after each attempt (a run that "
                        "follows a completed run on the same host lost its services within a minute, 2026-11-19)")
    g = sub.add_parser("grade")
    g.add_argument("run")
    sub.add_parser("table")
    d = sub.add_parser("down")
    d.add_argument("--lane", default="")
    a = p.parse_args()
    if a.cmd == "run":
        run(parse(" ".join(a.cell)), a.lane)
    elif a.cmd == "batch":
        FRESH = a.fresh
        cells = [parse(line) for line in a.file.read_text().splitlines() if line.strip() and not line.startswith("#")]
        # a lane's host is sized by its first cell: largest cells first, then dealt across the lanes
        cells.sort(key=lambda c: -(1 if c["arm"] == "solo" else int(c.get("team", 0)) or int(c.get("agents", len(c["features"])))))
        lanes = [f"{a.prefix}{i}" for i in range(a.lanes)]

        def work(k):
            time.sleep(20 * k)  # lease names carry the second they were asked for
            for cell in cells[k::a.lanes]:
                try:
                    run(cell, lanes[k])
                except Exception as e:  # one failed cell must not end the lane
                    print(f"[{lanes[k]}] {cell}: {e!r}", flush=True)
                # one run per server: a host that ran a cell is not reused (registration and helper failures were
                # seen on reused hosts, 2026-11-19), so every cell of the lane gets a fresh lease
                sh([BIN, "down", "--on", "do"], cwd=lane_dir(lanes[k]))
        with concurrent.futures.ThreadPoolExecutor(a.lanes) as pool:
            list(pool.map(work, range(a.lanes)))
    elif a.cmd == "grade":
        print(grade(a.run))
    elif a.cmd == "table":
        for d_ in sorted((P / "runs").glob("*/cell.json")):
            print(json.dumps(summary(d_.parent.name)))
    elif a.cmd == "down":
        for lane in ([a.lane] if a.lane else [x.name for x in (P / "lanes").iterdir()]):
            print(lane, sh([BIN, "down", "--on", "do"], cwd=lane_dir(lane)).stdout.strip()[-200:])


if __name__ == "__main__":
    main()
