import copy
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

import pytest

from openswarm import runner_worker, runtime_broker
from openswarm.evidence import RunEvidence
from openswarm.journal import Journal
from openswarm.runner import Policy
from openswarm.runtime_broker import RuntimeBroker
from openswarm.sequencer import Sequencer
from openswarm.services import Access, WorldService
from test_runtime_broker import Runtime


def spec(directory, **kwargs):
    return {"protocol": runner_worker.PROTOCOL, "world_socket": str(directory / "world.sock"),
            "world_uid": os.geteuid() or 65010, "broker_socket": str(directory / "broker.sock"),
            "participants": [{"agent": "box/a", "edge_address": "172.30.0.1", "edge_port": 8000}],
            "policy": {"max_episodes": 1, "episode_seconds": 60, "output_bytes": 65536},
            "model": "gpt-6-luna", "evidence_dir": str(directory / "runner"),
            "open_world": False, **kwargs}


@pytest.mark.parametrize("changes", [{"open_world": 1}, {"world_uid": 0},
    {"world_uid": True}, {"broker_socket": "relative"}, {"participants": []},
    {"participants": [{"agent": "../../root", "edge_address": "172.30.0.1", "edge_port": 80}]},
    {"policy": {"max_episodes": 1}}, {"model": "gpt-a --api-key=secret"},
    {"provider": {"stop": "host command"}}])
def test_launch_contract_rejects_ambient_or_unbounded_authority(tmp_path, changes):
    with pytest.raises(ValueError):
        runner_worker.validate_spec(spec(tmp_path, **changes))


def test_duplicate_participant_refused(tmp_path):
    value = spec(tmp_path)
    value["participants"].append(copy.deepcopy(value["participants"][0]))
    with pytest.raises(ValueError, match="duplicated"):
        runner_worker.validate_spec(value)


async def test_worker_is_unprivileged_world_client_and_never_finishes_world(tmp_path, monkeypatch):
    uid = os.geteuid()
    if uid == 0:
        pytest.skip("local same-UID test requires unprivileged caller; Linux split proof is separate")
    monkeypatch.setattr(runner_worker, "RUNNER_UID", uid)
    monkeypatch.setattr(runtime_broker, "ROOT_UID", uid)
    monkeypatch.setattr(runtime_broker, "RUNNER_UID", uid)
    config = {"task": "market", "agents": ["box/a", "box/b"], "durationS": 10}
    journal = Journal(tmp_path / "world", config, {})
    sequencer = Sequencer(config, journal)
    evidence = RunEvidence(tmp_path / "root")
    runtime = Runtime()
    with tempfile.TemporaryDirectory(prefix="osbw-", dir="/tmp") as name:
        directory = Path(name).resolve()
        value = spec(directory)
        world = WorldService(sequencer, directory / "world.sock", {uid: Access(frozenset(["box/a"]))})
        broker = RuntimeBroker(directory / "broker.sock", {"box/a": runtime}, evidence,
                               policy=Policy(**value["policy"]))
        await world.start()
        await broker.start()
        await sequencer.open()
        try:
            result = await runner_worker.serve(value)
            assert result["ok"] and result["participants"] == [{"ok": True, "agent": "box/a",
                "episodes": 1, "reason": "episodes-exhausted"}]
            assert (await sequencer.health())["state"] == "open"
            events = [json.loads(line)["event"] for line in
                      (directory / "runner/host-events.jsonl").read_text().splitlines()]
            assert any(e["kind"] == "runner.episode-end" for e in events)
            assert len(list((directory / "runner").glob("*.stdout"))) == 1
            assert len(list(evidence.root.glob("*.stdout"))) == 1
        finally:
            await broker.close()
            await world.close()
            evidence.close()
            journal.close()


async def test_root_or_other_uid_cannot_run_participant_worker(tmp_path, monkeypatch):
    monkeypatch.setattr(runner_worker, "RUNNER_UID", os.geteuid() + 1)
    with pytest.raises(PermissionError, match="dedicated runner UID"):
        await runner_worker.serve(spec(tmp_path))


@pytest.mark.skipif(sys.platform != "linux", reason="Linux service address-space limit")
def test_fifty_control_calls_fit_service_address_space():
    # Run outside pytest's process: the real service cap must cover the pool,
    # allocator reservations, imports and asyncio's executor shutdown thread.
    script = '''
import asyncio, json, resource, time
from openswarm import runner_worker
from openswarm.guest_executor import _rpc
resource.setrlimit(resource.RLIMIT_AS, (768 << 20, 768 << 20))
async def workload(spec):
    await asyncio.gather(*(_rpc(time.sleep, .05) for _ in range(50)))
    return {"ok": True, "calls": 50}
runner_worker.serve = workload
print(json.dumps(asyncio.run(runner_worker.run_with_bounded_pool({}))))
'''
    result = subprocess.run([sys.executable, "-c", script], capture_output=True,
                            text=True, timeout=15, check=True)
    assert json.loads(result.stdout) == {"ok": True, "calls": 50}
