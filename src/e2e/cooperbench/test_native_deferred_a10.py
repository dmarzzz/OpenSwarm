"""Deferred grading preserves evidence and cannot bypass the nine-run gate."""
import contextlib
import hashlib
import json
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest

sys.path.insert(0, str(Path(__file__).parent / "native"))
import resume_deferred_a10 as resume  # noqa: E402
from cheap_results import A12_JOBS  # noqa: E402


def write(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value))


@pytest.fixture
def priorities(tmp_path, monkeypatch):
    monkeypatch.setattr(resume.cb, "P", tmp_path)
    summaries = {}
    for rid, (tag, arm) in resume.PRIORITY.items():
        solo = arm == "solo"
        cell = {"tag": tag, "arm": arm, "task": "multi", "features": list(range(1, 44)),
                "jobs": A12_JOBS, "agents": 1 if solo else 5,
                "model": "gpt-5.5-2026-04-23" if solo or tag.startswith("a13") else "gpt-5.4-mini-2026-03-17",
                "actions": 1000 if solo else 200, "output_tokens": 65536, "deadline": 300,
                "duration": 3600, "api": "responses", "effort": "medium", "cpus": 1,
                "memory_mib": 8192, "seed": 20261111}
        write(tmp_path / "runs" / rid / "cell.json", cell)
        write(tmp_path / "runs" / rid / "run.json", {
            "id": rid, "state": "completed", "results": {"accepted": True, "replay_match": True}})
        summaries[rid] = {"graded": True, "passed": [False] * 43}
    monkeypatch.setattr(resume.cb, "summary", lambda rid: summaries[rid])
    return tmp_path, summaries


def test_all_nine_complete_gate_does_not_require_wins(priorities):
    resume.require_priorities()


@pytest.mark.parametrize("change", ["pending", "partial", "nonbool", "errors", "rejected", "replay", "settings"])
def test_any_unready_priority_blocks_before_grading(priorities, change):
    root, summaries = priorities
    rid = next(reversed(resume.PRIORITY))
    if change == "pending":
        summaries[rid]["graded"] = False
    elif change == "partial":
        summaries[rid]["passed"].pop()
    elif change == "nonbool":
        summaries[rid]["passed"][0] = 1
    elif change == "errors":
        summaries[rid]["grading_errors"] = [5]
    elif change == "settings":
        path = root / "runs" / rid / "cell.json"
        cell = json.loads(path.read_text())
        cell["deadline"] = 600
        write(path, cell)
    else:
        path = root / "runs" / rid / "run.json"
        record = json.loads(path.read_text())
        record["results"]["accepted" if change == "rejected" else "replay_match"] = False
        write(path, record)
    with pytest.raises(RuntimeError, match=rid):
        resume.require_priorities()


def test_preserved_file_tampering_and_unsafe_paths_are_read_only(tmp_path):
    path = tmp_path / "receipt.json"
    original = b"valid receipt"
    path.write_bytes(original)
    expected = {"bytes": len(original), "sha256": hashlib.sha256(original).hexdigest()}
    resume.verify_preserved(tmp_path, {path.name: expected})
    path.write_bytes(b"invalid receipt")
    with pytest.raises(RuntimeError, match="evidence changed"):
        resume.verify_preserved(tmp_path, {path.name: expected})
    assert path.read_bytes() == b"invalid receipt"
    with pytest.raises(RuntimeError, match="unsafe checkpoint"):
        resume.verify_preserved(tmp_path, {"../receipt.json": expected})
    link = tmp_path / "link"
    link.symlink_to(path)
    with pytest.raises(RuntimeError, match="evidence changed"):
        resume.verify_preserved(tmp_path, {"link": expected})


@pytest.fixture
def deferred(tmp_path, monkeypatch):
    monkeypatch.setattr(resume.cb, "P", tmp_path)
    monkeypatch.setattr(resume.cb, "MAC", tmp_path)
    monkeypatch.setattr(resume, "HELPER_PINS", {})
    monkeypatch.setattr(resume.cb, "process_identity", lambda _: None)
    monkeypatch.setattr(resume.adopt_batch, "no_writers", lambda _: None)
    monkeypatch.setattr(resume.adopt_batch, "processes", lambda: [])
    monkeypatch.setattr(resume.adopt_batch, "accepted_export", lambda *args: None)
    monkeypatch.setattr(resume.adopt_batch, "check_submissions", lambda *args: None)
    monkeypatch.setattr(resume.checks, "existing_grades", lambda *args: None)
    jobs = [(f"earlier-{i}", [1]) for i in range(11)] + resume.REMAINING
    monkeypatch.setattr(resume.cb, "jobs_of", lambda _: jobs)
    catalog = {name: {"repo": name, "task": i, "admission_receipt": f"{name}.json"}
               for i, (name, _) in enumerate(resume.REMAINING)}
    monkeypatch.setattr(resume.cb.mktasks, "catalog", lambda: catalog)
    for name, _ in resume.REMAINING:
        write(tmp_path / f"{name}.json", {"image": "example@sha256:" + "a" * 64})
    transfer = {"runs": {}}
    for rid, (lane, pid, tag) in resume.TARGETS.items():
        run = tmp_path / "runs" / rid
        cell = {"tag": tag, "arm": "no-comm", "agents": 13,
                "model": "gpt-5.4-mini-2026-03-17", "features": list(range(1, 83))}
        write(run / "cell.json", cell)
        write(run / "export/manifest.json", {})
        write(run / "submissions/receipt.json", {})
        transfer["runs"][rid] = {
            "run": rid, "lane": lane, "parent_pid": pid, "parent_identity": "old identity",
            "retired": True, "parent_exit_verified": True, "current_cleanup_verified": True,
            "current_owned_containers_absent": True, "invalid_completed_grades": [],
            "completed_grades": [{"job": n} for n in range(1, 12)],
            "remaining_jobs": [{"job": n, "task": task, "features": feats}
                               for n, (task, feats) in enumerate(resume.REMAINING, 12)],
            "preserved_files": {}, "cell": cell,
            "export_manifest_sha256": resume.grade_cache_grader.digest(run / "export/manifest.json")}
    return transfer


def test_preflight_allows_exact_six_uncached_commands(deferred):
    cells, commands = resume.preflight(deferred)
    assert set(cells) == set(resume.TARGETS)
    assert len(commands) == 6
    assert {Path(command[command.index("--output") + 1]).name for command in commands} == {"grade-12", "grade-13"}
    assert all(Path(command[2]).name == "campaign_grader.py" for command in commands)


@pytest.mark.parametrize("change", ["liveparent", "cleanup", "wrongjob", "missingold", "submission", "extra_run", "writer", "partial_log"])
def test_invalid_transfer_refused(deferred, monkeypatch, change):
    rid = next(iter(resume.TARGETS))
    row = deferred["runs"][rid]
    if change == "liveparent":
        monkeypatch.setattr(resume.cb, "process_identity", lambda _: "old identity")
    elif change == "cleanup":
        row["current_owned_containers_absent"] = False
    elif change == "wrongjob":
        row["remaining_jobs"][0]["task"] = "another-task"
    elif change == "missingold":
        row["completed_grades"].pop()
    elif change == "submission":
        (resume.cb.P / "runs" / rid / "submissions/receipt.json").unlink()
    elif change == "writer":
        monkeypatch.setattr(resume.adopt_batch, "processes", lambda: [(1, f"python grade_cache_grader.py --output {rid}/grade-12")])
    elif change == "partial_log":
        (resume.cb.P / "runs" / rid / "grade-12.log").write_text("interrupted before output directory")
    else:
        deferred["runs"]["unexpected"] = row
    with pytest.raises(RuntimeError):
        resume.preflight(deferred)


def test_only_declared_commands_forwarded_and_failure_propagates():
    calls = []

    def run(argv, **kwargs):
        calls.append((argv, kwargs))
        return SimpleNamespace(returncode=kwargs.get("returncode", 0))

    proxy = resume.OriginalOnly(SimpleNamespace(run=run), {("python", "campaign_grader.py")})
    assert proxy.run(["python", "campaign_grader.py"]).returncode == 0
    with pytest.raises(RuntimeError, match="only six"):
        proxy.run(["python", "submissions_native.py"])
    assert len(calls) == 1
    with pytest.raises(RuntimeError, match="evidence preserved"):
        proxy.run(["python", "campaign_grader.py"], returncode=1)


def test_admission_rechecks_after_single_slot_acquisition(monkeypatch):
    events = []
    checks = iter([False, True, False, True, True])
    monkeypatch.setattr(resume.grade_cache_grader, "admitted", lambda _: next(checks))
    monkeypatch.setattr(resume.time, "sleep", lambda _: events.append("wait"))

    @contextlib.contextmanager
    def slot():
        events.append("acquire")
        try:
            yield
        finally:
            events.append("release")

    with resume.admitted_slot(slot, Path("control.json")):
        events.append("grade")
    assert events == ["wait", "acquire", "release", "wait", "acquire", "grade", "release"]


def test_attestation_is_write_once_and_checks_source_and_transfer(tmp_path, monkeypatch):
    monkeypatch.setattr(resume.cb, "P", tmp_path)
    monkeypatch.setattr(resume.checks, "sources", lambda: {"helper": "pinned"})
    transfer = tmp_path / "transfer.json"
    transfer.write_text("original transfer")
    resume.attest(transfer)
    receipt = tmp_path / "a10-deferred-continuation.json"
    original = receipt.read_bytes()
    resume.attest(transfer)
    transfer.write_text("changed transfer")
    with pytest.raises(RuntimeError, match="provenance differs"):
        resume.attest(transfer)
    assert receipt.read_bytes() == original
