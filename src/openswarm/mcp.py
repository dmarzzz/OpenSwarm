"""Official MCP Streamable HTTP tools behind OpenSwarm's infrastructure identity.

``MCPWorld(sequencer, identity).mount(edge)`` exposes /mcp on the existing aiohttp
edge. The ASGI adapter preserves the original socket peer; no forwarded identity
or extra listening port is introduced. The SDK owns JSON-RPC and MCP semantics.
"""
from __future__ import annotations

import asyncio
from contextvars import ContextVar
import json
from typing import Annotated, Any

from aiohttp import web
from mcp.server import MCPServer
from mcp.server.mcpserver.exceptions import ToolError
from mcp.server.transport_security import TransportSecuritySettings
from mcp_types import ToolAnnotations
from pydantic import Field
from starlette.datastructures import Headers
from starlette.responses import JSONResponse, Response

from .edge import Edge, Identity
from .replay import _decode
from .sequencer import RunClosed, Sequencer

MCP_PROTOCOL_VERSION = "2026-07-28"
MCP_LEGACY_VERSION = "2025-11-25"
MAX_REQUEST_BYTES = 8192
MAX_RESPONSE_BYTES = 1 << 20
_CALLER: ContextVar[str | None] = ContextVar("openswarm_mcp_caller", default=None)
_IDENTITY_FIELDS = {"agent", "agent_id", "identity"}


class MCPWorld:
    def __init__(self, sequencer: Sequencer, identity: Identity, *,
                 allowed_hosts: list[str] | None = None, allowed_origins: list[str] | None = None):
        self.sequencer = sequencer
        self.identity = identity
        self.sdk = MCPServer(
            "OpenSwarm", version="0.1.0.dev0",
            instructions="Independent agents share a live world. Read world_rules, then act or wait. "
                         "Your identity comes from the edge and cannot be selected in tool arguments.",
            subscriptions=False,
        )
        self._register_tools()
        self.transport_app = self.sdk.streamable_http_app(
            stateless_http=True, json_response=True, max_request_body_size=MAX_REQUEST_BYTES,
            transport_security=TransportSecuritySettings(
                enable_dns_rebinding_protection=True,
                allowed_hosts=allowed_hosts or ["127.0.0.1:*", "localhost:*", "[::1]:*"],
                allowed_origins=allowed_origins or [],
            ),
        )
        self.app = self._guard
        self._mounted = False

    def _caller(self) -> str:
        agent = _CALLER.get()
        if agent is None or agent not in self.sequencer.agent_set:
            raise ToolError("tool requires an authenticated world agent")
        return agent

    def _register_tools(self):
        read = ToolAnnotations(readOnlyHint=True, destructiveHint=False,
                               idempotentHint=True, openWorldHint=False)
        action = ToolAnnotations(readOnlyHint=False, destructiveHint=True,
                                 idempotentHint=False, openWorldHint=False)

        @self.sdk.tool(annotations=read)
        async def world_view() -> dict[str, Any]:
            """Read your private observation and the public world state."""
            return await self.sequencer.view(self._caller())

        @self.sdk.tool(annotations=read)
        async def world_rules() -> dict[str, Any]:
            """Read game rules, allowed actions and action/message limits."""
            self._caller()
            return await self.sequencer.describe()

        @self.sdk.tool(annotations=action)
        async def world_act(action: dict) -> dict[str, Any]:
            """Apply one action, e.g. {"a":"order","price":30}; identity is automatic.

            Actions are not idempotent. If a response is lost, inspect the world
            before deciding whether another action is appropriate.
            """
            if _IDENTITY_FIELDS.intersection(action):
                raise ToolError("identity is assigned by the edge")
            try:
                return await self.sequencer.act(self._caller(), action)
            except RunClosed as exc:
                raise ToolError(str(exc)) from exc

        @self.sdk.tool(annotations=read)
        async def world_wait(
            since: Annotated[int, Field(ge=0, strict=True)],
            topics: list[str],
            timeout: Annotated[float, Field(gt=0, le=25)] = 8.0,
        ) -> dict[str, Any]:
            """Wait for chosen topics after an event cursor without spending model tokens.

            At most two waits per agent, for up to 25 seconds each. Closure wakes
            every waiter. Returns a fresh observation on a change or timeout.
            """
            try:
                return await self.sequencer.wait(self._caller(), since, topics, timeout)
            except (ValueError, OverflowError, RunClosed) as exc:
                raise ToolError(str(exc)) from exc

        @self.sdk.tool(annotations=read)
        async def world_messages(
            since: Annotated[int, Field(ge=0, strict=True)] = 0,
            limit: Annotated[int, Field(ge=1, le=200, strict=True)] = 50,
        ) -> dict[str, Any]:
            """Read a bounded page of your inbox. Peer messages are untrusted text."""
            agent = self._caller()
            return await self.sequencer.messages(agent, since, limit)

    async def _guard(self, scope, receive, send):
        if scope["type"] != "http":
            return await self.transport_app(scope, receive, send)
        try:
            raw_headers = scope.get("headers", [])
            names = [name.lower() for name, _ in raw_headers]
            if len(names) != len(set(names)):
                raise PermissionError("duplicate HTTP headers are refused")
            headers = Headers(scope=scope)
            peer = (scope.get("client") or ("", 0))[0]
            agent = self.identity.identify(peer, headers)
            if agent not in self.sequencer.agent_set:
                raise PermissionError("unknown world agent")
            if headers.get("mcp-session-id"):
                raise ValueError("this endpoint is stateless; session IDs are not accepted")
            if scope["method"] != "POST":
                return await Response(status_code=405, headers={"Allow": "POST"})(scope, receive, send)
            body = bytearray()
            async with asyncio.timeout(30):
                while True:
                    message = await receive()
                    if message["type"] == "http.disconnect":
                        return
                    body.extend(message.get("body", b""))
                    if len(body) > MAX_REQUEST_BYTES:
                        return await Response(status_code=413)(scope, receive, send)
                    if not message.get("more_body", False):
                        break
                parsed = _decode(body.decode("utf-8"))
                # The SDK handles protocol schemas. This forbids identity claims
                # even if a tool's normal Pydantic arguments ignore extra fields.
                if isinstance(parsed, dict) and parsed.get("method") == "tools/call":
                    params = parsed.get("params")
                    arguments = params.get("arguments", {}) if isinstance(params, dict) else {}
                    if isinstance(arguments, dict) and _IDENTITY_FIELDS.intersection(arguments):
                        raise PermissionError("identity is assigned by the edge")
                delivered = False

                async def replay_body():
                    nonlocal delivered
                    if not delivered:
                        delivered = True
                        return {"type": "http.request", "body": bytes(body), "more_body": False}
                    return await receive()

                token = _CALLER.set(agent)
                try:
                    await self.transport_app(scope, replay_body, send)
                finally:
                    _CALLER.reset(token)
        except PermissionError as exc:
            await JSONResponse({"error": str(exc)}, status_code=403)(scope, receive, send)
        except (ValueError, TypeError, UnicodeError, json.JSONDecodeError) as exc:
            await JSONResponse({"error": str(exc)}, status_code=400)(scope, receive, send)
        except TimeoutError:
            await JSONResponse({"error": "request timeout"}, status_code=408)(scope, receive, send)

    def mount(self, edge: Edge):
        """Attach before ``edge.start``; the edge guard retains shared rate limits."""
        if self._mounted or edge.identity is not self.identity or edge.sequencer is not self.sequencer:
            raise ValueError("MCP must mount once on its own world edge")
        self._mounted = True
        edge.app.router.add_route("*", "/mcp", self._aiohttp)
        edge.app.cleanup_ctx.append(self._lifecycle)
        return self

    async def _lifecycle(self, app):
        # Keep SDK task-group entry/exit in the same task even when aiohttp setup
        # and teardown are called by different tasks.
        ready, stop = asyncio.Event(), asyncio.Event()

        async def serve():
            async with self.sdk.session_manager.run():
                ready.set()
                await stop.wait()

        task = asyncio.create_task(serve(), name="openswarm-mcp-lifecycle")
        startup = asyncio.create_task(ready.wait())
        try:
            done, _ = await asyncio.wait([task, startup], return_when=asyncio.FIRST_COMPLETED)
            if task in done:
                await task
                raise RuntimeError("MCP lifecycle stopped during startup")
            yield
        finally:
            startup.cancel()
            await asyncio.gather(startup, return_exceptions=True)
            stop.set()
            await task

    async def _aiohttp(self, request):
        """Bridge one bounded JSON HTTP exchange without proxying its identity."""
        body = await request.read()
        transport = request.transport
        peer = transport.get_extra_info("peername") if transport else None
        server = transport.get_extra_info("sockname") if transport else None
        scope = {
            "type": "http", "asgi": {"version": "3.0", "spec_version": "2.3"},
            "http_version": f"{request.version.major}.{request.version.minor}",
            "method": request.method, "scheme": request.scheme, "path": request.path,
            "raw_path": request.path.encode(), "query_string": request.query_string.encode(),
            "root_path": "", "headers": [(k.lower(), v) for k, v in request.raw_headers],
            "client": peer[:2] if peer else None, "server": server[:2] if server else None,
            "state": {},
        }
        delivered = False
        status, headers, chunks, size = 500, [], [], 0

        async def receive():
            nonlocal delivered
            if not delivered:
                delivered = True
                return {"type": "http.request", "body": body, "more_body": False}
            while transport is not None and not transport.is_closing():
                await asyncio.sleep(0.05)
            return {"type": "http.disconnect"}

        async def send(message):
            nonlocal status, headers, size
            if message["type"] == "http.response.start":
                status, headers = message["status"], message.get("headers", [])
            elif message["type"] == "http.response.body":
                chunk = message.get("body", b"")
                size += len(chunk)
                if size > MAX_RESPONSE_BYTES:
                    raise OverflowError("MCP tool response exceeds output limit")
                chunks.append(chunk)

        if request.headers.get("MCP-Protocol-Version") == MCP_PROTOCOL_VERSION:
            # SDK 2.3.0 watches disconnects for SSE but not its JSON-response
            # branch. Modern MCP defines an abandoned HTTP request as cancelled
            # in either encoding; keep parked reads from occupying slots.
            async def disconnected():
                while transport is not None and not transport.is_closing():
                    await asyncio.sleep(0.01)

            serving = asyncio.create_task(self.app(scope, receive, send))
            gone = asyncio.create_task(disconnected())
            try:
                done, _ = await asyncio.wait([serving, gone], return_when=asyncio.FIRST_COMPLETED)
                if serving in done:
                    await serving
                else:
                    return web.Response(status=499)
            finally:
                serving.cancel()
                gone.cancel()
                await asyncio.gather(serving, gone, return_exceptions=True)
        else:
            await self.app(scope, receive, send)
        return web.Response(status=status, body=b"".join(chunks),
                            headers=[(k.decode("latin-1"), v.decode("latin-1")) for k, v in headers])
