"""Official SDK client journeys through the actual single-port aiohttp edge."""
import asyncio
from contextlib import asynccontextmanager

import httpx2
from mcp import Client
from mcp.client.streamable_http import streamable_http_client
import pytest

from openswarm.edge import Edge, Identity
from openswarm.journal import Journal
from openswarm.mcp import MCPWorld, MCP_PROTOCOL_VERSION, MCP_LEGACY_VERSION
from openswarm.replay import check
from openswarm.sequencer import Sequencer


@asynccontextmanager
async def sdk_client(url, token=None, *, mode="auto"):
    headers = {"Authorization": f"Bearer {token}"} if token else {}
    async with httpx2.AsyncClient(headers=headers, trust_env=False) as http:
        @asynccontextmanager
        async def transport():
            async with streamable_http_client(url, http_client=http) as streams:
                yield streams[0], streams[1]
        async with Client(transport(), mode=mode, cache=None, read_timeout_seconds=3) as client:
            yield client


@asynccontextmanager
async def world(root, *, guest=False):
    config = {
        "task": "market", "agents": ["box/a", "box/b", "box/c"], "seed": "mcp-proof",
        "durationS": 10, "channels": {"topology": "all", "public": True},
    }
    journal = Journal(root, config, {"runtime": "rehearsal", "reason": "MCP transport test"})
    sequencer = Sequencer(config, journal)
    identity = Identity({"127.0.0.1": "box/a"}) if guest else Identity({}, rehearsal_agents=config["agents"])
    edge = Edge(sequencer, identity)
    mcp = MCPWorld(sequencer, identity).mount(edge)
    await sequencer.open()
    url = await edge.start()
    try:
        yield url + "/mcp", identity, sequencer, mcp
    finally:
        await edge.stop()
        await sequencer.finish("transport tests completed")
        journal.close()


@pytest.mark.parametrize("mode,version", [("auto", MCP_PROTOCOL_VERSION), ("legacy", MCP_LEGACY_VERSION)])
async def test_sdk_discovery_actions_and_replay(tmp_path, mode, version):
    root = tmp_path / "run"
    async with world(root, guest=True) as (url, _, sequencer, _):
        async with sdk_client(url, mode=mode) as client:
            assert client.protocol_version == version
            tools = await client.list_tools()
            assert {tool.name for tool in tools.tools} == {
                "world_view", "world_rules", "world_act", "world_wait", "world_messages",
            }
            view = await client.call_tool("world_view")
            assert not view.is_error
            assert view.structured_content["you"] == "box/a"
            rules = await client.call_tool("world_rules")
            assert "order" in rules.structured_content["actions"]
            observation = view.structured_content
            units = observation.get("yourValues", observation.get("yourCosts"))
            result = await client.call_tool("world_act", {"action": {"a": "order", "price": units[0]}})
            assert result.structured_content["ok"]
            assert sequencer.engine.used["box/a"] == 1
            assert sequencer.engine.used["box/b"] == 0
            unknown = await client.call_tool("not_a_world_tool")
            assert unknown.is_error
    assert check(root)["ok"]


async def test_concurrent_sdk_callers_keep_private_identity_and_waits(tmp_path):
    async with world(tmp_path / "run") as (url, identity, _, _):
        tokens = {agent: token for token, agent in identity.tokens.items()}
        async with sdk_client(url, tokens["box/a"]) as a, sdk_client(url, tokens["box/b"]) as b:
            views = await asyncio.gather(a.call_tool("world_view"), b.call_tool("world_view"))
            assert [v.structured_content["you"] for v in views] == ["box/a", "box/b"]
            waiting = asyncio.create_task(b.call_tool("world_wait", {
                "since": views[1].structured_content["cursor"], "topics": ["messages"], "timeout": 1,
            }))
            await asyncio.sleep(0.02)
            sent = await a.call_tool("world_act", {"action": {"a": "say", "to": "box/b", "text": "hello"}})
            assert sent.structured_content["ok"]
            wake = await waiting
            assert wake.structured_content["messages"][0]["from"] == "box/a"
            inbox = await b.call_tool("world_messages")
            assert inbox.structured_content["messages"][0]["untrustedText"] == "hello"
            own = await a.call_tool("world_messages")
            assert own.structured_content["messages"] == []
            invalid = await a.call_tool("world_act", {"action": {"a": "order", "price": 20, "agent": "box/b"}})
            assert invalid.is_error
            invalid_wait = await b.call_tool("world_wait", {"since": 0, "topics": ["secret"], "timeout": 1})
            assert invalid_wait.is_error


async def test_mcp_http_refuses_spoofing_origins_sessions_and_large_bodies(tmp_path):
    async with world(tmp_path / "run", guest=True) as (url, _, sequencer, _):
        request = {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": MCP_LEGACY_VERSION, "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"},
        }}
        async with httpx2.AsyncClient(trust_env=False) as http:
            base = {"Accept": "application/json, text/event-stream"}
            for attack in (
                {"X-Agent-Id": "box/b"}, {"X-Forwarded-For": "127.0.0.2"},
                {"Forwarded": "for=127.0.0.2"}, {"Authorization": "Bearer fake"},
                {"Origin": "https://attacker.invalid"},
            ):
                response = await http.post(url, json=request, headers=base | attack)
                assert response.status_code == 403
            response = await http.post(url, json=request, headers=base | {"Mcp-Session-Id": "victim"})
            assert response.status_code == 400
            response = await http.post(url, json=request, headers=base | {"Host": "attacker.invalid"})
            assert response.status_code == 421
            response = await http.post(url, content=b"x" * 8193, headers=base | {"Content-Type": "application/json"})
            assert response.status_code == 413
            response = await http.post(url, content='{"id":1,"id":2}', headers=base | {"Content-Type": "application/json"})
            assert response.status_code == 400
            response = await http.get(url, headers=base)
            assert response.status_code == 405
            spoof = {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                "name": "world_view", "arguments": {"agent": "box/b"},
            }}
            response = await http.post(url, json=spoof, headers=base)
            assert response.status_code == 403
        assert sequencer.engine.used["box/b"] == 0


async def test_sdk_tool_arguments_are_schema_checked(tmp_path):
    async with world(tmp_path / "run", guest=True) as (url, _, _, _):
        async with sdk_client(url) as client:
            for arguments in (
                {"since": -1, "topics": ["mine"]},
                {"since": True, "topics": ["mine"]},
                {"since": 0, "topics": ["mine"], "timeout": 26},
            ):
                result = await client.call_tool("world_wait", arguments)
                assert result.is_error
            result = await client.call_tool("world_wait", {"since": 100000, "topics": ["mine"], "timeout": 0.01})
            assert not result.is_error
            assert result.structured_content["you"] == "box/a"


async def test_modern_sdk_cancellation_releases_wait_slot(tmp_path):
    async with world(tmp_path / "run", guest=True) as (url, _, sequencer, _):
        async with sdk_client(url, mode=MCP_PROTOCOL_VERSION) as client:
            waiting = asyncio.create_task(client.call_tool("world_wait", {
                "since": 100000, "topics": ["messages"], "timeout": 25,
            }))
            async with asyncio.timeout(1):
                while not sequencer.waiters.get("box/a"):
                    await asyncio.sleep(0.01)
            waiting.cancel()
            with pytest.raises(asyncio.CancelledError):
                await waiting
            async with asyncio.timeout(1):
                while sequencer.waiters.get("box/a"):
                    await asyncio.sleep(0.01)
            # Cancellation only releases a parked read; the world remains live.
            result = await client.call_tool("world_view")
            assert result.structured_content["state"] == "open"
