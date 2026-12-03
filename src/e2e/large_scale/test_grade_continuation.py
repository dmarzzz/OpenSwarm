"""Bounded scheduling and immutable ownership-transfer checks."""
import contextlib
import importlib.util
import json
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest

sys.path.insert(0, str(Path(__file__).parent))
spec = importlib.util.spec_from_file_location("large_scale_grade_continuation", Path(__file__).with_name("grade_continuation.py"))
g = importlib.util.module_from_spec(spec)
spec.loader.exec_module(g)


def test_admission_is_rechecked_after_lock_before_work():
    decisions = iter([False, True, False, True, True])
    events = []

    @contextlib.contextmanager
    def original_slot():
        events.append("acquire")
        try:
            yield
        finally:
            events.append("release")

    slot = g.bounded_slot(original_slot, lambda: next(decisions), sleep=lambda _: events.append("wait"))
    with slot():
        events.append("work")
    assert events == ["wait", "acquire", "release", "wait", "acquire", "work", "release"]


@pytest.mark.parametrize("enabled,slots,disk,memory,expected", [
    (True, 8, 3, 25, True), (False, 8, 5, 75, False), (True, 9, 5, 75, False),
    (True, 8, 2, 75, False), (True, 8, 5, 24, False),
])
def test_existing_resource_thresholds_and_eight_slot_cap(tmp_path, monkeypatch, enabled, slots, disk, memory, expected):
    control = tmp_path / "control.json"
    control.write_text(json.dumps({"admit_new_jobs": enabled, "max_total_shared_slots": slots}))
    monkeypatch.setattr(g.shutil, "disk_usage", lambda _: SimpleNamespace(free=disk * 1024**3))
    monkeypatch.setattr(g.subprocess, "run", lambda *a, **k: SimpleNamespace(stdout=f"System-wide memory free percentage: {memory}%"))
    assert g.admission_allowed(control, tmp_path) is expected


@pytest.mark.parametrize("arm,patches", [("feature43", 43), ("project5", 5)])
def test_manifest_covers_exact_declared_assignments_and_refuses_drift(tmp_path, arm, patches):
    declaration = {"arm": arm, "assignments": g.driver.assignments(arm)}
    names = g.required_inputs(declaration)
    assert len([n for n in names if n.startswith("submissions/agent-")]) == patches
    entries = {}
    for name in names:
        path = tmp_path / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(name)
        entries[name] = {"bytes": path.stat().st_size, "sha256": g.driver.digest(path)}
    g.verify_preserved(tmp_path, entries, declaration)
    (tmp_path / "merged-products/merges.json").write_text("changed")
    with pytest.raises(ValueError, match="preserved primary input changed"):
        g.verify_preserved(tmp_path, entries, declaration)


def test_live_prior_owner_is_refused(tmp_path):
    declaration = {"arm": "feature43", "assignments": g.driver.assignments()}
    (tmp_path / "declaration.json").write_text(json.dumps(declaration))
    transfer = {"schema": "openswarm-large-scale-grade-transfer/1", "run": str(tmp_path),
                "parent_pid": 62804, "parent_identity": "prior identity", "retired": True,
                "parent_exit_verified": True, "childless_verified": True, "grade_outputs_absent": True}
    with pytest.raises(RuntimeError, match="prior grading owner still exists"):
        g.verify_transfer(tmp_path, transfer, SimpleNamespace(process_identity=lambda _: "prior identity"))


def test_continuation_changes_only_process_local_scheduling(tmp_path, monkeypatch):
    monkeypatch.setattr(g.driver, "ROOT", tmp_path)
    run = tmp_path / ".runs/large-scale-20261114-v3/feature43/runs/r1114-230224"
    run.mkdir(parents=True)
    (run / "declaration.json").write_text(json.dumps({"pins": {}}))
    transfer = tmp_path / "transfer.json"
    transfer.write_text(json.dumps({"preserved_files": {"fixed": "input"}}))
    events = []

    @contextlib.contextmanager
    def original_slot():
        events.append("acquire")
        try:
            yield
        finally:
            events.append("release")

    cb = SimpleNamespace(GRADE_SLOTS=3, grade_slot=original_slot, P=tmp_path)
    def original_helper():
        return cb
    monkeypatch.setattr(g.driver, "helper", original_helper)
    monkeypatch.setattr(g, "historical_verifier", lambda trial, original: lambda declaration: declaration)
    monkeypatch.setattr(g, "load_frozen_helper", lambda trial: cb)
    monkeypatch.setattr(g, "snapshot_exceptions", lambda *args: {})
    monkeypatch.setattr(g, "verify_transfer", lambda *args: events.append("transfer"))
    monkeypatch.setattr(g, "verify_preserved", lambda *args: events.append("preserved"))
    monkeypatch.setattr(g, "admission_allowed", lambda *args: True)

    def unchanged_grade(path):
        assert path == run
        assert g.driver.helper() is cb and cb.GRADE_SLOTS == 8
        with cb.grade_slot():
            events.append("grade")
        return {"valid": True}

    monkeypatch.setattr(g.driver, "grade", unchanged_grade)
    assert g.continue_grade(transfer, run) == {"valid": True}
    assert events == ["transfer", "acquire", "grade", "release", "preserved"]
    assert cb.GRADE_SLOTS == 3 and cb.grade_slot is original_slot
    assert g.driver.helper is original_helper
    attestation = json.loads((run.parent.parent / "grade-continuation-attestation.json").read_text())
    assert attestation["scheduling"]["shared_slots"] == 8
    assert attestation["scheduling"]["workers"] == 1
    assert attestation["grader_commands_unchanged"] is True
    assert attestation["cache_adoption"] is False


@pytest.fixture
def historical_inputs(tmp_path, monkeypatch):
    native = tmp_path / "canonical/native"
    native.mkdir(parents=True)
    monkeypatch.setattr(g.driver, "NATIVE", native)
    files = [native / "cb.py", native.parent / "guest_client.py", native.parent / "campaign_grader.py", native.parent / "verify.py"]
    for path in files:
        path.write_text("original " + path.name)
    monkeypatch.setattr(g.driver, "frozen_files", lambda: files)
    trial = tmp_path / "trial"
    snapshots = trial / "source-snapshots"
    snapshots.mkdir(parents=True)
    for path in files[:2]:
        (snapshots / path.name).write_bytes(path.read_bytes())
    snapshot = trial / "spec.toml"
    snapshot.write_text("fixed spec")
    declaration = {"pins": {str(path): g.driver.digest(path) for path in files},
                   "lane": str(trial / "lane"), "spec_path": str(snapshot), "spec_sha256": g.driver.digest(snapshot)}
    files[0].write_text("changed shared cb")
    files[1].write_text("changed shared guest client")
    return trial, declaration, files


def test_exactly_two_archived_exceptions_and_real_grader_drift_refuses(historical_inputs):
    trial, declaration, files = historical_inputs
    verifier = g.historical_verifier(trial, g.driver.verify_declaration_pins)
    assert verifier(declaration) == declaration
    for path in files[2:]:
        original = path.read_bytes()
        path.write_text("changed executing grader")
        with pytest.raises(ValueError, match="frozen input changed"):
            verifier(declaration)
        path.write_bytes(original)


@pytest.mark.parametrize("name", ["cb.py", "guest_client.py"])
def test_changed_snapshot_refuses(historical_inputs, name):
    trial, declaration, _ = historical_inputs
    (trial / "source-snapshots" / name).write_text("changed archived source")
    with pytest.raises(ValueError, match="frozen source snapshot differs"):
        g.historical_verifier(trial, g.driver.verify_declaration_pins)(declaration)


def test_frozen_helper_executes_snapshot_with_canonical_file_location(tmp_path, monkeypatch):
    native = tmp_path / "canonical/native"
    native.mkdir(parents=True)
    monkeypatch.setattr(g.driver, "NATIVE", native)
    (native / "cb.py").write_text("VALUE = 'changed canonical'\n")
    trial = tmp_path / "trial"
    (trial / "source-snapshots").mkdir(parents=True)
    (trial / "source-snapshots/cb.py").write_text("from pathlib import Path\nHERE = Path(__file__).resolve().parent\nVALUE = 'frozen'\n")
    loaded = g.load_frozen_helper(trial)
    assert loaded.VALUE == "frozen"
    assert loaded.HERE == native
    assert loaded.__file__ == str(native / "cb.py")


def test_fresh_control_requires_exact_run_and_pins_unchanged_fixed_merge(tmp_path, monkeypatch):
    monkeypatch.setattr(g.driver, "ROOT", tmp_path)
    run = tmp_path / ".runs/large-scale-20261114-v3" / g.FRESH_CONTROL
    run.mkdir(parents=True)
    declaration = {"arm": "project5", "assignments": g.driver.assignments("project5")}
    names = g.required_inputs(declaration)
    for name in names:
        if name.startswith("merged-products/"):
            continue
        path = run / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(name)
    events = []
    monkeypatch.setattr(g, "no_writers", lambda *args: events.append("no writers"))
    monkeypatch.setattr(g.driver, "accepted_export", lambda path: path == run)
    cb = SimpleNamespace(mktasks=SimpleNamespace(catalog=lambda: {"exact": "catalog"}))

    def unchanged_merge(helper, assignments, submissions, output, catalog):
        assert helper is cb and assignments == declaration["assignments"]
        assert submissions == run / "submissions" and catalog == {"exact": "catalog"}
        output.mkdir()
        for name in names:
            if name.startswith("merged-products/"):
                (run / name).write_text(name)
        events.append("fixed merge")

    monkeypatch.setattr(g.driver, "merge_projects", unchanged_merge)
    entries = g.fresh_inputs(run, declaration, cb, lambda _: events.append("strict pins"))
    assert events == ["strict pins", "no writers", "fixed merge"]
    g.verify_preserved(run, entries, declaration)
    with pytest.raises(ValueError, match="restricted"):
        g.fresh_inputs(run.parent / "another-run", declaration, cb, lambda _: None)
    with pytest.raises(RuntimeError, match="untouched outputs"):
        g.fresh_inputs(run, declaration, cb, lambda _: None)
