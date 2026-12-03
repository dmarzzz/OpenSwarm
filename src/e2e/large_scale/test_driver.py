"""Assignment coverage, merged-product semantics and fail-closed result checks."""
import importlib.util
import json
import runpy
import sys
import shutil
import subprocess
import tomllib
from pathlib import Path
from types import SimpleNamespace

import pytest

spec = importlib.util.spec_from_file_location("large_scale_driver", Path(__file__).with_name("driver.py"))
driver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(driver)


def execute_wrapper(command, monkeypatch, agent="agent-1", model=driver.MODEL):
    # Match the guest's whole-argument-only template substitution rule.
    mapping = {"{agent}": agent, "{model}": model}
    filled = []
    for argument in command:
        if argument in mapping:
            filled.append(mapping[argument])
        else:
            if "{agent}" in argument or "{model}" in argument:
                raise ValueError("placeholder embedded in an argument")
            filled.append(argument)
    calls = []
    monkeypatch.setattr(sys, "argv", ["-c", *filled[4:]])
    monkeypatch.setattr(runpy, "run_path", lambda path, run_name: calls.append((path, run_name, list(sys.argv))))
    exec(filled[3], {"__name__": "__main__"})
    assert len(calls) == 1 and calls[0][1] == "__main__"
    assert calls[0][0] == "/opt/cooperbench/guest_client.py"
    return calls[0][2]


@pytest.mark.parametrize("arm,count,actions", [("feature43", 43, 23), ("project5", 5, 200)])
def test_effective_spec_covers_each_feature_once(arm, count, actions, monkeypatch):
    cb = driver.helper()
    document = tomllib.loads(driver.render_spec(cb, arm, "/usr/local/bin/python3.11"))
    argv = execute_wrapper(document["agents"]["command"], monkeypatch)
    jobs = cb.jobs_of({"jobs": argv[argv.index("--jobs") + 1]})
    actual = [(name, feature) for name, features in jobs for feature in features]
    expected = [(name, feature) for name, features in driver.PROJECTS.items() for feature in features]
    assert actual == expected
    assert len(actual) == len(set(actual)) == 43
    assert len(jobs) == document["agents"]["count"] == count
    assert int(argv[argv.index("--max-actions") + 1]) == actions
    assert argv[argv.index("--deadline") + 1] == "300"
    assert argv[argv.index("--max-output-tokens") + 1] == "65536"
    assert document["gateway"]["max_output_tokens"] == 65536
    assert document["sandbox"] == {"kind": "firecracker", "cpus": 1, "memory_mib": 8192, "start_parallel": 1}
    assert document["agents"]["model"] == driver.MODEL


def patch_for(base, destination, filename, content):
    work = destination.with_suffix(".work")
    shutil.copytree(base, work)

    def git(*args):
        return subprocess.run(["git", "-c", "user.name=test", "-c", "user.email=test@example.test",
                               "-C", str(work), *args], check=True, capture_output=True, text=True)

    git("init", "-q")
    git("add", "--all")
    git("commit", "-qm", "base")
    (work / filename).write_text(content)
    git("add", "--all")
    destination.write_text(git("diff", "--cached", "--binary", "HEAD").stdout)


def test_project_merges_retain_conflicts_and_original_global_agent_ids(tmp_path):
    cb = driver.helper()
    source_a = tmp_path / "base-a"
    source_b = tmp_path / "base-b"
    source_a.mkdir()
    source_b.mkdir()
    (source_a / "value.txt").write_text("one\ntwo\nthree\n")
    (source_b / "value.txt").write_text("different project\n")
    submissions = tmp_path / "submissions"
    submissions.mkdir()
    patch_for(source_a, submissions / "agent-1.patch", "value.txt", "ONE\ntwo\nthree\n")
    patch_for(source_b, submissions / "agent-2.patch", "value.txt", "second project done\n")
    patch_for(source_a, submissions / "agent-3.patch", "value.txt", "conflicting\ntwo\nthree\n")
    rows = [{"agent": "agent-1", "project": "a", "features": [1]},
            {"agent": "agent-2", "project": "b", "features": [1]},
            {"agent": "agent-3", "project": "a", "features": [2]},
            {"agent": "agent-4", "project": "a", "features": [3]}]
    helper = SimpleNamespace(MAC=tmp_path, merge=cb.merge)
    catalog = {"a": {"baseline": "base-a"}, "b": {"baseline": "base-b"}}
    result = driver.merge_projects(helper, rows, submissions, tmp_path / "merged", catalog)
    assert [(r["agent"], r["status"]) for r in result["a"]["merge"]["agents"]] == [
        ("agent-1", "merged"), ("agent-3", "conflict"), ("agent-4", "missing")]
    assert result["a"]["features"] == [1, 2, 3]
    assert result["b"]["merge"]["agents"][0]["agent"] == "agent-2"
    assert "+ONE" in Path(result["a"]["patch"]).read_text()
    assert "conflicting" not in Path(result["a"]["patch"]).read_text()
    assert "+second project done" in Path(result["b"]["patch"]).read_text()


@pytest.mark.parametrize("receipt", [{}, {"passed": True},
    {"passed": True, "result": {"features": {"1": {"passed": True}}}},
    {"passed": True, "result": {"features": {"1": {"passed": True}, "2": {"passed": 1}}}},
    {"passed": True, "errors": ["timeout"], "result": {"features": {"1": {"passed": True}, "2": {"passed": False}}}},
])
def test_incomplete_or_failed_grades_are_not_scores(receipt):
    assert driver.valid_grade(receipt, [1, 2]) is False


def test_valid_failure_is_a_score():
    assert driver.valid_grade({"passed": True, "result": {"features": {
        "1": {"passed": True}, "2": {"passed": False}}}}, [1, 2]) is True


def test_acceptance_requires_both_record_and_export_replay(tmp_path):
    (tmp_path / "export").mkdir()
    (tmp_path / "run.json").write_text(json.dumps({"state": "completed", "results": {
        "accepted": True, "replay_match": True}}))
    (tmp_path / "export/acceptance.json").write_text(json.dumps({
        "export_acceptance_passed": True, "world_replay_match": False}))
    assert driver.accepted_export(tmp_path) is False
    (tmp_path / "export/acceptance.json").write_text(json.dumps({
        "export_acceptance_passed": True, "world_replay_match": True}))
    assert driver.accepted_export(tmp_path) is True


def test_source_drift_refuses_before_dependent_work(tmp_path):
    source = tmp_path / "grader.py"
    source.write_text("original")
    lane = tmp_path / "lane"
    lane.mkdir()
    (lane / "openswarm.toml").write_text("frozen spec")
    declaration = {"pins": {str(source): driver.digest(source)}, "lane": str(lane),
                   "spec_sha256": driver.digest(lane / "openswarm.toml")}
    assert driver.verify_declaration_pins(declaration) == declaration
    source.write_text("changed")
    with pytest.raises(ValueError, match="frozen input changed"):
        driver.verify_declaration_pins(declaration)


@pytest.mark.parametrize("accepted,keep_host", [(True, False), (False, False), (True, True)])
def test_one_native_attempt_only_and_teardown_requires_authenticated_export(tmp_path, monkeypatch, accepted, keep_host):
    trial = tmp_path / "feature43"
    lane = trial / "bscale43"
    lane.mkdir(parents=True)
    records = tmp_path / "native-records"
    records.mkdir()
    events = []
    rid = "r1114-123456"
    declaration = {"lane": str(lane), "assignments": driver.assignments()}
    monkeypatch.setattr(driver, "verify_pins", lambda _: declaration)
    monkeypatch.setattr(driver.shutil, "disk_usage", lambda _: SimpleNamespace(free=3 << 30))

    def launch(argv, *, cwd, stdout):
        events.append("launch")
        assert argv == [str(driver.BINARY), "run", "--on", "do", "--ttl", "2h", "--rekit"]
        assert cwd == lane
        source = lane / "runs" / rid
        (source / "export").mkdir(parents=True)
        (source / "run.json").write_text(json.dumps({"state": "completed", "results": {
            "accepted": accepted, "replay_match": accepted}}))
        (source / "export/acceptance.json").write_text(json.dumps({
            "export_acceptance_passed": accepted, "world_replay_match": accepted}))
        (records / f"{rid}.json").write_text("{}")
        return 0 if accepted else 1

    monkeypatch.setattr(driver, "helper", lambda: SimpleNamespace(native_records=lambda _: records, launch_attempt=launch))
    monkeypatch.setattr(driver, "authenticate_submissions", lambda _: events.append("authenticate"))

    def down(argv, **kwargs):
        events.append("down")
        assert argv == [str(driver.BINARY), "down", "--on", "do"]
        assert kwargs["cwd"] == lane
        return SimpleNamespace(returncode=0)

    monkeypatch.setattr(driver.subprocess, "run", down)
    if accepted:
        result = driver.run(tmp_path, auto_grade=False, keep_host=keep_host)
        assert result["accepted"] is True
        assert result["run_id"] == rid
        assert events == (["launch", "authenticate"] if keep_host else ["launch", "authenticate", "down"])
        assert result["cleanup"] == ("retained-for-explicit-next-arm-under-existing-lease-TTL" if keep_host else "native-down-succeeded")
    else:
        with pytest.raises(RuntimeError, match="not accepted"):
            driver.run(tmp_path, auto_grade=False)
        state = json.loads((trial / "status.json").read_text())
        assert state["phase"] == "rejected"
        assert state["cleanup"] == "retained-for-evidence-recovery-until-two-hour-TTL"
        assert events == ["launch"]
    assert (trial / "runs" / rid / "run.json").exists()
    with pytest.raises(FileExistsError):
        driver.run(tmp_path, auto_grade=False)
    assert events.count("launch") == 1


def test_compact_fallback_preserves_all_jobs_below_original_command_length(monkeypatch):
    cb = driver.helper()
    command = execute_wrapper(tomllib.loads(driver.render_spec(cb, "feature43", "/usr/local/bin/python3.11"))["agents"]["command"], monkeypatch)
    assert command[command.index("--features") + 1] == "1"
    jobs = cb.jobs_of({"jobs": command[command.index("--jobs") + 1]})
    assert len(jobs) == 43
    assert sum(len(features) for _, features in jobs) == 43
    old_fallback = ",".join(map(str, range(1, 44)))
    assert len(old_fallback.encode()) - len(b"1") == 118


def test_snapshot_verification_survives_lane_reuse_but_launch_refuses_changed_lane(tmp_path):
    lane = tmp_path / "lane"
    lane.mkdir()
    trial = tmp_path / "trial"
    trial.mkdir()
    snapshot = trial / "spec.toml"
    snapshot.write_text("original")
    (lane / "openswarm.toml").write_text("new arm")
    declaration = {"pins": {}, "lane": str(lane), "spec_path": str(snapshot),
                   "spec_sha256": driver.digest(snapshot)}
    (trial / "declaration.json").write_text(json.dumps(declaration))
    assert driver.verify_declaration_pins(declaration) == declaration
    with pytest.raises(ValueError, match="live lane spec differs"):
        driver.verify_pins(trial)


def test_reuse_refuses_live_native_and_controller_then_accepts_terminal_missing(tmp_path, monkeypatch):
    lane = tmp_path / "trial/bscale43"
    lane.mkdir(parents=True)
    prior = lane.parent
    (prior / "declaration.json").write_text(json.dumps({
        "schema": "openswarm-large-scale/1", "lane": str(lane)}))
    (prior / "attempt.json").write_text(json.dumps({"pid": 100}))
    records = tmp_path / "records"
    records.mkdir()
    record = {"state": "failed", "pid": 200, "pid_identity": "native identity"}
    (records / "r1114-123456.json").write_text(json.dumps(record))
    cb = SimpleNamespace(native_records=lambda _: records, process_identity=lambda _: "native identity")
    monkeypatch.setattr(driver, "pid_alive", lambda pid: pid == 100)
    with pytest.raises(RuntimeError, match="controller is still alive"):
        driver.reusable_lane(cb, lane)
    monkeypatch.setattr(driver, "pid_alive", lambda pid: pid == 200)
    with pytest.raises(RuntimeError, match="native process is still alive"):
        driver.reusable_lane(cb, lane)
    monkeypatch.setattr(driver, "pid_alive", lambda _: False)
    assert driver.reusable_lane(cb, lane) == (prior, [records / "r1114-123456.json"])
    record["state"] = "running"
    (records / "r1114-123456.json").write_text(json.dumps(record))
    with pytest.raises(RuntimeError, match="not terminal"):
        driver.reusable_lane(cb, lane)


def test_prepare_reuses_owned_lane_and_preserves_original_inputs(tmp_path, monkeypatch):
    actual_cb = driver.helper()
    home = tmp_path / "home"
    binary_dir = home / "osw-projects/cb/bin"
    binary_dir.mkdir(parents=True)
    (binary_dir / "tasks.json").write_text(json.dumps({
        "client_python": "/usr/local/bin/python3.11",
        "tasks": {name: {"features": features} for name, features in driver.PROJECTS.items()}}))
    monkeypatch.setattr(Path, "home", lambda: home)
    old_trial = tmp_path / "old/feature43"
    lane = old_trial / "bscale43"
    lane.mkdir(parents=True)
    old_spec = "original failed attempt spec\n"
    old_lock = json.dumps(actual_cb.LOCK)
    (lane / "openswarm.toml").write_text(old_spec)
    (lane / "openswarm.lock").write_text(old_lock)
    (old_trial / "declaration.json").write_text(json.dumps({
        "schema": "openswarm-large-scale/1", "lane": str(lane)}))
    records = tmp_path / "records"
    records.mkdir()
    (records / "r1114-123456.json").write_text(json.dumps({"state": "failed"}))
    fake_cb = SimpleNamespace(SPEC=actual_cb.SPEC, LOCK=actual_cb.LOCK, native_records=lambda _: records)
    monkeypatch.setattr(driver, "helper", lambda: fake_cb)
    source = tmp_path / "source.py"
    source.write_text("frozen input")
    monkeypatch.setattr(driver, "frozen_files", lambda: [source])
    evidence = tmp_path / "new"
    result = driver.prepare(evidence, reuse_lane=lane)
    trial = evidence / "feature43"
    assert result["reused_lane"] is True
    assert result["prior_trial"] == str(old_trial)
    assert (trial / "reused-lane-before/openswarm.toml").read_text() == old_spec
    assert (trial / "reused-lane-before/openswarm.lock").read_text() == old_lock
    assert (lane / "openswarm.lock").read_text() == old_lock
    assert (old_trial / "spec.toml").read_text() == old_spec
    assert (trial / "source-snapshots/source.py").read_text() == "frozen input"
    assert (trial / "spec.toml").read_bytes() == (lane / "openswarm.toml").read_bytes()
    assert driver.verify_pins(trial) == result
    assert json.loads((lane / ".large-scale-owner.json").read_text())["trial"] == str(trial)


@pytest.mark.parametrize("arm", ["feature43", "project5"])
def test_wrapper_executes_exact_original_argv_for_every_agent(arm, monkeypatch):
    cb = driver.helper()
    original_rows = []

    class CaptureSpec:
        def format(self, **kwargs):
            text = cb.SPEC.format(**kwargs)
            original_rows.append(tomllib.loads(text)["agents"]["command"])
            return text

    wrapped = tomllib.loads(driver.render_spec(SimpleNamespace(SPEC=CaptureSpec()), arm, "/usr/local/bin/python3.11"))["agents"]["command"]
    assert wrapped[:3] == ["/usr/local/bin/python3.11", "-IB", "-c"]
    for index in range(1, 44):
        identity = f"agent-{index}"
        expected = [identity if arg == "{agent}" else driver.MODEL if arg == "{model}" else arg
                    for arg in original_rows[0][2:]]
        assert execute_wrapper(wrapped, monkeypatch, identity) == expected
