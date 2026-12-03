#!/usr/bin/env python3
"""Finite 43-agent decomposition trial using the existing native CooperBench kit.

prepare writes the frozen declaration and spec without paid operations. run starts
one attempt, retains its native ID/export, then tears down only this lane before
grading. Failed attempts never retry automatically. grade authenticates submissions,
merges feature patches in agent order per project, and grades the merged products.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import time
import tomllib
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
EVIDENCE = ROOT / ".runs/large-scale-20261114"
NATIVE = Path(__file__).resolve().parents[1] / "cooperbench" / "native"
BINARY = Path.home() / "osw-projects/cb/bin/openswarm"
PROJECTS = {
    "pallets_click-2068": list(range(1, 13)),
    "pallets_jinja-1621": list(range(1, 11)),
    "samuelcolvin_dirty_equals-43": list(range(1, 10)),
    "dspy-8563": list(range(1, 7)),
    "dspy-8635": list(range(1, 7)),
}
MODEL = "gpt-5.4-mini-2026-03-17"
BOOTSTRAP = (
    "import base64,json,runpy,sys,zlib;"
    "p,a,m=sys.argv[1:];"
    "sys.argv=json.loads(zlib.decompress(base64.b64decode(p)));"
    "sys.argv[2]=a;sys.argv[4]=m;"
    "runpy.run_path(sys.argv[0],run_name='__main__')"
)


def helper():
    sys.path.insert(0, str(NATIVE))
    spec = importlib.util.spec_from_file_location("large_scale_cb", NATIVE / "cb.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def digest(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def write_json(path: Path, value: dict, *, exclusive=False):
    path.parent.mkdir(parents=True, exist_ok=True)
    if exclusive:
        with path.open("x") as stream:
            json.dump(value, stream, indent=2)
            stream.write("\n")
    else:
        temp = path.with_name(path.name + f".{os.getpid()}.tmp")
        temp.write_text(json.dumps(value, indent=2) + "\n")
        temp.replace(path)


def assignments(arm="feature43") -> list[dict]:
    if arm not in ("feature43", "project5"):
        raise ValueError("unknown arm")
    pairs = ((name, [f]) for name, fs in PROJECTS.items() for f in fs) if arm == "feature43" else PROJECTS.items()
    return [{"agent": f"agent-{i}", "project": name, "features": list(fs)}
            for i, (name, fs) in enumerate(pairs, 1)]


def render_spec(cb, arm: str, python: str) -> str:
    rows = assignments(arm)
    jobs = ";".join(row["project"] + ":" + ",".join(map(str, row["features"])) for row in rows)
    spec = cb.SPEC.format(
        name=f"bscale-{arm}-mini-r1", seed=20261111, duration=3600,
        topology="none", budget=100 * (len(rows) - 1),
        world_extra="params = { maxPatchBytes = 262144, chunkBytes = 2048 }\n",
        count=len(rows), model=MODEL, python=python, task="multi",
        # --jobs supplies every assignment; this required fallback is unused.
        # Repeating 1..43 here exceeded the guest's 2047-byte kernel command line.
        features="1", arm="no-comm", extra="",
        sharing=', "--deadline", "300"', jobsarg=f', "--jobs", "{jobs}"',
        actions=23 if arm == "feature43" else 200, output_tokens=65536,
        effort=', "--reasoning-effort", "medium"', api="responses",
        timeout=4200, cpus=1, memory=8192, parallel=1, keeparg="", gw_mode="openai", gw_upstream="",
    )
    original = tomllib.loads(spec)["agents"]["command"]
    if original[3:7] != ["--agent", "{agent}", "--model", "{model}"]:
        raise ValueError("guest identity/model argument positions changed")
    # Preserve the exact guest argv without putting the repeated job names into
    # the kernel command line. Substitution stays outside the compressed data.
    encoded = base64.b64encode(zlib.compress(json.dumps(original[2:], separators=(",", ":")).encode(), 9)).decode()
    command = original[:2] + ["-c", BOOTSTRAP, encoded, "{agent}", "{model}"]
    lines = spec.splitlines(keepends=True)
    positions = [i for i, line in enumerate(lines) if line.startswith("command = ")]
    if len(positions) != 1:
        raise ValueError("expected exactly one guest command")
    lines[positions[0]] = "command = " + json.dumps(command) + "\n"
    return "".join(lines)


def frozen_files():
    return [Path(__file__), BINARY, NATIVE / "cb.py", NATIVE / "mktasks.py",
            NATIVE.parent / "submissions_native.py", NATIVE.parent / "submissions.py",
            NATIVE.parent / "campaign_grader.py", NATIVE.parent / "verify.py", NATIVE.parent / "guest_client.py",
            Path.home() / "osw-projects/cb/bin/tasks.json"]


def pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def reusable_lane(cb, lane: Path) -> tuple[Path, list[Path]]:
    """Refuse a foreign lane or any still-running native/controller process."""
    owner = lane / ".large-scale-owner.json"
    prior = Path(json.loads(owner.read_text())["trial"]) if owner.exists() else lane.parent
    declaration = json.loads((prior / "declaration.json").read_text())
    if declaration.get("schema") != "openswarm-large-scale/1" or Path(declaration["lane"]).resolve() != lane.resolve():
        raise ValueError("reuse requires an owned large-scale lane")
    attempt = prior / "attempt.json"
    if attempt.exists() and pid_alive(int(json.loads(attempt.read_text())["pid"])):
        raise RuntimeError("prior large-scale controller is still alive")
    records = sorted(cb.native_records(lane).glob("*.json"))
    for path in records:
        record = json.loads(path.read_text())
        if record.get("state") not in ("completed", "failed", "stopped", "cancelled"):
            raise RuntimeError(f"prior native record is not terminal: {path.name}")
        pid = record.get("pid")
        if pid and pid_alive(int(pid)):
            current = cb.process_identity(int(pid))
            if not record.get("pid_identity") or current == record["pid_identity"]:
                raise RuntimeError(f"prior native process is still alive: {pid}")
    return prior, records


def prepare(evidence=EVIDENCE, arm="feature43", reuse_lane: Path | None = None):
    cb = helper()
    trial = evidence / arm
    if trial.exists():
        raise FileExistsError(f"retain existing trial: {trial}")
    tasks = json.loads((Path.home() / "osw-projects/cb/bin/tasks.json").read_text())
    for name, features in PROJECTS.items():
        if tasks["tasks"][name]["features"] != features:
            raise ValueError(f"catalog feature set changed for {name}")
    spec = render_spec(cb, arm, tasks["client_python"])
    lane = reuse_lane.resolve() if reuse_lane else trial / "bscale43"
    reused = reusable_lane(cb, lane) if reuse_lane else None
    trial.mkdir(parents=True)
    if reused:
        prior, records = reused
        backup = trial / "reused-lane-before"
        backup.mkdir()
        for name in ("openswarm.toml", "openswarm.lock"):
            shutil.copy2(lane / name, backup / name)
        shutil.copy2(prior / "declaration.json", backup / "declaration.json")
        for name in ("source-snapshots", "failure-sources"):
            if (prior / name).is_dir():
                shutil.copytree(prior / name, backup / name)
        for path in records:
            shutil.copy2(path, backup / path.name)
        # Preserve the prior immutable spec even for first-version declarations.
        old_snapshot = prior / "spec.toml"
        if not old_snapshot.exists():
            shutil.copy2(lane / "openswarm.toml", old_snapshot)
    else:
        lane.mkdir()
        write_json(lane / "openswarm.lock", cb.LOCK, exclusive=True)
    (trial / "spec.toml").write_text(spec)
    (lane / "openswarm.toml").write_text(spec)
    snapshots = trial / "source-snapshots"
    snapshots.mkdir()
    for path in frozen_files():
        if path != BINARY:
            shutil.copy2(path, snapshots / path.name)
    declaration = {
        "schema": "openswarm-large-scale/1", "arm": arm,
        "prepared_at": time.time(), "model": MODEL, "agents": len(assignments(arm)),
        "assignments": assignments(arm), "projects": PROJECTS,
        "actions_per_agent": 23 if arm == "feature43" else 200,
        "total_action_ceiling": 989 if arm == "feature43" else 1000,
        "coding_deadline_seconds": 300, "output_tokens_per_response": 65536,
        "ttl": "2h", "attempts": 1, "lane": str(lane),
        "spec_path": str(trial / "spec.toml"),
        "reused_lane": bool(reuse_lane), "prior_trial": str(reused[0]) if reused else None,
        "primary_measure": "Hidden features passing on each project's deterministic merged product, summed over all 43 features",
        "limits": ["Exploratory single attempt, no population inference", "No equal aggregate CPU, memory, or agent-time claim", "989 versus 1000 aggregate tool-action ceilings", "No automatic retries or best-patch selection"],
        "pins": {str(path): digest(path) for path in frozen_files()},
        "spec_sha256": hashlib.sha256(spec.encode()).hexdigest(),
    }
    write_json(trial / "declaration.json", declaration, exclusive=True)
    write_json(trial / "status.json", {"phase": "prepared", "paid_run_started": False})
    write_json(lane / ".large-scale-owner.json", {"trial": str(trial.resolve())})
    return declaration


def verify_declaration_pins(declaration: dict, *, include_driver=True):
    for name, expected in declaration["pins"].items():
        if not include_driver and Path(name) == Path(__file__):
            continue
        if digest(Path(name)) != expected:
            raise ValueError(f"frozen input changed: {name}")
    lane = Path(declaration["lane"])
    legacy_snapshot = lane.parent / "spec.toml"
    snapshot = (Path(declaration["spec_path"]) if declaration.get("spec_path")
                else legacy_snapshot if legacy_snapshot.exists() else lane / "openswarm.toml")
    if digest(snapshot) != declaration["spec_sha256"]:
        raise ValueError("frozen spec changed")
    return declaration


def verify_pins(trial: Path):
    declaration = verify_declaration_pins(json.loads((trial / "declaration.json").read_text()))
    if digest(Path(declaration["lane"]) / "openswarm.toml") != declaration["spec_sha256"]:
        raise ValueError("live lane spec differs from frozen launch spec")
    return declaration


def accepted_export(run: Path) -> bool:
    record = json.loads((run / "run.json").read_text())
    acceptance = json.loads((run / "export/acceptance.json").read_text())
    return (record.get("state") == "completed"
            and record.get("results", {}).get("accepted") is True
            and record.get("results", {}).get("replay_match") is True
            and acceptance.get("export_acceptance_passed") is True
            and acceptance.get("world_replay_match") is True)


def run(evidence=EVIDENCE, arm="feature43", auto_grade=True, keep_host=False):
    if keep_host and auto_grade:
        raise ValueError("--keep-host requires --no-grade; host cannot idle through queued grading")
    trial = evidence / arm
    declaration = verify_pins(trial)
    if shutil.disk_usage(evidence).free < 2 * (1 << 30):
        raise RuntimeError("less than 2 GiB local evidence headroom; no paid attempt started")
    if arm == "project5":
        large_status = json.loads((evidence / "feature43/status.json").read_text())
        if not large_status.get("accepted") or not accepted_export(Path(large_status["export"])):
            raise RuntimeError("project5 control requires an accepted feature43 export")
    cb, lane = helper(), Path(declaration["lane"])
    write_json(trial / "attempt.json", {"pid": os.getpid(), "started_at": time.time()}, exclusive=True)
    state = {"phase": "running", "paid_run_started": True, "pid": os.getpid(), "arm": arm}
    write_json(trial / "status.json", state)
    records = cb.native_records(lane)
    before = set(records.glob("*.json"))
    exported, authenticated = None, False
    try:
        with (trial / "native.log").open("x") as log:
            code = cb.launch_attempt([str(BINARY), "run", "--on", "do", "--ttl", "2h", "--rekit"], cwd=lane, stdout=log)
        fresh = sorted(set(records.glob("*.json")) - before)
        if len(fresh) != 1:
            raise RuntimeError(f"expected one native record, found {len(fresh)}; no retry")
        rid = fresh[0].stem
        state.update(native_exit=code, run_id=rid)
        source = lane / "runs" / rid
        if not source.is_dir() or not (source / "export").is_dir():
            raise RuntimeError("native export missing; retain host for evidence recovery until TTL")
        exported = trial / "runs" / rid
        if exported.exists():
            raise FileExistsError(exported)
        exported.parent.mkdir(exist_ok=True)
        shutil.move(source, exported)
        write_json(exported / "declaration.json", declaration, exclusive=True)
        state.update(export=str(exported), accepted=accepted_export(exported), phase="exported")
        if state["accepted"]:
            authenticate_submissions(exported)
            authenticated = True
            state["authenticated_submissions"] = True
        write_json(trial / "status.json", state)
    except Exception as exc:
        state.update(phase="failed", error=f"{type(exc).__name__}: {exc}")
        write_json(trial / "status.json", state)
        raise
    finally:
        # Replay/acceptance flags and authenticated event-to-patch binding must
        # pass before deleting the only remote evidence copy.
        if authenticated and keep_host:
            state["cleanup"] = "retained-for-explicit-next-arm-under-existing-lease-TTL"
            state["host_retained"] = True
            write_json(trial / "status.json", state)
        elif authenticated:
            with (trial / "down.log").open("x") as log:
                down = subprocess.run([str(BINARY), "down", "--on", "do"], cwd=lane, stdout=log, stderr=subprocess.STDOUT)
            state["down_exit"] = down.returncode
            state["cleanup"] = "native-down-succeeded" if down.returncode == 0 else "native-down-failed"
            write_json(trial / "status.json", state)
        else:
            state["cleanup"] = "retained-for-evidence-recovery-until-two-hour-TTL"
            write_json(trial / "status.json", state)
    if not state.get("accepted"):
        state["phase"] = "rejected"
        write_json(trial / "status.json", state)
        raise RuntimeError("attempt export was not accepted; no retry or score")
    if not keep_host and state.get("down_exit") != 0:
        raise RuntimeError("owned host teardown failed; inspect down.log before grading")
    if auto_grade:
        state["phase"] = "grading"
        write_json(trial / "status.json", state)
        try:
            result = grade(exported)
        except Exception as exc:
            state.update(phase="grading-failed", error=f"{type(exc).__name__}: {exc}")
            write_json(trial / "status.json", state)
            raise
        state.update(phase="complete" if result["valid"] else "grading-invalid", result=result)
        write_json(trial / "status.json", state)
    return state


def merge_projects(cb, rows: list[dict], submissions: Path, output: Path, catalog: dict):
    """Merge per project in original agent order, retaining every missing/conflicting patch."""
    output.mkdir(parents=True, exist_ok=True)
    grouped = {}
    for row in rows:
        grouped.setdefault(row["project"], []).append(row)
    result = {}
    for name, agents in grouped.items():
        merged = output / f"{name}.patch"
        if merged.exists():
            raise FileExistsError(merged)
        outcome = cb.merge(cb.MAC / catalog[name]["baseline"],
                           [submissions / f"{row['agent']}.patch" for row in agents], merged)
        for entry, row in zip(outcome["agents"], agents, strict=True):
            entry["agent"] = row["agent"]
            entry["features"] = row["features"]
        result[name] = {"patch": str(merged), "merge": outcome,
                        "features": sorted(f for row in agents for f in row["features"])}
    write_json(output / "merges.json", result, exclusive=True)
    return result


def valid_grade(receipt: dict, features: list[int]) -> bool:
    result = receipt.get("result") or {}
    rows = result.get("features") or {}
    return (receipt.get("passed") is True and not receipt.get("errors") and result.get("error") is None
            and all(isinstance(rows.get(str(f)), dict) and type(rows[str(f)].get("passed")) is bool for f in features))


def authenticate_submissions(run_dir: Path):
    submissions = run_dir / "submissions"
    if not submissions.exists():
        subprocess.run([sys.executable, "-B", str(NATIVE.parent / "submissions_native.py"),
                        str(run_dir / "export"), str(submissions)], check=True)
    if not (submissions / "receipt.json").is_file():
        raise ValueError("authenticated submission receipt missing")
    return submissions


def grade(run_dir: Path):
    if not accepted_export(run_dir):
        raise ValueError("only accepted replay-matching exports can be graded")
    declaration = verify_declaration_pins(json.loads((run_dir / "declaration.json").read_text()))
    cb = helper()
    submissions = authenticate_submissions(run_dir)
    catalog = cb.mktasks.catalog()
    merge_dir = run_dir / "merged-products"
    merges = (json.loads((merge_dir / "merges.json").read_text()) if (merge_dir / "merges.json").exists()
              else merge_projects(cb, declaration["assignments"], submissions, merge_dir, catalog))
    scores = {}
    for name, row in merges.items():
        task = catalog[name]
        out = run_dir / f"grade-{name}"
        receipt_path = out / "receipt.json"
        if not receipt_path.exists():
            if out.exists():
                raise RuntimeError(f"retain incomplete grader attempt: {out}")
            image = json.loads((cb.MAC / task["admission_receipt"]).read_text())["image"].rsplit("@", 1)[1]
            with cb.grade_slot(), (run_dir / f"grade-{name}.log").open("x") as log:
                subprocess.run([str(cb.UPSTREAM / ".venv/bin/python"), "-B", str(NATIVE.parent / "campaign_grader.py"),
                                "--upstream", str(cb.UPSTREAM), "--output", str(out), "--repo", task["repo"],
                                "--task", str(task["task"]), "--features", *map(str, row["features"]),
                                "--image-digest", image, "--mode", "multi", "--patch", row["patch"]],
                               cwd=cb.MAC, stdout=log, stderr=subprocess.STDOUT)
        receipt = json.loads(receipt_path.read_text()) if receipt_path.exists() else {}
        valid = valid_grade(receipt, row["features"])
        scores[name] = {"valid": valid, "feature_count": len(row["features"]),
                       "passed": sum(receipt["result"]["features"][str(f)]["passed"] for f in row["features"]) if valid else None}
    valid = all(row["valid"] for row in scores.values()) and set(scores) == set(PROJECTS)
    result = {"valid": valid, "projects": scores, "total_features": 43,
              "passed": sum(row["passed"] for row in scores.values()) if valid else None}
    write_json(run_dir / "graded-result.json", result)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("prepare", "run", "grade"))
    parser.add_argument("--arm", choices=("feature43", "project5"), default="feature43")
    parser.add_argument("--evidence", type=Path, default=EVIDENCE)
    parser.add_argument("--run-dir", type=Path)
    parser.add_argument("--no-grade", action="store_true")
    parser.add_argument("--reuse-lane", type=Path, help="prepare only: reuse an owned idle lane and retain its old inputs")
    parser.add_argument("--keep-host", action="store_true", help="run with --no-grade: retain accepted host for an explicit next arm")
    args = parser.parse_args()
    if args.command == "prepare":
        result = prepare(args.evidence, args.arm, args.reuse_lane)
    elif args.command == "run":
        result = run(args.evidence, args.arm, not args.no_grade, args.keep_host)
    else:
        if not args.run_dir:
            parser.error("grade requires --run-dir")
        result = grade(args.run_dir)
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
