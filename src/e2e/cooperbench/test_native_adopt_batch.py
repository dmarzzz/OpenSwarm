"""Existing CLI adoption never invents a run or shares an output writer."""
import copy
import fcntl
import gzip
import json
import shutil
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent / "native"))
import adopt_batch as adopt  # noqa: E402


def put(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value))


@pytest.fixture
def owned(tmp_path, monkeypatch):
    project, state = tmp_path / "project", tmp_path / "state"
    project.mkdir()
    (project / "codex-double.txt").write_text("pinned manifest\n")
    spec = project / "lanes/ad3/openswarm.toml"
    spec.parent.mkdir(parents=True)
    spec.write_text("pinned spec\n")
    log = project / "logs/ad3-cell.log"
    log.parent.mkdir()
    log.write_text("kit abc built in 1200 s\nr1114-202447: completed in 2200 s\n")
    record = {"id": "r1114-202447", "state": "completed", "pid": 123,
              "pid_identity": "Sun Nov 15 01:24:47 2026 python openswarm-host deploy-run",
              "lease": "lease-3", "host": "host-3", "agents": 3, "started_at": 42,
              "results": {"accepted": True, "replay_match": True}}
    put(state / "runs/r1114-202447.json", record)
    put(state / "targets/do/target.json", {"state": "up", "lease": "lease-3", "host": "host-3"})
    cell = {"task": "multi", "jobs": "a:1;b:1;c:1", "features": [1, 2, 3], "arm": "no-comm",
            "model": adopt.MODEL, "tag": "a9m1", "api": "responses", "effort": "medium", "actions": 400}
    lane = {"lane": "ad3", "state_dir": str(state), "lease": "lease-3", "host": "host-3",
            "name": "cell", "cell": cell, "agents": 3, "log": str(log), "checkpoint_log": log.read_text(),
            "spec_sha256": adopt.digest(spec), "attempts": [{"id": record["id"], "record": copy.deepcopy(record)}]}
    plan = {"project": str(project), "parent_pid": 999, "parent_identity": "parent", "lanes": [lane],
            "manifest_sha256": adopt.digest(project / "codex-double.txt"),
            "binary_revision": adopt.PINNED_REVISION, "excluded_lanes": [], "retain_hosts": []}
    monkeypatch.setattr(adopt, "process", lambda pid: {"identity": "parent", "ppid": 1, "status": "T"} if pid == 999 else None)
    monkeypatch.setattr(adopt, "processes", lambda: [])
    return plan, lane, record


def export(plan, lane, record, destination=False):
    project = Path(plan["project"])
    path = project / "runs" / record["id"] if destination else project / "lanes" / lane["lane"] / "runs" / record["id"]
    put(path / "run.json", record)
    exported = path / "export"
    tree = exported / "tree/var/lib/openswarm" / record["id"]
    tree.mkdir(parents=True)
    put(tree / "final.json", {"sealed": "fixture"})
    put(exported / "acceptance.json", {"export_acceptance_passed": True, "world_replay_match": True})
    (exported / "evidence.tar.gz").write_bytes(b"sealed fixture archive")
    files = {str(p.relative_to(exported)): adopt.digest(p) for p in exported.rglob("*") if p.is_file()}
    put(exported / "manifest.json", {"schema": "openswarm.host.export.v1", "run_id": record["id"],
        "missing_paths": [], "host_cleanup_ok": True, "execution": {"ok": True}, "files": files,
        "archive_sha256": files["evidence.tar.gz"], "verify_native": {"ran": True, "exit": 0,
        "acceptance_sha256": files["acceptance.json"]}})
    return path


def test_frozen_parent_required_and_identity_pinned(owned, monkeypatch):
    plan, _, _ = owned
    adopt.assert_frozen(plan)
    for parent in (None, {"identity": "parent", "status": "S"}, {"identity": "replacement", "status": "T"}):
        monkeypatch.setattr(adopt, "process", lambda pid, value=parent: value)
        with pytest.raises(adopt.AdoptionError, match="gone, replaced, or resumed"):
            adopt.assert_frozen(plan)


def test_matching_zombie_is_ended_but_wrong_start_is_refused(owned, monkeypatch):
    plan, _, record = owned
    zombie = {"identity": "Sun Nov 15 01:24:47 2026 (Python)", "ppid": 999, "status": "Z"}
    monkeypatch.setattr(adopt, "process", lambda pid: zombie)
    assert not adopt.child_running(record, plan["parent_pid"])
    zombie["identity"] = "Sun Nov 15 01:24:48 2026 (Python)"
    with pytest.raises(adopt.AdoptionError, match="PID identity"):
        adopt.child_running(record, plan["parent_pid"])


def test_new_attempt_and_changed_lease_are_refused(owned):
    plan, lane, record = owned
    adopt.assert_lane(plan, lane)
    other = Path(lane["state_dir"]) / "runs/r1114-210000.json"
    put(other, {**record, "id": "r1114-210000"})
    with pytest.raises(adopt.AdoptionError, match="unplanned attempt"):
        adopt.assert_lane(plan, lane)
    other.unlink()
    put(Path(lane["state_dir"]) / "targets/do/target.json", {"lease": "new", "host": "host-3"})
    with pytest.raises(adopt.AdoptionError, match="lease identity changed"):
        adopt.assert_lane(plan, lane)


def test_owned_grader_is_refused_other_run_is_allowed(monkeypatch):
    monkeypatch.setattr(adopt, "processes", lambda: [["456", "python campaign_grader.py --output /runs/r1114-202447/grade-1"]])
    adopt.no_writers(["r1114-111111"])
    with pytest.raises(adopt.AdoptionError, match="live grading writer"):
        adopt.no_writers(["r1114-202447"])


def test_accepted_export_moves_atomically_and_resumes(owned):
    plan, lane, record = owned
    source = export(plan, lane, record)
    target = adopt.collect(plan, lane, record)
    assert not source.exists()
    assert target == Path(plan["project"]) / "runs" / record["id"]
    assert adopt.read(target / "cell.json")["kit_build_s"] == 1200
    assert adopt.read(target / "cell.json")["run_s"] == 2200
    assert adopt.collect(plan, lane, record) == target


@pytest.mark.parametrize("damage", [None, "different_bytes", "corrupt_gzip"])
def test_gzip_gateway_keeps_original_manifest_seal(owned, damage):
    plan, lane, record = owned
    source = export(plan, lane, record)
    root = source / "export"
    body = root / f"tree/var/lib/openswarm/{record['id']}/gateway/bodies.jsonl"
    body.parent.mkdir()
    body.write_bytes(b'{"call":1}\n')
    manifest = adopt.read(root / "manifest.json")
    manifest["files"][str(body.relative_to(root))] = adopt.digest(body)
    put(root / "manifest.json", manifest)
    seal = (root / "manifest.json").read_bytes()
    payload = b'{"call":2}\n' if damage == "different_bytes" else body.read_bytes()
    compressed = gzip.compress(payload, mtime=0)
    body.with_name(body.name + ".gz").write_bytes(compressed[:-4] if damage == "corrupt_gzip" else compressed)
    body.unlink()
    if damage:
        with pytest.raises(adopt.AdoptionError, match="hash mismatch|corrupt gzip"):
            adopt.accepted_export(source, record["id"])
    else:
        assert adopt.accepted_export(source, record["id"]) == record
    assert (root / "manifest.json").read_bytes() == seal
    assert not body.exists()


def test_gzip_fallback_does_not_replace_other_sealed_files(owned):
    plan, lane, record = owned
    source = export(plan, lane, record)
    acceptance = source / "export/acceptance.json"
    acceptance.with_name("acceptance.json.gz").write_bytes(gzip.compress(acceptance.read_bytes()))
    acceptance.unlink()
    with pytest.raises(adopt.AdoptionError, match="nonregular sealed export"):
        adopt.accepted_export(source, record["id"])


def test_export_already_renamed_without_cell_recovers(owned):
    plan, lane, record = owned
    target = export(plan, lane, record, destination=True)
    assert not (target / "cell.json").exists()
    assert adopt.collect(plan, lane, record) == target
    assert adopt.read(target / "cell.json")["binary"] == adopt.PINNED_REVISION


@pytest.mark.parametrize("bad", ["acceptance", "replay", "tree", "duplicate", "metadata"])
def test_incomplete_or_ambiguous_export_never_moves(owned, bad):
    plan, lane, record = owned
    source = export(plan, lane, record)
    if bad in {"acceptance", "replay"}:
        record["results"]["accepted" if bad == "acceptance" else "replay_match"] = False
        put(source / "run.json", record)
    elif bad == "tree":
        shutil.rmtree(source / "export/tree/var/lib/openswarm" / record["id"])
    elif bad == "duplicate":
        export(plan, lane, record, destination=True)
    else:
        put(source / "cell.json", {"model": "wrong"})
    with pytest.raises(adopt.AdoptionError):
        adopt.collect(plan, lane, record)
    assert source.exists()


def test_failed_handoff_preserves_attempt_and_ignores_future_spec(owned, monkeypatch):
    plan, lane, record = owned
    plan["excluded_lanes"] = ["ad3"]  # unit-test the ownership primitive, not the CLI allowlist
    record.update(state="failed", results={"accepted": False})
    put(Path(lane["state_dir"]) / "runs" / f"{record['id']}.json", record)
    checkpoint = Path(plan["project"]) / "checkpoint"
    receipt = adopt.relinquish(plan, checkpoint)
    assert receipt["lanes"] == ["ad3"] and receipt["future_teardown"] is False
    saved = adopt.read(checkpoint / "attempts" / f"{record['id']}.json")
    assert saved["record"]["state"] == "failed" and saved["cell"] == lane["cell"]
    monkeypatch.setattr(adopt, "assert_lane", lambda *args: pytest.fail("relinquished lane was inspected again"))
    assert adopt.relinquish(plan, checkpoint) == receipt


def test_relinquish_refuses_live_child(owned, monkeypatch):
    plan, lane, record = owned
    plan["excluded_lanes"] = ["ad3"]
    record.update(state="failed", results={})
    put(Path(lane["state_dir"]) / "runs" / f"{record['id']}.json", record)
    original = adopt.process
    monkeypatch.setattr(adopt, "process", lambda pid: {"identity": record["pid_identity"], "ppid": 999, "status": "S"}
                        if pid == 123 else original(pid))
    with pytest.raises(adopt.AdoptionError, match="still active"):
        adopt.relinquish(plan, Path(plan["project"]) / "checkpoint")


def test_retained_lane_cannot_be_torn_down(owned):
    plan, lane, _ = owned
    plan["retain_hosts"] = [lane["lane"]]
    with pytest.raises(adopt.AdoptionError, match="explicitly retained"):
        adopt.release(plan, lane)


def test_six_slots_share_existing_global_lock_files(tmp_path, monkeypatch):
    monkeypatch.setattr(adopt.cb, "P", tmp_path)
    monkeypatch.setattr(adopt.cb, "GRADE_SLOTS", 6)
    held = []
    try:
        for i in range(5):
            handle = (tmp_path / ("grade.lock" if i == 0 else f"grade.lock.{i}")).open("a")
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            held.append(handle)
        with adopt.cb.grade_slot():
            with (tmp_path / "grade.lock.5").open("a") as probe:
                with pytest.raises(BlockingIOError):
                    fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
        with (tmp_path / "grade.lock.5").open("a") as probe:
            fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
    finally:
        for handle in held:
            handle.close()


def test_duplicate_adopter_lock_is_refused(tmp_path):
    with adopt.adoption_lock(tmp_path):
        with pytest.raises(adopt.AdoptionError, match="another adopter"):
            with adopt.adoption_lock(tmp_path):
                pytest.fail("duplicate adopter entered")


def test_durable_metadata_is_never_overwritten(tmp_path):
    path = tmp_path / "checkpoint.json"
    adopt.write_once(path, {"value": 1})
    adopt.write_once(path, {"value": 1})
    with pytest.raises(adopt.AdoptionError, match="conflicting existing"):
        adopt.write_once(path, {"value": 2})
    assert adopt.read(path) == {"value": 1}


@pytest.mark.parametrize("change", [None, "output", "model", "features"])
def test_spec_contract_pins_original_allowances(owned, change):
    plan, lane, _ = owned
    cell = dict(lane["cell"], duration=3600)
    name, count = adopt.description(cell)
    command = ["python", "guest_client.py", "--task", "multi", "--features", "1,2,3",
               "--arm", "no-comm", "--model", "{model}", "--api", "responses",
               "--reasoning-effort", "medium", "--max-actions", "400", "--jobs", "a:1;b:1;c:1",
               "--max-output-tokens", "16384"]
    if change == "features":
        command[command.index("--features") + 1] = "1,2,4"
    model = "gpt-5.5" if change == "model" else adopt.MODEL
    allowance = 65536 if change == "output" else 16384
    spec = Path(plan["project"]) / "contract.toml"
    spec.write_text(f'name = "{name}"\n[agents]\ncount = {count}\nmodel = "{model}"\n'
                    f'command = {json.dumps(command)}\n[sandbox]\nkind = "firecracker"\n'
                    f'[world]\nduration_s = 3600\n[gateway]\nmax_output_tokens = {allowance}\n')
    if change:
        with pytest.raises(adopt.AdoptionError):
            adopt.validate_spec(spec, cell)
    else:
        adopt.validate_spec(spec, cell)


@pytest.mark.parametrize("damage", ["hash", "run", "unsafe", "empty"])
def test_manifest_seal_is_required_before_host_release(owned, damage):
    plan, lane, record = owned
    source = export(plan, lane, record)
    manifest = adopt.read(source / "export/manifest.json")
    if damage == "hash":
        (source / "export/evidence.tar.gz").write_bytes(b"truncated")
    elif damage == "run":
        manifest["run_id"] = "r1114-000000"
    elif damage == "unsafe":
        manifest["files"]["../outside"] = "0" * 64
    else:
        manifest["files"] = {}
    put(source / "export/manifest.json", manifest)
    with pytest.raises(adopt.AdoptionError):
        adopt.collect(plan, lane, record)
    assert source.exists()


def test_partial_submission_extraction_cannot_be_graded(owned):
    plan, lane, record = owned
    run = export(plan, lane, record)
    put(run / "cell.json", {"agents": 3})
    submissions = run / "submissions"
    submissions.mkdir()
    with pytest.raises(adopt.AdoptionError, match="partial submission extraction"):
        adopt.check_submissions(run, record["id"])
    patch = submissions / "agent-1.patch"
    patch.write_text("a complete patch")
    receipt = {"schema": "cooperbench-native-submissions/1", "run": record["id"],
               "acceptance": {"export_acceptance_passed": True, "world_replay_match": True},
               "submissions": {"agent-1": {"status": "submitted", "bytes": patch.stat().st_size,
                                "sha256": adopt.digest(patch)}, "agent-2": {"status": "missing"},
                                "agent-3": {"status": "missing"}}}
    put(submissions / "receipt.json", receipt)
    adopt.check_submissions(run, record["id"])
    patch.write_text("partial")
    with pytest.raises(adopt.AdoptionError, match="partial or altered submission"):
        adopt.check_submissions(run, record["id"])
