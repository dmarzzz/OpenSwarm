"""Live process recording, resume, integrity, and unsafe-file refusal."""

import asyncio
import json
import os
import sys

import pytest

from openswarm.journal import Journal
from openswarm.recorder import Recorder, record, verify_acknowledgement
from openswarm.replay import check
from openswarm.sequencer import Sequencer


def world(root):
    config = {"task": "market", "agents": ["box/a", "box/b"], "durationS": 10}
    journal = Journal(root, config, {"runtime": "recorder-test", "modelCalls": 0})
    return journal, Sequencer(config, journal)


async def test_live_recorder_runs_independently_before_world_closes(tmp_path):
    source, destination = tmp_path / "world", tmp_path / "recorded"
    journal, seq = world(source)
    child = await asyncio.create_subprocess_exec(
        sys.executable, "-m", "openswarm.recorder", str(source), str(destination), "--timeout", "5",
        stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
    )
    try:
        await seq.open()
        await seq.act("box/a", {"a": "order", "price": 120})
        async with asyncio.timeout(3):
            while not (destination / "arena-inputs.jsonl").exists():
                await asyncio.sleep(.02)
        assert child.returncode is None
        assert not (destination / "recorder.json").exists()
        await seq.finish("test complete")
        stdout, stderr = await asyncio.wait_for(child.communicate(), 3)
        assert child.returncode == 0, stderr.decode()
        receipt = json.loads(stdout)
        assert receipt["ok"] and receipt["inputs"] > 1
        assert check(destination)["ok"]
        for name in receipt["files"]:
            assert (source / name).read_bytes() == (destination / name).read_bytes()
    finally:
        if child.returncode is None:
            child.kill()
            await child.wait()
        journal.close()


async def test_recorder_resumes_partial_copy_without_duplicates(tmp_path):
    source, destination = tmp_path / "world", tmp_path / "recorded"
    journal, seq = world(source)
    recorder = Recorder(source, destination)
    try:
        await seq.open()
        assert recorder.step() is None
        recorder.close()
        await seq.act("box/a", {"a": "order", "price": 120})
        await seq.finish()
        receipt = record(source, destination, timeout=1)
        assert receipt["ok"]
        assert record(source, destination, timeout=1) == receipt
        assert verify_acknowledgement(destination) == receipt
        assert check(destination)["ok"]
        (destination / "run.json").write_text('{"changed":true}\n')
        with pytest.raises(ValueError, match="no longer matches"):
            verify_acknowledgement(destination)
    finally:
        recorder.close()
        journal.close()


async def test_changed_prefix_and_failed_replay_never_acknowledge(tmp_path):
    source, destination = tmp_path / "world", tmp_path / "recorded"
    journal, seq = world(source)
    recorder = Recorder(source, destination)
    try:
        await seq.open()
        assert recorder.step() is None
        with (destination / "arena-inputs.jsonl").open("r+b") as stream:
            stream.write(b"!")
        with pytest.raises(ValueError, match="diverged"):
            recorder.step()
        assert not (destination / "recorder.json").exists()
    finally:
        recorder.close()
        await seq.finish()
        journal.close()
    # A complete but corrupted source is copied only as failed evidence.
    (source / "arena-final.json").write_text('{}\n')
    with pytest.raises(ValueError, match="replay failed"):
        record(source, tmp_path / "corrupted", timeout=1)
    assert not (tmp_path / "corrupted" / "recorder.json").exists()


@pytest.mark.parametrize("kind", ["fifo", "symlink"])
def test_recorder_refuses_unsafe_leaf_files_without_blocking(tmp_path, kind):
    source, destination = tmp_path / "world", tmp_path / "recorded"
    journal, _ = world(source)
    journal.close()
    path = source / "arena-inputs.jsonl"
    path.unlink()
    if kind == "fifo":
        os.mkfifo(path)
    else:
        path.symlink_to(source / "run.json")
    with pytest.raises((OSError, ValueError)):
        record(source, destination, timeout=.1)
    assert not (destination / "recorder.json").exists()


def test_recorder_excludes_a_second_owner_and_timeout_is_incomplete(tmp_path):
    source, destination = tmp_path / "world", tmp_path / "recorded"
    journal, _ = world(source)
    recorder = Recorder(source, destination)
    try:
        with pytest.raises(ValueError, match="another recorder"):
            Recorder(source, destination)
    finally:
        recorder.close()
        journal.close()
    with pytest.raises(TimeoutError, match="without terminal"):
        record(source, destination, timeout=.02, interval=.01)
    assert not (destination / "recorder.json").exists()


async def test_acknowledgement_sync_failure_is_removed(tmp_path, monkeypatch):
    source, destination = tmp_path / "world", tmp_path / "recorded"
    journal, seq = world(source)
    await seq.open()
    await seq.finish()
    journal.close()
    def fail(_):
        raise OSError("injected directory sync failure")
    monkeypatch.setattr("openswarm.recorder._sync_directory", fail)
    with pytest.raises(OSError, match="sync failure"):
        record(source, destination, timeout=1)
    assert not (destination / "recorder.json").exists()


def test_aggregate_limit_refuses_before_copying_extra_bytes(tmp_path, monkeypatch):
    source, destination = tmp_path / "world", tmp_path / "recorded"
    journal, _ = world(source)
    journal.close()
    maximum = (source / "arena-config.json").stat().st_size
    monkeypatch.setattr("openswarm.recorder.MAX_EVIDENCE_BYTES", maximum)
    with pytest.raises(ValueError, match="aggregate"):
        record(source, destination, timeout=1)
    assert not (destination / "run.json").exists()
