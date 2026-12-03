"""One-frame private guest-world RPC with kernel-UID capability checks.

Only the fixed host roles use this transport. Guest participants never receive
its paths or credentials. World output remains bounded untrusted JSON data.
"""
from __future__ import annotations

import asyncio
import os
from pathlib import Path

from ..services import peer_uid, trusted_socket_path
from .bundle import canonical, decode

PROTOCOL = 'openswarm.guest-world-host-rpc.v1'
FRAME_LIMIT = (1 << 20) + 65536


class RpcLost(RuntimeError):
    pass


class RpcServer:
    def __init__(self, path, access, dispatch, *, seconds=8, abandoned=None):
        if not access or any(type(uid) is not int or uid < 0 or type(ops) is not frozenset
                             or not ops or any(type(op) is not str for op in ops) for uid, ops in access.items()):
            raise ValueError('host RPC requires explicit UID operation capabilities')
        if type(seconds) not in {int, float} or not 0 < seconds <= 25:
            raise ValueError('host RPC deadline is invalid')
        self.path, self.access, self.dispatch = Path(path), dict(access), dispatch
        self.seconds, self.abandoned = seconds, abandoned
        self.tasks, self.server, self.closing = set(), None, False
        self._closing_task = None

    async def start(self):
        trusted_socket_path(self.path, os.geteuid(), existing=False)
        self.server = await asyncio.start_unix_server(self._connected, path=self.path, limit=FRAME_LIMIT)
        os.chmod(self.path, 0o666)
        return self

    def _connected(self, reader, writer):
        try:
            uid = peer_uid(writer.get_extra_info('socket'))
            if uid not in self.access or self.closing or len(self.tasks) >= 8:
                raise PermissionError('host RPC admission refused')
        except (OSError, RuntimeError):
            writer.close()
            return
        task = asyncio.create_task(self._serve(reader, writer, uid))
        self.tasks.add(task)

        def finished(done):
            self.tasks.discard(done)
            if not done.cancelled():
                done.exception()

        task.add_done_callback(finished)

    async def _invoke(self, request, uid):
        if type(request) is not dict or set(request) != {'protocol', 'operation', 'payload'} \
                or request['protocol'] != PROTOCOL or type(request['operation']) is not str \
                or request['operation'] not in self.access[uid] or type(request['payload']) is not dict:
            raise PermissionError('host RPC operation is outside its capability')
        async with asyncio.timeout(self.seconds):
            return await self.dispatch(uid, request['operation'], request['payload'])

    async def _serve(self, reader, writer, uid):
        call = gone = None
        try:
            async with asyncio.timeout(2):
                raw = await reader.readline()
            if not raw.endswith(b'\n') or len(raw) > FRAME_LIMIT:
                raise ValueError('incomplete or oversized host RPC frame')
            request = decode(raw[:-1], maximum=FRAME_LIMIT)
            call = asyncio.create_task(self._invoke(request, uid))
            gone = asyncio.create_task(reader.read(1))
            done, _ = await asyncio.wait((call, gone), return_when=asyncio.FIRST_COMPLETED)
            if gone in done:
                # Never abandon a dispatched input or publication on disconnect.
                await asyncio.gather(call, return_exceptions=True)
                if self.abandoned is not None:
                    await self.abandoned(uid)
                return
            result = await call
            raw = canonical({'protocol': PROTOCOL, 'ok': True, 'result': result}) + b'\n'
            if len(raw) > FRAME_LIMIT:
                raise ValueError('host RPC response exceeds its bound')
            writer.write(raw)
            async with asyncio.timeout(2):
                await writer.drain()
        except Exception as error:
            try:
                writer.write(canonical({'protocol': PROTOCOL, 'ok': False, 'error': type(error).__name__}) + b'\n')
                async with asyncio.timeout(1):
                    await writer.drain()
            except (OSError, TimeoutError):
                pass
        finally:
            if call is not None and not call.done():
                await asyncio.gather(call, return_exceptions=True)
            if gone is not None:
                gone.cancel()
                await asyncio.gather(gone, return_exceptions=True)
            writer.close()
            try:
                async with asyncio.timeout(1):
                    await writer.wait_closed()
            except (OSError, TimeoutError):
                writer.transport.abort()

    async def close(self):
        if self._closing_task is None:
            self._closing_task = asyncio.create_task(self._close())
        # Shutdown owns accepted work even when the caller is cancelled again.
        while True:
            try:
                return await asyncio.shield(self._closing_task)
            except asyncio.CancelledError:
                if self._closing_task.done():
                    return self._closing_task.result()

    async def _close(self):
        self.closing = True
        if self.server is not None:
            self.server.close()
            await self.server.wait_closed()
        await asyncio.gather(*tuple(self.tasks), return_exceptions=True)


class RpcClient:
    def __init__(self, path, uid, *, seconds=10):
        if type(uid) is not int or uid < 0 or type(seconds) not in {int, float} or not 0 < seconds <= 28:
            raise ValueError('invalid private host capability')
        self.path, self.uid, self.seconds = Path(path), uid, seconds

    async def call(self, operation, payload):
        raw = canonical({'protocol': PROTOCOL, 'operation': operation, 'payload': payload}) + b'\n'
        if len(raw) > FRAME_LIMIT:
            raise ValueError('host RPC request exceeds its bound')
        writer = None
        try:
            trusted_socket_path(self.path, self.uid, existing=True)
            async with asyncio.timeout(self.seconds):
                reader, writer = await asyncio.open_unix_connection(self.path, limit=FRAME_LIMIT)
                if peer_uid(writer.get_extra_info('socket')) != self.uid:
                    raise PermissionError('host RPC server UID differs')
                writer.write(raw)
                await writer.drain()
                raw = await reader.readline()
                if not raw.endswith(b'\n') or len(raw) > FRAME_LIMIT:
                    raise RpcLost('host RPC response is incomplete')
                value = decode(raw[:-1], maximum=FRAME_LIMIT)
                if type(value) is dict and set(value) == {'protocol', 'ok', 'result'} \
                        and value['protocol'] == PROTOCOL and value['ok'] is True:
                    return value['result']
                raise RpcLost('host RPC refused or failed; operation outcome may be unknown')
        except (OSError, TimeoutError, ValueError):
            raise RpcLost('host RPC lost; operation outcome may be unknown') from None
        finally:
            if writer is not None:
                writer.close()
                try:
                    async with asyncio.timeout(1):
                        await writer.wait_closed()
                except (OSError, TimeoutError):
                    writer.transport.abort()
