"""Resume only three declared retired a13 graders using isolated cached children.

No model or host operation. The parent never holds a grade slot; each child owns
one of the existing eight global slots. A root-produced transfer receipt is
required before any extraction or grading mutation.
"""
import argparse
import contextlib
import fcntl
import json
import re
import sys
from pathlib import Path

import adopt_batch
import cb
import grade_cache_grader
from cheap_results import _declared_43

TARGETS = {"ap0": ("r1114-220824", 29891, "a13r1"),
           "ap1": ("r1114-220858", 31301, "a13r2"),
           "ap2": ("r1114-220935", 32595, "a13r3")}
HERE = Path(__file__).resolve().parent
SEED = cb.P / "grade-cache-probe-20261114-v2/receipt.json"
REFERENCE = cb.P / "runs/r1114-214138/grade-4/receipt.json"
SAFETY_PINS = {
    "cb.py": "dcc1bd68529dc3b5c50299cd71f4eb47c9e637655d09536b585206d7eccd05d8",
    "adopt_batch.py": "36cc8ea7b22b53766472a06d57f64f10bdf36e4c8587238d41c3ad0c6987933b",
    "mktasks.py": "b7737aca9d1836b1e29857bdb7ae5dfbb24f504ab3373015b4263e7506e5d1eb",
    "cheap_results.py": "6ea32cdc9efa3872a58867f6076c47a1e0d682e2a442e26cfe1b57e0b718f2fd",
}


def sources():
    paths = (HERE / "cb.py", HERE.parent / "campaign_grader.py", HERE.parent / "verify.py",
             HERE / "grade_cache_grader.py", HERE / "grade_cache_probe.py", Path(__file__),
             HERE / "adopt_batch.py", HERE / "mktasks.py", HERE / "cheap_results.py")
    return {str(path): grade_cache_grader.digest(path) for path in paths}


def rewrite(argv, run, cell):
    """Redirect only the exact five known grading commands; refuse lookalikes."""
    argv = list(map(str, argv))
    grader = str(HERE.parent / "campaign_grader.py")
    if not any(Path(arg).name == "campaign_grader.py" for arg in argv):
        return argv
    catalog = cb.mktasks.catalog()
    for number, (name, feats) in enumerate(cb.jobs_of(cell), 1):
        task = catalog[name]
        image = json.loads((cb.MAC / task["admission_receipt"]).read_text())["image"].rsplit("@", 1)[1]
        expected = [str(cb.UPSTREAM / ".venv/bin/python"), "-B", grader,
                    "--upstream", str(cb.UPSTREAM), "--output", str(run / f"grade-{number}"),
                    "--repo", task["repo"], "--task", str(task["task"]), "--features", *map(str, feats),
                    "--image-digest", image, "--mode", "multi", "--patch", str(run / f"job-{number}.patch")]
        if argv == expected:
            return [*argv[:2], str(HERE / "grade_cache_grader.py"), "--cache-receipt", str(SEED),
                    "--reference", str(REFERENCE), "--admission-control", str(cb.P / "a12-priority-grades-control.json"),
                    *argv[3:]]
    raise RuntimeError("unrecognized grading invocation; refusing unlocked child")


def existing_grades(run, cell):
    for number, (name, feats) in enumerate(cb.jobs_of(cell), 1):
        directory = run / f"grade-{number}"
        if not directory.exists():
            continue
        path = directory / "receipt.json"
        if not path.is_file():
            raise RuntimeError("incomplete grading evidence is preserved; refusing automatic replacement")
        receipt = json.loads(path.read_text())
        result = receipt.get("result") or {}
        rows = result.get("features") or {}
        task = cb.mktasks.catalog()[name]
        pin = json.loads((cb.MAC / task["admission_receipt"]).read_text())["image"]
        if (run / f"job-{number}.patch").read_bytes() != (run / f"submissions/agent-{number}.patch").read_bytes():
            raise RuntimeError("completed job patch differs from authenticated submission")
        valid = (receipt.get("finished_at") and receipt.get("passed") is True and not receipt.get("errors")
                 and result.get("error") is None and receipt.get("image") == pin
                 and receipt.get("task", {}).get("repo") == task["repo"]
                 and receipt.get("task", {}).get("task") == task["task"]
                 and receipt.get("task", {}).get("features") == feats
                 and receipt.get("resources") == {"cpus": 2, "memory_mib": 2048}
                 and receipt.get("producer_sha256") == grade_cache_grader.digest(HERE.parent / "campaign_grader.py")
                 and receipt.get("backend_source_sha256") == grade_cache_grader.digest(HERE.parent / "verify.py")
                 and receipt.get("patches") == [{"path": str(run / f"job-{number}.patch"),
                     "sha256": grade_cache_grader.digest(run / f"job-{number}.patch")}]
                 and receipt.get("cleanup") and all(x.get("absent") is True for x in receipt["cleanup"])
                 and {x["name"] for x in receipt["cleanup"]} == set(receipt.get("owned_containers", []))
                 and all(type((rows.get(str(f)) or {}).get("passed")) is bool
                         and rows[str(f)].get("error") is None for f in feats))
        if not valid:
            raise RuntimeError("invalid or unfinished existing grade is preserved")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lane", choices=TARGETS, default="ap2")
    lane = parser.parse_args().lane
    rid, parent, tag = TARGETS[lane]
    transfer_path = cb.P / f"a13-{lane}-cache-grade-transfer.json"
    with (cb.P / f"cached-grade-{rid}.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if any(grade_cache_grader.digest(HERE / name) != sha for name, sha in SAFETY_PINS.items()):
            raise RuntimeError("shared runner source changed")
        transfer = json.loads(transfer_path.read_text())
        if (transfer.get("runs") != [rid] or transfer.get("lane") != lane or transfer.get("parent_pid") != parent
                or transfer.get("tag") != tag or transfer.get("retired") is not True
                or transfer.get("parent_exit_verified") is not True or not transfer.get("parent_identity")
                or transfer.get("current_cleanup_verified") is not True
                or transfer.get("current_owned_containers_absent") is not True
                or cb.process_identity(parent) == transfer["parent_identity"]):
            raise RuntimeError("retired owner checkpoint does not match")
        adopt_batch.no_writers([rid])
        for _, command in adopt_batch.processes():
            if "grade_cache_grader.py" in command and re.search(rf"(?<![\w-]){rid}(?![\w-])", command):
                raise RuntimeError("existing cached grader owns this run")
        run = cb.P / "runs" / rid
        if grade_cache_grader.digest(run / "export/manifest.json") != transfer.get("export_manifest_sha256"):
            raise RuntimeError("sealed export changed after handoff")
        for rel, expected in transfer["preserved_files"].items():
            relative = Path(rel)
            if relative.is_absolute() or ".." in relative.parts:
                raise RuntimeError("unsafe handoff path")
            item = run / relative
            if item.is_symlink() or item.stat().st_size != expected["bytes"] or grade_cache_grader.digest(item) != expected["sha256"]:
                raise RuntimeError("preserved handoff evidence changed")
        adopt_batch.accepted_export(run, rid)
        if not (run / "submissions/receipt.json").is_file():
            raise RuntimeError("authenticated submissions must already exist for this finite continuation")
        adopt_batch.check_submissions(run, rid)
        cell = json.loads((run / "cell.json").read_text())
        if cell.get("lane") != lane or cell.get("tag") != tag or not _declared_43(cell, premium_team=True):
            raise RuntimeError("declared premium cell differs")
        grade_cache_grader.validate_seed(SEED)
        existing_grades(run, cell)
        reference = json.loads(REFERENCE.read_text())
        if (reference["producer_sha256"] != grade_cache_grader.digest(HERE.parent / "campaign_grader.py")
                or reference["backend_source_sha256"] != grade_cache_grader.digest(HERE.parent / "verify.py")):
            raise RuntimeError("shared grading source differs from validated proof reference")
        attestation = {"run": rid, "sources": sources(),
                       "transfer_sha256": grade_cache_grader.digest(transfer_path),
                       "seed_receipt_sha256": grade_cache_grader.digest(SEED)}
        attestation_path = run / "cached-continuation.json"
        if attestation_path.exists():
            if json.loads(attestation_path.read_text()) != attestation:
                raise RuntimeError("cached continuation provenance differs")
        else:
            with attestation_path.open("x") as stream:
                json.dump(attestation, stream, indent=2)
                stream.write("\n")
        original_module, original_slot = cb.subprocess, cb.grade_slot

        class Redirect:
            def __getattr__(self, name):
                return getattr(original_module, name)

            def run(self, argv, **kwargs):
                command = rewrite(argv, run, cell)
                result = original_module.run(command, **kwargs)
                if str(HERE / "grade_cache_grader.py") in command and result.returncode:
                    raise RuntimeError("cached grader failed; evidence retained")
                return result

        cb.subprocess = Redirect()
        cb.grade_slot = contextlib.nullcontext
        try:
            print(cb.grade(rid), flush=True)
            existing_grades(run, cell)
            if cb.summary(rid).get("graded") is not True:
                raise RuntimeError("full grading incomplete")
        finally:
            cb.subprocess, cb.grade_slot = original_module, original_slot


if __name__ == "__main__":
    sys.exit(main())
