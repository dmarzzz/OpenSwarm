"""Exclusive bounded host evidence, distinct from the authoritative world log."""
from __future__ import annotations

from contextlib import suppress
import os
from pathlib import Path
import re
import time

from .journal import EvidenceLimit, encode
from .replay import _validate_json


class RunEvidence:
    def __init__(self, root: Path, *, cap=64 << 20):
        if type(cap) is not int or not 1024 <= cap <= 256 << 20:
            raise ValueError("invalid host evidence byte cap")
        self.root, self.cap, self.used, self.seq = root, cap, 0, 0
        self.failed = self.closed = False
        root.mkdir(mode=0o700, parents=True, exist_ok=False)
        self.stream = os.fdopen(os.open(root / "host-events.jsonl", os.O_WRONLY | os.O_CREAT |
                                       os.O_EXCL | os.O_NOFOLLOW, 0o600), "wb")
        try:
            self._sync_directory()
        except BaseException:
            self.failed = True
            with suppress(OSError):
                self.close()
            raise

    def _sync_directory(self):
        fd = os.open(self.root, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)

    def _reserve(self, raw):
        if self.failed or self.closed:
            raise RuntimeError("host evidence is closed or incomplete")
        if type(raw) is not bytes:
            raise ValueError("host evidence payload must be bytes")
        if self.used + len(raw) > self.cap:
            self.failed = True
            raise EvidenceLimit("host evidence reached its byte cap")
        self.used += len(raw)

    def event(self, value):
        _validate_json(value, max_nodes=8192, max_text_chars=65536)
        raw = encode({"seq": self.seq + 1, "host_monotonic_ns": time.monotonic_ns(), "event": value})
        if len(raw) > 65536:
            raise ValueError("host event exceeds its frame limit")
        self._reserve(raw)
        try:
            self.stream.write(raw)
            self.stream.flush()
            os.fsync(self.stream.fileno())
            self.seq += 1
        except BaseException:
            self.failed = True
            raise

    def blob(self, name, raw):
        if not isinstance(name, str) or not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,127}", name):
            raise ValueError("evidence filenames must be bounded host-assigned leaves")
        self._reserve(raw)
        staged, published = False, False
        temporary, destination = self.root / ("." + name + ".pending"), self.root / name
        try:
            fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
            staged = True
            with os.fdopen(fd, "wb") as stream:
                stream.write(raw)
                stream.flush()
                os.fsync(stream.fileno())
            os.link(temporary, destination)
            published = True
            temporary.unlink()
            self._sync_directory()
        except BaseException:
            self.failed = True
            if published:
                with suppress(OSError):
                    destination.unlink()
            if staged:
                with suppress(OSError):
                    temporary.unlink()
            with suppress(OSError):
                self._sync_directory()
            raise

    def document(self, name, value):
        _validate_json(value)
        self.blob(name, encode(value))

    def retain_episode(self, result):
        # The caller got this ID and cohort proof from privileged init, not stdout.
        if result.cohort_empty is not True or not re.fullmatch(r"episode-[0-9a-f]{16}", result.episode_id):
            raise ValueError("episode collection requires a root-owned completed cohort")
        self.blob(result.episode_id + ".stdout", result.stdout)
        self.blob(result.episode_id + ".stderr", result.stderr)

    def close(self):
        if not self.closed:
            self.closed = True
            self.stream.close()
