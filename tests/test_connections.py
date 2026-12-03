"""Real TCP admission, slow-header, cancellation and connection-release proofs."""

import asyncio
import gzip
from contextlib import suppress
from urllib.parse import urlsplit

import pytest
from aiohttp import web

from openswarm.demo import run_demo
from openswarm.edge import Edge, Identity
from openswarm.journal import Journal
from openswarm.sequencer import Sequencer


async def eventually(predicate):
    async with asyncio.timeout(2):
        while not predicate():
            await asyncio.sleep(.005)


async def closed(reader):
    with suppress(ConnectionResetError):
        async with asyncio.timeout(2):
            assert await reader.read(1) == b""


@pytest.fixture
async def edge_factory(tmp_path):
    config = {"task": "market", "agents": ["box/a", "box/b"], "durationS": 10}
    journal = Journal(tmp_path / "run", config, {"runtime": "test"})
    seq = Sequencer(config, journal, clock=lambda: 0)
    await seq.open()
    edges = []

    async def start(identity=None, inspect_payload=None, **kwargs):
        edge = Edge(seq, identity or Identity({"127.0.0.1": "box/a"}), **kwargs)
        if inspect_payload is not None:
            edge.app.middlewares.insert(0, inspect_payload)
        await edge.start()
        edges.append(edge)
        return edge

    yield start
    for edge in edges:
        await edge.stop()
    journal.close()


@pytest.fixture
async def connect():
    writers = []

    async def open_socket(edge, data=b""):
        url = urlsplit(edge.url)
        reader, writer = await asyncio.open_connection(url.hostname, url.port)
        writers.append(writer)
        if data:
            writer.write(data)
            await writer.drain()
        return reader, writer

    yield open_socket
    for writer in writers:
        writer.close()
        with suppress(ConnectionResetError, BrokenPipeError):
            await writer.wait_closed()


PARTIAL = b"GET /view HTTP/1.1\r\nHost: localhost\r\nX-Stall: "
BODY = (b"POST /act HTTP/1.1\r\nHost: localhost\r\n"
        b"Content-Type: application/json\r\nContent-Length: 100\r\n\r\n{")


async def test_guest_socket_cap_precedes_headers_and_releases_capacity(edge_factory, connect):
    edge = await edge_factory()
    sockets = [await connect(edge, PARTIAL) for _ in range(12)]
    await eventually(lambda: len(edge.connection_server.admitted) == 8)
    for reader, _ in sockets[8:]:
        await closed(reader)
    assert len(edge.connection_server.connections) == 8
    assert edge.connection_server.peers == {"127.0.0.1": 8}
    assert edge.connection_server.http.requests_count == 0
    assert not edge.active
    sockets[0][1].close()
    await eventually(lambda: len(edge.connection_server.admitted) == 7)
    await connect(edge, PARTIAL)
    await eventually(lambda: len(edge.connection_server.admitted) == 8)


@pytest.mark.parametrize("rehearsal,limit", [(False, 3), (True, 10)])
async def test_aggregate_limit_applies_before_headers_in_both_modes(
    edge_factory, connect, rehearsal, limit,
):
    identity = (Identity({}, rehearsal_agents=[f"local/agent-{i}" for i in range(50)])
                if rehearsal else Identity({"127.0.0.1": "box/a"}))
    edge = await edge_factory(identity, connection_limit=limit)
    sockets = [await connect(edge, PARTIAL) for _ in range(limit + 1)]
    await closed(sockets[-1][0])
    assert len(edge.connection_server.admitted) == limit
    assert edge.connection_server.peers == {"127.0.0.1": limit}
    assert not edge.active


async def test_unknown_peer_is_closed_before_http_handler_allocation(edge_factory, connect):
    edge = await edge_factory(Identity({"192.0.2.1": "box/a"}))
    reader, _ = await connect(edge)
    await closed(reader)
    assert not edge.connection_server.admitted
    assert not edge.connection_server.handlers
    assert not edge.connection_server.connections
    assert edge.connection_server.http.requests_count == 0


@pytest.mark.parametrize("drip", [False, True])
async def test_initial_header_deadline_cannot_be_extended_by_bytes(edge_factory, connect, drip):
    edge = await edge_factory(header_timeout=.2)
    reader, writer = await connect(edge, PARTIAL if drip else b"")

    async def send_bytes():
        while True:
            writer.write(b"x")
            await writer.drain()
            await asyncio.sleep(.025)

    sender = asyncio.create_task(send_bytes()) if drip else None
    try:
        await closed(reader)
        await eventually(lambda: not edge.connection_server.admitted)
        assert not edge.connection_server.handlers
        assert not edge.connection_server.peers
        assert not edge.active
        assert edge.connection_server.http.requests_count == 0
    finally:
        if sender:
            sender.cancel()
            with suppress(asyncio.CancelledError, ConnectionResetError, BrokenPipeError):
                await sender


async def test_complete_headers_end_initial_deadline_and_body_disconnect_cancels(
    edge_factory, connect,
):
    edge = await edge_factory(header_timeout=.1)
    _, writer = await connect(edge, BODY)
    await eventually(lambda: edge.active["box/a"] == 1)
    await asyncio.sleep(.2)
    assert len(edge.connection_server.admitted) == 1
    assert edge.active["box/a"] == 1
    # The 30-second body deadline remains in the middleware, but disconnect must
    # release this handler immediately instead of holding an agent request slot.
    writer.transport.abort()
    await eventually(lambda: not edge.connection_server.admitted and edge.active["box/a"] == 0)
    assert not edge.sequencer.failed


async def test_disconnect_cancels_wait_and_frees_agent_waiter(edge_factory, connect):
    edge = await edge_factory()
    cursor = edge.sequencer.engine.cursor
    request = (f"GET /wait?since={cursor}&on=closed&timeout=25 HTTP/1.1\r\n"
               "Host: localhost\r\n\r\n").encode()
    _, writer = await connect(edge, request)
    await eventually(lambda: edge.sequencer.waiters.get("box/a") == 1)
    assert edge.active["box/a"] == 1
    writer.transport.abort()
    await eventually(lambda: edge.sequencer.waiters["box/a"] == 0 and edge.active["box/a"] == 0)
    await eventually(lambda: not edge.connection_server.admitted)


async def test_stop_closes_partial_headers_and_incomplete_bodies(edge_factory, connect):
    edge = await edge_factory()
    readers = [(await connect(edge, data))[0] for data in (PARTIAL, BODY)]
    await eventually(lambda: edge.active["box/a"] == 1)
    async with asyncio.timeout(2):
        await edge.stop()
    for reader in readers:
        await closed(reader)
    await eventually(lambda: not edge.connection_server.admitted)
    assert not edge.connection_server.handlers
    assert edge.active["box/a"] == 0


async def test_fifty_agent_rehearsal_still_replays_exactly(tmp_path):
    result = await run_demo(tmp_path / "fifty", agents=50, seconds=1)
    assert result["ok"], result
    assert result["replay"]["eventMismatches"] == 0
    assert not result["replay"]["finalMismatch"]
    assert result["metrics"]["accepted"] >= 50
    assert result["metrics"]["modelCalls"] == 0


async def test_compressed_input_stays_raw_before_guard_rejection(edge_factory, connect):
    sampled = []

    @web.middleware
    async def inspect_payload(request, handler):
        if request.headers.get("Content-Encoding") == "gzip":
            # Sample what the parser delivered before the production guard.
            # This fails even if a header-only rejection masks decompression.
            sampled.append(await request.content.read(8192))
        return await handler(request)

    edge = await edge_factory(inspect_payload=inspect_payload)
    compressed = gzip.compress(b'{"input":"' + b"x" * (512 << 10) + b'"}')
    assert len(compressed) < 8192
    request = (f"POST /act HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n"
               f"Content-Encoding: gzip\r\nContent-Length: {len(compressed)}\r\n"
               "Connection: close\r\n\r\n").encode() + compressed
    reader, _ = await connect(edge, request)
    assert b" 400 " in await asyncio.wait_for(reader.readline(), 2)
    assert sampled == [compressed]
    await eventually(lambda: not edge.connection_server.admitted)
    reader, _ = await connect(edge, b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
    assert b" 200 " in await asyncio.wait_for(reader.readline(), 2)
    assert not edge.sequencer.failed
