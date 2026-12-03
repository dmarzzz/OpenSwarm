import asyncio
import json
from pathlib import Path
import subprocess

from aiohttp import ClientSession
import pytest

from openswarm.demo import run_demo
from openswarm.edge import Edge, Identity
from openswarm.journal import EvidenceLimit, Journal
from openswarm.sequencer import Replica, RunClosed, Sequencer, validate_config


def config():
    return {"task": "market", "agents": ["box/a", "box/b"], "seed": 42, "durationS": 1}


@pytest.fixture
def seq(tmp_path):
    journal = Journal(tmp_path / "run", config(), {"runtime": "test"})
    value = Sequencer(config(), journal, clock=lambda: 0)
    yield value
    journal.close()


async def test_concurrent_actions_replay_and_terminal_immutability(seq):
    from openswarm.replay import check, load
    await seq.open()
    await asyncio.gather(*(seq.act("box/a", {"a": "order", "price": 1}) for _ in range(10)))
    await seq.finish("test complete")
    before = (seq.journal.root / "arena-inputs.jsonl").read_bytes()
    with pytest.raises(RunClosed):
        await seq.act("box/a", {"a": "order", "price": 1})
    assert before == (seq.journal.root / "arena-inputs.jsonl").read_bytes()
    assert check(seq.journal.root)["ok"]
    cfg, records = load(seq.journal.root)
    replica = Replica(cfg)
    for rec in records:
        replica.apply(rec)
    assert replica.engine.final() == seq.engine.final()
    with pytest.raises(ValueError, match="contiguous"):
        replica.apply(records[-1])


async def test_durable_input_precedes_mutation_and_failure_poison(seq):
    await seq.open()
    seq.journal.cap = seq.journal.used
    with pytest.raises(EvidenceLimit):
        await seq.act("box/a", {"a": "order", "price": 1})
    assert seq.failed
    with pytest.raises(RunClosed):
        await seq.finish()
    assert not (seq.journal.root / "arena-final.json").exists()


async def test_wait_wakes_on_close_and_is_bounded(seq):
    await seq.open()
    cursor = seq.engine.cursor
    waits = [asyncio.create_task(seq.wait("box/a", cursor, ["closed"], .5)) for _ in range(2)]
    await asyncio.sleep(0)
    with pytest.raises(OverflowError):
        await seq.wait("box/a", cursor, ["closed"], .5)
    await seq.finish()
    assert all(x["state"] == "closed" for x in await asyncio.gather(*waits))
    assert seq.waiters["box/a"] == 0


async def test_edge_real_tcp_identity_and_request_bounds(seq):
    await seq.open()
    identity = Identity({}, rehearsal_agents=["box/a"])
    edge = Edge(seq, identity)
    await edge.start()
    token = next(iter(identity.tokens))
    try:
        async with ClientSession() as client:
            async with client.get(edge.url + "/view") as response:
                assert response.status == 403
            headers = {"Authorization": f"Bearer {token}"}
            async with client.get(edge.url + "/view", headers=headers) as response:
                assert response.status == 200
                assert (await response.json())["you"] == "box/a"
            async with client.get(edge.url + "/view", headers={**headers, "X-Agent-ID": "box/b"}) as response:
                assert response.status == 403
            async with client.post(edge.url + "/act", headers=headers, json={"a": "order", "agent": "box/b"}) as response:
                assert response.status == 403
            async with client.post(edge.url + "/act", headers=headers, json={"a": "x" * 9000}) as response:
                assert response.status == 413
            async with client.post(edge.url + "/act", headers={**headers, "Content-Type": "application/json"},
                                   data='{"a":"order","price":1,"price":2}') as response:
                assert response.status == 400
    finally:
        await edge.stop()


def test_infrastructure_identity_never_uses_guest_claims():
    identity = Identity({"10.0.0.2": "box/a"})
    assert identity.identify("10.0.0.2", {}) == "box/a"
    with pytest.raises(PermissionError):
        identity.identify("10.0.0.3", {"Authorization": "Bearer whatever"})
    with pytest.raises(PermissionError):
        identity.identify("10.0.0.2", {"Authorization": "Bearer whatever"})


@pytest.mark.parametrize("changes", [
    {"agents": ["no-namespace"]}, {"agents": ["box/a", "box/a"]},
    {"durationS": float("nan")}, {"standingsEveryS": 0}, {"bundle": {}},
    {"teams": {"one": ["box/a"], "two": ["box/a"]}},
])
def test_invalid_launch_config(changes):
    with pytest.raises(ValueError):
        validate_config({**config(), **changes})


async def test_http_demo_and_separate_replay_cli(tmp_path):
    run = tmp_path / "journey"
    result = await run_demo(run, agents=3, seconds=.4)
    assert result["ok"], result
    assert result["metrics"]["accepted"] > 0
    assert result["metrics"]["modelCalls"] == 0
    assert not result["metrics"]["sandboxVerified"]
    import sys
    child = subprocess.run([sys.executable, "-m", "openswarm.cli", "replay", str(run)],
                           capture_output=True, text=True, timeout=10)
    assert child.returncode == 0, child.stderr + child.stdout
    assert json.loads(child.stdout)["ok"]
    with pytest.raises(FileExistsError):
        await run_demo(run, agents=3, seconds=.4)


def test_cli_validation_outside_import_path(tmp_path):
    import sys
    child = subprocess.run([sys.executable, "-m", "openswarm.cli", "demo", "--agents", "-1"],
                           cwd=tmp_path, capture_output=True, text=True, timeout=10)
    assert child.returncode == 1
    assert json.loads(child.stderr)["ok"] is False
    assert not (Path(tmp_path) / ".runs").exists()
