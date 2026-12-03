"""Failure publication, authoritative time and live replica regressions."""

import json
import os

import pytest

from openswarm.journal import Journal
from openswarm.replay import check, load
from openswarm.sequencer import Replica, RunClosed, Sequencer


@pytest.fixture
def authority(tmp_path):
    config = {"task": "market", "agents": ["box/a", "box/b"], "seed": 42,
              "durationS": 1, "params": {"unitsPerAgent": 1}}
    journal = Journal(tmp_path / "run", config, {"runtime": "test"})
    clock = [0.0]
    seq = Sequencer(config, journal, clock=lambda: clock[0])
    yield seq, clock
    journal.close()


@pytest.mark.parametrize("failure", ["file-sync", "directory-sync"])
async def test_failed_final_publication_cannot_replay_as_success(authority, monkeypatch, failure):
    seq, _ = authority
    await seq.open()
    root = seq.journal.root
    pending = root / ".arena-final.json.pending"
    final = root / "arena-final.json"
    sync = os.fsync
    directory_sync = seq.journal._sync_directory

    def fail_file(fd):
        if pending.exists() and os.fstat(fd).st_ino == pending.stat().st_ino:
            raise OSError("injected final-file sync failure")
        return sync(fd)

    def fail_directory():
        if final.exists():
            raise OSError("injected final-directory sync failure")
        return directory_sync()

    if failure == "file-sync":
        monkeypatch.setattr(os, "fsync", fail_file)
    else:
        monkeypatch.setattr(seq.journal, "_sync_directory", fail_directory)
    with pytest.raises(OSError, match="injected"):
        await seq.finish()
    assert seq.failed and not seq.finished
    assert not final.exists()
    assert not pending.exists()
    assert not check(root)["ok"]
    with pytest.raises(RunClosed):
        await seq.finish()


async def test_atomic_publication_never_replaces_existing_evidence(authority):
    seq, _ = authority
    await seq.open()
    await seq.finish()
    final = seq.journal.root / "arena-final.json"
    original = final.read_bytes()
    with pytest.raises(FileExistsError):
        seq.journal.write_once("arena-final.json", {"forged": True})
    assert final.read_bytes() == original
    assert not (seq.journal.root / ".arena-final.json.pending").exists()
    assert check(seq.journal.root)["ok"]


async def test_open_sets_epoch_once_and_preserves_full_game_duration(authority):
    seq, clock = authority
    clock[0] = 30.0  # setup, model bootstrap and listeners are outside game time.
    assert seq.now() == 0
    await seq.open()
    await seq.tick()
    assert seq.now() == 0
    assert seq.engine.state == "open"
    clock[0] = 30.25
    with pytest.raises(RunClosed):
        await seq.open()
    assert seq.now() == 250
    clock[0] = 31.0
    await seq.tick()
    assert seq.engine.state == "closed"
    await seq.finish()
    assert check(seq.journal.root)["ok"]


@pytest.mark.parametrize("close_with_tick", [True, False])
async def test_timer_progress_and_terminal_state_reach_live_replica(authority, close_with_tick):
    seq, clock = authority
    await seq.open()
    clock[0] = 0.25
    await seq.tick()
    # No timer is due yet, so the idle polling loop adds no journal record.
    assert [r["k"] for r in load(seq.journal.root)[1]] == ["open"]
    clock[0] = 0.5
    await seq.tick()
    config, records = load(seq.journal.root)
    assert [r["k"] for r in records] == ["open", "tick"]
    replica = Replica(config)
    for record in records:
        replica.apply(record)
    assert replica.engine.final() == seq.engine.final()
    clock[0] = 1.1
    if close_with_tick:
        await seq.tick()
    await seq.finish()
    _, all_records = load(seq.journal.root)
    for record in all_records[len(records):]:
        replica.apply(record)
    assert replica.engine.state == "closed"
    assert replica.engine.final() == seq.engine.final()
    events = [json.loads(line) for line in (seq.journal.root / "arena-events.jsonl").read_text().splitlines()]
    assert replica.events == events
    assert check(seq.journal.root)["ok"]
