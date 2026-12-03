"""Owned no-NIC world workload over PID1's bounded untrusted-data bridge."""
from __future__ import annotations

import asyncio
import re
import secrets
import time

from ..guestworld.bundle import validate
from ..guestworld.protocol import REQUEST_LIMIT, RESPONSE_LIMIT
from .firecracker import SandboxError
from .network import HostEgress
from .runtime import EpisodeHandle, GuestRuntime


class WorldTransport:
    def __init__(self, runtime: GuestRuntime):
        if type(runtime) is not GuestRuntime:
            raise TypeError('world transport requires an owned guest runtime')
        self.runtime = runtime
        self.episode = None
        self.failed = False
        self._pending = set()
        self.identity = runtime.handle.spec.vm_id

    def start(self, bundle: bytes, *, deadline_s=120):
        validate(bundle)
        r = self.runtime
        with r._lock:
            if self.episode is not None or r.proof is None or r._active is not None or r._episodes \
                    or r.handle.network_owner is not None or r.handle.network_lease is not None \
                    or type(r.handle.host_egress) is not HostEgress:
                raise SandboxError('world requires a fresh, confined, no-NIC guest and owned host fence')
            if type(deadline_s) is not int or not 1 <= deadline_s <= 900:
                raise ValueError('invalid world lifetime bound')
            r.handle.host_egress.verify()
            try:
                for offset in range(0, len(bundle), 8192):
                    chunk = bundle[offset:offset + 8192]
                    result = r._request('WORLDPUT', str(offset), chunk.hex())
                    if result.get('kind') != 'world-ingress' or result.get('bytes') != offset + len(chunk):
                        raise SandboxError('world ingress acknowledgement differs')
                episode = EpisodeHandle('world-' + secrets.token_hex(8), self.identity, 262144)
                # Own the ambiguous launch before dispatch, like ordinary episodes.
                self.episode = episode
                r._episodes[episode.episode_id] = episode
                r._active = episode
                result = r._request('WORLDSTART', episode.episode_id, str(deadline_s))
                if result.get('kind') != 'world-started' or result.get('uid') != 1000 \
                        or any(result.get(k) is not True for k in ('no_nic', 'bundle_readonly', 'proc_status_verified')):
                    raise SandboxError('world runtime admission is unproven')
                return {k: result[k] for k in ('kind', 'uid', 'no_nic', 'bundle_readonly', 'proc_status_verified')}
            except BaseException:
                self.failed = True
                raise

    def _exchange(self, raw):
        r = self.runtime
        with r._lock:
            if self.failed or self.episode is None or r._active is not self.episode:
                raise SandboxError('world transport is unavailable')
            if type(raw) is not bytes or not 0 < len(raw) <= REQUEST_LIMIT or b'\n' in raw or b'\x00' in raw:
                raise ValueError('invalid bounded world request')
            r.handle.host_egress.verify()
            try:
                deadline = time.monotonic() + 6
                result = r._request('WORLDSTEP', self.episode.episode_id, raw.hex(), timeout_s=6)
                size = result.get('untrusted_bytes')
                if result.get('kind') != 'world-response' or type(size) is not int or not 0 < size <= RESPONSE_LIMIT:
                    raise SandboxError('invalid world response size')
                data = bytearray()
                while len(data) < size:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise SandboxError('world response transfer exceeded its deadline')
                    amount = min(4096, size - len(data))
                    chunk = r._request('WORLDREAD', self.episode.episode_id, str(len(data)), str(amount), timeout_s=remaining)
                    text = chunk.get('data_hex')
                    if chunk.get('kind') != 'untrusted-world-chunk' or chunk.get('offset') != len(data) \
                            or type(text) is not str or len(text) != amount * 2 or not re.fullmatch('[a-f0-9]+', text):
                        raise SandboxError('world response chunk differs')
                    data.extend(bytes.fromhex(text))
                return bytes(data)
            except BaseException:
                self.failed = True
                raise

    async def exchange(self, raw):
        task = asyncio.create_task(asyncio.to_thread(self._exchange, raw))
        self._pending.add(task)
        try:
            return await asyncio.shield(task)
        except BaseException:
            self.failed = True
            raise
        finally:
            if task.done():
                if not task.cancelled():
                    task.exception()
                self._pending.discard(task)

    async def close(self):
        # Drain the bounded root operation before killing/collecting its cohort.
        # Shield teardown from repeated caller cancellation; retain its task.
        if not hasattr(self, '_closing'):
            self._closing = asyncio.create_task(self._close())
        return await asyncio.shield(self._closing)

    async def _close(self):
        if self._pending:
            await asyncio.gather(*tuple(self._pending), return_exceptions=True)
        if self.episode is not None:
            return await asyncio.to_thread(self.runtime.finish_episode, self.episode)
        return await asyncio.to_thread(self.runtime.stop)
