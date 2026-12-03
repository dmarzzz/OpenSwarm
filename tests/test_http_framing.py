"""Real TCP ambiguous-framing and pipelined identity tests, without VM resources."""

import asyncio
from contextlib import suppress
from urllib.parse import urlsplit

import pytest

from openswarm.edge import Edge, Identity
from openswarm.journal import Journal
from openswarm.sequencer import Sequencer


@pytest.fixture
async def boundary(tmp_path):
    config = {"task": "market", "agents": ["box/a", "box/b"], "durationS": 10}
    journal = Journal(tmp_path / "run", config, {"runtime": "HTTP boundary test"})
    sequencer = Sequencer(config, journal, clock=lambda: 0)
    await sequencer.open()
    calls = []
    original = sequencer.act

    async def observed(agent, body):
        calls.append((agent, body))
        return await original(agent, body)

    sequencer.act = observed
    edge = Edge(sequencer, Identity({"127.0.0.1": "box/a"}))
    await edge.start()
    try:
        yield edge, calls
    finally:
        await edge.stop()
        journal.close()


async def exchange(edge, request):
    url = urlsplit(edge.url)
    reader, writer = await asyncio.open_connection(url.hostname, url.port)
    try:
        writer.write(request)
        await writer.drain()
        async with asyncio.timeout(2):
            response = await reader.read(65537)
            # The first read need not contain the whole response. Demand EOF,
            # retaining a hard aggregate cap even on a bad parser regression.
            while response and len(response) <= 65536:
                chunk = await reader.read(65537 - len(response))
                if not chunk:
                    break
                response += chunk
            assert len(response) <= 65536
        return response
    finally:
        writer.close()
        with suppress(ConnectionResetError, BrokenPipeError):
            await writer.wait_closed()


def action(headers=b"", body=b'{}', close=True):
    return (b"POST /act HTTP/1.1\r\nHost: localhost\r\n"
            b"Content-Type: application/json\r\nContent-Length: "
            + str(len(body)).encode() + b"\r\n" + headers
            + (b"Connection: close\r\n" if close else b"") + b"\r\n" + body)


@pytest.mark.parametrize("headers,body", [
    (b"Content-Length: 5\r\nTransfer-Encoding: chunked\r\n", b"0\r\n\r\n"),
    (b"Content-Length: 2\r\nContent-Length: 2\r\n", b"{}"),
    (b"Content-Length: 2\r\nContent-Length: 5\r\n", b"{}"),
    (b"Transfer-Encoding: chunked, identity\r\n", b"0\r\n\r\n"),
    (b"Transfer-Encoding: chunked\r\n", b"xyz\r\n{}\r\n0\r\n\r\n"),
    (b"Content-Length : 2\r\n", b"{}"),
    (b"Transfer-Encoding: chunked\r\n Content-Length: 2\r\n", b"0\r\n\r\n"),
], ids=["cl-te", "duplicate-cl", "conflicting-cl", "nonfinal-chunked",
        "invalid-chunk", "space-before-colon", "folded-transfer-encoding"])
async def test_ambiguous_framing_closes_without_dispatch_or_pipeline_recovery(boundary, headers, body):
    edge, calls = boundary
    malformed = (b"POST /act HTTP/1.1\r\nHost: localhost\r\n"
                 b"Content-Type: application/json\r\n" + headers + b"\r\n" + body)
    response = await exchange(edge, malformed + action())
    assert response.split(b"\r\n", 1)[0].split()[1] == b"400", response[:512]
    assert response.count(b"HTTP/1.") == 1
    assert calls == []
    assert not edge.sequencer.failed


@pytest.mark.parametrize("forgery", [
    b"X-Agent-ID: box/b\r\n", b"X-Forwarded-For: 192.0.2.1\r\n",
    b"Forwarded: for=192.0.2.1\r\n", b"Authorization: Bearer attacker\r\n",
])
async def test_pipelined_requests_recheck_identity_for_every_request(boundary, forgery):
    edge, calls = boundary
    response = await exchange(edge, action(close=False) + action(forgery))
    assert response.startswith(b"HTTP/1.1 200 "), response[:512]
    assert response.count(b"HTTP/1.1 ") == 2
    assert b"HTTP/1.1 403 " in response
    assert calls == [("box/a", {})]
    assert not edge.sequencer.failed


async def test_oversized_header_cannot_dispatch_following_action(boundary):
    edge, calls = boundary
    malformed = b"GET /view HTTP/1.1\r\nHost: localhost\r\nX-Fill: " + b"a" * 4097 + b"\r\n\r\n"
    response = await exchange(edge, malformed + action())
    assert response.split(b"\r\n", 1)[0].split()[1] == b"400", response[:512]
    assert response.count(b"HTTP/1.") == 1
    assert calls == []
