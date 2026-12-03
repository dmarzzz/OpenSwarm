"""Observer-only OpenEnv wire bridge; reset attaches, and step never acts."""
from __future__ import annotations

import asyncio
import json
import math
import time

from aiohttp import WSMsgType, web

from openswarm.edge import AGENT
from openswarm.replay import _decode
from openswarm.sequencer import RunClosed


class OpenEnvObserver:
    """Mount before Edge.start(); inherits its infrastructure identity and limits.

    A session occupies one edge request/socket slot for its entire lifetime.
    Every frame also spends the same per-agent token budget as HTTP requests.
    """

    def __init__(self, edge, *, session_timeout: float = 25):
        if not math.isfinite(session_timeout) or not 0 < session_timeout <= 25:
            raise ValueError("observer session timeout must be between 0 and 25 seconds")
        self.edge = edge
        self.session_timeout = session_timeout
        edge.app.router.add_get("/openenv/ws", self.handle)

    def _charge(self, agent):
        # Same event loop as Edge.guard: refill/debit is atomic without an await.
        now = time.monotonic()
        tokens, last = self.edge.buckets.get(agent, (40.0, now))
        tokens = min(40.0, tokens + (now - last) * 20)
        if tokens < 1:
            raise OverflowError("agent request limit exceeded")
        self.edge.buckets[agent] = (tokens - 1, now)

    async def _dispatch(self, agent, message):
        if type(message) is not dict or set(message) - {"type", "data"}:
            raise ValueError("expected an observer protocol message")
        kind, data = message.get("type"), message.get("data", {})
        if type(data) is not dict:
            raise ValueError("message data must be an object")
        seq = self.edge.sequencer
        if kind in {"reset", "state"}:
            if data:
                raise ValueError("observer reset/state accepts no options; the world is shared")
            view = await seq.view(agent)
        elif kind == "step":
            if data == {"op": "observe"}:
                view = await seq.view(agent)
            elif data.get("op") == "wait" and not set(data) - {"op", "since", "on", "timeout"}:
                topics = data.get("on", ["mine", "board", "closed"])
                if type(topics) is not list or any(type(x) is not str for x in topics):
                    raise ValueError("wait topics must be a list of names")
                timeout = data.get("timeout", 8)
                if type(timeout) not in (int, float):
                    raise ValueError("wait timeout must be a number")
                view = await seq.wait(agent, data.get("since", 0), topics, timeout)
            else:
                raise ValueError("observer step supports only observe or wait; mutations are disabled")
        else:
            raise ValueError("unsupported observer message type")
        metadata = {"mode": "observer-only", "reset_semantics": "attach-to-shared-world",
                    "session_timeout_seconds": self.session_timeout}
        if kind == "state":
            return {"type": "state", "data": {"view": view, "rules": await seq.rules(),
                                               "metadata": metadata}}
        return {"type": "observation", "data": {"observation": view, "reward": None,
                "done": view["state"] == "closed", "metadata": metadata}}

    async def _send(self, ws, value):
        raw = json.dumps(value, allow_nan=False, separators=(",", ":"))
        if len(raw.encode()) > 1 << 20:
            raise ValueError("observer response exceeds 1 MiB")
        await ws.send_str(raw)

    async def handle(self, request):
        agent = request[AGENT]
        ws = web.WebSocketResponse(max_msg_size=8192, compress=False, autoping=False, timeout=.2)
        await ws.prepare(request)
        try:
            async with asyncio.timeout(self.session_timeout):
                async for frame in ws:
                    self._charge(agent)
                    if frame.type == WSMsgType.PING:
                        await ws.pong(frame.data)
                        continue
                    if frame.type == WSMsgType.PONG:
                        continue
                    if frame.type != WSMsgType.TEXT:
                        await ws.close(code=1003, message=b"text JSON required")
                        break
                    try:
                        message = _decode(frame.data)
                        if message == {"type": "close"}:
                            break
                        result = await self._dispatch(agent, message)
                        await self._send(ws, result)
                    except (ValueError, TypeError, KeyError, RunClosed) as exc:
                        await self._send(ws, {"type": "error", "data": {
                            "message": str(exc), "code": "observer_request_rejected"}})
        except OverflowError:
            await ws.close(code=1008, message=b"agent request limit exceeded")
        except TimeoutError:
            await ws.close(code=1012, message=b"observer session expired; reconnect to observe")
        finally:
            await ws.close()
        return ws
