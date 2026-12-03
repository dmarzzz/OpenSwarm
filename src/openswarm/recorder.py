"""Independent, resumable copying of a live host-owned world journal.

Only the fixed world evidence files are read. This is not a guest collector.
The source's ancestor directories must be trusted by the operator, as with replay.
A terminal acknowledgement requires byte equality and successful independent
replay; a partial copy or an interrupted process never earns acknowledgement.
"""

from __future__ import annotations

import argparse
from contextlib import suppress
import fcntl
import hashlib
import json
import math
import os
from pathlib import Path
import stat
import time

from .journal import encode
from .replay import MAX_EVIDENCE_BYTES, _decode, check

FILES = ("arena-config.json", "run.json", "arena-inputs.jsonl", "arena-events.jsonl",
         "arena-final.json")


def _open_regular(path: Path, flags: int, mode=0o600):
    fd = os.open(path, flags | os.O_NOFOLLOW | os.O_NONBLOCK, mode)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            raise ValueError(f"recorder refuses non-regular file: {path.name}")
        if info.st_size > MAX_EVIDENCE_BYTES:
            raise ValueError("recording file exceeds its byte limit")
        return fd
    except BaseException:
        os.close(fd)
        raise


def _same_prefix(source: int, target: int, size: int):
    position = 0
    while position < size:
        count = min(65536, size - position)
        left, right = os.pread(source, count, position), os.pread(target, count, position)
        if len(left) != count or left != right:
            raise ValueError("source changed or existing recorder bytes diverged")
        position += count


def _sync_directory(path):
    fd = os.open(path, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def _digest(path):
    fd = _open_regular(path, os.O_RDONLY)
    with os.fdopen(fd, "rb") as stream:
        digest = hashlib.sha256()
        count = 0
        while chunk := stream.read(65536):
            count += len(chunk)
            if count > MAX_EVIDENCE_BYTES:
                raise ValueError("recording grew beyond its byte limit")
            digest.update(chunk)
        return {"bytes": count, "sha256": digest.hexdigest()}


def verify_acknowledgement(destination: Path):
    """Revalidate retained bytes before using an earlier acknowledgement."""
    destination = Path(destination)
    fd = _open_regular(destination / "recorder.json", os.O_RDONLY)
    with os.fdopen(fd, "rb") as stream:
        raw = stream.read(8193)
    if len(raw) > 8192:
        raise ValueError("recorder acknowledgement exceeds 8 KiB")
    receipt = _decode(raw)
    files = {name: _digest(destination / name) for name in FILES}
    if sum(item["bytes"] for item in files.values()) > MAX_EVIDENCE_BYTES:
        raise ValueError("recording exceeds the aggregate byte limit")
    replay = check(destination)
    expected = {"schema": "openswarm.recorder.v1", "ok": True, "files": files,
                "inputs": replay["inputs"], "events": replay["events"]}
    if not replay["ok"] or receipt != expected:
        raise ValueError("recorder acknowledgement no longer matches its evidence")
    return receipt


class Recorder:
    def __init__(self, source: Path, destination: Path):
        self.source, self.destination = Path(source).absolute(), Path(destination).absolute()
        if (self.source.is_symlink() or self.destination.is_symlink()
                or self.source.resolve() == self.destination.resolve()):
            raise ValueError("source and destination must be distinct host-owned directories")
        self.destination.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.lock = _open_regular(self.destination / ".recorder.lock", os.O_RDWR | os.O_CREAT)
        try:
            fcntl.flock(self.lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BaseException:
            os.close(self.lock)
            self.lock = None
            raise ValueError("another recorder owns this destination") from None

    def close(self):
        if self.lock is not None:
            os.close(self.lock)
            self.lock = None

    def _copy(self, name, remaining=MAX_EVIDENCE_BYTES):
        source = _open_regular(self.source / name, os.O_RDONLY)
        try:
            size = os.fstat(source).st_size
            if size > remaining:
                raise ValueError("recording exceeds the aggregate byte limit")
            target = _open_regular(self.destination / name, os.O_RDWR | os.O_CREAT)
            try:
                offset = os.fstat(target).st_size
                if offset > size:
                    raise ValueError("source recording was truncated")
                _same_prefix(source, target, offset)
                os.lseek(target, offset, os.SEEK_SET)
                while offset < size:
                    chunk = os.pread(source, min(65536, size - offset), offset)
                    if not chunk:
                        raise ValueError("source truncated during copy")
                    view = memoryview(chunk)
                    while view:
                        written = os.write(target, view)
                        if written <= 0:
                            raise OSError("recorder write made no progress")
                        view = view[written:]
                    offset += len(chunk)
                os.fsync(target)
                return size
            finally:
                os.close(target)
        finally:
            os.close(source)

    def step(self):
        if self.lock is None:
            raise ValueError("recorder is closed")
        used = 0
        sizes = {}
        for name in FILES[:-1]:
            sizes[name] = self._copy(name, MAX_EVIDENCE_BYTES - used)
            used += sizes[name]
        try:
            used += self._copy(FILES[-1], MAX_EVIDENCE_BYTES - used)
        except FileNotFoundError:
            if (self.destination / "arena-final.json").exists():
                raise ValueError("source terminal record disappeared") from None
            return None
        # The terminal file may have appeared just after copying a live tail.
        # The producer publishes it only after syncing inputs and events.
        for name in ("arena-inputs.jsonl", "arena-events.jsonl"):
            used -= sizes[name]
            used += self._copy(name, MAX_EVIDENCE_BYTES - used)
        files = {}
        for name in FILES:
            original, copied = _digest(self.source / name), _digest(self.destination / name)
            if original != copied:
                raise ValueError("source and recorder digests differ")
            files[name] = copied
        if sum(item["bytes"] for item in files.values()) > MAX_EVIDENCE_BYTES:
            raise ValueError("recording exceeds the aggregate byte limit")
        replay = check(self.destination)
        if not replay["ok"]:
            raise ValueError("recorder replay failed; no acknowledgement")
        acknowledgement = {"schema": "openswarm.recorder.v1", "ok": True,
                           "files": files, "inputs": replay["inputs"], "events": replay["events"]}
        path = self.destination / "recorder.json"
        if path.exists() or path.is_symlink():
            fd = _open_regular(path, os.O_RDONLY)
            with os.fdopen(fd, "rb") as stream:
                previous = _decode(stream.read(MAX_EVIDENCE_BYTES + 1))
                os.fsync(stream.fileno())
            if previous != acknowledgement:
                raise ValueError("existing recorder acknowledgement differs")
            _sync_directory(self.destination)
        else:
            temporary = self.destination / f".recorder-{os.getpid()}.pending"
            published = False
            try:
                fd = _open_regular(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL)
                with os.fdopen(fd, "wb") as stream:
                    stream.write(encode(acknowledgement))
                    stream.flush()
                    os.fsync(stream.fileno())
                os.link(temporary, path)
                published = True
                temporary.unlink()
                _sync_directory(self.destination)
            except BaseException:
                with suppress(OSError):
                    temporary.unlink(missing_ok=True)
                if published:
                    with suppress(OSError):
                        path.unlink()
                    with suppress(OSError):
                        _sync_directory(self.destination)
                # Never return an acknowledgement when its persistence failed.
                raise
        return acknowledgement


def record(source: Path, destination: Path, *, timeout: float = 3600, interval: float = .25):
    if not math.isfinite(timeout) or not 0 < timeout <= 86400:
        raise ValueError("recording timeout must be between 0 and 86400 seconds")
    if not math.isfinite(interval) or not .01 <= interval <= 5:
        raise ValueError("recording interval must be between .01 and 5 seconds")
    recorder = Recorder(source, destination)
    try:
        deadline = time.monotonic() + timeout
        while True:
            result = recorder.step()
            if result is not None:
                return result
            if time.monotonic() >= deadline:
                raise TimeoutError("recording timed out without terminal acknowledgement")
            time.sleep(min(interval, max(0, deadline - time.monotonic())))
    finally:
        recorder.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--timeout", type=float, default=3600)
    args = parser.parse_args()
    try:
        print(json.dumps(record(args.source, args.destination, timeout=args.timeout), sort_keys=True))
        return 0
    except (OSError, ValueError, RuntimeError) as exc:
        print(json.dumps({"ok": False, "error": str(exc)}))
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
