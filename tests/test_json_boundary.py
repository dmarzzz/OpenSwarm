"""Malformed JSON must be refused before it can poison a shared world."""

from __future__ import annotations

import asyncio

from aiohttp import ClientSession
import pytest

from openswarm.edge import Edge, Identity
from openswarm.journal import EvidenceLimit, Journal
from openswarm.replay import check
from openswarm.sequencer import RunClosed, Sequencer


@pytest.fixture
def sequencer(tmp_path):
    config = {"task": "market", "agents": ["box/a", "box/b"], "durationS": 1}
    journal = Journal(tmp_path / "run", config, {"runtime": "test"})
    value = Sequencer(config, journal, clock=lambda: 0)
    yield value
    journal.close()


async def test_tcp_rejects_nonfinite_and_deep_json_without_losing_world(sequencer):
    await sequencer.open()
    identity = Identity({}, rehearsal_agents=["box/a"])
    edge = Edge(sequencer, identity)
    await edge.start()
    headers = {
        "Authorization": "Bearer " + next(iter(identity.tokens)),
        "Content-Type": "application/json",
    }
    bad = [
        '{"a":"order","price":1e999}',
        '{"a":"cancel","ignored":{"number":-1e999}}',
        '{"a":"cancel","ignored":[NaN]}',
        '{"a":"cancel","ignored":' + "[" * 70 + "0" + "]" * 70 + "}",
        '{"a":"cancel","ignored":' + "[" * 2000 + "0" + "]" * 2000 + "}",
    ]
    before = (sequencer.journal.root / "arena-inputs.jsonl").read_bytes()
    try:
        async with ClientSession(headers=headers) as client:
            for body in bad:
                async with client.post(edge.url + "/act", data=body) as response:
                    assert response.status == 400, await response.text()
                async with client.get(edge.url + "/view") as response:
                    assert response.status == 200
                    assert (await response.json())["state"] == "open"
                assert not sequencer.failed
                assert (sequencer.journal.root / "arena-inputs.jsonl").read_bytes() == before
            async with client.post(edge.url + "/act", json={"a": "cancel"}) as response:
                assert response.status == 200
    finally:
        await edge.stop()
    await sequencer.finish()
    assert check(sequencer.journal.root)["ok"]


async def test_python_api_rejects_invalid_data_before_journal_boundary(sequencer):
    await sequencer.open()
    cyclic = []
    cyclic.append(cyclic)
    repeated = [0]
    for _ in range(20):
        repeated = [repeated, repeated]
    invalid = [
        {"a": "order", "price": float("inf")},
        {"a": "cancel", "nested": {"number": float("nan")}},
        {"a": "cancel", "not_json": {1, 2}},
        {"a": "cancel", "cycle": cyclic},
        {"a": "cancel", "repeated": repeated},
        {"a": "cancel", "large": "x" * 8193},
        {"a": "cancel", 42: "non-string key"},
    ]
    before = (sequencer.journal.root / "arena-inputs.jsonl").read_bytes()
    for body in invalid:
        with pytest.raises(ValueError):
            await sequencer.act("box/a", body)
        assert not sequencer.failed
        assert (sequencer.journal.root / "arena-inputs.jsonl").read_bytes() == before
    await sequencer.act("box/a", {"a": "cancel"})
    await sequencer.finish()
    assert check(sequencer.journal.root)["ok"]


async def test_python_action_is_snapshotted_before_waiting_for_sequencer(sequencer):
    await sequencer.open()
    await sequencer.lock.acquire()
    body = {"a": "cancel", "ignored": {"number": 1}}
    action = asyncio.create_task(sequencer.act("box/a", body))
    try:
        await asyncio.sleep(0)
        body["ignored"]["number"] = float("inf")
    finally:
        sequencer.lock.release()
    await action
    assert not sequencer.failed
    await sequencer.finish()
    assert check(sequencer.journal.root)["ok"]


async def test_recording_failure_still_poisoned_after_valid_input(sequencer):
    await sequencer.open()
    sequencer.journal.cap = sequencer.journal.used
    with pytest.raises(EvidenceLimit):
        await sequencer.act("box/a", {"a": "cancel"})
    assert sequencer.failed
    with pytest.raises(RunClosed):
        await sequencer.finish()


@pytest.mark.parametrize("agents", [10**18, -1, True, [], ["box/a"] * 1001])
def test_launch_cardinality_is_checked_before_expansion(agents, monkeypatch):
    from openswarm import sequencer as module

    def unsafe_expand(_config):
        pytest.fail("out-of-bounds agent count reached allocating expansion")

    # Prevent a regression from actually attempting an enormous allocation.
    monkeypatch.setattr(module, "expand", unsafe_expand)
    with pytest.raises(ValueError, match="between 1 and 1000"):
        module.validate_config({"task": "market", "agents": agents})
