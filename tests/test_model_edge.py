import asyncio
from contextlib import asynccontextmanager
import json
from types import SimpleNamespace

import aiohttp
import pytest

from openswarm.agents import GUEST_PLACEHOLDER
from openswarm.edge import Edge, Identity
from openswarm.model_edge import ModelGateway
from openswarm.models.accounting import AccountingUnavailable, AdmissionExceeded
from openswarm.models.service import ModelResponse, ModelTransportError


class Service:
    request_timeout, accounting_timeout = 1, 1
    policy = SimpleNamespace(max_input_bytes=32768)
    def __init__(self, error=None, stream=False):
        self.calls, self.outputs = [], []
        self.error, self.stream = error, stream

    async def responses(self, agent, body):
        self.calls.append((agent, body))
        if self.error:
            raise self.error
        response = ModelResponse("edge-test")
        response.status = 200
        response.content_type = "text/event-stream" if self.stream else "application/json"
        self.outputs.append(response)
        await response.send(b'data: {"type":"response.created"}\n\n' if self.stream else b'{"ok":true}')
        if not self.stream:
            response.done.set()
        return response


@asynccontextmanager
async def gateway(**kwargs):
    service = Service(**kwargs)
    edge = Edge(None, Identity({"127.0.0.1": "box/a"}))
    ModelGateway(service).mount(edge)
    await edge.start()
    try:
        yield edge, service
    finally:
        await edge.stop()


async def test_large_model_body_uses_socket_identity_and_only_placeholder_auth():
    async with gateway() as (edge, service):
        body = {"input": "x" * 9000}
        async with aiohttp.ClientSession() as client:
            for headers in ({}, {"Authorization": "Bearer " + GUEST_PLACEHOLDER}):
                async with client.post(edge.url + "/v1/responses", json=body, headers=headers) as response:
                    assert response.status == 200 and await response.json() == {"ok": True}
            for path in ("/v1/responses", "/view"):
                headers = {"Authorization": "Bearer guest-supplied-secret"}
                async with client.post(edge.url + path, json=body, headers=headers) as response:
                    assert response.status == 403
            async with client.get(edge.url + "/view", headers={"Authorization": "Bearer " + GUEST_PLACEHOLDER}) as response:
                assert response.status == 403
        assert service.calls == [("box/a", body), ("box/a", body)]
        assert all(output.gone.is_set() for output in service.outputs)


@pytest.mark.parametrize("headers,body,status", [
    ({"x-agent-id": "box/b"}, {}, 403),
    ({"Forwarded": "for=other"}, {}, 403),
    ({"Content-Encoding": "gzip"}, {}, 400),
    ({}, {"input": "x" * 33000}, 413),
])
async def test_model_route_rejects_identity_claims_and_oversized_bodies(headers, body, status):
    async with gateway() as (edge, service):
        async with aiohttp.ClientSession() as client:
            async with client.post(edge.url + "/v1/responses", json=body, headers=headers) as response:
                assert response.status == status
        assert not service.calls


async def test_chunked_model_limit_before_dispatch():
    async with gateway() as (edge, service):
        async def body():
            for _ in range(5):
                yield b"x" * 8192
        async with aiohttp.ClientSession() as client:
            async with client.post(edge.url + "/v1/responses", data=body(), headers={"Content-Type": "application/json"}) as response:
                assert response.status == 413
        assert not service.calls


@pytest.mark.parametrize("error,status", [(AdmissionExceeded("held"), 429),
    (AccountingUnavailable("held"), 503), (ModelTransportError("bad"), 503), (ValueError("bad"), 400)])
async def test_preheader_failures_are_explicit(error, status):
    async with gateway(error=error) as (edge, service):
        async with aiohttp.ClientSession() as client:
            async with client.post(edge.url + "/v1/responses", json={}) as response:
                assert response.status == status


async def test_client_disconnect_marks_consumer_gone():
    async with gateway(stream=True) as (edge, service):
        async with aiohttp.ClientSession() as client:
            async with client.post(edge.url + "/v1/responses", json={}) as response:
                assert response.status == 200
                assert await response.content.readline() == b'data: {"type":"response.created"}\n'
            async with asyncio.timeout(1):
                while not service.outputs[0].gone.is_set():
                    await asyncio.sleep(.01)
        assert not service.outputs[0].done.is_set()  # Owned accounting work remains independent.


async def test_duplicate_authorization_is_refused():
    async with gateway() as (edge, service):
        port = int(edge.url.rsplit(":", 1)[1])
        reader, writer = await asyncio.open_connection("127.0.0.1", port)
        try:
            body = json.dumps({}).encode()
            writer.write((f"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n"
                          f"Content-Length: {len(body)}\r\nAuthorization: Bearer {GUEST_PLACEHOLDER}\r\n"
                          f"Authorization: Bearer {GUEST_PLACEHOLDER}\r\nConnection: close\r\n\r\n").encode() + body)
            await writer.drain()
            assert b"403" in await asyncio.wait_for(reader.readline(), 1)
        finally:
            writer.close()
            await writer.wait_closed()
        assert not service.calls
