"""Root orchestration contracts; these fixtures make no isolation claim."""
import asyncio
import os
from pathlib import Path
import threading
from types import SimpleNamespace

import pytest

from openswarm.guestworld.bundle import SCHEMA, canonical
from openswarm.guestworld.session import WorldSession, read_bundle
from openswarm.sandbox.firecracker import Artifact


async def test_lost_boot_reply_retains_world_handle_until_verified_teardown(tmp_path):
    entered, release = threading.Event(), threading.Event()
    stopped, live = [], []
    runtime = SimpleNamespace(stop=lambda: {"cohort_empty": True}, wipe_scratch=lambda: {"wiped": True})

    def bootstrap(spec, **kwargs):
        entered.set()
        assert release.wait(3)
        handle = SimpleNamespace(spec=spec)
        live.append(handle)
        return handle

    def stop(handle):
        assert handle in live
        stopped.append(handle)
        live.remove(handle)
        return {"vm_id": handle.spec.vm_id, "cgroup_empty": True, "vmm_gone": True, "guest_cohort_proof": True}

    provider = SimpleNamespace(bootstrap=bootstrap, teardown_proof=lambda handle: None,
                               runtime_control=lambda handle: runtime, stop=stop)
    artifact = Artifact(Path("/unused/test-only"), "a" * 64)
    session = WorldSession(provider, {"kernel": artifact, "rootfs": artifact}, None, b"{}", {},
                           tmp_path / "test", {"recorder": tmp_path}, None, None)
    pending = asyncio.create_task(session.start())
    try:
        async with asyncio.timeout(1):
            while not entered.is_set():
                await asyncio.sleep(.001)
        pending.cancel()
        release.set()
        with pytest.raises(asyncio.CancelledError):
            await pending
        assert len(session.handles) == 1 and session.handles == live
        receipt = await session.close()
        assert receipt["host_death_proven"] and receipt["errors"] == []
        assert len(stopped) == 1 and not live
        assert await session.close() == receipt and len(stopped) == 1
    finally:
        release.set()
        await asyncio.gather(pending, return_exceptions=True)
        await session.close()


def test_bundle_loading_only_parses_source_and_refuses_symlinks(tmp_path, monkeypatch):
    monkeypatch.setattr("openswarm.guestworld.session._trusted_path", lambda path: None)
    marker = tmp_path / "must-not-exist"
    raw = canonical({"schema": SCHEMA, "manifest": {"name": "custom-world", "api": 1, "entry": "task:World"},
                     "files": {"task.py": f"open({str(marker)!r}, 'w').write('executed')"}})
    source = tmp_path / "bundle.json"
    source.write_bytes(raw)
    assert read_bundle(source)[0] == raw and not marker.exists()
    link = tmp_path / "link"
    link.symlink_to(source)
    with pytest.raises(OSError):
        read_bundle(link)
    fifo = tmp_path / "fifo"
    os.mkfifo(fifo)
    with pytest.raises(ValueError, match="regular file"):
        read_bundle(fifo)


def test_pack_cli_preserves_canonical_source_without_execution_or_overwrite(tmp_path, capsys):
    import json
    from openswarm.cli import main
    from openswarm.guestworld.bundle import validate
    directory = tmp_path / "source"
    directory.mkdir()
    (directory / "task.py").write_text("raise AssertionError('source must never execute while packing')")
    output = tmp_path / "world.json"
    args = ["world-pack", str(directory), "--name", "test-world", "--entry", "task:World", "--output", str(output)]
    assert main(args) == 0
    receipt = json.loads(capsys.readouterr().out)
    raw = output.read_bytes()
    assert receipt["sha256"] == validate(raw)["sha256"]
    assert main(args) == 1
    assert output.read_bytes() == raw
