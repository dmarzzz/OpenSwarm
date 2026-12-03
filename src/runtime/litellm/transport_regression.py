"""Pinned dependency regression using local dummy TCP replies; no model calls.

Run in an isolated environment containing the locked LiteLLM dependencies. The
injected connection error occurs after a real dummy POST was accepted, proving
why a transparent redispatch cannot share one accounting attempt. A separate
idle-socket test uses real graceful close/reset and no injected Python error.
"""

import argparse
import asyncio
import hashlib
from importlib import metadata
import inspect
import json
import os
from pathlib import Path
import socket
import struct

os.environ['LITELLM_LOCAL_MODEL_COST_MAP'] = 'True'
os.environ['LITELLM_TELEMETRY'] = 'False'

import httpx
import litellm
from aiohttp import web
from litellm.llms.custom_httpx import http_handler
from litellm.llms.custom_httpx.http_handler import AsyncHTTPHandler
from patch_transport import AFTER_SHA256, BEFORE_SHA256, PATCH_ID

BODY = b'data: dummy\n\n'


async def read_request(reader):
    headers = await asyncio.wait_for(reader.readuntil(b'\r\n\r\n'), 2)
    length = next((int(row.split(b':', 1)[1]) for row in headers.split(b'\r\n')
                   if row.lower().startswith(b'content-length:')), 0)
    if length > 65536:
        raise ValueError('oversized test request')
    await reader.readexactly(length)
    return headers.split(b'\r\n', 1)[0].decode('ascii')


def response_headers():
    return (b'HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: '
            + str(len(BODY)).encode() + b'\r\n\r\n')


class UncertainAfterAcceptance(httpx.AsyncBaseTransport):
    def __init__(self, exception):
        self.exception = exception
        self.real = httpx.AsyncHTTPTransport(retries=0)
        self.attempts = 0

    async def handle_async_request(self, request):
        self.attempts += 1
        response = await self.real.handle_async_request(request)
        await response.aread()
        await response.aclose()
        raise self.exception('synthetic uncertain connection after dummy POST accepted', request=request)

    async def aclose(self):
        await self.real.aclose()


async def uncertain_case(disable, exception, stream, expect):
    accepted = []
    writers = set()
    tasks = set()
    unblock = asyncio.Event()

    async def upstream(reader, writer):
        tasks.add(asyncio.current_task())
        writers.add(writer)
        try:
            accepted.append(await read_request(reader))
            writer.write(response_headers())
            await writer.drain()
            if len(accepted) > 1 and stream:
                await unblock.wait()
            writer.write(BODY)
            await writer.drain()
        except (ConnectionError, asyncio.IncompleteReadError):
            pass
        finally:
            writers.discard(writer)
            writer.close()
            try:
                await writer.wait_closed()
            except ConnectionError:
                pass

    server = await asyncio.start_server(upstream, '127.0.0.1', 0)
    litellm.disable_aiohttp_transport = disable
    litellm.num_retries = 0
    handler = AsyncHTTPHandler(timeout=2)
    await handler.close()
    fault = UncertainAfterAcceptance(exception)
    handler.client = httpx.AsyncClient(transport=fault, timeout=2)
    result = {'aiohttp_disabled': disable, 'stream': stream,
              'initial_exception': exception.__name__, 'configured_num_retries': 0}
    try:
        try:
            response = await handler.post(
                'http://127.0.0.1:%d/dummy' % server.sockets[0].getsockname()[1],
                json={'dummy': True}, stream=stream)
        except exception as exc:
            result['request_error'] = type(exc).__name__
        else:
            result['status'] = response.status_code
            try:
                result['body_sha256'] = hashlib.sha256(await response.aread()).hexdigest()
            except httpx.ReadError as exc:
                result['body_error'] = {'type': type(exc).__name__, 'text': str(exc)}
            finally:
                await response.aclose()
        result['accepted_posts'] = len(accepted)
        result['first_transport_dispatches'] = fault.attempts
        if expect == 'original':
            assert len(accepted) == 2 and result['status'] == 200
            assert ('body_error' in result) == stream
            if stream and not disable:
                assert result['body_error']['text'] == 'Connection closed.'
        else:
            assert len(accepted) == 1 and result['request_error'] == exception.__name__
            assert 'status' not in result
    finally:
        unblock.set()
        await handler.client.aclose()
        server.close()
        await server.wait_closed()
        for writer in tuple(writers):
            writer.close()
        if tasks:
            await asyncio.wait_for(asyncio.gather(*tasks), 3)
    return result


async def idle_case(disable, reset, at_reuse):
    accepted = 0
    connections = 0
    writers = set()
    tasks = set()
    closed = asyncio.Event()
    reuse = asyncio.Event()

    async def upstream(reader, writer):
        nonlocal accepted, connections
        tasks.add(asyncio.current_task())
        writers.add(writer)
        connections += 1
        connection = connections
        try:
            while True:
                await read_request(reader)
                accepted += 1
                if connection == 1 and at_reuse and accepted == 2:
                    break
                writer.write(response_headers() + BODY)
                await writer.drain()
                if connection == 1 and not at_reuse:
                    await reuse.wait()
                    break
        except (ConnectionError, asyncio.IncompleteReadError):
            pass
        finally:
            if reset:
                writer.get_extra_info('socket').setsockopt(
                    socket.SOL_SOCKET, socket.SO_LINGER, struct.pack('ii', 1, 0))
                writer.transport.abort()
            else:
                writer.close()
            writers.discard(writer)
            closed.set()
            try:
                await writer.wait_closed()
            except ConnectionError:
                pass

    server = await asyncio.start_server(upstream, '127.0.0.1', 0)
    litellm.disable_aiohttp_transport = disable
    handler = AsyncHTTPHandler(timeout=2)
    url = 'http://127.0.0.1:%d/dummy' % server.sockets[0].getsockname()[1]
    result = {'aiohttp_disabled': disable, 'reset': reset,
              'close_at_reuse': at_reuse}
    try:
        first = await handler.post(url, json={'dummy': True}, stream=True)
        assert await first.aread() == BODY
        await first.aclose()
        reuse.set()
        if not at_reuse:
            await asyncio.wait_for(closed.wait(), 2)
            await asyncio.sleep(.03)  # Let the client observe the real idle EOF/RST.
        try:
            second = await handler.post(url, json={'dummy': True}, stream=True)
            try:
                assert await second.aread() == BODY
                result['outcome'] = 'complete'
            finally:
                await second.aclose()
        except httpx.HTTPError as exc:
            result['outcome'] = type(exc).__name__
        result.update(accepted_posts=accepted, tcp_connections=connections)
        if not at_reuse:
            assert result['outcome'] == 'complete' and accepted == 2 and connections == 2
    finally:
        await handler.close()
        server.close()
        await server.wait_closed()
        for writer in tuple(writers):
            writer.close()
        if tasks:
            await asyncio.wait_for(asyncio.gather(*tasks), 3)
    return result


async def fresh_case(disable):
    connections = set()
    accepted = 0

    async def upstream(request):
        nonlocal accepted
        await request.read()
        assert request.headers.get('Connection') == 'close'
        accepted += 1
        connections.add(request.transport)
        response = web.StreamResponse(headers={'Content-Type': 'text/event-stream'})
        await response.prepare(request)
        await response.write(BODY[:5])
        await asyncio.sleep(.001)
        await response.write(BODY[5:])
        await response.write_eof()
        return response

    app = web.Application(client_max_size=65536)
    app.router.add_post('/dummy', upstream)
    runner = web.AppRunner(app, access_log=None, keepalive_timeout=.02)
    await runner.setup()
    site = web.TCPSite(runner, '127.0.0.1', 0)
    await site.start()
    litellm.disable_aiohttp_transport = disable
    handler = AsyncHTTPHandler(timeout=2)
    try:
        url = 'http://127.0.0.1:%d/dummy' % site._server.sockets[0].getsockname()[1]
        for _ in range(16):
            response = await handler.post(url, json={'dummy': True}, stream=True,
                                          headers={'Connection': 'close'})
            assert await response.aread() == BODY
            await response.aclose()
        assert accepted == len(connections) == 16
        return {'aiohttp_disabled': disable, 'trusted_header': 'Connection: close',
                'accepted_posts': accepted, 'tcp_connections': len(connections),
                'complete_streams': 16, 'upstream': 'local aiohttp fixture'}
    finally:
        await handler.close()
        await runner.cleanup()


async def prove(expect):
    source = Path(inspect.getfile(http_handler)).read_bytes()
    digest = hashlib.sha256(source).hexdigest()
    assert digest == (BEFORE_SHA256 if expect == 'original' else AFTER_SHA256)
    assert metadata.version('litellm') == '1.105.0'
    result = {'scope': 'local dependency TCP regression; no model calls', 'expect': expect,
              'patch_id': PATCH_ID, 'handler_sha256': digest,
              'versions': {name: metadata.version(name)
                           for name in ('litellm', 'aiohttp', 'httpx', 'openai')},
              'uncertain_cases': [], 'idle_cases': [], 'fresh_cases': []}
    for disable in (False, True):
        for exception in (httpx.ConnectError, httpx.RemoteProtocolError):
            for stream in (True, False):
                result['uncertain_cases'].append(
                    await uncertain_case(disable, exception, stream, expect))
        for reset in (False, True):
            for at_reuse in (False, True):
                case = await idle_case(disable, reset, at_reuse)
                if expect == 'patched' and at_reuse:
                    # The second accepted POST is deliberately given no reply.
                    # It must propagate failure without a third dispatch.
                    assert case['accepted_posts'] == 2 and case['tcp_connections'] == 1
                    assert case['outcome'] in ('ConnectError', 'ReadError', 'RemoteProtocolError')
                result['idle_cases'].append(case)
        result['fresh_cases'].append(await fresh_case(disable))
    result['ok'] = True
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--expect', choices=('original', 'patched'), required=True)
    args = parser.parse_args()
    print(json.dumps(asyncio.run(prove(args.expect)), indent=2))


if __name__ == '__main__':
    main()
