"""Offline CLI journey preserves recorded bytes and refuses altered evidence."""
import asyncio
import hashlib
import json
import subprocess
import sys

import pytest

from openswarm.journal import Journal
from openswarm.recorder import record
from openswarm.sequencer import Sequencer


def test_lab_export_cli_retains_exact_objects_and_refuses_tamper(tmp_path):
    config = {"task": "market", "agents": ["box/a", "box/b"], "durationS": 10}
    journal = Journal(tmp_path / "world", config, {"runtime": "trusted-test"})
    seq = Sequencer(config, journal)

    async def play():
        await seq.open()
        await seq.act("box/a", {"a": "order", "price": 120})
        await seq.finish("fixture finished")

    asyncio.run(play())
    journal.close()
    recording = tmp_path / "recording"
    record(tmp_path / "world", recording, timeout=1)
    target = tmp_path / "export"
    command = [sys.executable, "-m", "openswarm.compat.lab", str(recording), str(target)]
    process = subprocess.run(command, capture_output=True, text=True)
    assert process.returncode == 0, process.stderr
    assert json.loads(process.stdout)["ok"]
    entries = json.loads((target / "evidence-request.json").read_bytes())["entries"]
    manifest = json.loads((target / "manifest-fragment.json").read_bytes())
    assert len(entries) == 7 and manifest["streams"] == []
    for entry in entries:
        raw = (target / entry["sha256"]).read_bytes()
        assert len(raw) == entry["bytes"] and hashlib.sha256(raw).hexdigest() == entry["sha256"]
        if entry["path"] != "openswarm/summary.json":
            assert raw == (recording / entry["path"].split("/")[1]).read_bytes()
        else:
            summary = json.loads(raw)
            assert summary["model_spend"] is None
            assert summary["scores"] == json.loads((recording / "arena-final.json").read_bytes())["scores"]
    # An existing destination cannot be silently replaced or merged.
    assert subprocess.run(command, capture_output=True).returncode != 0
    (recording / "arena-final.json").write_text('{}')
    failed = tmp_path / "failed"
    process = subprocess.run(command[:-1] + [str(failed)], capture_output=True)
    assert process.returncode != 0 and not failed.exists()


def test_lab_export_rejects_symlinked_recording_file(tmp_path):
    from openswarm.compat.lab import recording_snapshot
    source = tmp_path / "source"
    source.mkdir()
    (source / "arena-config.json").symlink_to(tmp_path / "outside")
    with pytest.raises((ValueError, OSError)):
        recording_snapshot(source)
