"""Bounded local world RPC, authenticated by kernel Unix socket credentials.

One request per connection, with no retry of actions. The listening service owns
the sequencer and journal. Only explicitly configured service UIDs can connect;
their agent scope and administrative capability are assigned by the supervisor.
This is a local process boundary, not the authenticated cross-box transport.
"""
from __future__ import annotations

import asyncio
import ctypes
import os
from pathlib import Path
import socket
import stat
import struct
import sys
from dataclasses import dataclass

from .journal import encode
from .replay import _decode
from .sequencer import RunClosed

PROTOCOL = "openswarm.world-rpc.v1"
REQUEST_LIMIT = 16384
RESPONSE_LIMIT = 1 << 20
ERRORS = {cls.__name__: cls for cls in (ValueError, PermissionError, OverflowError, RunClosed)}


def peer_uid(sock) -> int:
    if sys.platform == "linux":
        return struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[1]
    if sys.platform == "darwin":
        # Darwin libc's getpeereid(int, uid_t*, gid_t*) reads kernel credentials.
        libc = ctypes.CDLL(None, use_errno=True)
        function = libc.getpeereid
        function.argtypes = (ctypes.c_int, ctypes.POINTER(ctypes.c_uint), ctypes.POINTER(ctypes.c_uint))
        function.restype = ctypes.c_int
        uid, gid = ctypes.c_uint(), ctypes.c_uint()
        if function(sock.fileno(), ctypes.byref(uid), ctypes.byref(gid)) != 0:
            raise OSError(ctypes.get_errno(), "cannot authenticate local socket peer")
        return uid.value
    raise RuntimeError("Unix peer credentials are supported only on Linux and macOS")


def trusted_socket_path(path: Path, owner_uid: int, *, existing: bool):
    if not path.is_absolute() or len(os.fsencode(path)) > 100:
        raise ValueError("world socket needs an absolute path of at most 100 bytes")
    for parent in (path.parent, *path.parent.parents):
        info = parent.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid not in {0, owner_uid} or info.st_mode & 0o022:
            # A sticky OS temporary root is acceptable; its child must still be
            # owned by the service and must not be writable by another UID.
            if not (parent in {Path("/tmp"), Path("/private/tmp")} and info.st_uid == 0
                    and stat.S_ISDIR(info.st_mode) and info.st_mode & stat.S_ISVTX):
                raise PermissionError("world socket ancestor is not a trusted directory")
    if existing:
        info = path.lstat()
        if not stat.S_ISSOCK(info.st_mode) or info.st_uid != owner_uid:
            raise PermissionError("world socket owner or file type mismatch")
    elif os.path.lexists(path):
        raise FileExistsError("refusing to replace an existing world socket")


@dataclass(frozen=True)
class Access:
    agents: frozenset[str]
    administrative: bool = False
    replication: bool = False


class WorldService:
    def __init__(self, sequencer, path: Path, access: dict[int, Access], *, connection_limit=256):
        if not access or any(type(uid) is not int or uid < 0 or not isinstance(value, Access)
                             or type(value.administrative) is not bool
                             or type(value.replication) is not bool
                             or not value.agents <= sequencer.agent_set for uid, value in access.items()):
            raise ValueError("world service requires explicit UID and agent scopes")
        if type(connection_limit) is not int or not 1 <= connection_limit <= 1024:
            raise ValueError("invalid world service connection limit")
        self.sequencer, self.path, self.access = sequencer, path, dict(access)
        self.connection_limit = connection_limit
        self.tasks, self.counts = set(), {}
        self.server = None

    async def start(self):
        trusted_socket_path(self.path, os.geteuid(), existing=False)
        self.server = await asyncio.start_unix_server(self._connected, path=self.path, limit=REQUEST_LIMIT)
        os.chmod(self.path, 0o666)  # UID authorization is checked before reading any frame.
        return self

    def _connected(self, reader, writer):
        try:
            uid = peer_uid(writer.get_extra_info("socket"))
            if uid not in self.access or len(self.tasks) >= self.connection_limit or self.counts.get(uid, 0) >= 128:
                raise PermissionError("world service connection refused")
        except (OSError, PermissionError, RuntimeError):
            writer.close()
            return
        self.counts[uid] = self.counts.get(uid, 0) + 1
        task = asyncio.create_task(self._serve(reader, writer, uid))
        self.tasks.add(task)
        def finished(done):
            self.tasks.discard(done)
            self.counts[uid] -= 1
        task.add_done_callback(finished)

    async def _dispatch(self, request, uid):
        if type(request) is not dict or set(request) != {"protocol", "operation", "agent", "params"} \
                or request["protocol"] != PROTOCOL or type(request["params"]) is not dict:
            raise ValueError("invalid world RPC envelope")
        operation, agent, params = request["operation"], request["agent"], request["params"]
        if type(operation) is not str or agent is not None and type(agent) is not str:
            raise ValueError("invalid world RPC operation or agent")
        access = self.access[uid]
        methods = {"health": set(), "rules": set(), "describe": set(), "view": set(),
                   "act": {"body"}, "messages": {"since", "limit"},
                   "wait": {"since", "topics", "timeout"}, "open": set(), "tick": set(), "finish": {"why"},
                   "replication_head": set(),
                   "replication_page": {"source_id", "stream", "offset", "stop", "limit"}}
        if operation not in methods or set(params) != methods[operation]:
            raise ValueError("unknown operation or parameters")
        if operation in {"open", "tick", "finish"} and not access.administrative:
            raise PermissionError("world administration is not granted to this service")
        if operation in {"replication_head", "replication_page"} and not access.replication:
            raise PermissionError("world replication is not granted to this service")
        if operation in {"view", "act", "messages", "wait"}:
            if agent not in access.agents:
                raise PermissionError("agent is outside this service's assigned scope")
            if operation == "wait" and (type(params["topics"]) is not list or
                    any(type(topic) is not str for topic in params["topics"]) or
                    type(params["timeout"]) not in {int, float}):
                raise ValueError("invalid wait parameters")
            return await getattr(self.sequencer, operation)(agent, **params)
        if agent is not None:
            raise ValueError("this operation does not accept an agent")
        if operation == "finish" and (type(params["why"]) is not str or len(params["why"]) > 256):
            raise ValueError("invalid finish reason")
        return await getattr(self.sequencer, operation)(**params)

    async def dispatch(self, request, uid):
        """Fixed capability dispatcher for separately authenticated transports.

        The transport supplies an identity from its immutable trusted mapping;
        the request cannot choose or enlarge this principal's capabilities.
        """
        if type(uid) is not int or uid not in self.access:
            raise PermissionError("world service principal is not authorized")
        return await self._dispatch(request, uid)

    async def _serve(self, reader, writer, uid):
        call = gone = None
        try:
            async with asyncio.timeout(2):
                raw = await reader.readline()
            if not raw.endswith(b"\n") or len(raw) > REQUEST_LIMIT:
                raise ValueError("incomplete or oversized world request")
            request = _decode(raw.decode())
            async with asyncio.timeout(30):
                call = asyncio.create_task(self._dispatch(request, uid))
                gone = asyncio.create_task(reader.read(1))
                done, _ = await asyncio.wait([call, gone], return_when=asyncio.FIRST_COMPLETED)
                if gone in done:
                    return  # EOF or extra bytes abandon this one-request connection.
                result = await call
            payload = encode({"protocol": PROTOCOL, "ok": True, "result": result})
            if len(payload) > RESPONSE_LIMIT:
                raise OverflowError("world response exceeds its output bound")
            writer.write(payload)
            async with asyncio.timeout(2):
                await writer.drain()
        except (ValueError, PermissionError, OverflowError, RunClosed) as error:
            writer.write(encode({"protocol": PROTOCOL, "ok": False,
                                 "error": type(error).__name__, "message": str(error)[:512]}))
            try:
                async with asyncio.timeout(1):
                    await writer.drain()
            except (OSError, TimeoutError):
                pass
        except (OSError, TimeoutError):
            pass
        except Exception:
            # Do not expose a host traceback or convert an unknown failure into
            # a successful response. The client treats an absent reply as loss.
            pass
        finally:
            for task in (call, gone):
                if task is not None:
                    task.cancel()
            await asyncio.gather(*(task for task in (call, gone) if task is not None), return_exceptions=True)
            writer.close()
            try:
                await writer.wait_closed()
            except OSError:
                pass

    async def close(self):
        if self.server is not None:
            self.server.close()
            await self.server.wait_closed()
        tasks = tuple(self.tasks)
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)


class WorldRemote:
    """An explicit capability to one local world, checked again by its server."""
    def __init__(self, path: Path, *, server_uid: int, agents):
        if type(server_uid) is not int or server_uid < 0:
            raise ValueError("invalid world server UID")
        self.path, self.server_uid, self.agent_set = path, server_uid, frozenset(agents)

    async def _call(self, operation, agent=None, **params):
        raw = encode({"protocol": PROTOCOL, "operation": operation, "agent": agent, "params": params})
        if len(raw) > REQUEST_LIMIT:
            raise ValueError("world request exceeds its bound")
        writer = None
        try:
            trusted_socket_path(self.path, self.server_uid, existing=True)
            async with asyncio.timeout(32):
                reader, writer = await asyncio.open_unix_connection(self.path, limit=RESPONSE_LIMIT)
                if peer_uid(writer.get_extra_info("socket")) != self.server_uid:
                    raise PermissionError("world server kernel UID mismatch")
                writer.write(raw)
                await writer.drain()
                response = await reader.readline()
                if len(response) > RESPONSE_LIMIT or not response.endswith(b"\n"):
                    raise RunClosed("world service lost; response incomplete")
                reply = _decode(response.decode())
                if type(reply) is not dict or reply.get("protocol") != PROTOCOL or type(reply.get("ok")) is not bool:
                    raise RunClosed("world service returned an invalid envelope")
                if reply["ok"] and set(reply) == {"protocol", "ok", "result"}:
                    return reply["result"]
                if not reply["ok"] and set(reply) == {"protocol", "ok", "error", "message"} \
                        and reply["error"] in ERRORS and type(reply["message"]) is str:
                    raise ERRORS[reply["error"]](reply["message"])
                raise RunClosed("world service returned an invalid result")
        except PermissionError:
            raise
        except (OSError, TimeoutError) as error:
            raise RunClosed("world service connection failed; action outcome may be unknown") from error
        finally:
            if writer is not None:
                writer.close()
                try:
                    await writer.wait_closed()
                except OSError:
                    pass

    async def health(self):
        return await self._call("health")

    async def rules(self):
        return await self._call("rules")

    async def describe(self):
        return await self._call("describe")

    async def view(self, agent):
        return await self._call("view", agent)

    async def act(self, agent, body):
        return await self._call("act", agent, body=body)

    async def messages(self, agent, since=0, limit=50):
        return await self._call("messages", agent, since=since, limit=limit)

    async def wait(self, agent, since, topics, timeout):
        return await self._call("wait", agent, since=since, topics=topics, timeout=timeout)

    async def open(self):
        return await self._call("open")

    async def tick(self):
        return await self._call("tick")

    async def finish(self, why="operator stopped"):
        return await self._call("finish", why=why)

    async def replication_head(self):
        return await self._call("replication_head")

    async def replication_page(self, *, source_id, stream, offset, stop, limit):
        return await self._call("replication_page", source_id=source_id, stream=stream,
                                offset=offset, stop=stop, limit=limit)
