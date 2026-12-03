"""Four bounded external Data API readers. Transport evidence never accepts a trial."""

from __future__ import annotations

import asyncio
from dataclasses import asdict, dataclass
import hashlib
import ipaddress
import json
import math
import os
from pathlib import Path
import re
import socket
import time
from urllib.parse import urlsplit

from .protocol import Refused, Stream, chunks, headers


ROLES = ("regular-1", "regular-2", "reconnect", "slow")


async def within(awaitable, seconds):
    """Own and reap each I/O task, including completion concurrent with cancellation.

    Older Python wait_for can swallow cancellation when its child completes in
    the same loop turn. Explicit ownership keeps all four readers cancellable.
    """
    task = asyncio.ensure_future(awaitable)
    try:
        done, _ = await asyncio.wait((task,), timeout=seconds)
        if not done:
            raise asyncio.TimeoutError
        return task.result()
    finally:
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False).encode() + b"\n"


@dataclass(frozen=True)
class Settings:
    """Frozen load bounds; endpoint/run identity is separate from paired settings."""

    duration_s: float = 30
    connection_timeout_s: float = 30
    idle_timeout_s: float = 20
    reconnect_s: float = 2
    slow_read_delay_s: float = 0.1
    max_requests: int = 128
    max_body_bytes: int = 64 * 1024 * 1024
    max_response_bytes: int = 16 * 1024 * 1024
    read_bytes: int = 4096
    max_frame_bytes: int = 1024 * 1024
    receive_buffer_bytes: int = 16384

    def __post_init__(self):
        for name in ("duration_s", "connection_timeout_s", "idle_timeout_s", "reconnect_s",
                     "slow_read_delay_s"):
            value = getattr(self, name)
            if type(value) not in (int, float) or not math.isfinite(value) or not 0 < value <= 600:
                raise Refused("INVALID_SETTINGS")
        bounds = {"max_requests": (4, 4096), "max_body_bytes": (1, 256 * 1024 * 1024),
                  "max_response_bytes": (1, 16 * 1024 * 1024), "read_bytes": (1, 65536),
                  "max_frame_bytes": (64, 1024 * 1024), "receive_buffer_bytes": (1024, 65536)}
        for name, (low, high) in bounds.items():
            if type(getattr(self, name)) is not int or not low <= getattr(self, name) <= high:
                raise Refused("INVALID_SETTINGS")

    def record(self):
        return {"schema": "openswarm.reader-settings/1", "roles": ROLES, **asdict(self)}

    def digest(self):
        return hashlib.sha256(canonical(self.record())).hexdigest()


def endpoint(url):
    """Only literal loopback HTTP through an existing tunnel; no auth, redirects or DNS."""
    try:
        value = urlsplit(url)
        address = ipaddress.ip_address(value.hostname or "")
        if (value.scheme != "http" or not address.is_loopback or value.username is not None
                or value.password is not None or value.path not in ("", "/")
                or value.query or value.fragment or not value.port):
            raise ValueError
        return str(address), value.port
    except ValueError as error:
        raise Refused("INVALID_LOOPBACK_ENDPOINT") from error


def save(path, value):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "wb") as output:
        output.write(canonical(value))
        output.flush()
        os.fsync(output.fileno())
    sync_directory(path.parent)


def sync_directory(path):
    fd = os.open(path, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


class Session:
    """Single-event-loop ownership makes shared admissions and byte reservations atomic."""

    def __init__(self, directory, settings, ready):
        self.settings = settings
        self.offered = self.refused = self.requests = self.body_bytes = self.reserved_bytes = 0
        self.active = self.peak_active = 0
        self.open_connections = self.peak_connections = 0
        self.closing = set()
        self.established = set()
        self.ready = ready
        self.all_established_ns = None
        self.dispatched = 0
        self.failure = None
        self.stop = asyncio.Event()
        self.started_ns = time.monotonic_ns()
        self.deadline = asyncio.get_running_loop().time() + settings.duration_s
        self.log = os.open(directory / "requests.jsonl", os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        try:
            sync_directory(directory)
        except OSError:
            os.close(self.log)
            raise
        self.seq = 0

    def record(self, **row):
        self.seq += 1
        raw = canonical({"seq": self.seq, "elapsed_ns": time.monotonic_ns() - self.started_ns, **row})
        if len(raw) > 4096 or os.write(self.log, raw) != len(raw):
            raise OSError("reader evidence write failed")
        os.fsync(self.log)

    def fail(self, code):
        if self.failure is None:
            self.failure = code
        self.stop.set()


class BodyReader:
    """Reserve shared read capacity before awaiting; no four-reader cap overshoot."""

    def __init__(self, reader, session, state):
        self.reader, self.session, self.state = reader, session, state
        self.bytes = 0

    def __getattr__(self, name):
        return getattr(self.reader, name)

    async def read(self, size):
        session = self.session
        available = session.settings.max_body_bytes - session.body_bytes - session.reserved_bytes
        remaining = session.settings.max_response_bytes - self.bytes
        if available <= 0 or remaining <= 0:
            raise Refused("GLOBAL_BODY_LIMIT" if available <= 0 else "RESPONSE_BODY_LIMIT")
        amount = min(size, available, remaining)
        session.reserved_bytes += amount
        try:
            data = await self.reader.read(amount)
            self.bytes += len(data)
            session.body_bytes += len(data)
            self.state["body_bytes"] += len(data)
            return data
        finally:
            session.reserved_bytes -= amount


async def connection(session, state, host, port, rid):
    settings = session.settings
    if session.stop.is_set() or asyncio.get_running_loop().time() >= session.deadline:
        session.stop.set()
        return
    session.offered += 1
    state["offered"] += 1
    if session.requests >= settings.max_requests:
        session.refused += 1
        state["refused"] += 1
        session.record(event="request_refused", offer=session.offered, reader=state["reader"],
                       code="REQUEST_BUDGET", cursor=state["cursor"])
        raise Refused("REQUEST_BUDGET")
    session.requests += 1
    number = session.requests
    session.record(event="request_admitted", request=number, reader=state["reader"],
                   cursor=state["cursor"])
    state["requests"] += 1
    writer = None
    stream = Stream(state, rid, settings.max_frame_bytes)
    terminal = "cancelled"
    dispatched = False
    started = time.monotonic_ns()
    connection_deadline = asyncio.get_running_loop().time() + settings.connection_timeout_s
    starting_bytes = state["body_bytes"]
    pacing = state["reader"] == "slow"
    planned = state["reader"] == "reconnect"

    def check_deadline():
        if asyncio.get_running_loop().time() >= min(connection_deadline, session.deadline):
            raise asyncio.TimeoutError
        if session.stop.is_set():
            raise asyncio.CancelledError

    async def consume():
        nonlocal writer, dispatched
        # Admission fsync and other readers can consume the remaining duration.
        # A retained reservation never authorizes dispatch after its deadline.
        check_deadline()
        reader, writer = await asyncio.open_connection(host, port, limit=16384)
        session.open_connections += 1
        session.peak_connections = max(session.peak_connections, session.open_connections)
        # The connection may resume after the deadline, in the same loop turn
        # as the timer. Never queue GET merely because connect succeeded.
        check_deadline()
        sock = writer.get_extra_info("socket")
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, settings.receive_buffer_bytes)
        state["receive_buffer_actual"] = sock.getsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF)
        authority = f"[{host}]:{port}" if ":" in host else f"{host}:{port}"
        check_deadline()
        writer.write((f"GET /v1/runs/{rid}/stream HTTP/1.1\r\nHost: {authority}\r\n"
                      f"Last-Event-ID: {state['cursor']}\r\nAccept: text/event-stream\r\n"
                      f"User-Agent: openswarm-perf/{state['reader']}\r\nConnection: close\r\n\r\n").encode())
        dispatched = True
        session.dispatched += 1
        state["dispatched"] += 1
        await writer.drain()
        try:
            count, framing = await within(headers(reader, 16384), settings.idle_timeout_s)
        except asyncio.TimeoutError:
            raise Refused("HEADER_TIMEOUT") from None
        state["validated_header_bytes"] += count
        body = chunks(BodyReader(reader, session, state), framing, settings.read_bytes)
        reconnect_at = None
        while True:
            check_deadline()
            if reconnect_at is not None and asyncio.get_running_loop().time() >= reconnect_at:
                return
            if pacing:
                # Delay consumption before each bounded body read. StreamReader
                # owns transport pause/resume as its finite buffer fills. Manual
                # resume would bypass its high-water state and defeat the bound.
                await asyncio.sleep(settings.slow_read_delay_s)
            check_deadline()
            try:
                timeout = settings.idle_timeout_s
                if reconnect_at is not None:
                    timeout = min(timeout, max(0, reconnect_at - asyncio.get_running_loop().time()))
                data = await within(body.__anext__(), timeout)
            except asyncio.TimeoutError:
                if reconnect_at is not None and asyncio.get_running_loop().time() >= reconnect_at:
                    return  # A planned cut starts after a valid hello, not before connection.
                raise Refused("IDLE_TIMEOUT") from None
            except StopAsyncIteration:
                raise Refused("TRUNCATED_SSE" if stream.partial() else "PEER_EOF") from None
            # Consumed payload bytes remain charged, but a late read cannot
            # advance the in-window cursor or claim an in-window hello.
            check_deadline()
            previous_hello = stream.hello
            stream.feed(data)
            if stream.hello and not previous_hello:
                if state["first_hello_ns"] is None:
                    state["first_hello_ns"] = time.monotonic_ns() - session.started_ns
                session.established.add(state["reader"])
                if len(session.established) == 4 and session.all_established_ns is None:
                    session.all_established_ns = time.monotonic_ns() - session.started_ns
                    session.record(event="readers_established", readers=4)
                    check_deadline()
                    if session.ready is not None:
                        session.ready.set()
            if planned and stream.hello and reconnect_at is None:
                reconnect_at = asyncio.get_running_loop().time() + settings.reconnect_s

    session.active += 1
    session.peak_active = max(session.peak_active, session.active)
    try:
        try:
            timeout = max(0, min(connection_deadline, session.deadline) - asyncio.get_running_loop().time())
            await within(consume(), timeout)
        except asyncio.TimeoutError:
            if session.deadline <= connection_deadline:
                terminal = "duration_cancel" if dispatched else "duration_unsent"
                session.stop.set()
                return
            raise Refused("CONNECTION_TIMEOUT") from None
        terminal = "planned_reconnect"
        state["reconnects"] += 1
    except asyncio.CancelledError:
        terminal = ("duration_cancel" if session.failure is None else "failure_cancel") if dispatched else "cancelled_unsent"
        raise
    except Refused as error:
        terminal = str(error)
        session.fail(terminal)
        raise
    except (OSError, asyncio.IncompleteReadError):
        terminal = "TRANSPORT_ERROR"
        session.fail(terminal)
        raise Refused(terminal) from None
    finally:
        owner = asyncio.current_task()
        session.closing.add(owner)
        session.established.discard(state["reader"])
        try:
            if writer is not None:
                # abort closes immediately; no unbounded TLS or peer-close wait.
                writer.transport.abort()
                try:
                    await within(writer.wait_closed(), 1)
                except (OSError, asyncio.TimeoutError):
                    session.fail("CONNECTION_CLOSE_UNCONFIRMED")
                session.open_connections -= 1
            session.active -= 1
            if stream.partial():
                state["partial_frames_discarded"] += 1
            state["terminals"][terminal] = state["terminals"].get(terminal, 0) + 1
            session.record(event="request_finished", request=number, reader=state["reader"],
                           terminal=terminal, elapsed_request_ns=time.monotonic_ns() - started,
                           cursor=state["cursor"], events=state["events"], gaps=state["gaps"],
                           skipped_events=state["skipped_events"], body_bytes=state["body_bytes"],
                           response_body_bytes=state["body_bytes"] - starting_bytes,
                           dispatched=dispatched,
                           partial=stream.partial())
        finally:
            session.closing.remove(owner)


async def run_readers(url: str, rid: str, directory: Path, settings: Settings = Settings(), *, ready=None):
    """Retain settings/admissions/result under a new directory, including failed attempts.

    Completion means the requested transport-load duration ran and every local
    connection closed. It never establishes run correctness or native acceptance.
    """
    host, port = endpoint(url)
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]{0,127}", rid):
        raise Refused("INVALID_RUN_ID")
    directory = Path(directory)
    directory.mkdir(mode=0o700, exist_ok=False)
    sync_directory(directory.parent)
    save(directory / "settings.json", {"settings": settings.record(), "sha256": settings.digest(),
                                      "target": {"host": host, "port": port, "rid": rid}})
    session = Session(directory, settings, ready)
    states = [{"reader": role, "cursor": 0, "events": 0, "hellos": 0, "comments": 0,
               "gaps": 0, "snapshots": 0, "skipped_events": 0, "requests": 0, "reconnects": 0,
               "offered": 0, "refused": 0,
               "dispatched": 0, "first_hello_ns": None,
               "body_bytes": 0, "validated_header_bytes": 0, "head_last_hello": None,
               "partial_frames_discarded": 0, "receive_buffer_actual": None, "terminals": {}}
              for role in ROLES]

    async def worker(state):
        try:
            while not session.stop.is_set():
                await connection(session, state, host, port, rid)
        except Refused as error:
            session.fail(str(error))
        except Exception:
            session.fail("LOCAL_READER_FAILURE")

    tasks = [asyncio.create_task(worker(state)) for state in states]
    elapsed = False
    cancelled = False
    try:
        try:
            await within(session.stop.wait(), max(0, session.deadline - asyncio.get_running_loop().time()))
            elapsed = asyncio.get_running_loop().time() >= session.deadline
        except asyncio.TimeoutError:
            elapsed = True
        except asyncio.CancelledError:
            cancelled = True
            session.fail("EXTERNAL_CANCELLED")
        finally:
            session.stop.set()
            for task in tasks:
                # A peer failure can wake this coordinator while another worker
                # is already closing. Do not interrupt its bounded final receipt.
                if task not in session.closing:
                    task.cancel()
            shutdown = asyncio.gather(*tasks, return_exceptions=True)
            while not shutdown.done():
                try:
                    await asyncio.shield(shutdown)
                except asyncio.CancelledError:
                    # Cancellation can arrive after the duration has ended,
                    # while bounded close/readback receipts are being retained.
                    cancelled = True
                    session.fail("EXTERNAL_CANCELLED")
            outcomes = shutdown.result()
            if any(isinstance(value, Exception) for value in outcomes):
                session.fail("LOCAL_READER_FAILURE")
        if session.all_established_ns is None:
            session.fail("READER_NOT_ESTABLISHED")
        complete = elapsed and session.failure is None and session.active == 0 and session.open_connections == 0
        result = {"schema": "openswarm.reader-result/1", "scope": "provider_transport_load",
                  "settings_sha256": settings.digest(), "load_complete": complete,
                  "native_acceptance": False, "scored_evidence": False,
                  "failure": session.failure, "duration_elapsed": elapsed,
                  "elapsed_ns": time.monotonic_ns() - session.started_ns,
                  "offered": session.offered, "refused": session.refused,
                  "requests": session.requests, "body_bytes": session.body_bytes,
                  "dispatched": session.dispatched, "unsent": session.requests - session.dispatched,
                  "all_readers_established_ns": session.all_established_ns,
                  "body_byte_scope": "transfer-decoded SSE payload; excludes HTTP headers/chunk framing, TCP and prefetch",
                  "finished_requests": sum(sum(state["terminals"].values()) for state in states),
                  "peak_inflight_requests": session.peak_active, "requests_remaining": session.active,
                  "peak_connections": session.peak_connections, "connections_remaining": session.open_connections,
                  "readers": states}
        session.record(event="load_finished", complete=complete, failure=session.failure)
        save(directory / "result.json", result)
        if cancelled:
            raise asyncio.CancelledError
        return result
    finally:
        os.close(session.log)
