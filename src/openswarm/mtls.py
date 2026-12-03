"""Game-scoped mTLS world/replica transport; Unix RPC remains the local default."""
from __future__ import annotations

import asyncio
from dataclasses import dataclass
import hashlib
import ipaddress
import os
from pathlib import Path
import re
import secrets
import socket
import ssl
import stat
import time
from types import MappingProxyType

from .journal import encode
from .replay import _decode, _validate_json
from .sequencer import RunClosed
from .services import Access, ERRORS, PROTOCOL as WORLD_PROTOCOL, WorldRemote, WorldService

PROTOCOL = "openswarm.world-mtls.v1"
REQUEST_LIMIT, RESPONSE_LIMIT = 32768, (1 << 20) + 1024
_NAME = re.compile(r"[a-z0-9][a-z0-9-]{0,39}")
_HASH = re.compile(r"[0-9a-f]{64}")


class TransportLost(RunClosed):
    """No verified semantic response; a submitted action may have committed."""


def _name(value):
    if type(value) is not str or not _NAME.fullmatch(value):
        raise ValueError("game and box names must be bounded identifiers")
    return value


def _address(value):
    if type(value) is not str:
        raise ValueError("transport address must be an IPv4 literal")
    ip = ipaddress.IPv4Address(value)
    if ip.is_unspecified or ip.is_multicast or str(ip) != value:
        raise ValueError("transport address must be a specific IPv4 literal")
    return value


def _pin(value):
    if type(value) is not str or not _HASH.fullmatch(value):
        raise ValueError("certificate pin must be a SHA256 digest")
    return value


def identity_uri(game, box=None):
    return f"urn:openswarm:game:{_name(game)}:" + ("server" if box is None else "box:" + _name(box))


def _pem(path: Path, *, private=False):
    if not path.is_absolute():
        raise ValueError("TLS material requires explicit absolute paths")
    for parent in (path.parent, *path.parent.parents):
        info = parent.lstat()
        trusted_tmp = parent in {Path("/tmp"), Path("/private/tmp")} and info.st_uid == 0 \
            and stat.S_ISDIR(info.st_mode) and info.st_mode & stat.S_ISVTX
        if not trusted_tmp and (not stat.S_ISDIR(info.st_mode) or info.st_uid not in {0, os.geteuid()}
                                or info.st_mode & 0o022):
            raise PermissionError("untrusted TLS material ancestor")
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid not in {0, os.geteuid()} or info.st_nlink != 1 \
                or info.st_size > 65536 or info.st_mode & (0o077 if private else 0o022):
            raise PermissionError("TLS material ownership, mode or file type is invalid")
        return os.read(fd, 65537).decode("ascii")
    finally:
        os.close(fd)


@dataclass(frozen=True)
class TLSFiles:
    ca: Path
    certificate: Path
    private_key: Path

    def context(self, *, server: bool):
        authority = _pem(self.ca)
        _pem(self.certificate)
        _pem(self.private_key, private=True)
        # Construct directly: never honor an ambient SSLKEYLOGFILE or system CAs.
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER if server else ssl.PROTOCOL_TLS_CLIENT)
        context.minimum_version = context.maximum_version = ssl.TLSVersion.TLSv1_3
        context.verify_mode = ssl.CERT_REQUIRED
        context.verify_flags = ssl.VERIFY_X509_STRICT
        context.load_verify_locations(cadata=authority)
        def no_password_prompt():
            raise ValueError("encrypted TLS keys require a separate trusted secret loader")
        context.load_cert_chain(self.certificate, self.private_key, password=no_password_prompt)
        context.options |= ssl.OP_NO_TICKET
        if server:
            context.num_tickets = 0
        return context


@dataclass(frozen=True)
class BoxGrant:
    box: str
    certificate_sha256: str
    peer_address: str
    agents: frozenset[str]
    replication: bool = False

    def __post_init__(self):
        _name(self.box)
        _pin(self.certificate_sha256)
        _address(self.peer_address)
        if type(self.agents) is not frozenset or type(self.replication) is not bool or any(
                type(agent) is not str or not re.fullmatch(re.escape(self.box) + r"/[a-z0-9-]{1,40}", agent)
                for agent in self.agents):
            raise ValueError("a box may speak only for its own agent namespace")


def _peer(writer, pin, uri):
    tls = writer.get_extra_info("ssl_object")
    if tls is None or tls.version() != "TLSv1.3" \
            or hashlib.sha256(tls.getpeercert(binary_form=True)).hexdigest() != pin \
            or {value for kind, value in tls.getpeercert().get("subjectAltName", ())
                if kind == "URI"} != {uri}:
        raise PermissionError("TLS peer pin or game identity mismatch")


async def _close(writer):
    writer.close()
    try:
        async with asyncio.timeout(1):
            await writer.wait_closed()
    except (OSError, TimeoutError):
        writer.transport.abort()


class MTLSWorldService:
    def __init__(self, sequencer, game: str, files: TLSFiles, grants: tuple[BoxGrant, ...], *,
                 required_boxes: frozenset[str], loss_seconds=10, connection_limit=128,
                 per_address_limit=64, source_id=None):
        self.game = _name(game)
        self.source_id = None if source_id is None else _pin(source_id)
        self._source_journal = None if source_id is None else sequencer.journal
        if self.source_id is not None and sequencer.journal.replication.identity["source_id"] != self.source_id:
            raise ValueError("configured transport source differs from its journal")
        if type(grants) is not tuple or not 1 <= len(grants) <= 1000 \
                or any(not isinstance(grant, BoxGrant) for grant in grants) \
                or len({g.box for g in grants}) != len(grants) \
                or len({g.certificate_sha256 for g in grants}) != len(grants):
            raise ValueError("box identities and certificate pins must be unique")
        if type(required_boxes) is not frozenset or not required_boxes \
                or not required_boxes <= {grant.box for grant in grants}:
            raise ValueError("loss policy requires explicit designated boxes")
        if type(loss_seconds) not in {int, float} or not .1 <= loss_seconds <= 300 \
                or type(connection_limit) is not int or not 1 <= connection_limit <= 256 \
                or type(per_address_limit) is not int or not 1 <= per_address_limit <= connection_limit:
            raise ValueError("invalid transport or loss-policy bounds")
        self.files, self.sequencer = files, sequencer
        self.grants = MappingProxyType({g.certificate_sha256: (i, g) for i, g in enumerate(grants)})
        access = {i: Access(g.agents, False, g.replication) for i, g in enumerate(grants)}
        self.dispatcher = WorldService(sequencer, Path("/unused-mtls-dispatcher"), access)
        self.dispatcher.access = MappingProxyType(access)
        self.required_boxes, self.loss_seconds = required_boxes, loss_seconds
        self.connection_limit, self.per_address_limit = connection_limit, per_address_limit
        self.tasks, self.counts, self.seen = set(), {}, {}
        self.socket = self.acceptor = self.watcher = None
        self.closing = self.armed = False
        self.lost_box = self.loss_error = None
        self.loss_event = asyncio.Event()
        self._loss_lock = asyncio.Lock()

    def _check_source(self):
        # A live service's sequencer/journal is immutable. Replacement requires
        # a new service and contract, even if a caller copied the old ID.
        if self.source_id is not None and (
                self.sequencer.journal is not self._source_journal
                or self.dispatcher.sequencer is not self.sequencer
                or self._source_journal.replication.identity["source_id"] != self.source_id):
            raise PermissionError("transport journal changed during its lifetime")

    async def start(self, host, port):
        _address(host)
        if type(port) is not int or not 0 <= port <= 65535 or self.socket is not None:
            raise ValueError("invalid listener port or duplicate start")
        self.context = self.files.context(server=True)
        listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        listener.setblocking(False)
        try:
            listener.bind((host, port))
            listener.listen(self.connection_limit)
        except BaseException:
            listener.close()
            raise
        self.socket = listener
        self.port = listener.getsockname()[1]
        self.acceptor = asyncio.create_task(self._accept())
        self.watcher = asyncio.create_task(self._watch())
        return self

    async def _accept(self):
        allowed = {grant.peer_address for _, grant in self.grants.values()}
        loop = asyncio.get_running_loop()
        while not self.closing:
            channel, (address, _) = await loop.sock_accept(self.socket)
            if address not in allowed or len(self.tasks) >= self.connection_limit \
                    or self.counts.get(address, 0) >= self.per_address_limit:
                channel.close()
                continue
            channel.setblocking(False)
            self.counts[address] = self.counts.get(address, 0) + 1
            task = asyncio.create_task(self._handshake(channel, address))
            self.tasks.add(task)
            def finished(done, peer=address):
                self.tasks.discard(done)
                self.counts[peer] -= 1
                if not done.cancelled():
                    done.exception()
            task.add_done_callback(finished)

    async def _handshake(self, channel, address):
        writer = None
        try:
            loop = asyncio.get_running_loop()
            reader = asyncio.StreamReader(limit=REQUEST_LIMIT)
            protocol = asyncio.StreamReaderProtocol(reader)
            transport, _ = await loop.connect_accepted_socket(lambda: protocol, channel, ssl=self.context,
                ssl_handshake_timeout=2, ssl_shutdown_timeout=1)
            writer = asyncio.StreamWriter(transport, protocol, reader, loop)
            tls = writer.get_extra_info("ssl_object")
            pin = hashlib.sha256(tls.getpeercert(binary_form=True)).hexdigest()
            if pin not in self.grants:
                raise PermissionError("certificate has no game capability")
            principal, grant = self.grants[pin]
            _peer(writer, pin, identity_uri(self.game, grant.box))
            if grant.peer_address != address:
                raise PermissionError("box certificate source address differs")
            async with asyncio.timeout(2):
                raw = await reader.readline()
            if len(raw) > REQUEST_LIMIT or not raw.endswith(b"\n"):
                raise ValueError("incomplete or oversized transport request")
            envelope = _decode(raw)
            _validate_json(envelope, max_nodes=8192, max_text_chars=REQUEST_LIMIT)
            fields = {"protocol", "game", "nonce", "request"}
            if self.source_id is not None:
                fields.add("source_id")
            if type(envelope) is not dict or set(envelope) != fields \
                    or envelope["protocol"] != PROTOCOL or envelope["game"] != self.game \
                    or type(envelope["nonce"]) is not str or not re.fullmatch(r"[0-9a-f]{32}", envelope["nonce"]):
                raise PermissionError("transport game or envelope differs")
            if self.source_id is not None and envelope["source_id"] != self.source_id:
                raise PermissionError("transport journal identity differs")
            self._check_source()
            await self._expire()
            self._check_source()
            self.seen[grant.box] = time.monotonic()
            request = envelope["request"]
            try:
                if type(request) is dict and request.get("operation") in {"act", "open", "tick"}:
                    if self.lost_box is not None:
                        raise RunClosed("designated box lost; game is closed")
                    if not self.armed:
                        raise RunClosed("designated box loss policy is not armed")
                # Complete a dispatched mutation even if its reply is lost.
                # Sequencer ordering/fsync remains the only action authority.
                async with asyncio.timeout(30):
                    self._check_source()
                    result = await self.dispatcher.dispatch(request, principal)
                reply = {"ok": True, "result": result}
            except tuple(ERRORS.values()) as error:
                reply = {"ok": False, "error": type(error).__name__, "message": str(error)[:512]}
            binding = {} if self.source_id is None else {"source_id": self.source_id}
            await self._send(writer, {"protocol": PROTOCOL, "game": self.game,
                                      "nonce": envelope["nonce"], **binding, **reply})
        except (OSError, ValueError, RuntimeError, TimeoutError):
            pass
        finally:
            if writer is not None:
                await _close(writer)
            else:
                channel.close()

    async def _send(self, writer, value):
        raw = encode(value)
        if len(raw) > RESPONSE_LIMIT:
            raise OverflowError("transport response exceeds its bound")
        writer.write(raw)
        async with asyncio.timeout(2):
            await writer.drain()

    def arm_loss_policy(self):
        if self.armed or self.closing or self.lost_box is not None \
                or not self.required_boxes <= set(self.seen):
            raise RuntimeError("every designated box must authenticate before arming")
        if any(time.monotonic() - self.seen[box] >= self.loss_seconds for box in self.required_boxes):
            raise RuntimeError("designated box heartbeat already expired")
        self.armed = True

    async def _lose(self, box):
        async with self._loss_lock:
            if self.lost_box is not None:
                return
            self.lost_box = box
            try:
                await self.sequencer.finish("box-loss:" + box)
            except Exception as error:
                self.loss_error = type(error).__name__
            finally:
                self.loss_event.set()  # Supervisor must stop guest cohorts.

    async def _expire(self):
        if self.armed and self.lost_box is None:
            for box in sorted(self.required_boxes):
                if time.monotonic() - self.seen[box] >= self.loss_seconds:
                    await self._lose(box)
                    break

    async def _watch(self):
        try:
            while not self.closing:
                await self._expire()
                await asyncio.sleep(min(.1, self.loss_seconds / 4))
        except Exception:
            await self._lose("watch-failed")

    async def close(self):
        self.closing = True
        try:
            if self.armed and self.lost_box is None:
                try:
                    closed = (await self.sequencer.health())["state"] == "closed"
                except Exception:
                    closed = False
                if not closed:
                    await self._lose("transport-closed")
        finally:
            for task in (self.acceptor, self.watcher):
                if task is not None:
                    task.cancel()
            await asyncio.gather(*(t for t in (self.acceptor, self.watcher) if t is not None), return_exceptions=True)
            if self.socket is not None:
                self.socket.close()
            await asyncio.gather(*tuple(self.tasks), return_exceptions=True)


class MTLSRemote(WorldRemote):
    """Same fixed world/replica API, one fresh authenticated request, no retries."""
    def __init__(self, host, port, game, box, files: TLSFiles, server_pin, *, agents=(), source_id=None):
        self.host, self.port, self.game, self.box = _address(host), port, _name(game), _name(box)
        if type(port) is not int or not 1 <= port <= 65535:
            raise ValueError("invalid remote port")
        self.server_pin = _pin(server_pin)
        self.source_id = None if source_id is None else _pin(source_id)
        self.agent_set = frozenset(agents)
        if any(type(a) is not str or not a.startswith(box + "/") for a in self.agent_set):
            raise ValueError("remote agent namespace differs from its box")
        self.context = files.context(server=False)

    async def _call(self, operation, agent=None, **params):
        nonce = secrets.token_hex(16)
        binding = {} if self.source_id is None else {"source_id": self.source_id}
        raw = encode({"protocol": PROTOCOL, "game": self.game, "nonce": nonce, **binding,
                      "request": {"protocol": WORLD_PROTOCOL, "operation": operation,
                                  "agent": agent, "params": params}})
        if len(raw) > REQUEST_LIMIT:
            raise ValueError("transport request exceeds its bound")
        writer = None
        try:
            async with asyncio.timeout(35):
                reader, writer = await asyncio.open_connection(self.host, self.port, ssl=self.context,
                    server_hostname="openswarm-" + self.game + ".internal", limit=RESPONSE_LIMIT,
                    ssl_handshake_timeout=2, ssl_shutdown_timeout=1)
                _peer(writer, self.server_pin, identity_uri(self.game))
                writer.write(raw)
                await writer.drain()
                raw_reply = await reader.readline()
                if len(raw_reply) > RESPONSE_LIMIT or not raw_reply.endswith(b"\n"):
                    raise TransportLost("transport response lost; action outcome may be unknown")
                reply = _decode(raw_reply)
                _validate_json(reply, max_nodes=100000, max_text_chars=RESPONSE_LIMIT)
                if type(reply) is not dict or reply.get("protocol") != PROTOCOL \
                        or reply.get("game") != self.game or reply.get("nonce") != nonce \
                        or type(reply.get("ok")) is not bool:
                    raise TransportLost("transport response identity differs")
                base = {"protocol", "game", "nonce", "ok"}
                if self.source_id is not None:
                    base.add("source_id")
                    if reply.get("source_id") != self.source_id:
                        raise TransportLost("transport response journal identity differs")
                if reply["ok"] and set(reply) == base | {"result"}:
                    return reply["result"]
                if not reply["ok"] and set(reply) == base | {"error", "message"} \
                        and type(reply["error"]) is str and reply["error"] in ERRORS \
                        and type(reply["message"]) is str:
                    remote_error = ERRORS[reply["error"]](reply["message"])
                else:
                    raise TransportLost("invalid transport response")
        except PermissionError:
            raise
        except (OSError, TimeoutError, ValueError) as error:
            raise TransportLost("authenticated transport failed; action outcome may be unknown") from error
        finally:
            if writer is not None:
                await _close(writer)
        raise remote_error

    async def heartbeats(self, stopped: asyncio.Event, *, interval=1):
        if type(interval) not in {int, float} or not .05 <= interval <= 60:
            raise ValueError("invalid heartbeat interval")
        while not stopped.is_set():
            await self.health()
            try:
                await asyncio.wait_for(stopped.wait(), interval)
            except TimeoutError:
                pass
