import json
import os
from pathlib import Path
import subprocess
import sys

import pytest

from openswarm import __version__
from openswarm.control import PROTOCOL, remote_mock_run, validate_job_reply
from openswarm.worker_jobs import start, validate_job, validate_start


@pytest.mark.parametrize("job", ["../other", "-option", "x" * 32, "a" * 31, "A" * 32, None])
def test_job_id_cannot_select_other_paths(job):
    with pytest.raises(ValueError):
        validate_job(job)


@pytest.mark.parametrize("change", [{"agents": True}, {"agents": 51}, {"seconds": 0},
                                    {"seconds": 901}, {"command": "id"}, {"operator": "/secret"},
                                    {"world": "/arbitrary/file"}, {"world": {"path": "/secret"}},
                                    {"world": "bundle", "seconds": 781}])
def test_mock_request_has_no_command_or_credential_surface(change):
    with pytest.raises(ValueError):
        validate_start({"job_id": "a" * 32, "agents": 3, "seconds": 120, **change})


def test_guest_world_uses_only_the_operator_profile(tmp_path, monkeypatch):
    request = {"job_id": "a" * 32, "agents": 3, "seconds": 120, "world": "bundle"}
    validate_start(request)
    monkeypatch.setattr("openswarm.worker_jobs.os.geteuid", lambda: 0)
    monkeypatch.setattr("openswarm.worker_jobs.sys.platform", "linux")
    monkeypatch.setattr("openswarm.worker_jobs.profile", lambda: {"jobs": str(tmp_path)})
    with pytest.raises(ValueError, match="no configured guest world"):
        start(request)
    assert list(tmp_path.iterdir()) == []


async def test_bundle_selector_is_retained_before_remote_submission(tmp_path, monkeypatch):
    async def lost(command, request):
        assert request["request"]["world"] == "bundle"
        retained = json.loads((tmp_path / "control" / "submission.json").read_text())
        assert retained["world"] == "bundle"
        assert set(request["request"]) == {"job_id", "agents", "seconds", "world"}
        raise RuntimeError("lost reply")

    monkeypatch.setattr("openswarm.control._exchange", lost)
    with pytest.raises(RuntimeError, match="lost reply"):
        await remote_mock_run("worker", tmp_path / "control", world="bundle")


def test_completed_remote_reply_cannot_claim_failed_receipt_passed():
    reply = {"protocol": PROTOCOL, "version": __version__, "operation": "run-status",
             "result": {"job_id": "a" * 32, "state": "completed", "ok": True, "result": {"ok": False}}}
    with pytest.raises(ValueError, match="completion"):
        validate_job_reply(reply, "run-status", "a" * 32)


async def test_lost_submission_keeps_reconciliation_id_and_never_resubmits(tmp_path, monkeypatch):
    output = tmp_path / "control"
    calls = []

    async def lose_reply(command, request):
        retained = json.loads((output / "submission.json").read_text())
        assert retained["job_id"] == request["request"]["job_id"]
        calls.append(request)
        raise RuntimeError("SSH lost after remote submission")

    monkeypatch.setattr("openswarm.control._exchange", lose_reply)
    with pytest.raises(RuntimeError, match="SSH lost"):
        await remote_mock_run("worker", output)
    assert len(calls) == 1
    assert not (output / "result.json").exists()


def test_repeated_job_id_observes_original_without_new_process(tmp_path, monkeypatch):
    request = {"job_id": "a" * 32, "agents": 3, "seconds": 120}
    directory = tmp_path / request["job_id"]
    directory.mkdir()
    (directory / "request.json").write_text(json.dumps(request))
    monkeypatch.setattr("openswarm.worker_jobs.os.geteuid", lambda: 0)
    monkeypatch.setattr("openswarm.worker_jobs.sys.platform", "linux")
    monkeypatch.setattr("openswarm.worker_jobs.profile", lambda: {"jobs": str(tmp_path)})
    monkeypatch.setattr("openswarm.worker_jobs._trusted_path", lambda *a, **k: None)
    def unexpected(*args, **kwargs):
        pytest.fail("duplicate job spawned a process")
    monkeypatch.setattr("openswarm.worker_jobs.subprocess.Popen", unexpected)
    assert start(request) == {"job_id": request["job_id"], "state": "incomplete", "ok": False}
    with pytest.raises(ValueError, match="another request"):
        start({**request, "agents": 4})


def test_read_document_refuses_oversized_receipt(tmp_path, monkeypatch):
    from openswarm.worker_jobs import read_document
    path = Path(tmp_path) / "result.json"
    path.write_bytes(b" " * 100)
    monkeypatch.setattr("openswarm.worker_jobs._trusted_path", lambda *a, **k: None)
    with pytest.raises(ValueError, match="bound"):
        read_document(path, 99)


def test_identity_publication_failure_kills_gated_child_before_runtime(tmp_path, monkeypatch):
    request = {"job_id": "a" * 32, "agents": 3, "seconds": 120}
    marker = tmp_path / "runtime-started"
    children = []
    original_popen, original_fsync = subprocess.Popen, os.fsync
    syncs = 0

    def child(command, **kwargs):
        script = "import os,pathlib; b=os.read(0,1); pathlib.Path(" + repr(str(marker)) + ").write_text('started') if b == b'\\x01' else None"
        value = original_popen([sys.executable, "-c", script], **kwargs)
        children.append(value)
        return value

    def fail_publication(fd):
        nonlocal syncs
        syncs += 1
        if syncs == 2:
            raise OSError("simulated metadata persistence failure")
        return original_fsync(fd)

    monkeypatch.setattr("openswarm.worker_jobs.os.geteuid", lambda: 0)
    monkeypatch.setattr("openswarm.worker_jobs.sys.platform", "linux")
    monkeypatch.setattr("openswarm.worker_jobs.profile", lambda: {"jobs": str(tmp_path)})
    monkeypatch.setattr("openswarm.worker_jobs.subprocess.Popen", child)
    monkeypatch.setattr("openswarm.worker_jobs._process_start_time", lambda pid: "test-start")
    monkeypatch.setattr("openswarm.worker_jobs.os.fsync", fail_publication)
    with pytest.raises(OSError, match="persistence"):
        start(request)
    assert len(children) == 1 and children[0].poll() is not None
    assert not marker.exists()
