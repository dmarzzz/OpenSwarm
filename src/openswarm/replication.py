"""Read-only replication of fsynced world prefixes; recovery is verified replay.

Checkpoints verify materialization, not a serialized Engine implementation.
No checkpoint grants promotion, assigns time, or reissues a world action.
"""
from __future__ import annotations

import asyncio
import base64
import copy
import fcntl
import hashlib
import os
from pathlib import Path
import re
import secrets
import stat
from contextlib import suppress

from .journal import encode
from .replay import _decode

PROTOCOL = "openswarm.replication.v1"
PAGE_LIMIT = 192 << 10
DISK_LIMIT = 64 << 20
CHECKPOINT_LIMIT = 8 << 20
CHECKPOINT_COUNT_LIMIT = 1024
STREAMS = {"inputs": "replica-inputs.jsonl", "events": "replica-events.jsonl"}
HASH = re.compile(r"[0-9a-f]{64}\Z")
CHECKPOINT_NAME = re.compile(r"checkpoint-([0-9]{20})-([0-9a-f]{64})\.json\Z")


def digest(raw):
    return hashlib.sha256(raw).hexdigest()


def _json(raw):
    value = _decode(raw.decode("utf-8"))
    if encode(value) != raw:
        raise ValueError("replication requires canonical complete JSON frames")
    return value


def _frames(raw):
    if raw and not raw.endswith(b"\n"):
        raise ValueError("incomplete replication frame")
    for line in raw.splitlines(keepends=True):
        value = _json(line)
        if type(value) is not dict:
            raise ValueError("replication frame must be an object")
        yield value


class CommittedSource:
    """Journal-owned heads published only after the sequencer's fsync barrier.

    Reads use the journal's original descriptors, never caller-selected paths.
    The enclosing sequencer lock serializes writes, commit, and these reads.
    """
    def __init__(self, config):
        self.identity = {"protocol": PROTOCOL, "source_id": secrets.token_hex(32),
                         "config_sha256": digest(encode(config))}
        self.config = copy.deepcopy(config)
        self.hashes = {name: hashlib.sha256() for name in STREAMS}
        self.counts = dict.fromkeys(STREAMS, 0)
        self.offsets = dict.fromkeys(STREAMS, 0)
        self.last_input = None
        self.commit()

    def append(self, stream, raw):
        self.hashes[stream].update(raw)
        self.offsets[stream] += len(raw)
        self.counts[stream] += 1
        if stream == "inputs":
            self.last_input = _json(raw)

    def commit(self):
        self.head = {**self.identity, "config": copy.deepcopy(self.config), **{
            name: {"offset": self.offsets[name], "count": self.counts[name],
                   "sha256": self.hashes[name].hexdigest()} for name in STREAMS}}

    def page(self, streams, *, source_id, stream, offset, stop, limit):
        if source_id != self.identity["source_id"]:
            raise ValueError("foreign replication source")
        if type(stream) is not str or stream not in STREAMS or type(offset) is not int or type(stop) is not int \
                or not 0 <= offset <= stop <= self.head[stream]["offset"] \
                or type(limit) is not int or not 1 <= limit <= PAGE_LIMIT:
            raise ValueError("invalid committed replication page")
        fd = streams[stream].fileno()
        if offset and os.pread(fd, 1, offset - 1) != b"\n" \
                or stop and os.pread(fd, 1, stop - 1) != b"\n":
            raise ValueError("replication page is not on a frame boundary")
        raw = os.pread(fd, min(limit, stop - offset), offset)
        if raw and not raw.endswith(b"\n"):
            raw = raw[:raw.rfind(b"\n") + 1]
        if offset < stop and not raw:
            raise OverflowError("one replication frame exceeds the page bound or source is truncated")
        return {"source_id": source_id, "stream": stream, "offset": offset,
                "next": offset + len(raw), "data": base64.b64encode(raw).decode("ascii")}


def materialized_engine(engine, last_input):
    """A stable JSON verification projection for every built-in world.

    All private views stay in replica-owned mode-0600 evidence. RNG and task
    implementation objects are reconstructed only by replay, never deserialized.
    """
    value = {"state": engine.state, "seq": engine.seq, "cursor": engine.cursor,
             "last_t": engine.last_t, "opened": engine.opened,
             "last_input": last_input,
             "timers": sorted(engine.timers), "timer_n": engine.timer_n,
             "views": {agent: engine.view(agent, engine.last_t) for agent in engine.agents},
             "standings": engine.standings(), "final": engine.final(),
             "inboxes": engine.inbox, "buckets": engine.bucket,
             "message_buckets": engine.say_bucket,
             "changed": sorted([who, topic, cursor] for (who, topic), cursor
                               in engine.changed.items())}
    return _json(encode(value))


def materialized(replica):
    return materialized_engine(replica.engine, replica.inputs[-1] if replica.inputs else None)


def _head(head, config):
    if type(head) is not dict or set(head) != {
        "protocol", "source_id", "config_sha256", "config", "inputs", "events", "materialized_sha256"
    } or head["protocol"] != PROTOCOL or type(head["source_id"]) is not str \
            or not HASH.fullmatch(head["source_id"]) or head["config"] != config \
            or head["config_sha256"] != digest(encode(config)) \
            or type(head["materialized_sha256"]) is not str or not HASH.fullmatch(head["materialized_sha256"]):
        raise ValueError("foreign configuration or invalid replication head")
    for name in STREAMS:
        item = head[name]
        if type(item) is not dict or set(item) != {"offset", "count", "sha256"} \
                or type(item["offset"]) is not int or not 0 <= item["offset"] <= DISK_LIMIT \
                or type(item["count"]) is not int or not 0 <= item["count"] <= item["offset"] \
                or type(item["sha256"]) is not str or not HASH.fullmatch(item["sha256"]):
            raise ValueError("invalid replication stream head")
    if sum(head[name]["offset"] for name in STREAMS) > DISK_LIMIT:
        raise ValueError("replication prefix exceeds its byte bound")
    return head


def _open(path, *, create=False, links=1):
    flags = os.O_RDWR | os.O_NONBLOCK | getattr(os, "O_NOFOLLOW", 0)
    if create:
        flags |= os.O_CREAT | os.O_EXCL
    fd = os.open(path, flags, 0o600)
    info = os.fstat(fd)
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid() \
            or info.st_mode & 0o077 or info.st_nlink != links:
        os.close(fd)
        raise PermissionError("replica evidence is not an exclusively owned private regular file")
    return fd


def _directory_sync(root):
    fd = os.open(root, os.O_RDONLY | getattr(os, "O_DIRECTORY", 0))
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def _publish(root, name, value):
    """Complete fsynced file, no-overwrite publication, durable directory entry."""
    raw = encode(value)
    if len(raw) > CHECKPOINT_LIMIT:
        raise OverflowError("replica checkpoint exceeds its byte bound")
    temporary, destination = root / ("." + name + ".pending"), root / name
    staged = published = False
    try:
        fd = _open(temporary, create=True)
        staged = True
        with os.fdopen(fd, "wb") as output:
            output.write(raw)
            output.flush()
            os.fsync(output.fileno())
        os.link(temporary, destination)
        published = True
        temporary.unlink()
        _directory_sync(root)
    except BaseException:
        if published:
            with suppress(OSError):
                destination.unlink()
        if staged:
            with suppress(OSError):
                temporary.unlink()
        with suppress(OSError):
            _directory_sync(root)
        raise


def _read(fd, stop):
    raw = os.pread(fd, stop, 0)
    if len(raw) != stop:
        raise ValueError("replica evidence is shorter than its checkpoint")
    return raw


class DurableReplica:
    """One follower owner. Any failed sync requires close and verified recovery."""
    def __init__(self, root: Path, config: dict, *, restore=False):
        from .sequencer import Replica, validate_config
        self.root, self.config = Path(root), validate_config(config)
        self.replica = Replica(self.config)
        self.files, self.lock_fd, self.checkpoint = {}, None, None
        self.poisoned = False
        self.source_id = None
        self.sync_lock = asyncio.Lock()
        try:
            if not restore:
                # The supervisor provisions the parent. Sync its entry below;
                # silently creating an ancestor chain would need more barriers.
                self.root.mkdir(mode=0o700, exist_ok=False)
            info = self.root.lstat()
            if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o077:
                raise PermissionError("replica directory must be private and owned")
            self.lock_fd = _open(self.root / ".replica.lock", create=not restore)
            fcntl.flock(self.lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            os.fsync(self.lock_fd)
            if not restore:
                _publish(self.root, "replica-config.json", self.config)
            config_fd = _open(self.root / "replica-config.json")
            try:
                size = os.fstat(config_fd).st_size
                if size > CHECKPOINT_LIMIT or _json(_read(config_fd, size)) != self.config:
                    raise ValueError("foreign replica configuration")
            finally:
                os.close(config_fd)
            for name, filename in STREAMS.items():
                self.files[name] = _open(self.root / filename, create=not restore)
                if not restore:
                    os.fsync(self.files[name])
            if restore:
                self._restore()
            _directory_sync(self.root)
            if not restore:
                _directory_sync(self.root.parent)
        except BaseException:
            self.close()
            raise

    def _restore(self):
        for item in self.root.iterdir():
            if item.name.startswith("checkpoint-") and not CHECKPOINT_NAME.fullmatch(item.name):
                raise ValueError("malformed replica checkpoint filename")
            if item.name.startswith(".checkpoint-") and not (
                item.name.endswith(".pending") and CHECKPOINT_NAME.fullmatch(item.name[1:-8])
            ):
                raise ValueError("malformed pending checkpoint filename")
        # A crash between hard-link publication and unlinking the staging name
        # can leave exactly two names for one owned inode. Remove only that
        # known staging name; arbitrary hard links remain a refusal.
        for pending in self.root.glob(".checkpoint-*.json.pending"):
            name = pending.name[1:-8]
            if not CHECKPOINT_NAME.fullmatch(name):
                continue
            info = pending.lstat()
            destination = self.root / name
            same = destination.exists() and os.path.samestat(info, destination.lstat())
            fd = _open(pending, links=2 if same else 1)
            os.close(fd)
            pending.unlink()
        _directory_sync(self.root)
        names = sorted(item.name for item in self.root.iterdir() if CHECKPOINT_NAME.fullmatch(item.name))
        if len(names) > CHECKPOINT_COUNT_LIMIT:
            raise OverflowError("too many replica checkpoints")
        if names:
            fd = _open(self.root / names[-1])
            try:
                size = os.fstat(fd).st_size
                if size > CHECKPOINT_LIMIT:
                    raise ValueError("oversized replica checkpoint")
                checkpoint = _json(_read(fd, size))
            finally:
                os.close(fd)
            if type(checkpoint) is not dict or set(checkpoint) != {
                "protocol", "recovery", "head", "materialized", "materialized_sha256"
            } or checkpoint["protocol"] != PROTOCOL \
                    or checkpoint["recovery"] != "verified-prefix-replay":
                raise ValueError("invalid replica checkpoint")
            head = _head(checkpoint["head"], self.config)
            if self._name(head) != names[-1]:
                raise ValueError("checkpoint name and source offset disagree")
            for record in _frames(_read(self.files["inputs"], head["inputs"]["offset"])):
                self.replica.apply(record)
            self._verify(head)
            state = materialized(self.replica)
            if checkpoint["materialized"] != state \
                    or checkpoint["materialized_sha256"] != digest(encode(state)):
                raise ValueError("checkpoint materialized state diverged from replay")
            self.checkpoint, self.source_id = checkpoint, head["source_id"]
        # Only our private, unpublished suffix is discarded. A checkpointed
        # prefix is verified before any truncation, and is never repaired.
        for name, fd in self.files.items():
            stop = self.checkpoint["head"][name]["offset"] if self.checkpoint else 0
            os.ftruncate(fd, stop)
            os.fsync(fd)

    @staticmethod
    def _name(head):
        return f"checkpoint-{head['inputs']['count']:020d}-{head['inputs']['sha256']}.json"

    def _verify(self, head):
        for name, fd in self.files.items():
            raw = _read(fd, head[name]["offset"])
            if digest(raw) != head[name]["sha256"] \
                    or sum(1 for _ in _frames(raw)) != head[name]["count"]:
                raise ValueError("replication prefix digest or count mismatch")
        if len(self.replica.inputs) != head["inputs"]["count"] \
                or len(self.replica.events) != head["events"]["count"]:
            raise ValueError("replication input/event count mismatch")
        offset = 0
        for event in self.replica.events:
            raw = encode(event)
            if os.pread(self.files["events"], len(raw), offset) != raw:
                raise ValueError("replica events diverged from sequencer events")
            offset += len(raw)
        if offset != head["events"]["offset"]:
            raise ValueError("replication event offset mismatch")
        if digest(encode(materialized(self.replica))) != head["materialized_sha256"]:
            raise ValueError("source materialized state diverged from replication")

    def _budget(self, head, checkpoint):
        files = list(self.root.iterdir())
        count = sum(bool(CHECKPOINT_NAME.fullmatch(item.name)) for item in files)
        size = sum(item.lstat().st_size for item in files)
        growth = sum(head[name]["offset"] - os.fstat(fd).st_size for name, fd in self.files.items())
        if count >= CHECKPOINT_COUNT_LIMIT or size + growth + len(encode(checkpoint)) > DISK_LIMIT:
            raise OverflowError("replica durable evidence budget exhausted")

    async def sync(self, source):
        async with self.sync_lock:
            return await self._sync(source)

    async def _sync(self, source):
        from .sequencer import RunClosed
        if self.poisoned or self.lock_fd is None:
            raise RunClosed("replica failed; close and restore a verified checkpoint")
        try:
            head = _head(await source.replication_head(), self.config)
            if self.source_id is not None and head["source_id"] != self.source_id:
                raise ValueError("foreign replication source")
            if self.checkpoint and head == self.checkpoint["head"]:
                return copy.deepcopy(self.checkpoint)
            self._budget(head, {})
            for name, fd in self.files.items():
                offset = self.checkpoint["head"][name]["offset"] if self.checkpoint else 0
                stop = head[name]["offset"]
                if offset > stop or os.fstat(fd).st_size != offset:
                    raise ValueError("replication source regressed or local suffix is uncommitted")
                while offset < stop:
                    page = await source.replication_page(source_id=head["source_id"], stream=name,
                                                         offset=offset, stop=stop, limit=PAGE_LIMIT)
                    if type(page) is not dict or set(page) != {"source_id", "stream", "offset", "next", "data"} \
                            or page["source_id"] != head["source_id"] or page["stream"] != name \
                            or page["offset"] != offset or type(page["data"]) is not str \
                            or len(page["data"]) > PAGE_LIMIT * 4 // 3:
                        raise ValueError("invalid replication page envelope")
                    raw = base64.b64decode(page["data"], validate=True)
                    if not raw or len(raw) > PAGE_LIMIT or type(page["next"]) is not int \
                            or page["next"] != offset + len(raw) or page["next"] > stop:
                        raise ValueError("replication page gap or offset mismatch")
                    records = list(_frames(raw))
                    self._append(fd, raw)
                    if name == "inputs":
                        for record in records:
                            self.replica.apply(record)
                    offset = page["next"]
                os.fsync(fd)
            self._verify(head)
            state = materialized(self.replica)
            checkpoint = {"protocol": PROTOCOL, "recovery": "verified-prefix-replay", "head": head,
                          "materialized": state, "materialized_sha256": digest(encode(state))}
            self._budget(head, checkpoint)
            _publish(self.root, self._name(head), checkpoint)
            self.checkpoint, self.source_id = checkpoint, head["source_id"]
            return copy.deepcopy(checkpoint)
        except BaseException:
            self.poisoned = True
            raise

    @staticmethod
    def _append(fd, raw):
        os.lseek(fd, 0, os.SEEK_END)
        view = memoryview(raw)
        while view:
            written = os.write(fd, view)
            if written <= 0:
                raise OSError("short replica append")
            view = view[written:]

    def close(self):
        for fd in self.files.values():
            os.close(fd)
        self.files.clear()
        if self.lock_fd is not None:
            os.close(self.lock_fd)
            self.lock_fd = None

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()
