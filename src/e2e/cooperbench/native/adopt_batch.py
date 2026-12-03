#!/usr/bin/env python3
"""Adopt the existing ad0..ad12 batch without launching or retrying model runs.

Checkpoint procedure (operator-owned, never performed by this program): freeze only
the old batch PID; leave its tool session and all CLI children alive. Run ``plan``
and review its JSON, then run ``apply PLAN`` from a separate tool session. The old
parent MUST remain frozen until every pinned CLI child has exited and its evidence
has been secured. Terminating it earlier can make the tool supervisor kill children.

The adopter shares grade.lock and grade.lock.1..5 with existing graders. A frozen
parent holding a grade lock must be resolved separately; six available slots are
not inferred merely from selecting six. No process signals are sent here.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import contextlib
import fcntl
import hashlib
import json
import os
import re
import subprocess
import time
from pathlib import Path

import cb
import evidence_io

SCHEMA = "cooperbench-existing-batch-adoption/1"
LANES = tuple(f"ad{i}" for i in range(13))
MODEL = "gpt-5.4-mini-2026-03-17"
PINNED_REVISION = "0bbf27cbbb81843ad927d032481b6e388b6d2c3b"
DECLARED_MANIFEST_SHA256 = "4794f47625d8d23106ae3f4b7a78c8bc83d92d1eea8eeac31e8e3d4f4e792346"
TERMINAL = {"completed", "failed", "interrupted", "stopped", "inert", "recovered", "gone-with-host"}


class AdoptionError(RuntimeError):
    """Ownership or evidence is insufficient for a safe handoff."""


def require(ok, message):
    if not ok:
        raise AdoptionError(message)


def read(path):
    return json.loads(Path(path).read_text())


def digest(path):
    h = hashlib.sha256()
    with Path(path).open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def write_once(path, value):
    """Never replace a different checkpoint or metadata record."""
    path = Path(path)
    if path.exists():
        require(read(path) == value, f"conflicting existing metadata: {path}")
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    data = json.dumps(value, indent=2) + "\n"
    temporary = path.with_name(path.name + f".tmp-{os.getpid()}")
    with temporary.open("x") as out:
        out.write(data)
        out.flush()
        os.fsync(out.fileno())
    try:
        os.link(temporary, path)  # exclusive publication, unlike replace()
    finally:
        temporary.unlink()


def process(pid):
    """Use the same UTC lstart+command identity as native run records."""
    env = dict(os.environ, TZ="UTC0")
    result = subprocess.run(["ps", "-p", str(pid), "-o", "lstart=", "-o", "command="],
                            capture_output=True, text=True, env=env)
    if result.returncode == 1 and not result.stdout.strip():
        return None
    require(result.returncode == 0, f"cannot inspect process {pid}")
    extra = subprocess.run(["ps", "-p", str(pid), "-o", "ppid=", "-o", "stat="],
                           capture_output=True, text=True, env=env)
    if extra.returncode == 1 and not extra.stdout.strip():
        return None
    require(extra.returncode == 0, f"cannot inspect process state {pid}")
    parent, status = extra.stdout.split()
    return {"identity": result.stdout.strip(), "ppid": int(parent), "status": status}


def processes():
    result = subprocess.run(["ps", "ax", "-o", "pid=", "-o", "command="],
                            capture_output=True, text=True)
    require(result.returncode == 0, "cannot enumerate possible grading writers")
    return [line.strip().split(None, 1) for line in result.stdout.splitlines() if line.strip()]


def no_writers(run_ids):
    for pid, command in processes():
        if int(pid) == os.getpid():
            continue
        writer = "campaign_grader.py" in command or re.search(r"cb\.py\s+grade\s", command)
        if writer and any(re.search(rf"(?<![\w-]){re.escape(rid)}(?![\w-])", command) for rid in run_ids):
            raise AdoptionError(f"live grading writer PID {pid} overlaps adopted evidence")


def child_matches(current, record, parent_pid):
    if current is None:
        return False
    if current["identity"] == record.get("pid_identity"):
        return True
    # ps replaces a zombie's command with '(...)' or '<defunct>'. UTC start
    # time plus the still-frozen parent establishes which unreaped child it is.
    return (current["status"].startswith("Z") and current["ppid"] == parent_pid
            and current["identity"].split()[:5] == record.get("pid_identity", "").split()[:5])


def child_running(record, parent_pid):
    current = process(record["pid"]) if record.get("pid") else None
    if current is not None:
        require(child_matches(current, record, parent_pid), f"PID identity mismatch for {record['id']}")
    return current is not None and not current["status"].startswith("Z")


def description(cell):
    jobs = cb.jobs_of(cell)
    count = 1 if cell["arm"] == "solo" else len(jobs) if jobs else len(cell["features"]) + bool(cell.get("integrator"))
    tag = cell["tag"][:6]
    if jobs:
        name = f"cb-multi-{len(jobs)}j{len(cell['features'])}f-{cell['arm']}-{tag}"
    else:
        short = cell["task"].rsplit("-", 1)[0].split("_")[-1]
        name = f"cb-{short}-{cell['task'].rsplit('-', 1)[1]}-f{'.'.join(map(str, cell['features']))}-{cell['arm']}-{tag}"
    if cell.get("deadline"):
        name += f"-d{cell['deadline']}"
    return name, int(count)


def cells_for(manifest):
    cells = [cb.parse(line) for line in Path(manifest).read_text().splitlines()
             if line.strip() and not line.lstrip().startswith("#")]
    cells.sort(key=lambda c: -(1 if c["arm"] == "solo" else len(c["features"])))
    require(len(cells) == 13, "only the existing thirteen-cell batch is supported")
    expected = [(f"a10m{i}", "no-comm", 13, 82, "medium") for i in range(1, 4)]
    expected += [(f"a9m{i}", "no-comm", 3, 24, "medium") for i in range(1, 4)]
    expected += [("a11p1", "comm", 9, 8, "medium")]
    expected += [(f"a9m{i}", "solo", 1, 24, "medium") for i in range(1, 4)]
    expected += [(f"a9h{i}", "solo", 1, 24, "high") for i in range(1, 4)]
    for cell, wanted in zip(cells, expected):
        _, count = description(cell)
        actual = cell.get("tag"), cell["arm"], count, len(cell["features"]), cell.get("effort")
        require(actual == wanted and cell["model"] == MODEL and cell.get("api") == "responses",
                f"cell outside the declared ad batch: {actual}")
    return cells


def run_records(state):
    return {path.stem: read(path) for path in (Path(state) / "runs").glob("*.json")}


def validate_spec(path, cell):
    # tomllib is supplied by the SDK Python (3.11+); no host or guest code is executed.
    import tomllib
    spec = tomllib.loads(Path(path).read_text())
    name, count = description(cell)
    require(spec["name"] == name and spec["agents"]["count"] == count, "spec identity mismatch")
    require(spec["agents"]["model"] == MODEL and spec["sandbox"]["kind"] == "firecracker",
            "model or sandbox mismatch")
    command = spec["agents"]["command"]
    values = {flag: command[i + 1] for i, flag in enumerate(command[:-1]) if flag.startswith("--")}
    wanted = {"--task": cell["task"], "--features": ",".join(map(str, cell["features"])),
              "--arm": cell["arm"], "--model": "{model}", "--api": "responses",
              "--reasoning-effort": cell["effort"], "--max-actions": str(cell["actions"]),
              "--max-output-tokens": "16384"}
    if cell.get("jobs"):
        wanted["--jobs"] = cell["jobs"]
    if cell.get("deadline"):
        wanted["--deadline"] = str(cell["deadline"])
    require(all(values.get(k) == v for k, v in wanted.items()), "spec command differs from declared cell")
    require(spec["world"]["duration_s"] == cell["duration"], "spec duration mismatch")
    require(spec["gateway"]["max_output_tokens"] == 16384, "original output allowance changed")
    require(("--integrator" in command) == bool(cell.get("integrator")), "integrator mismatch")


def make_plan(project, state_root, parent_pid, exclude_lanes=()):
    project, state_root = Path(project).resolve(), Path(state_root).resolve()
    require(set(exclude_lanes) <= set(LANES), "only explicitly owned ad lanes may be excluded")
    manifest = project / "codex-double.txt"
    require(digest(manifest) == DECLARED_MANIFEST_SHA256, "manifest differs from the declared original batch")
    parent = process(parent_pid)
    require(parent is not None and parent["status"].startswith("T"), "old batch parent must be frozen first")
    require("cb.py batch" in parent["identity"] and str(manifest) in parent["identity"]
            and "--lanes 13" in parent["identity"] and "--prefix ad" in parent["identity"],
            "parent is not the declared ad batch")
    plan = {"schema": SCHEMA, "project": str(project), "manifest_sha256": digest(manifest),
            "parent_pid": parent_pid, "parent_identity": parent["identity"], "grade_slots": 6,
            "binary_sha256": digest(project / "bin/openswarm"),
            "binary_revision": PINNED_REVISION, "retain_hosts": ["ad0", "ad1", "ad2"],
            "excluded_lanes": sorted(set(exclude_lanes)), "lanes": []}
    for lane, cell in zip(LANES, cells_for(manifest)):
        directories = list(state_root.glob(lane + "-*"))
        require(len(directories) == 1, f"ambiguous native state for {lane}")
        state = directories[0]
        spec = project / "lanes" / lane / "openswarm.toml"
        validate_spec(spec, cell)
        target = read(state / "targets/do/target.json")
        records = run_records(state)
        require(bool(records), f"no existing attempt for {lane}")
        name, count = description(cell)
        attempts = []
        live = []
        for rid, record in sorted(records.items(), key=lambda item: item[1]["started_at"]):
            require(record.get("id") == rid and re.fullmatch(r"r\d{4}-\d{6}", rid), "unexpected run ID")
            require(record.get("target") == "do" and record.get("agents") == count, "attempt identity mismatch")
            current = process(record["pid"]) if record.get("pid") else None
            if current and child_matches(current, record, parent_pid):
                require(current["ppid"] == parent_pid and (current["status"].startswith("Z")
                        or "openswarm-host deploy-run" in current["identity"]),
                        f"unexpected CLI parent for {rid}")
                require(record["lease"] == target["lease"] and record["host"] == target["host"], "active lease mismatch")
                live.append(rid)
            elif record["state"] not in TERMINAL:
                raise AdoptionError(f"nonterminal attempt {rid} has no matching CLI process")
            attempts.append({"id": rid, "record": record, "was_live": rid in live})
        require(len(live) <= 1, f"multiple live attempts in {lane}")
        if lane in exclude_lanes:
            require(all(r["state"] in TERMINAL and not child_running(r, parent_pid) for r in records.values()),
                    f"excluded lane {lane} still has unfinished CLI work")
            require(not any((r.get("results") or {}).get("accepted") for r in records.values()),
                    f"excluded lane {lane} has an accepted export needing a separate handoff")
        log = project / "logs" / f"{lane}-{name}.log"
        require(log.is_file(), f"missing controller log for {lane}")
        revisions = {kit.get("commit") for kit in target.get("kits", {}).values()}
        require(not revisions or revisions == {PINNED_REVISION}, f"unexpected kit revision in {lane}")
        plan["lanes"].append({"lane": lane, "cell": cell, "name": name, "agents": count,
                              "state_dir": str(state), "spec_sha256": digest(spec),
                              "lease": target["lease"], "host": target["host"], "attempts": attempts,
                              "log": str(log), "checkpoint_log": log.read_text()[-1048576:]})
    no_writers([a["id"] for lane in plan["lanes"] for a in lane["attempts"]])
    assert_frozen(plan)
    return plan


def assert_frozen(plan):
    parent = process(plan["parent_pid"])
    require(parent is not None and parent["identity"] == plan["parent_identity"]
            and parent["status"].startswith("T"), "old batch parent is gone, replaced, or resumed; refusing adoption")


def assert_lane(plan, lane):
    assert_frozen(plan)
    project, state = Path(plan["project"]), Path(lane["state_dir"])
    require(digest(project / "codex-double.txt") == plan["manifest_sha256"], "manifest changed")
    require(digest(project / "lanes" / lane["lane"] / "openswarm.toml") == lane["spec_sha256"], "spec changed")
    records = run_records(state)
    require(set(records) == {a["id"] for a in lane["attempts"]}, "unplanned attempt appeared; no automatic adoption")
    target = read(state / "targets/do/target.json")
    require(target["lease"] == lane["lease"] and target["host"] == lane["host"], "lease identity changed")
    for attempt in lane["attempts"]:
        record, old = records[attempt["id"]], attempt["record"]
        for key in ("id", "pid", "pid_identity", "lease", "host", "agents", "started_at"):
            require(record.get(key) == old.get(key), f"attempt identity changed: {attempt['id']} {key}")
        current = process(record["pid"]) if record.get("pid") else None
        if current:
            require(child_matches(current, record, plan["parent_pid"]), f"PID reused for {attempt['id']}")
    return records


def accepted_export(path, rid):
    path = Path(path)
    require(path.is_dir() and not path.is_symlink(), f"missing or indirect export: {path}")
    record = read(path / "run.json")
    require(record.get("id") == rid and record.get("state") == "completed", "export is not a completed matching run")
    result = record.get("results") or {}
    require(result.get("accepted") is True and result.get("replay_match") is True, "export lacks accepted replay")
    exported = path / "export"
    manifest = read(exported / "manifest.json")
    require(manifest.get("schema") == "openswarm.host.export.v1" and manifest.get("run_id") == rid,
            "export manifest identity mismatch")
    require(manifest.get("missing_paths") == [] and manifest.get("host_cleanup_ok") is True
            and manifest.get("execution", {}).get("ok") is True, "incomplete native export manifest")
    verifier = manifest.get("verify_native") or {}
    require(verifier.get("ran") is True and verifier.get("exit") == 0, "native export verifier did not pass")
    files = manifest.get("files") or {}
    require(not exported.is_symlink(), "export directory is indirect")
    require(isinstance(files, dict) and {"acceptance.json", "evidence.tar.gz"} <= set(files)
            and any(rel.startswith(f"tree/var/lib/openswarm/{rid}/") for rel in files),
            "manifest has no sealed run evidence")
    for rel, expected in files.items():
        relative = Path(rel)
        require(relative.parts and not relative.is_absolute() and ".." not in relative.parts,
                "unsafe export manifest path")
        original = exported / relative
        compressed_body = rel == f"tree/var/lib/openswarm/{rid}/gateway/bodies.jsonl"
        try:
            item = evidence_io.stored_path(original, allow_gzip=compressed_body)
        except (OSError, evidence_io.EvidenceError) as error:
            raise AdoptionError(f"nonregular sealed export file: {rel}: {error}") from error
        require(item.is_file() and not any((exported / Path(*relative.parts[:i])).is_symlink()
                for i in range(1, len(relative.parts) + 1)), f"nonregular sealed export file: {rel}")
        try:
            actual = evidence_io.digest(original, allow_gzip=compressed_body)
        except (OSError, evidence_io.EvidenceError) as error:
            raise AdoptionError(f"unreadable sealed export file: {rel}: {error}") from error
        require(actual == expected, f"sealed export hash mismatch: {rel}")
    require(manifest.get("archive_sha256") == files["evidence.tar.gz"]
            and verifier.get("acceptance_sha256") == files["acceptance.json"], "manifest seal mismatch")
    acceptance = read(exported / "acceptance.json")
    require(acceptance.get("export_acceptance_passed") is True and acceptance.get("world_replay_match") is True,
            "native acceptance or replay failed")
    return record


def check_submissions(path, rid):
    """cb.grade must not mistake a crashed extraction's partial directory for a receipt."""
    directory = Path(path) / "submissions"
    if not directory.exists():
        return
    require(not directory.is_symlink() and (directory / "receipt.json").is_file(),
            "partial submission extraction requires manual quarantine and re-extraction")
    receipt = read(directory / "receipt.json")
    require(receipt.get("schema") == "cooperbench-native-submissions/1" and receipt.get("run") == rid,
            "submission receipt identity mismatch")
    acceptance = receipt.get("acceptance") or {}
    require(acceptance.get("export_acceptance_passed") is True and acceptance.get("world_replay_match") is True,
            "submission acceptance missing")
    submissions = receipt.get("submissions") or {}
    count = read(Path(path) / "cell.json")["agents"]
    require(set(submissions) == {f"agent-{i}" for i in range(1, count + 1)}, "incomplete submission receipt")
    for agent, row in submissions.items():
        require(re.fullmatch(r"agent-[1-9][0-9]*", agent), "invalid submission identity")
        require(row.get("status") in {"submitted", "missing"}, "invalid submission status")
        if row.get("status") == "submitted":
            patch = directory / f"{agent}.patch"
            require(patch.is_file() and not patch.is_symlink() and patch.stat().st_size == row.get("bytes")
                    and digest(patch) == row.get("sha256"), f"partial or altered submission: {agent}")
        else:
            require(not (directory / f"{agent}.patch").exists(), "unsealed patch beside missing submission")


def collect(plan, lane, record):
    """Called only after every pinned CLI in this lane has exited."""
    assert_lane(plan, lane)
    rid, project = record["id"], Path(plan["project"])
    no_writers([rid])
    source = project / "lanes" / lane["lane"] / "runs" / rid
    target = project / "runs" / rid
    require(not (source.exists() and target.exists()), f"two export locations for {rid}")
    location = target if target.exists() else source
    accepted_export(location, rid)
    log = Path(lane["log"]).read_text()
    kit = re.search(r"kit\s+(\S+) built in (\d+) s", log)
    done = re.search(r"completed in (\d+) s", log)
    metadata = {**lane["cell"], "agents": lane["agents"], "name": lane["name"], "lane": lane["lane"],
                "binary": plan["binary_revision"], "kit_build_s": int(kit[2]) if kit else 0,
                "run_s": int(done[1]) if done else None}
    if (location / "cell.json").exists():
        old = read(location / "cell.json")
        require(all(old.get(k) == v for k, v in metadata.items() if k not in {"kit_build_s", "run_s"}),
                "existing cell metadata differs from the pinned plan")
    else:
        write_once(location / "cell.json", metadata)
    if location == source:
        target.parent.mkdir(parents=True, exist_ok=True)
        require(source.stat().st_dev == target.parent.stat().st_dev, "cross-device export handoff is unsupported")
        os.rename(source, target)
    accepted_export(target, rid)
    return target


def release(plan, lane):
    require(lane["lane"] not in plan.get("retain_hosts", []), "lane is explicitly retained for corrected trials")
    assert_lane(plan, lane)
    project, state = Path(plan["project"]), Path(lane["state_dir"])
    target = read(state / "targets/do/target.json")
    if target["state"] != "down":
        require(digest(project / "bin/openswarm") == plan["binary_sha256"], "CLI binary changed before teardown")
        result = subprocess.run([str(project / "bin/openswarm"), "down", "--on", "do"],
                                cwd=project / "lanes" / lane["lane"], capture_output=True, text=True)
        require(result.returncode == 0, f"teardown refused for {lane['lane']}: {result.stderr[-300:]}")
        target = read(state / "targets/do/target.json")
    require(target.get("state") == "down" and any(h.get("lease") == lane["lease"]
            and h.get("reprobe", {}).get("gone") is True for h in target.get("history", [])),
            f"independent teardown readback missing for {lane['lane']}")
    return {"lane": lane["lane"], "down_verified": True}


@contextlib.contextmanager
def adoption_lock(project):
    with (Path(project) / "adopt-ad.lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as exc:
            raise AdoptionError("another adopter holds the batch lock") from exc
        yield


def preserve_attempts(checkpoint, lane, records):
    for rid, record in records.items():
        require(record["state"] in TERMINAL, f"CLI exited without terminal evidence: {rid}")
        write_once(checkpoint / "attempts" / f"{rid}.json", {
            "record": record, "cell": lane["cell"], "name": lane["name"], "lane": lane["lane"],
            "native_state": str(Path(lane["state_dir"]) / "host" / rid),
            "controller_log": lane["log"], "checkpoint_log": lane["checkpoint_log"],
            "note": "All native evidence retained in place; shared lane log may describe only the latest attempt."})


def relinquish(plan, checkpoint):
    """Publish the explicit warm-host handoff before waiting for other children."""
    receipt_path = checkpoint / "relinquished.json"
    if receipt_path.exists():
        receipt = read(receipt_path)
        require(receipt.get("lanes") == plan.get("excluded_lanes", []), "conflicting relinquishment receipt")
        return receipt
    for lane in plan["lanes"]:
        if lane["lane"] not in plan.get("excluded_lanes", []):
            continue
        records = assert_lane(plan, lane)
        require(all(r["state"] in TERMINAL and not child_running(r, plan["parent_pid"])
                    for r in records.values()), f"excluded lane {lane['lane']} is still active")
        require(not any((r.get("results") or {}).get("accepted") for r in records.values()),
                "accepted excluded attempts require a separate export handoff")
        preserve_attempts(checkpoint, lane, records)
    receipt = {"lanes": plan.get("excluded_lanes", []), "hosts_retained": True,
               "future_spec_checks": False, "future_grading": False, "future_teardown": False,
               "parent_must_never_resume": True}
    write_once(receipt_path, receipt)
    return receipt


def apply(plan, poll_s=10, wait_s=21600):
    require(plan.get("schema") == SCHEMA and plan.get("grade_slots") == 6, "unsupported checkpoint")
    require(plan.get("manifest_sha256") == DECLARED_MANIFEST_SHA256
            and plan.get("binary_revision") == PINNED_REVISION, "checkpoint source pins differ from the original batch")
    require([lane["lane"] for lane in plan["lanes"]] == list(LANES), "checkpoint is not the thirteen-lane batch")
    require(set(plan.get("excluded_lanes", [])) <= set(LANES), "unsupported exclusions")
    project = Path(plan["project"])
    require(project.resolve() == cb.P.resolve(), "adoption project differs from cb runtime")
    require([lane["cell"] for lane in plan["lanes"]] == cells_for(project / "codex-double.txt"),
            "checkpoint cells differ from the original manifest")
    require(0 < poll_s <= 45 and wait_s > 0, "invalid polling bounds")
    with adoption_lock(project):
        assert_frozen(plan)
        all_ids = [a["id"] for lane in plan["lanes"] for a in lane["attempts"]]
        no_writers(all_ids)
        checkpoint = project / "adoption" / hashlib.sha256(json.dumps(plan, sort_keys=True).encode()).hexdigest()[:16]
        already_relinquished = (checkpoint / "relinquished.json").exists()
        for lane in plan["lanes"]:
            if already_relinquished and lane["lane"] in plan.get("excluded_lanes", []):
                continue
            assert_lane(plan, lane)
        write_once(checkpoint / "plan.json", plan)
        print(json.dumps({"handoff": str(checkpoint / "relinquished.json"),
                          "relinquished": relinquish(plan, checkpoint)}), flush=True)
        cb.GRADE_SLOTS = 6  # only this interpreter; old graders still share slots 0..2
        deadline = time.monotonic() + wait_s
        invocation = checkpoint / "results" / f"{time.time_ns()}-{os.getpid()}"

        def worker(lane, cleanup):
            while True:
                records = assert_lane(plan, lane)
                alive = [r for r in records.values() if child_running(r, plan["parent_pid"])]
                if not alive:
                    break
                require(time.monotonic() < deadline, f"timed out observing {lane['lane']}; no retry launched")
                time.sleep(poll_s)
            preserve_attempts(checkpoint, lane, records)
            accepted = [r for r in records.values() if r.get("state") == "completed"
                        and (r.get("results") or {}).get("accepted") is True]
            require(len(accepted) <= 1, f"multiple accepted attempts in {lane['lane']}; manual selection required")
            if not accepted:
                return {"lane": lane["lane"], "failed_attempts": list(records), "graded": False, "host_retained": True}
            record = accepted[0]
            collect(plan, lane, record)
            cleanup_future = (None if lane["lane"] in plan.get("retain_hosts", [])
                              else cleanup.submit(release, plan, lane))
            assert_lane(plan, lane)
            no_writers([record["id"]])
            check_submissions(Path(plan["project"]) / "runs" / record["id"], record["id"])
            result = cb.grade(record["id"])
            return {"lane": lane["lane"], "run": record["id"], "grade": result,
                    "teardown": cleanup_future.result() if cleanup_future else {"host_retained": True}}

        with concurrent.futures.ThreadPoolExecutor(13) as cleanup:
            with concurrent.futures.ThreadPoolExecutor(13) as workers:
                futures = {workers.submit(worker, lane, cleanup): lane["lane"] for lane in plan["lanes"]
                           if lane["lane"] not in plan.get("excluded_lanes", [])}
                errors = []
                for future in concurrent.futures.as_completed(futures):
                    lane = futures[future]
                    try:
                        result = future.result()
                    except Exception as exc:
                        result = {"lane": lane, "error": str(exc), "no_retry_launched": True}
                        errors.append(result)
                    write_once(invocation / f"{lane}.json", result)
                    print(json.dumps(result), flush=True)
        print(json.dumps({"checkpoint": str(checkpoint), "finished": not errors,
                          "parent_retirement": "Verify all pinned CLI children ended (matching zombies count) and their evidence is secured before retiring the frozen parent."}), flush=True)
        require(not errors, "one or more lanes refused adoption; inspect checkpoint records, no retries launched")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    inspect = sub.add_parser("plan")
    inspect.add_argument("--parent-pid", type=int, default=94824)
    inspect.add_argument("--exclude-lanes", default="", help="explicit warm-host handoff, comma-separated")
    execute = sub.add_parser("apply")
    execute.add_argument("plan", type=Path)
    execute.add_argument("--poll-seconds", type=float, default=10)
    execute.add_argument("--wait-seconds", type=float, default=21600)
    args = parser.parse_args()
    try:
        if args.command == "plan":
            excluded = [lane for lane in args.exclude_lanes.split(",") if lane]
            print(json.dumps(make_plan(cb.P, Path.home() / ".local/state/openswarm/projects", args.parent_pid, excluded), indent=2))
        else:
            apply(read(args.plan), args.poll_seconds, args.wait_seconds)
    except (AdoptionError, OSError, ValueError, KeyError) as exc:
        parser.exit(2, f"adoption refused: {exc}\n")


if __name__ == "__main__":
    main()
