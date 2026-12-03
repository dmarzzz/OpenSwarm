"""Finite grade-only continuation for an a12 pair after its old controller retires.

No model launch, host operation, shared-helper edit, or completed-receipt deletion.
The transfer receipt pins the two existing runs and retired controller identity.
"""
import argparse
import concurrent.futures
import contextlib
import fcntl
import json
import re
import shutil
import subprocess
import time

import cb
import adopt_batch
from cheap_results import _declared_43

PAIRS = {
    1: ["r1114-214138", "r1114-215843"],
    2: ["r1114-215916", "r1114-214230"],
    3: ["r1114-215050", "r1114-221044"],
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pair", type=int, choices=PAIRS, default=1)
    pair = parser.parse_args().pair
    with (cb.P / f"a12-pair{pair}-grade-continuation.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        run_transferred_grades(pair)


def run_transferred_grades(pair):
    receipt_path = cb.P / f"a12-pair{pair}-grade-transfer.json"
    receipt = json.loads(receipt_path.read_text())
    runs = PAIRS[pair]
    if receipt.get("runs") != runs or receipt.get("retired") is not True:
        raise RuntimeError("reviewed grade ownership transfer is missing")
    if cb.process_identity(receipt["parent_pid"]) == receipt["parent_identity"]:
        raise RuntimeError("prior controller still exists; no duplicate grading")
    adopt_batch.no_writers(runs)
    for run_id, arm in zip(runs, ["no-comm", "solo"]):
        record = json.loads((cb.P / "runs" / run_id / "run.json").read_text())
        cell = json.loads((cb.P / "runs" / run_id / "cell.json").read_text())
        results = record.get("results") or {}
        if (record.get("id") != run_id or record.get("state") != "completed"
                or results.get("accepted") is not True
                or results.get("replay_match") is not True):
            raise RuntimeError("run does not have accepted replay-matching execution")
        if cell.get("tag") != f"a12r{pair}" or cell.get("arm") != arm or not _declared_43(cell):
            raise RuntimeError("run identity or declared comparison settings differ")

    cb.GRADE_SLOTS = 8  # shared locks cap all old/new processes at eight guests total
    original_slot = cb.grade_slot
    control = cb.P / "a12-priority-grades-control.json"

    def admission_allowed():
        policy = json.loads(control.read_text())
        if not policy.get("admit_new_jobs", False):
            return False
        if shutil.disk_usage(cb.P).free < 3 * 1024**3:
            return False
        result = subprocess.run(["memory_pressure"], capture_output=True, text=True, check=True)
        match = re.search(r"System-wide memory free percentage:\s*(\d+)%", result.stdout)
        return bool(match and int(match[1]) >= 25)

    @contextlib.contextmanager
    def bounded_slot():
        while True:
            if admission_allowed():
                with original_slot():
                    # Recheck after waiting for a slot; a running guest is never killed.
                    if admission_allowed():
                        yield
                        return
            time.sleep(5)

    cb.grade_slot = bounded_slot
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as workers:
        jobs = {workers.submit(cb.grade, run_id): run_id for run_id in runs}
        for future in concurrent.futures.as_completed(jobs):
            print(jobs[future], future.result(), flush=True)


if __name__ == "__main__":
    main()
