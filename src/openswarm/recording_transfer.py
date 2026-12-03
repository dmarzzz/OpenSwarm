"""Bounded, resumable transfer of one sealed built-in world recording.

This module is a transport-neutral codec and disk owner, not authentication or a
network service. A recorder service must bind its manifest digest to the game
contract over authenticated transport. Source/destination ancestor directories
must be host-owned. No caller-selected path or guest output is transferred.
"""
from __future__ import annotations

import base64
import binascii
from contextlib import suppress
import fcntl
import hashlib
import os
from pathlib import Path
import re
import stat

from .journal import encode
from .recorder import FILES
from .replay import MAX_EVIDENCE_BYTES, _decode, _validate_json
from . import bounded_replay

MANIFEST_SCHEMA = "openswarm.sealed-recording.v1"
CHUNK_SCHEMA = "openswarm.recording-chunk.v1"
CHUNK_BYTES = 65536
MANIFEST_BYTES = 8192
FRAME_BYTES = 90000
_MANIFEST = ".transfer-manifest.json"


def _integer(value, maximum):
    if type(value) is not int or not 0 <= value <= maximum:
        raise ValueError("recording transfer integer outside its bound")
    return value


def _keys(value, names):
    if type(value) is not dict or set(value) != set(names.split()):
        raise ValueError("recording transfer fields differ")


def _parse(raw, maximum):
    if type(raw) is not bytes or len(raw) > maximum:
        raise ValueError("recording transfer requires bounded encoded bytes")
    return _decode(raw)


def _manifest(raw):
    value = _parse(raw, MANIFEST_BYTES)
    _keys(value, "schema recording")
    if value["schema"] != MANIFEST_SCHEMA:
        raise ValueError("unknown sealed recording schema")
    receipt = value["recording"]
    _keys(receipt, "schema ok files inputs events")
    if receipt["schema"] != "openswarm.recorder.v1" or receipt["ok"] is not True:
        raise ValueError("a successful recorder acknowledgement is required")
    _integer(receipt["inputs"], 10**9)
    _integer(receipt["events"], 10**9)
    files = receipt["files"]
    if type(files) is not dict or set(files) != set(FILES):
        raise ValueError("sealed recording must contain exactly the fixed files")
    total = 0
    for item in files.values():
        _keys(item, "bytes sha256")
        total += _integer(item["bytes"], MAX_EVIDENCE_BYTES)
        if type(item["sha256"]) is not str or not re.fullmatch(r"[0-9a-f]{64}", item["sha256"]):
            raise ValueError("invalid recording digest")
    if total > MAX_EVIDENCE_BYTES:
        raise ValueError("sealed recording exceeds its aggregate byte limit")
    canonical = encode(value)
    if raw != canonical:
        raise ValueError("manifest must use canonical encoding")
    return value, hashlib.sha256(canonical).hexdigest()


def _expected(config):
    _validate_json(config, max_nodes=16384, max_text_chars=65536)
    return _parse(encode(config), 65536)


def _completed(root, expected, receipt):
    replay = bounded_replay.verify(root, expected)
    if not replay["ok"] or replay["inputs"] != receipt["inputs"] \
            or replay["events"] != receipt["events"] or replay["files"] != receipt["files"]:
        raise ValueError("independent shipped recording replay failed")
    return replay


def _directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    return fd


def _regular(directory, name, flags, limit, *, private=False):
    fd = os.open(name, flags | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600, dir_fd=directory)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_size > limit:
            raise ValueError("recording transfer requires a bounded regular file")
        writable = bool(flags & (os.O_WRONLY | os.O_RDWR))
        if (writable or private) and (info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) & 0o077):
            raise ValueError("transfer targets must be private files owned by this service")
        if writable and info.st_nlink != 1:
            raise ValueError("writable transfer targets cannot have hardlink aliases")
        return fd
    except BaseException:
        os.close(fd)
        raise


def _digest(fd, bound):
    result = hashlib.sha256()
    position = 0
    while position <= bound:
        part = os.pread(fd, min(65536, bound + 1 - position), position)
        if not part:
            return {"bytes": position, "sha256": result.hexdigest()}
        position += len(part)
        result.update(part)
    raise ValueError("recording file grew beyond its declared bound")


def _write(fd, content, offset):
    remaining = memoryview(content)
    while remaining:
        size = os.pwrite(fd, remaining, offset)
        if size <= 0:
            raise OSError("recording transfer write made no progress")
        remaining = remaining[size:]
        offset += size


def _publish(directory, name, content):
    """Sync a bounded prefix-resumable staging file, then publish without replace."""
    try:
        fd = _regular(directory, name, os.O_RDONLY, len(content), private=True)
    except FileNotFoundError:
        pass
    else:
        try:
            if os.pread(fd, len(content) + 1, 0) != content:
                raise ValueError("existing transfer metadata differs")
            os.fsync(fd)
            os.fsync(directory)
            return
        finally:
            os.close(fd)
    pending = name + ".pending"
    fd = _regular(directory, pending, os.O_RDWR | os.O_CREAT, len(content))
    published = False
    try:
        offset = os.fstat(fd).st_size
        if os.pread(fd, offset, 0) != content[:offset]:
            raise ValueError("interrupted transfer metadata differs")
        _write(fd, content[offset:], offset)
        os.fsync(fd)
        os.link(pending, name, src_dir_fd=directory, dst_dir_fd=directory, follow_symlinks=False)
        published = True
        os.unlink(pending, dir_fd=directory)
        os.fsync(directory)
    except BaseException:
        if published:
            with suppress(OSError):
                os.unlink(name, dir_fd=directory)
            with suppress(OSError):
                os.fsync(directory)
        raise
    finally:
        os.close(fd)


class RecordingSource:
    """Own fixed file descriptors for a previously acknowledged recording."""
    def __init__(self, source: Path, *, expected_config: dict):
        self.root = Path(source).absolute()
        self._expected_config = _expected(expected_config)
        self.directory = None
        self.files = {}
        try:
            self.directory = _directory(self.root)
            fd = _regular(self.directory, "recorder.json", os.O_RDONLY, MANIFEST_BYTES)
            try:
                receipt = _parse(os.pread(fd, MANIFEST_BYTES + 1, 0), MANIFEST_BYTES)
            finally:
                os.close(fd)
            self.manifest = encode({"schema": MANIFEST_SCHEMA, "recording": receipt})
            self._value, self.digest = _manifest(self.manifest)
            for name in FILES:
                expected = receipt["files"][name]
                fd = _regular(self.directory, name, os.O_RDONLY, expected["bytes"])
                self.files[name] = fd
                if _digest(fd, expected["bytes"]) != expected:
                    raise ValueError("sealed source changed before transfer")
            self.verification = _completed(self.root, self._expected_config, receipt)
        except BaseException:
            self.close()
            raise

    def chunk(self, name: str, offset: int) -> bytes:
        if self.directory is None or name not in FILES:
            raise ValueError("closed source or unknown recording object")
        expected = self._value["recording"]["files"][name]
        _integer(offset, expected["bytes"])
        fd = self.files[name]
        if os.fstat(fd).st_size != expected["bytes"]:
            raise ValueError("sealed source size changed")
        length = min(CHUNK_BYTES, expected["bytes"] - offset)
        content = os.pread(fd, length, offset)
        if len(content) != length:
            raise ValueError("sealed source truncated during transfer")
        return encode({"schema": CHUNK_SCHEMA, "manifest_sha256": self.digest,
                       "name": name, "offset": offset,
                       "data": base64.b64encode(content).decode("ascii")})

    def close(self):
        for fd in self.files.values():
            os.close(fd)
        self.files.clear()
        if self.directory is not None:
            os.close(self.directory)
            self.directory = None

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()


class RecordingSink:
    """One locked receiver; acknowledged only after complete independent replay.

    Offsets are durable local lengths. Repeating an already received identical
    chunk is harmless; holes, conflicting prefixes and a different manifest are
    refused. Partial files survive interruption but never earn an acknowledgement.
    """
    def __init__(self, destination: Path, manifest: bytes, *, expected_config: dict):
        self._value, self.digest = _manifest(manifest)
        self._expected_config = _expected(expected_config)
        self.root = Path(destination).absolute()
        self.directory = self.lock = None
        self.files = {}
        self.failed = False
        try:
            # The supervisor creates the trusted parent. Sync this entry even
            # when resuming, so successful metadata can survive parent recovery.
            parent = _directory(self.root.parent)
            try:
                self.root.mkdir(mode=0o700, exist_ok=True)
                os.fsync(parent)
            finally:
                os.close(parent)
            self.directory = _directory(self.root)
            info = os.fstat(self.directory)
            if info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) & 0o077:
                raise ValueError("transfer destination must be private and owned by this service")
            self.lock = _regular(self.directory, ".transfer.lock", os.O_RDWR | os.O_CREAT, 0)
            fcntl.flock(self.lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            _publish(self.directory, _MANIFEST, manifest)
            for name in FILES:
                size = self._value["recording"]["files"][name]["bytes"]
                self.files[name] = _regular(self.directory, name, os.O_RDWR | os.O_CREAT, size)
                # A previous process may have died after write but before sync.
                # Reopening never advertises those lengths until sync succeeds.
                os.fsync(self.files[name])
            os.fsync(self.directory)
        except BaseException:
            self.close()
            raise

    def offset(self, name):
        if self.directory is None or self.failed or name not in FILES:
            raise ValueError("closed sink or unknown recording object")
        size = os.fstat(self.files[name]).st_size
        return _integer(size, self._value["recording"]["files"][name]["bytes"])

    def accept(self, frame: bytes):
        value = _parse(frame, FRAME_BYTES)
        _keys(value, "schema manifest_sha256 name offset data")
        if value["schema"] != CHUNK_SCHEMA or value["manifest_sha256"] != self.digest:
            raise ValueError("chunk is not bound to this sealed recording")
        name = value["name"]
        if type(name) is not str or name not in FILES or type(value["data"]) is not str:
            raise ValueError("invalid recording object or chunk data")
        size = self.offset(name)
        offset = _integer(value["offset"], size)
        try:
            content = base64.b64decode(value["data"], validate=True)
        except (ValueError, binascii.Error):
            raise ValueError("invalid chunk encoding") from None
        expected = self._value["recording"]["files"][name]["bytes"]
        if len(content) > CHUNK_BYTES or offset + len(content) > expected \
                or (not content and offset != expected):
            raise ValueError("chunk exceeds declared object bounds or makes no progress")
        prefix = min(size - offset, len(content))
        fd = self.files[name]
        if os.pread(fd, prefix, offset) != content[:prefix]:
            raise ValueError("received chunk conflicts with the durable prefix")
        try:
            _write(fd, content[prefix:], offset + prefix)
            os.fsync(fd)
        except BaseException:
            # No durable offset or completion can escape after a failed write.
            # Recovery requires close/reopen, which re-syncs every retained file.
            self.failed = True
            raise
        return self.offset(name)

    def finish(self):
        if self.directory is None or self.failed:
            raise ValueError("recording sink is closed")
        # The service owns its ancestor directories. Still refuse an accidental
        # rename/replacement rather than replaying a path other than our files.
        live = os.stat(self.root, follow_symlinks=False)
        owned = os.fstat(self.directory)
        if (live.st_dev, live.st_ino) != (owned.st_dev, owned.st_ino):
            raise ValueError("recording destination identity changed")
        receipt = self._value["recording"]
        for name in FILES:
            expected = receipt["files"][name]
            if _digest(self.files[name], expected["bytes"]) != expected:
                raise ValueError("received recording digest or length differs")
            # Replay opens fixed names. Bind each to the descriptor we own.
            current = os.stat(name, dir_fd=self.directory, follow_symlinks=False)
            held = os.fstat(self.files[name])
            if (current.st_dev, current.st_ino) != (held.st_dev, held.st_ino):
                raise ValueError("recording object identity changed")
            os.fsync(self.files[name])
        verification = _completed(self.root, self._expected_config, receipt)
        _publish(self.directory, "recorder.json", encode(receipt))
        return {"schema": "openswarm.recording-transfer.v1", "ok": True,
                "manifest_sha256": self.digest, "recording": _decode(encode(receipt)),
                "verification": verification,
                "scope": "sealed fixed world files; bounded independent replay; transport authentication external"}

    def close(self):
        for fd in self.files.values():
            os.close(fd)
        self.files.clear()
        if self.lock is not None:
            os.close(self.lock)
            self.lock = None
        if self.directory is not None:
            os.close(self.directory)
            self.directory = None

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()
