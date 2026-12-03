"""Bounded, exclusive run recordings. Inputs are synced before engine application."""

from __future__ import annotations

import json
import os
from contextlib import suppress
from pathlib import Path
from typing import Any


def encode(value: Any) -> bytes:
    return (json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False) + "\n").encode()


class EvidenceLimit(RuntimeError):
    pass


class Journal:
    """One owner, one new directory, no append-to-an-old-run ambiguity.

    A sync failure poisons the caller's sequencer. Partial runs remain on disk for
    diagnosis and cannot acquire a completed final record.
    """

    def __init__(self, root: Path, config: dict, metadata: dict, *, cap: int = 64 << 20,
                 read_gid: int | None = None):
        from .replication import CommittedSource
        if read_gid is not None and (type(read_gid) is not int or read_gid <= 0
                                     or read_gid not in {os.getegid(), *os.getgroups()}):
            raise ValueError("journal reader group must be an explicit process membership")
        self.root = root
        self.read_gid = read_gid
        self.cap = cap
        self.used = 0
        self.closed = False
        self.inputs = None
        self.events = None
        self.replication = CommittedSource(config)
        root.mkdir(mode=0o700, parents=True, exist_ok=False)
        try:
            if read_gid is not None:
                os.chown(root, -1, read_gid)
                os.chmod(root, 0o750)
            self.write_once("arena-config.json", config)
            self.write_once("run.json", metadata)
            self.write_once("replication-source.json", self.replication.identity)
            self.inputs = self._open("arena-inputs.jsonl")
            self.events = self._open("arena-events.jsonl")
            os.fsync(self.inputs.fileno())
            os.fsync(self.events.fileno())
            self._sync_directory()
        except BaseException:
            self.close()
            raise

    def _open(self, name: str):
        fd = os.open(self.root / name, os.O_RDWR | os.O_CREAT | os.O_EXCL
                     | getattr(os, "O_NOFOLLOW", 0), 0o600)
        if self.read_gid is not None:
            try:
                os.fchown(fd, -1, self.read_gid)
                os.fchmod(fd, 0o640)
            except BaseException:
                os.close(fd)
                raise
        return os.fdopen(fd, "w+b")

    def _write(self, stream, obj):
        raw = encode(obj)
        if self.used + len(raw) > self.cap:
            raise EvidenceLimit("run evidence reached its byte limit")
        stream.write(raw)
        self.used += len(raw)
        return raw

    def write_once(self, name: str, obj):
        temporary = self.root / f".{name}.pending"
        destination = self.root / name
        published = False
        staged = False
        try:
            stream = self._open(temporary.name)
            staged = True
            with stream:
                self._write(stream, obj)
                stream.flush()
                os.fsync(stream.fileno())
            # A hard link publishes the complete file atomically and refuses to
            # replace an existing record. Both paths are in the same directory.
            os.link(temporary, destination)
            published = True
            temporary.unlink()
            self._sync_directory()
        except BaseException:
            # A failed publication must not look like a completed world. If the
            # storage itself is unavailable, preserve the original failure and
            # make rollback best-effort; replay cannot attest crash durability.
            if published:
                with suppress(OSError):
                    destination.unlink()
            if staged:
                with suppress(OSError):
                    temporary.unlink()
            with suppress(OSError):
                self._sync_directory()
            raise

    def _sync_directory(self):
        # Persist newly created directory entries as well as file contents.
        fd = os.open(self.root, os.O_RDONLY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)

    def input(self, record):
        raw = self._write(self.inputs, record)
        self.inputs.flush()
        os.fsync(self.inputs.fileno())
        self.replication.append("inputs", raw)

    def event(self, record):
        raw = self._write(self.events, record)
        self.replication.append("events", raw)

    def sync_events(self):
        self.events.flush()
        os.fsync(self.events.fileno())
        self.replication.commit()

    def finish(self, final: dict):
        self.sync_events()
        self.write_once("arena-final.json", final)

    def close(self):
        if not self.closed:
            for stream in (self.inputs, self.events):
                if stream is not None:
                    stream.close()
            self.closed = True
