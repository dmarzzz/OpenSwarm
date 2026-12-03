"""Scoped follower-box Unix RPC bridge to one pinned, immutable world source.

This is a transport seam, not a distributed supervisor. The owner must observe
loss_event, stop local guest/model admission and prove teardown independently.
No world administration, retry, promotion or resource acquisition occurs here.
"""
from __future__ import annotations

import asyncio
import hashlib
from pathlib import Path
import ssl
import time
from types import MappingProxyType

from .distributed_contract import GameContract
from .guest_executor import _drain
from .mtls import MTLSRemote, TLSFiles, TransportLost, _pem
from .replication import _head
from .sequencer import RunClosed
from .services import Access, WorldRemote, WorldService


class _BridgeListener(WorldService):
    """Abort owned local transports before draining cancelled remote calls."""
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.writers = set()
        self.closing = False

    def _connected(self, reader, writer):
        if self.closing:
            writer.transport.abort()
            return
        self.writers.add(writer)
        super()._connected(reader, writer)
        if writer.is_closing():
            self.writers.discard(writer)

    async def _serve(self, reader, writer, uid):
        try:
            await super()._serve(reader, writer, uid)
        finally:
            self.writers.discard(writer)

    async def close(self):
        self.closing = True
        if self.server is not None:
            self.server.close()
        # A local reader that never consumes a response must not hold shutdown
        # in StreamWriter.wait_closed after the dispatch task is cancelled.
        for writer in tuple(self.writers):
            writer.transport.abort()
        await super().close()


class BetaWorldBridge(WorldRemote):
    """WorldRemote-compatible facade; local grants authenticate kernel UIDs.

    start() verifies a read-only source probe before opening its Unix socket.
    enable_actions() is an explicit local supervisor decision, not evidence of
    a two-box ready barrier. Probe failure permanently seals this instance.
    """
    def __init__(self, contract: GameContract, box: str, files: TLSFiles, path: Path,
                 access: dict[int, Access], *, connection_limit=256):
        if type(contract) is not GameContract:
            raise ValueError("bridge requires an immutable validated game contract")
        assignment = contract.box(box)
        if assignment.name == contract.source_box:
            raise ValueError("a source box cannot create its own follower bridge")
        if type(access) is not dict or not access:
            raise ValueError("bridge requires explicit local service grants")
        for grant in access.values():
            if type(grant) is not Access or type(grant.agents) is not frozenset \
                    or type(grant.administrative) is not bool or grant.administrative \
                    or type(grant.replication) is not bool \
                    or not grant.agents <= assignment.agents \
                    or grant.replication and grant.agents:
                raise ValueError("bridge grants separate follower agents/replication and never administration")
        leaf = ssl.PEM_cert_to_DER_cert(_pem(files.certificate))
        if hashlib.sha256(leaf).hexdigest() != assignment.certificate_sha256:
            raise PermissionError("bridge client leaf differs from the game contract")
        self.contract, self.box, self.path = contract, box, path
        self.agent_set = assignment.agents
        self.remote = MTLSRemote(contract.source_address, contract.source_port, contract.game,
            box, files, contract.source_pin, agents=assignment.agents, source_id=contract.source_id)
        self.listener = _BridgeListener(self, path, access, connection_limit=connection_limit)
        self.listener.access = MappingProxyType(dict(access))
        self.loss_event = asyncio.Event()
        self.loss_reason = None
        self.started = self.closing = self.closed = self.actions_enabled = False
        self._start_claimed = False
        self._watcher = self._close_task = None
        self._calls = set()
        self._epoch = None
        self._probes = 0
        self._last_probe_elapsed = None
        self._source_state = None
        self._admission_claimed = False

    def _lose(self, reason):
        if self.loss_reason is None:
            self.loss_reason = reason
            self.actions_enabled = False
            # Publish loss before draining network cancellation. A TLS peer may
            # consume up to one further second of shutdown; no lease depends on
            # waiting for that peer. The supervisor owns the separate VM stop.
            self.loss_event.set()
            for task in tuple(self._calls):
                if task is not asyncio.current_task():
                    task.cancel()

    def _healthy(self):
        if not self.started or self.closing or self.loss_reason is not None:
            raise RunClosed("follower bridge is not live; action outcome may be unknown")

    def _check_head(self, head):
        _head(head, self.contract.world())
        if head["source_id"] != self.contract.source_id:
            raise TransportLost("source journal identity differs from the game contract")

    async def _probe(self):
        health = await self.remote.health()
        if type(health) is not dict or set(health) != {"ok", "protocol", "state"} \
                or health["ok"] is not True or health["protocol"] != "openswarm-http-v0" \
                or health["state"] not in {"waiting", "open", "closed"}:
            raise RunClosed("source health is not valid")
        self._check_head(await self.remote.replication_head())
        self._source_state = health["state"]

    async def _bounded_probe(self):
        probe = asyncio.create_task(self._probe())
        try:
            remaining = self.contract.max_lifetime_seconds - (time.monotonic() - self._epoch)
            if remaining <= 0:
                self._lose("lifetime-expired")
                raise RunClosed("follower bridge lifetime expired")
            done, _ = await asyncio.wait((probe,), timeout=min(
                self.contract.probe_deadline_seconds, remaining))
            if not done:
                self._lose("lifetime-expired" if remaining <= self.contract.probe_deadline_seconds
                           else "source-probe-deadline")
                raise RunClosed("follower source probe exceeded its deadline")
            probe.result()
            self._probes += 1
            self._last_probe_elapsed = time.monotonic() - self._epoch
        except asyncio.CancelledError:
            raise
        except Exception:
            self._lose("source-probe-failed")
            raise
        finally:
            probe.cancel()
            # Repeated cancellation must not interrupt the owned TLS close.
            await _drain(asyncio.gather(probe, return_exceptions=True))

    async def start(self):
        if self._start_claimed or self.closing:
            raise RuntimeError("bridge may be started only once")
        self._start_claimed = True
        self._epoch = time.monotonic()
        try:
            await self._bounded_probe()
            await self.listener.start()
            self.started = True
            self._watcher = asyncio.create_task(self._watch())
            return self
        except BaseException:
            await self.close()
            raise

    def enable_actions(self, contract_digest):
        self._healthy()
        if type(contract_digest) is not str or contract_digest != self.contract.digest:
            raise PermissionError("action admission requires the exact local game contract")
        if self._admission_claimed or self._source_state == "closed":
            raise RunClosed("follower action admission cannot reopen")
        self._admission_claimed = True
        self.actions_enabled = True

    async def _watch(self):
        try:
            while not self.closing and self.loss_reason is None:
                remaining = self.contract.max_lifetime_seconds - (time.monotonic() - self._epoch)
                await asyncio.sleep(max(0, min(self.contract.probe_interval_seconds, remaining)))
                await self._bounded_probe()
        except asyncio.CancelledError:
            raise
        except Exception:
            self._lose("source-probe-failed")

    async def _call(self, operation, agent=None, **params):
        # Fixed local and remote dispatchers also enforce these capabilities.
        # Keep direct calls on the facade from acquiring administrative methods
        # inherited from WorldRemote, or accepting a foreign replica source.
        if operation in {"open", "tick", "finish"}:
            raise PermissionError("follower bridge has no world administration")
        if operation not in {"health", "rules", "describe", "view", "act", "messages", "wait",
                             "replication_head", "replication_page"}:
            raise ValueError("unknown follower operation")
        if operation in {"view", "act", "messages", "wait"} and agent not in self.agent_set:
            raise PermissionError("agent is outside this box's assignment")
        if operation == "replication_page" and params.get("source_id") != self.contract.source_id:
            raise PermissionError("foreign replica source is not granted")
        self._healthy()
        if operation == "act" and not self.actions_enabled:
            raise RunClosed("follower action admission is not enabled")
        task = asyncio.current_task()
        self._calls.add(task)
        try:
            # Fits the local dispatcher's 30s bound, including TLS cleanup;
            # long polls remain independently bounded to 25s by the source.
            async with asyncio.timeout(28):
                result = await self.remote._call(operation, agent, **params)
            if operation == "replication_head":
                try:
                    self._check_head(result)
                except ValueError:
                    self._lose("source-head-invalid")
                    raise RunClosed("source returned an invalid replication head") from None
            self._healthy()
            return result
        except asyncio.CancelledError:
            if operation == "act":
                self._lose("action-cancelled-unknown")
            if self.loss_reason is not None:
                raise RunClosed("bridge lost; action outcome may be unknown") from None
            raise
        except (TransportLost, OSError, TimeoutError, PermissionError):
            self._lose("source-call-failed")
            raise RunClosed("bridge call failed; action outcome may be unknown") from None
        except RunClosed:
            if operation == "act":
                # A verified refusal from a normally closed source is not a
                # lost response. Seal actions while preserving final reads.
                self.actions_enabled = False
            elif not self.closing:
                self._lose("source-read-refused")
            raise
        finally:
            self._calls.discard(task)

    def evidence(self):
        """Nonsecret local facts; these do not assert guest death or replay."""
        return {"protocol": "openswarm.beta-world-bridge.v1", "game": self.contract.game,
            "box": self.box, "contract_sha256": self.contract.digest,
            "source_id": self.contract.source_id, "world_sha256": self.contract.world_digest,
            "server_certificate_sha256": self.contract.source_pin,
            "client_certificate_sha256": self.contract.box(self.box).certificate_sha256,
            "agents": sorted(self.agent_set), "started": self.started, "closed": self.closed,
            "actions_enabled": self.actions_enabled, "loss_reason": self.loss_reason,
            "verified_probes": self._probes, "last_probe_elapsed_seconds": self._last_probe_elapsed,
            "source_state": self._source_state,
            "grants": [{"uid": uid, "agents": sorted(grant.agents), "replication": grant.replication,
                        "administrative": False} for uid, grant in sorted(self.listener.access.items())]}

    async def _close(self):
        if self._watcher is not None:
            self._watcher.cancel()
        await self.listener.close()
        calls = tuple(self._calls)
        for task in calls:
            task.cancel()
        await asyncio.gather(*calls, return_exceptions=True)
        if self._watcher is not None:
            await asyncio.gather(self._watcher, return_exceptions=True)
        self.closed = True

    async def close(self):
        self.closing = True
        self.actions_enabled = False
        if self._close_task is None:
            self._close_task = asyncio.create_task(self._close())
        try:
            await asyncio.shield(self._close_task)
        except asyncio.CancelledError:
            await _drain(self._close_task)
            raise
