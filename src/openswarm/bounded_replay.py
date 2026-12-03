"""Resource-bounded verification of fixed, host-owned built-in recordings.

The caller supplies a trusted, admitted configuration. Recording bytes never
choose a module or executable. This is a resource boundary for trusted built-in
reducer code, not a sandbox for arbitrary Python. Linux is currently required:
Darwin's large pre-reserved mappings prevent the same absolute memory claim.
"""
from __future__ import annotations

import asyncio
import base64
import errno
import hashlib
import json
import math
import os
from pathlib import Path
import selectors
import stat
import subprocess
import sys
import threading
import time

CONFIG_BYTES = 1 << 20
REQUEST_BYTES = 2 << 20
EVIDENCE_BYTES = 64 << 20
OUTPUT_BYTES = 4096
MEMORY_BYTES = 512 << 20
CPU_SECONDS = 3
WALL_SECONDS = 10
FILES_LIMIT = 32
INPUT_LIMIT = 100_000
EVENT_LIMIT = 1_000_000
# Time is relative to the sequencer's open epoch. Permit bounded late teardown,
# not a sender-selected replay horizon independent of the admitted duration.
LATE_INPUT_MS = 60_000
FILES = ("arena-config.json", "run.json", "arena-inputs.jsonl",
         "arena-events.jsonl", "arena-final.json")
SCHEMA = "openswarm.bounded-replay.v1"


class VerificationError(ValueError):
    """No acknowledgement may be produced for this verification attempt."""


class VerificationCancelled(VerificationError):
    pass


def _expected(config):
    from .journal import encode
    from .replay import _validate_json
    from .sequencer import validate_config

    _validate_json(config, max_nodes=100_000, max_text_chars=CONFIG_BYTES)
    validated = validate_config(config)
    raw = encode(config)
    if len(raw) > CONFIG_BYTES:
        raise VerificationError("admitted configuration exceeds its byte bound")
    # Validate without rewriting the canonical bytes supplied by the contract.
    return raw, int(validated.get("durationS", 600) * 1000) + LATE_INPUT_MS


def _read(directory, name, maximum):
    fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_size > maximum:
            raise VerificationError("recording requires bounded regular files")
        raw = bytearray()
        while len(raw) <= maximum:
            part = os.read(fd, min(65536, maximum + 1 - len(raw)))
            if not part:
                break
            raw.extend(part)
        after = os.fstat(fd)
        if len(raw) > maximum or len(raw) != info.st_size or after.st_size != info.st_size:
            raise VerificationError("recording file changed or exceeded its bound")
        return bytes(raw)
    finally:
        os.close(fd)


def _limits():
    """Set and read back hard limits before opening any recording data."""
    if sys.platform != "linux":
        raise VerificationError("unsupported resource enforcement platform")
    import mmap
    import resource

    requested = {"RLIMIT_AS": MEMORY_BYTES, "RLIMIT_CPU": CPU_SECONDS,
                 "RLIMIT_FSIZE": 0, "RLIMIT_NOFILE": FILES_LIMIT, "RLIMIT_CORE": 0}
    actual = {}
    for name, value in requested.items():
        key = getattr(resource, name)
        resource.setrlimit(key, (value, value))
        limits = resource.getrlimit(key)
        if limits != (value, value):
            raise VerificationError("resource limit readback differs")
        actual[name] = list(limits)
    # Readback alone is insufficient on platforms that accept ignored limits.
    # Neither probe touches physical pages beyond the limit; both must refuse
    # the allocation before any attacker-selected replay input is processed.
    try:
        mapping = mmap.mmap(-1, MEMORY_BYTES)
    except OSError as error:
        if error.errno != errno.ENOMEM:
            raise VerificationError("memory mapping enforcement probe failed") from error
    else:
        mapping.close()
        raise VerificationError("address space limit was not enforced")
    try:
        allocation = bytearray(MEMORY_BYTES)
    except MemoryError:
        pass
    else:
        del allocation
        raise VerificationError("allocator memory limit was not enforced")
    return actual


def _lines(raw, maximum):
    from .replay import _decode

    if raw.count(b"\n") > maximum:
        raise VerificationError("recording exceeds its record count bound")
    values = [_decode(line) for line in raw.splitlines() if line.strip()]
    if len(values) > maximum:
        raise VerificationError("recording exceeds its record count bound")
    return values


def _replay(directory, expected, limits):
    from .replay import _decode
    from .worlds.engine import dumps
    from .worlds.replay import replay

    canonical, maximum_time = _expected(expected)
    config = _read(directory, FILES[0], CONFIG_BYTES)
    if config != canonical:
        raise VerificationError("recorded configuration differs from the admitted configuration")
    raw = {FILES[0]: config}
    used = len(config)
    for name in FILES[1:]:
        raw[name] = _read(directory, name, EVIDENCE_BYTES - used)
        used += len(raw[name])
    inputs = _lines(raw["arena-inputs.jsonl"], INPUT_LIMIT)
    recorded_events = _lines(raw["arena-events.jsonl"], EVENT_LIMIT)
    recorded_final = _decode(raw["arena-final.json"])
    for record in inputs:
        if (type(record) is not dict or type(record.get("t")) is not int
                or not 0 <= record["t"] <= maximum_time):
            raise VerificationError("input timestamp exceeds the admitted replay horizon")
    # All potentially amplified built-in parameter/timer work happens only here,
    # after hard resource limits, configuration binding and timestamp checks.
    engine, events = replay(expected, inputs)
    if engine.state != "closed" or len(events) > EVENT_LIMIT:
        raise VerificationError("replay did not establish a bounded completed game")
    if len(recorded_events) != len(events) or any(
            dumps(left) != dumps(right) for left, right in zip(recorded_events, events)):
        raise VerificationError("replayed events differ")
    if dumps(recorded_final) != dumps(engine.final()):
        raise VerificationError("replayed final state differs")
    return {"schema": SCHEMA, "ok": True, "inputs": len(inputs), "events": len(events),
            "config_sha256": hashlib.sha256(canonical).hexdigest(),
            "files": {name: {"bytes": len(value), "sha256": hashlib.sha256(value).hexdigest()}
                      for name, value in raw.items()}, "limits": limits}


def _worker(directory):
    # This fixed entry is invoked as a script with -I and a clean environment.
    # Only the directory containing our own trusted package is added to sys.path.
    global __package__
    if not __package__:
        sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
        __package__ = "openswarm"
    try:
        limits = _limits()
        if not stat.S_ISDIR(os.fstat(directory).st_mode):
            raise VerificationError("recording descriptor is not a directory")
        request = sys.stdin.buffer.read(REQUEST_BYTES + 1)
        if len(request) > REQUEST_BYTES:
            raise VerificationError("worker request exceeds its bound")
        from .replay import _decode
        value = _decode(request)
        if type(value) is not dict or set(value) != {"config"}:
            raise VerificationError("unexpected worker request")
        canonical = base64.b64decode(value["config"], validate=True)
        if len(canonical) > CONFIG_BYTES:
            raise VerificationError("worker configuration exceeds its bound")
        expected = _decode(canonical)
        if _expected(expected)[0] != canonical:
            raise VerificationError("worker configuration is not canonical")
        result = _replay(directory, expected, limits)
        code = 0
    except BaseException as error:
        # Never copy configuration, file contents or arbitrary exception text to
        # the output pipe. The parent needs a refusal, not a full replay report.
        result = {"schema": SCHEMA, "ok": False, "error_type": type(error).__name__,
                  "unsupported": sys.platform != "linux"}
        code = 2
    raw = (json.dumps(result, sort_keys=True, separators=(",", ":")) + "\n").encode()
    if len(raw) > OUTPUT_BYTES:
        return 3
    sys.stdout.buffer.write(raw)
    sys.stdout.buffer.flush()
    return code


def _exchange(process, request, timeout, cancel):
    """Bound both pipes while writing a bounded request; never communicate() it."""
    deadline = time.monotonic() + timeout
    output, diagnostic = bytearray(), bytearray()
    pending = memoryview(request)
    with selectors.DefaultSelector() as selector:
        for stream, events, label in ((process.stdin, selectors.EVENT_WRITE, "stdin"),
                                      (process.stdout, selectors.EVENT_READ, "stdout"),
                                      (process.stderr, selectors.EVENT_READ, "stderr")):
            os.set_blocking(stream.fileno(), False)
            selector.register(stream, events, label)
        while selector.get_map():
            if cancel is not None and cancel.is_set():
                raise VerificationCancelled("replay verification cancelled")
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("bounded replay exceeded its wall deadline")
            for key, _ in selector.select(min(.05, remaining)):
                stream = key.fileobj
                if key.data == "stdin":
                    try:
                        written = os.write(stream.fileno(), pending[:65536])
                    except BrokenPipeError:
                        pending = pending[:0]
                    else:
                        pending = pending[written:]
                    if not pending:
                        selector.unregister(stream)
                        stream.close()
                    continue
                destination = output if key.data == "stdout" else diagnostic
                part = os.read(stream.fileno(), OUTPUT_BYTES + 1 - len(destination))
                if not part:
                    selector.unregister(stream)
                    stream.close()
                else:
                    destination.extend(part)
                    if len(destination) > OUTPUT_BYTES:
                        raise VerificationError("replay worker output exceeded its bound")
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("bounded replay exceeded its wall deadline")
        process.wait(timeout=remaining)
    return bytes(output), bytes(diagnostic)


def _reap(process):
    # The worker imports only fixed trusted reducer code and never forks. Popen
    # retains the owned child identity; no guessed process-group signal is used.
    if process.poll() is None:
        process.kill()
    try:
        process.wait(timeout=2)
    finally:
        for stream in (process.stdin, process.stdout, process.stderr):
            if stream is not None and not stream.closed:
                stream.close()


def verify(directory: Path, expected_config: dict, *, timeout=WALL_SECONDS,
           cancel: threading.Event | None = None):
    """Verify under hard Linux limits or raise, always terminating/reaping child.

    ``expected_config`` comes from the trusted admitted contract, never from the
    recording or its sender. Ancestor directories and this installed package are
    trusted host-owned paths. Darwin and unknown platforms refuse enforcement.
    """
    from .replay import _decode

    if type(timeout) not in (int, float) or not math.isfinite(timeout) or not 0 < timeout <= 30:
        raise ValueError("replay timeout must be finite and between zero and thirty seconds")
    canonical, _ = _expected(expected_config)
    request = json.dumps({"config": base64.b64encode(canonical).decode("ascii")}).encode()
    if len(request) > REQUEST_BYTES:
        raise VerificationError("worker request exceeds its byte bound")
    owned = os.open(Path(directory), os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    process = None
    try:
        if _read(owned, FILES[0], CONFIG_BYTES) != canonical:
            raise VerificationError("recorded configuration differs from the admitted configuration")
        if cancel is not None and cancel.is_set():
            raise VerificationCancelled("replay verification cancelled")
        process = subprocess.Popen(
            [sys.executable, "-I", "-B", str(Path(__file__).resolve()), "--worker", str(owned)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            cwd="/", env={"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "MallocNanoZone": "0"},
            close_fds=True, pass_fds=(owned,), start_new_session=True)
        raw, diagnostic = _exchange(process, request, timeout, cancel)
        try:
            value = _decode(raw)
        except (ValueError, UnicodeError):
            raise VerificationError("replay worker returned no valid bounded result") from None
        if type(value) is dict and value.get("unsupported") is True:
            raise VerificationError("unsupported resource enforcement platform")
        if (process.returncode != 0 or diagnostic or type(value) is not dict
                or value.get("schema") != SCHEMA or value.get("ok") is not True):
            raise VerificationError("bounded replay worker refused verification")
        if set(value) != {"schema", "ok", "inputs", "events", "config_sha256", "files", "limits"}:
            raise VerificationError("replay worker returned unexpected fields")
        if (value["config_sha256"] != hashlib.sha256(canonical).hexdigest()
                or type(value["inputs"]) is not int or not 0 <= value["inputs"] <= INPUT_LIMIT
                or type(value["events"]) is not int or not 0 <= value["events"] <= EVENT_LIMIT):
            raise VerificationError("replay worker result differs from its trusted request")
        return value
    finally:
        try:
            if process is not None:
                _reap(process)
        finally:
            os.close(owned)


async def verify_async(directory: Path, expected_config: dict, *, timeout=WALL_SECONDS):
    """Async adapter: cancellation requests child kill and waits for its reaping."""
    cancel = threading.Event()
    task = asyncio.create_task(asyncio.to_thread(verify, directory, expected_config,
                                               timeout=timeout, cancel=cancel))
    try:
        return await asyncio.shield(task)
    except asyncio.CancelledError:
        cancel.set()
        # Repeated cancellation must not orphan the owned worker thread/process.
        while not task.done():
            try:
                await asyncio.shield(task)
            except asyncio.CancelledError:
                continue
            except Exception:
                break
        if task.done() and not task.cancelled():
            task.exception()
        raise


if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[1] != "--worker" or not sys.argv[2].isdigit():
        raise SystemExit(2)
    raise SystemExit(_worker(int(sys.argv[2])))
