"""Observer semantics and evidence-preserving ATIF projection regressions."""
import asyncio
import copy
import json
import os
import time
from pathlib import Path

import aiohttp
import pytest

from openswarm.compat.atif import ANNOTATION, export, validate_projection
from openswarm.compat.openenv import OpenEnvObserver
from openswarm.edge import Edge, Identity
from openswarm.journal import Journal
from openswarm.sequencer import Sequencer


@pytest.fixture
async def world(tmp_path):
    config = {"task": "market", "agents": ["box/a", "box/b"], "durationS": 60}
    journal = Journal(tmp_path / "world", config, {"runtime": "compatibility-test"})
    seq = Sequencer(config, journal)
    await seq.open()
    try:
        yield seq, journal
    finally:
        await seq.finish()
        journal.close()


@pytest.fixture
async def observer(world):
    seq, journal = world
    edge = Edge(seq, Identity({"127.0.0.1": "box/a"}))
    OpenEnvObserver(edge, session_timeout=.5)
    await edge.start()
    try:
        yield edge, journal
    finally:
        await edge.stop()


async def request(ws, kind, data=None):
    await ws.send_json({"type": kind, **({"data": data} if data is not None else {})})
    return await ws.receive_json()


async def test_observer_reset_step_state_cannot_mutate(observer):
    edge, journal = observer
    before = (journal.root / "arena-inputs.jsonl").read_bytes()
    async with aiohttp.ClientSession() as session, session.ws_connect(edge.url + "/openenv/ws") as ws:
        result = await request(ws, "reset", {})
        assert result["data"]["observation"]["you"] == "box/a"
        assert result["data"]["reward"] is None
        assert not result["data"]["done"]
        for data in ({"seed": 7}, {"agent": "box/b"}):
            assert (await request(ws, "reset", data))["type"] == "error"
        for data in ({"op": "act", "body": {}}, {"op": "observe", "agent": "box/b"}):
            assert (await request(ws, "step", data))["type"] == "error"
        assert (await request(ws, "step", {"op": "observe"}))["type"] == "observation"
        state = await request(ws, "state")
        assert state["data"]["rules"] == await edge.sequencer.rules()
        assert state["data"]["metadata"]["mode"] == "observer-only"
    assert (journal.root / "arena-inputs.jsonl").read_bytes() == before


async def test_observer_session_expiry_reconnect_preserves_world(observer):
    edge, journal = observer
    async with aiohttp.ClientSession() as session:
        async with session.ws_connect(edge.url + "/openenv/ws") as ws:
            first = await request(ws, "reset", {})
            closed = await ws.receive(timeout=2)
            assert closed.type == aiohttp.WSMsgType.CLOSE and closed.data == 1012
        async with session.ws_connect(edge.url + "/openenv/ws") as ws:
            second = await request(ws, "reset", {})
            assert first["data"]["observation"]["cursor"] == second["data"]["observation"]["cursor"]
    assert len((journal.root / "arena-inputs.jsonl").read_text().splitlines()) == 1


async def test_observer_wait_cancellation_releases_sequencer(observer):
    edge, _ = observer
    view = await edge.sequencer.view("box/a")
    async with aiohttp.ClientSession() as session:
        ws = await session.ws_connect(edge.url + "/openenv/ws")
        await ws.send_json({"type": "step", "data": {"op": "wait", "since": view["cursor"],
                                                      "on": ["closed"], "timeout": 20}})
        await asyncio.sleep(.05)
        assert edge.sequencer.waiters["box/a"] == 1
        # The fixed session deadline also bounds a blocked wait.
        assert (await ws.receive(timeout=2)).type == aiohttp.WSMsgType.CLOSE
        await ws.close()
    assert edge.sequencer.waiters["box/a"] == 0


async def test_observer_disconnect_cancels_blocked_wait(observer):
    edge, _ = observer
    view = await edge.sequencer.view("box/a")
    async with aiohttp.ClientSession() as session:
        ws = await session.ws_connect(edge.url + "/openenv/ws")
        await ws.send_json({"type": "step", "data": {"op": "wait", "since": view["cursor"],
                                                      "on": ["closed"], "timeout": 20}})
        await asyncio.sleep(.02)
        assert edge.sequencer.waiters["box/a"] == 1
        ws._response.connection.transport.abort()
        async with asyncio.timeout(.3):
            while edge.sequencer.waiters["box/a"]:
                await asyncio.sleep(.01)
        await ws.close()


async def test_observer_shared_http_rate_limit(observer):
    edge, _ = observer
    async with aiohttp.ClientSession() as session, session.ws_connect(edge.url + "/openenv/ws") as ws:
        edge.buckets["box/a"] = (0, time.monotonic())
        await ws.send_json({"type": "reset", "data": {}})
        result = await ws.receive(timeout=2)
        assert result.type == aiohttp.WSMsgType.CLOSE and result.data == 1008


async def test_observer_identity_and_frame_bounds(observer):
    edge, _ = observer
    async with aiohttp.ClientSession() as session:
        with pytest.raises(aiohttp.WSServerHandshakeError) as error:
            await session.ws_connect(edge.url + "/openenv/ws", headers={"X-Agent-ID": "box/b"})
        assert error.value.status == 403
        async with session.ws_connect(edge.url + "/openenv/ws") as ws:
            await ws.send_str("x" * 9000)
            result = await ws.receive(timeout=2)
            assert result.type == aiohttp.WSMsgType.CLOSE and result.data == 1009


async def test_projection_has_actions_without_invented_transcript(world):
    seq, journal = world
    await seq.act("box/a", {"op": "invalid-action"})
    await seq.finish()
    doc = export(journal.root, "box/a")
    assert doc["schema_version"] == "ATIF-v1.8"
    assert doc["steps"][0]["message"] == ANNOTATION
    assert len(doc["steps"]) == 2
    action = doc["steps"][1]
    assert action["tool_calls"][0]["arguments"] == {"op": "invalid-action"}
    assert action["extra"]["input_seq"] == 2
    assert action["message"] == ""
    for key in ("observation", "metrics", "reasoning_content", "model_name", "timestamp", "llm_call_count"):
        assert key not in action
    assert not doc["extra"]["complete_model_transcript"]
    assert len(export(journal.root, "box/b")["steps"]) == 1
    assert export(journal.root, "box/a") == doc
    assert export(journal.root, "box/b")["session_id"] == doc["session_id"]
    with pytest.raises(ValueError, match="unknown"):
        export(journal.root, "box/unknown")


async def test_projection_refuses_incomplete_or_tampered_evidence(world):
    seq, journal = world
    with pytest.raises(ValueError):
        export(journal.root, "box/a")
    await seq.finish()
    path = journal.root / "arena-events.jsonl"
    path.write_text(path.read_text() + '{}\n')
    with pytest.raises(ValueError, match="exactly replayed"):
        export(journal.root, "box/a")


@pytest.mark.parametrize("mutation", ["gap", "message", "unknown-inference", "wrong-call", "observation"])
async def test_projection_subset_rejects_fabrication(world, mutation):
    seq, journal = world
    await seq.act("box/a", {"op": "bad"})
    await seq.finish()
    document = copy.deepcopy(export(journal.root, "box/a"))
    action = document["steps"][1]
    if mutation == "gap":
        action["step_id"] = 4
    elif mutation == "message":
        action["message"] = "invented"
    elif mutation == "unknown-inference":
        action["llm_call_count"] = 0
    elif mutation == "wrong-call":
        action["tool_calls"][0]["tool_call_id"] = "invented"
    elif mutation == "observation":
        action["observation"] = {"results": [{"content": "invented"}]}
    with pytest.raises(ValueError):
        validate_projection(document)


async def test_official_openenv_client(world):
    python = os.environ.get("OPENSWARM_UPSTREAM_PYTHON")
    if not python:
        pytest.skip("set OPENSWARM_UPSTREAM_PYTHON to the isolated pinned upstream environment")
    seq, journal = world
    edge = Edge(seq, Identity({"127.0.0.1": "box/a"}))
    OpenEnvObserver(edge, session_timeout=.5)
    await edge.start()
    try:
        program = '''
import asyncio, sys
from openenv.core.generic_client import GenericEnvClient
async def main():
    client = GenericEnvClient(base_url=sys.argv[1], mode="simulation", max_message_size_mb=1)
    first = await client.reset()
    assert first.reward is None and not first.done and first.observation["you"] == "box/a"
    assert (await client.step({"op":"observe"})).observation["cursor"] == first.observation["cursor"]
    assert (await client.state())["metadata"]["mode"] == "observer-only"
    try:
        await client.reset(seed=5)
    except RuntimeError:
        pass
    else:
        raise AssertionError("observer allowed global reset")
    await asyncio.sleep(.7)
    assert (await client.reset()).observation["cursor"] == first.observation["cursor"]
    await client.close()
asyncio.run(main())
'''
        process = await asyncio.create_subprocess_exec(python, "-c", program, edge.url + "/openenv",
                                                       stdout=asyncio.subprocess.PIPE,
                                                       stderr=asyncio.subprocess.PIPE)
        stdout, stderr = await asyncio.wait_for(process.communicate(), 30)
        assert process.returncode == 0, (stdout, stderr)
        assert len((journal.root / "arena-inputs.jsonl").read_text().splitlines()) == 1
    finally:
        await edge.stop()


async def test_official_harbor_model(world, tmp_path):
    python = os.environ.get("OPENSWARM_UPSTREAM_PYTHON")
    if not python:
        pytest.skip("set OPENSWARM_UPSTREAM_PYTHON to the isolated pinned upstream environment")
    seq, journal = world
    await seq.act("box/a", {"op": "bad"})
    await seq.finish()
    path = Path(tmp_path) / "projection.json"
    path.write_text(json.dumps(export(journal.root, "box/a")))
    program = '''
import json,sys
from harbor.models.trajectories.trajectory import Trajectory
with open(sys.argv[1]) as f:
    document=json.load(f)
assert Trajectory.model_validate(document).to_json_dict() == document
with open(sys.argv[2]) as f:
    assert Trajectory.model_json_schema() == json.load(f)
'''
    process = await asyncio.create_subprocess_exec(python, "-c", program, str(path),
                                                   str(Path("src/openswarm/compat/schema/atif-v1.8.json").resolve()),
                                                   stdout=asyncio.subprocess.PIPE,
                                                   stderr=asyncio.subprocess.PIPE)
    stdout, stderr = await asyncio.wait_for(process.communicate(), 30)
    assert process.returncode == 0, (stdout, stderr)
