"""Infrastructure identity and bounded HTTP access to a shared world.

The rehearsal authentication path is separate and loopback-only. Real guest
identity comes exclusively from the socket peer address supplied by the host.
"""

from __future__ import annotations

import asyncio
import ipaddress
import json
import math
import secrets
import time
from collections import defaultdict

from aiohttp import web

from .sequencer import RunClosed, Sequencer
from .replay import _decode

AGENT = web.RequestKey("agent", str)


class _AdmissionProtocol(asyncio.Protocol):
    """Admit the TCP peer before constructing aiohttp's HTTP parser or task."""

    def __init__(self, server):
        self.server = server
        self.transport = None
        self.http = None
        self.deadline = None

    def connection_made(self, transport):
        self.transport = transport
        address = transport.get_extra_info("peername")
        peer = address[0] if isinstance(address, tuple) and address else ""
        if not self.server.admit(self, peer):
            transport.abort()
            return
        self.deadline = asyncio.get_running_loop().call_later(
            self.server.header_timeout, self.abort,
        )
        try:
            self.http = self.server.http()
            self.server.handlers[self.http] = self
            self.http.connection_made(transport)
        except BaseException:
            self.abort()
            raise

    def headers_received(self):
        # aiohttp invokes request_factory once its parser has completed headers.
        # Dripping bytes cannot renew this fixed deadline.
        if self.deadline is not None:
            self.deadline.cancel()
            self.deadline = None

    def abort(self):
        if self.transport is not None:
            self.transport.abort()

    def data_received(self, data):
        if self.http is not None:
            self.http.data_received(data)

    def eof_received(self):
        return self.http.eof_received() if self.http is not None else False

    def pause_writing(self):
        if self.http is not None:
            self.http.pause_writing()

    def resume_writing(self):
        if self.http is not None:
            self.http.resume_writing()

    def connection_lost(self, exc):
        self.headers_received()
        self.server.release(self)
        if self.http is not None:
            self.http.connection_lost(exc)
        self.transport = None
        self.http = None


class _ConnectionServer:
    """Bounded protocol factory around aiohttp's Server, with no HTTP parsing.

    The only AppRunner integration hook is _make_server below. Everything else
    delegates its Server lifecycle, request_factory, and asyncio.Protocol API.
    This adapter is covered by real TCP tests against pinned aiohttp 3.14.5;
    dependency upgrades must retain those tests. TLS/HTTP upgrades are not used.
    """

    def __init__(self, http, identity, connection_limit, header_timeout):
        self.http = http
        self.identity = identity
        self.connection_limit = connection_limit
        self.header_timeout = header_timeout
        self.accepting = True
        self.admitted = {}
        self.peers = defaultdict(int)
        self.handlers = {}
        request_factory = http.request_factory

        def headers_complete(message, payload, protocol, writer, task):
            self.handlers[protocol].headers_received()
            return request_factory(message, payload, protocol, writer, task)

        http.request_factory = headers_complete

    def __call__(self):
        return _AdmissionProtocol(self)

    @property
    def connections(self):
        return self.http.connections

    def admit(self, connection, peer):
        if not self.accepting or len(self.admitted) >= self.connection_limit:
            return False
        if self.identity.tokens:
            try:
                if not ipaddress.ip_address(peer).is_loopback:
                    return False
            except ValueError:
                return False
            # Rehearsal tokens share loopback: a token is not known until headers
            # arrive. Only the separate aggregate limit applies at this stage.
        elif peer not in self.identity.peers or self.peers.get(peer, 0) >= 8:
            return False
        self.admitted[connection] = peer
        self.peers[peer] += 1
        return True

    def release(self, connection):
        peer = self.admitted.pop(connection, None)
        if peer is not None:
            self.peers[peer] -= 1
            if not self.peers[peer]:
                del self.peers[peer]
        self.handlers.pop(connection.http, None)

    def pre_shutdown(self):
        self.accepting = False
        # Edge shutdown cancels abandoned waits and incomplete bodies, too.
        for connection in tuple(self.admitted):
            connection.abort()
        self.http.pre_shutdown()

    async def shutdown(self, timeout=None):
        await self.http.shutdown(timeout)


class _BoundedRunner(web.AppRunner):
    def __init__(self, edge, **kwargs):
        super().__init__(edge.app, **kwargs)
        self.edge = edge

    async def _make_server(self):
        http = await super()._make_server()
        self.edge.connection_server = _ConnectionServer(
            http, self.edge.identity, self.edge.connection_limit, self.edge.header_timeout,
        )
        return self.edge.connection_server


class Identity:
    def __init__(self, peers: dict[str, str], *, rehearsal_agents=()):
        self.peers = dict(peers)
        self.tokens = {secrets.token_urlsafe(32): agent for agent in rehearsal_agents}
        if peers and self.tokens:
            raise ValueError("rehearsal and guest identity cannot share an edge")

    def identify(self, remote: str, headers, *, model_request: bool = False) -> str:
        if any(name.lower() in {"x-agent-id", "x-forwarded-for", "x-real-ip", "forwarded"}
               for name in headers):
            raise PermissionError("guest identity headers are forbidden")
        if self.tokens:
            if not ipaddress.ip_address(remote).is_loopback:
                raise PermissionError("rehearsal is loopback-only")
            token = headers.get("Authorization", "").removeprefix("Bearer ")
            if token not in self.tokens:
                raise PermissionError("unknown rehearsal caller")
            return self.tokens[token]
        if remote not in self.peers:
            raise PermissionError("unknown guest address")
        if "Authorization" in headers:
            from .agents import GUEST_PLACEHOLDER
            if not model_request or headers["Authorization"] != "Bearer " + GUEST_PLACEHOLDER:
                raise PermissionError("guest credentials are forbidden")
        return self.peers[remote]


class Edge:
    def __init__(self, sequencer: Sequencer, identity: Identity, *,
                 connection_limit: int | None = None, header_timeout: float = 5):
        self.sequencer = sequencer
        self.identity = identity
        maximum = 512 if identity.tokens else 1024
        self.connection_limit = maximum if connection_limit is None else connection_limit
        if type(self.connection_limit) is not int or not 1 <= self.connection_limit <= maximum:
            raise ValueError(f"connection limit must be between 1 and {maximum}")
        if not math.isfinite(header_timeout) or not 0 < header_timeout <= 5:
            raise ValueError("initial header timeout must be between 0 and 5 seconds")
        self.header_timeout = header_timeout
        self.buckets = {}
        self.active = defaultdict(int)
        self.model_gateway = None
        self.app = web.Application(client_max_size=8192, middlewares=[self.guard])
        self.app.add_routes([
            web.get("/health", self.health), web.get("/view", self.view),
            web.get("/rules", self.rules), web.post("/act", self.act),
            web.get("/wait", self.wait),
        ])

    @web.middleware
    async def guard(self, request, handler):
        agent = None
        try:
            if request.headers.get("Content-Encoding", "identity") != "identity":
                raise ValueError("compressed guest requests are disabled")
            model_request = self.model_gateway is not None and request.path == "/v1/responses"
            if model_request:
                names = [name.lower() for name, _ in request.raw_headers]
                if len(names) != len(set(names)):
                    raise PermissionError("duplicate model HTTP headers are refused")
            agent = self.identity.identify(request.remote or "", request.headers, model_request=model_request)
            now = time.monotonic()
            tokens, last = self.buckets.get(agent, (40.0, now))
            tokens = min(40.0, tokens + (now - last) * 20)
            if tokens < 1 or self.active[agent] >= 8:
                raise OverflowError("agent request limit exceeded")
            self.buckets[agent] = (tokens - 1, now)
            self.active[agent] += 1
            request[AGENT] = agent
            try:
                timeout = self.model_gateway.timeout + 1 if model_request else 30
                async with asyncio.timeout(timeout):
                    return await handler(request)
            finally:
                self.active[agent] -= 1
        except PermissionError as exc:
            return web.json_response({"error": str(exc)}, status=403)
        except (ValueError, TypeError, KeyError, json.JSONDecodeError) as exc:
            return web.json_response({"error": str(exc)}, status=400)
        except OverflowError as exc:
            return web.json_response({"error": str(exc)}, status=429)
        except RunClosed as exc:
            return web.json_response({"error": str(exc)}, status=409)
        except TimeoutError:
            return web.json_response({"error": "request timeout"}, status=408)

    async def health(self, request):
        return web.json_response(await self.sequencer.health())

    async def view(self, request):
        return web.json_response(await self.sequencer.view(request[AGENT]))

    async def rules(self, request):
        return web.json_response(await self.sequencer.rules())

    async def act(self, request):
        if request.content_type != "application/json":
            raise ValueError("application/json required")
        body = _decode(await request.text())
        if not isinstance(body, dict):
            raise ValueError("action must be an object")
        if any(key in body for key in ("agent", "agent_id", "identity")):
            raise PermissionError("identity is assigned by the edge")
        return web.json_response(await self.sequencer.act(request[AGENT], body))

    async def wait(self, request):
        since = int(request.query.get("since", "0"))
        topics = request.query.get("on", "mine,board,closed").split(",")
        timeout = float(request.query.get("timeout", "8"))
        return web.json_response(await self.sequencer.wait(request[AGENT], since, topics, timeout))

    async def start(self, host="127.0.0.1", port=0):
        if self.identity.tokens and not ipaddress.ip_address(host).is_loopback:
            raise ValueError("rehearsal cannot listen on a public interface")
        self.runner = _BoundedRunner(self, access_log=None, keepalive_timeout=10,
                                     max_line_size=4096, max_field_size=4096,
                                     handler_cancellation=True, auto_decompress=False)
        await self.runner.setup()
        try:
            site = web.TCPSite(self.runner, host, port)
            await site.start()
            self.url = f"http://{host}:{self.runner.addresses[0][1]}"
            return self.url
        except BaseException:
            await self.runner.cleanup()
            raise

    async def stop(self):
        await self.runner.cleanup()
