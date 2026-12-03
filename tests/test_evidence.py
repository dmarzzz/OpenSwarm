import json
import os

import pytest

from openswarm.evidence import RunEvidence
from openswarm.journal import EvidenceLimit
from openswarm.runner import EpisodeResult


def test_host_record_and_raw_outputs_are_exclusive_and_bounded(tmp_path):
    root = tmp_path / "evidence"
    recorder = RunEvidence(root)
    try:
        recorder.event({"kind": "start"})
        result = EpisodeResult("episode-1234567890abcdef", True, 0, False, False, 1, b"\xff", b"\x00")
        recorder.retain_episode(result)
        recorder.event({"kind": "end"})
        records = [json.loads(line) for line in (root / "host-events.jsonl").read_text().splitlines()]
        assert [record["seq"] for record in records] == [1, 2]
        assert (root / (result.episode_id + ".stdout")).read_bytes() == b"\xff"
        assert (root / (result.episode_id + ".stderr")).read_bytes() == b"\x00"
        with pytest.raises(FileExistsError):
            RunEvidence(root)
        with pytest.raises(ValueError):
            recorder.blob("../escape", b"bad")
    finally:
        recorder.close()


def test_limit_poison_and_publication_failure_cannot_look_complete(tmp_path, monkeypatch):
    recorder = RunEvidence(tmp_path / "evidence", cap=1024)
    try:
        with pytest.raises(EvidenceLimit):
            recorder.blob("too-large", b"x" * 1025)
        with pytest.raises(RuntimeError):
            recorder.document("terminal.json", {"ok": True})
        assert not (recorder.root / "terminal.json").exists()
    finally:
        recorder.close()
    recorder = RunEvidence(tmp_path / "sync-failure")
    original = os.fsync
    def fail_directory(fd):
        import stat
        if stat.S_ISDIR(os.fstat(fd).st_mode):
            raise OSError("directory sync failed")
        return original(fd)
    monkeypatch.setattr(os, "fsync", fail_directory)
    try:
        with pytest.raises(OSError):
            recorder.document("terminal.json", {"ok": True})
        assert not (recorder.root / "terminal.json").exists()
        assert recorder.failed
    finally:
        recorder.close()


def test_constructor_directory_sync_failure_closes_owned_stream(tmp_path, monkeypatch):
    streams = []
    fdopen = os.fdopen

    def track(fd, *args, **kwargs):
        stream = fdopen(fd, *args, **kwargs)
        streams.append(stream)
        return stream

    def fail_sync(self):
        raise OSError("initial directory sync failed")

    monkeypatch.setattr(os, "fdopen", track)
    monkeypatch.setattr(RunEvidence, "_sync_directory", fail_sync)
    with pytest.raises(OSError, match="initial directory sync") as raised:
        RunEvidence(tmp_path / "incomplete")
    # Keep the exception/constructor traceback alive: GC cannot supply cleanup.
    assert raised.value.__traceback__ is not None
    assert len(streams) == 1 and streams[0].closed
    assert not (tmp_path / "incomplete" / "terminal.json").exists()
