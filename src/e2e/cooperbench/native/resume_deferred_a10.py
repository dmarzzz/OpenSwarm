"""Finish six deferred a10 grading jobs only after all nine priority cells pass evidence checks.

Three existing runs, no new models or hosts. The original uncached grader is
unchanged; its parent holds one of the eight shared slots per grading job.
"""
import concurrent.futures
import contextlib
import fcntl
import json
import re
import sys
import time
from pathlib import Path

import adopt_batch
import cached_a13_resume as checks
import cb
import grade_cache_grader
from cheap_results import _declared_43

TARGETS = {"r1114-211753": ("ad0", 29281, "a10o1"),
           "r1114-211755": ("ad1", 29378, "a10o2"),
           "r1114-211756": ("ad2", 29384, "a10o3")}
PRIORITY = {"r1114-214138": ("a12r1", "no-comm"), "r1114-215843": ("a12r1", "solo"),
            "r1114-215916": ("a12r2", "no-comm"), "r1114-214230": ("a12r2", "solo"),
            "r1114-215050": ("a12r3", "no-comm"), "r1114-221044": ("a12r3", "solo"),
            "r1114-220824": ("a13r1", "no-comm"), "r1114-220858": ("a13r2", "no-comm"),
            "r1114-220935": ("a13r3", "no-comm")}
REMAINING = [("pillow-290", [1, 2, 3, 4, 5]), ("samuelcolvin_dirty_equals-43", list(range(1, 10)))]
HELPER_PINS = {**checks.SAFETY_PINS,
               "cached_a13_resume.py": "100189feb251d75869922c53806c99192a09b69c85cbd4411a8a8e8bb38c7489",
               "grade_cache_grader.py": "585319233e3c9c3a85147c2dfbe77079c8b46569e36f1e8578ce6fffdec7821c"}


def require_priorities():
    for rid, (tag, arm) in PRIORITY.items():
        run = cb.P / "runs" / rid
        cell = json.loads((run / "cell.json").read_text())
        record = json.loads((run / "run.json").read_text())
        result = record.get("results") or {}
        grade = cb.summary(rid)
        passed = grade.get("passed")
        valid = (cell.get("tag") == tag and cell.get("arm") == arm
                 and _declared_43(cell, premium_team=tag.startswith("a13"))
                 and record.get("id") == rid and record.get("state") == "completed"
                 and result.get("accepted") is True and result.get("replay_match") is True
                 and grade.get("graded") is True and not grade.get("grading_errors")
                 and isinstance(passed, list) and len(passed) == 43
                 and all(type(value) is bool for value in passed))
        if not valid:
            raise RuntimeError(f"priority run is not fully valid: {rid}")


def verify_preserved(run, preserved):
    for rel, expected in preserved.items():
        relative = Path(rel)
        if relative.is_absolute() or ".." in relative.parts:
            raise RuntimeError("unsafe checkpoint path")
        item = run / relative
        if (not item.is_file() or any(parent.is_symlink() for parent in (item, *item.parents))
                or item.stat().st_size != expected["bytes"]
                or grade_cache_grader.digest(item) != expected["sha256"]):
            raise RuntimeError(f"checkpoint evidence changed: {rel}")


def preflight(transfer):
    if set(transfer.get("runs", {})) != set(TARGETS):
        raise RuntimeError("unexpected deferred run set")
    if any(grade_cache_grader.digest(checks.HERE / name) != sha for name, sha in HELPER_PINS.items()):
        raise RuntimeError("shared helper changed")
    adopt_batch.no_writers(TARGETS)
    for _, command in adopt_batch.processes():
        if "grade_cache_grader.py" in command and any(re.search(rf"(?<![\w-]){rid}(?![\w-])", command) for rid in TARGETS):
            raise RuntimeError("existing cached writer overlaps deferred run")
    cells, commands = {}, set()
    catalog = cb.mktasks.catalog()
    for rid, (lane, parent, tag) in TARGETS.items():
        row = transfer["runs"][rid]
        if (row.get("run") != rid or row.get("lane") != lane or row.get("parent_pid") != parent
                or not row.get("parent_identity") or cb.process_identity(parent) == row["parent_identity"]
                or not all(row.get(k) is True for k in ("retired", "parent_exit_verified", "current_cleanup_verified", "current_owned_containers_absent"))
                or row.get("invalid_completed_grades")
                or [x["job"] for x in row["completed_grades"]] != list(range(1, 12))
                or [(x["job"], x["task"], x["features"]) for x in row["remaining_jobs"]]
                != [(i, task, feats) for i, (task, feats) in enumerate(REMAINING, 12)]):
            raise RuntimeError("retired ownership or deferred job set differs")
        run = cb.P / "runs" / rid
        verify_preserved(run, row["preserved_files"])
        if grade_cache_grader.digest(run / "export/manifest.json") != row["export_manifest_sha256"]:
            raise RuntimeError("sealed export changed")
        adopt_batch.accepted_export(run, rid)
        if not (run / "submissions/receipt.json").is_file():
            raise RuntimeError("authenticated submissions missing")
        adopt_batch.check_submissions(run, rid)
        cell = json.loads((run / "cell.json").read_text())
        if (cell != row["cell"] or cell.get("tag") != tag or cell.get("arm") != "no-comm"
                or cell.get("agents") != 13 or cell.get("model") != "gpt-5.4-mini-2026-03-17"
                or cb.jobs_of(cell)[11:] != REMAINING or len(cell["features"]) != 82):
            raise RuntimeError("deferred cell differs from checkpoint")
        checks.existing_grades(run, cell)
        for number in (12, 13):
            if (run / f"grade-{number}.log").exists() and not (run / f"grade-{number}/receipt.json").is_file():
                raise RuntimeError("incomplete grading log is preserved; refusing automatic replacement")
        cells[rid] = cell
        for number, (name, feats) in enumerate(REMAINING, 12):
            task = catalog[name]
            image = json.loads((cb.MAC / task["admission_receipt"]).read_text())["image"].rsplit("@", 1)[1]
            commands.add(tuple([str(cb.UPSTREAM / ".venv/bin/python"), "-B", str(checks.HERE.parent / "campaign_grader.py"),
                                "--upstream", str(cb.UPSTREAM), "--output", str(run / f"grade-{number}"),
                                "--repo", task["repo"], "--task", str(task["task"]), "--features", *map(str, feats),
                                "--image-digest", image, "--mode", "multi", "--patch", str(run / f"job-{number}.patch")]))
    return cells, commands


def attest(transfer_path):
    path = cb.P / "a10-deferred-continuation.json"
    value = {"runs": list(TARGETS), "sources": {**checks.sources(),
             str(Path(__file__).resolve()): grade_cache_grader.digest(Path(__file__))},
             "transfer_sha256": grade_cache_grader.digest(transfer_path)}
    if path.is_symlink():
        raise RuntimeError("unsafe continuation attestation")
    if path.exists():
        if json.loads(path.read_text()) != value:
            raise RuntimeError("deferred continuation provenance differs")
    else:
        with path.open("x") as stream:
            json.dump(value, stream, indent=2)
            stream.write("\n")


class OriginalOnly:
    def __init__(self, original, commands):
        self.original, self.commands = original, commands

    def __getattr__(self, name):
        return getattr(self.original, name)

    def run(self, argv, **kwargs):
        if tuple(map(str, argv)) not in self.commands:
            raise RuntimeError("only six declared uncached grading commands are permitted")
        result = self.original.run(argv, **kwargs)
        if result.returncode:
            raise RuntimeError("grader failed; evidence preserved")
        return result


@contextlib.contextmanager
def admitted_slot(original_slot, control):
    while True:
        if grade_cache_grader.admitted(control):
            with original_slot():
                if grade_cache_grader.admitted(control):
                    yield
                    return
        time.sleep(5)


def main():
    with (cb.P / "a10-deferred-continuation.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        require_priorities()
        transfer_path = cb.P / "a10-deferred-grading-transfer.json"
        transfer = json.loads(transfer_path.read_text())
        cells, commands = preflight(transfer)
        attest(transfer_path)
        original_slot, original_module, original_slots = cb.grade_slot, cb.subprocess, cb.GRADE_SLOTS
        cb.GRADE_SLOTS = 8
        control = cb.P / "a12-priority-grades-control.json"

        def slot():
            return admitted_slot(original_slot, control)

        cb.grade_slot, cb.subprocess = slot, OriginalOnly(original_module, commands)
        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=3) as workers:
                futures = {workers.submit(cb.grade, rid): rid for rid in TARGETS}
                for future in concurrent.futures.as_completed(futures):
                    rid = futures[future]
                    print(rid, future.result(), flush=True)
                    checks.existing_grades(cb.P / "runs" / rid, cells[rid])
                    if cb.summary(rid).get("graded") is not True:
                        raise RuntimeError("deferred full grading incomplete")
        finally:
            cb.grade_slot, cb.subprocess = original_slot, original_module
            cb.GRADE_SLOTS = original_slots


if __name__ == "__main__":
    sys.exit(main())
