"""The finite continuation cannot redirect unrelated work or erase old grades."""
import json
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent / "native"))
import cached_a13_resume as resume  # noqa: E402


@pytest.fixture
def task(tmp_path, monkeypatch):
    monkeypatch.setattr(resume.cb, "MAC", tmp_path)
    monkeypatch.setattr(resume.cb, "UPSTREAM", tmp_path / "upstream")
    monkeypatch.setattr(resume.cb, "jobs_of", lambda _: [("task", [1, 2])])
    monkeypatch.setattr(resume.cb.mktasks, "catalog", lambda: {
        "task": {"repo": "dspy_task", "task": 8563, "admission_receipt": "admission.json"}})
    image = "docker.io/example@sha256:" + "a" * 64
    (tmp_path / "admission.json").write_text(json.dumps({"image": image}))
    run = tmp_path / "run"
    run.mkdir()
    argv = [str(resume.cb.UPSTREAM / ".venv/bin/python"), "-B",
            str(resume.HERE.parent / "campaign_grader.py"), "--upstream", str(resume.cb.UPSTREAM),
            "--output", str(run / "grade-1"), "--repo", "dspy_task", "--task", "8563",
            "--features", "1", "2", "--image-digest", "sha256:" + "a" * 64,
            "--mode", "multi", "--patch", str(run / "job-1.patch")]
    return run, argv


def test_exact_grader_redirect_retains_arguments_and_adds_child_admission(task):
    run, argv = task
    result = resume.rewrite(argv, run, {})
    assert result[:3] == [*argv[:2], str(resume.HERE / "grade_cache_grader.py")]
    assert result[-len(argv[3:]):] == argv[3:]
    assert "--admission-control" in result
    assert resume.rewrite(["python", "submissions_native.py", "export", "output"], run, {}) == [
        "python", "submissions_native.py", "export", "output"]


@pytest.mark.parametrize("flag", ["--output", "--patch", "--image-digest", "--task", "--mode"])
def test_changed_grading_target_refused(task, flag):
    run, argv = task
    argv[argv.index(flag) + 1] = "unexpected"
    with pytest.raises(RuntimeError, match="unrecognized grading invocation"):
        resume.rewrite(argv, run, {})


def test_partial_grade_evidence_never_removed(task):
    run, _ = task
    directory = run / "grade-1"
    directory.mkdir()
    evidence = directory / "partial.log"
    evidence.write_text("keep partial evidence")
    with pytest.raises(RuntimeError, match="incomplete grading evidence"):
        resume.existing_grades(run, {})
    assert evidence.read_text() == "keep partial evidence"


def test_completed_job_patch_must_match_authenticated_submission(task):
    run, _ = task
    (run / "grade-1").mkdir()
    (run / "grade-1/receipt.json").write_text("{}")
    (run / "submissions").mkdir()
    (run / "submissions/agent-1.patch").write_text("sealed patch")
    (run / "job-1.patch").write_text("different patch")
    with pytest.raises(RuntimeError, match="differs from authenticated"):
        resume.existing_grades(run, {})
    assert (run / "job-1.patch").read_text() == "different patch"
