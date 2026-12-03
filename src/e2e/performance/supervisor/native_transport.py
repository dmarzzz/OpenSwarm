"""Bounded transport for the existing ``oswhost.Run.remote_factory`` boundary.

The injected builder pins SSH configuration, identity and role; it must disable
ProxyCommand/ProxyJump/ControlMaster and may not start unmanaged local children.
Commands remain in the caller's guardian group. This module reaps only its direct
SSH child, never claims remote cleanup, and never retries. A separate native owner
must enforce remote deadlines after a laptop/network failure. Regular local file
I/O requires a responsive filesystem; the outer guardian also bounds this process.

``run`` and ``fetch`` match oswhost's Result interface. Tree copies deliberately
refuse: the native adapter requires a pinned kit already present on the host.
Returned output is private data, never automatically logged. Errors contain codes
only; callers must retain the bounded result without printing arbitrary contents.
"""

from __future__ import annotations

from dataclasses import dataclass, field
import gzip
import hashlib
import io
import math
import os
from pathlib import Path
import selectors
import shlex
import stat
import subprocess
import tarfile
import time
from typing import Callable
import uuid
import zlib


@dataclass(frozen=True)
class Result:
    """Same public fields as oswhost.remote.Result; bytes are absent from repr."""

    rc: int
    out: bytes = field(default=b"", repr=False)
    err: bytes = field(default=b"", repr=False)

    @property
    def text(self) -> str:
        return self.out.decode(errors="replace")


class TransportError(RuntimeError):
    """Fail-closed code plus bounded output; cleanup refers to the direct child."""

    def __init__(self, code: str, *, result: Result | None = None,
                 child_reaped: bool = True, partial: Path | None = None):
        super().__init__(code)
        self.code = code
        self.result = result
        self.child_reaped = child_reaped
        self.partial = partial


def _integer(value, minimum, maximum):
    return type(value) is int and minimum <= value <= maximum


@dataclass(frozen=True)
class Limits:
    """Per-operation payload ceilings, not network wire bytes or run admission.

    The native adapter must supply limits from its admitted workload/retention
    budgets; these defaults confer no authorization to spend or retain that much.
    """

    stdout_bytes: int = 4 << 20
    stderr_bytes: int = 1 << 20
    stdin_bytes: int = 1 << 30
    download_bytes: int = 8 << 30
    terminate_s: float = 0.2
    cleanup_s: float = 3.0

    def __post_init__(self):
        for n in (self.stdout_bytes, self.stderr_bytes):
            if not _integer(n, 1, 16 << 20):
                raise TransportError("INVALID_OUTPUT_LIMIT")
        for n in (self.stdin_bytes, self.download_bytes):
            if not _integer(n, 1, 1 << 40):
                raise TransportError("INVALID_FILE_LIMIT")
        for n, maximum in ((self.terminate_s, 2), (self.cleanup_s, 10)):
            if type(n) not in (float, int) or not math.isfinite(n) or not .01 <= n <= maximum:
                raise TransportError("INVALID_CLEANUP_LIMIT")


def _deadline(deadline_ns: int) -> None:
    if not _integer(deadline_ns, 1, 2**63 - 1) or time.monotonic_ns() >= deadline_ns:
        raise TransportError("DEADLINE_EXPIRED")


def _identity(info):
    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def _regular(path: Path, cap: int):
    # O_NONBLOCK prevents opening a substituted FIFO from blocking before fstat.
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_size > cap:
            raise TransportError("INPUT_FILE_INVALID_OR_TOO_LARGE")
        return os.fdopen(fd, "rb", buffering=0), _identity(info)
    except BaseException:
        os.close(fd)
        raise


class BoundedSSH:
    """One finite-deadline transport; safe to inject as a Run remote factory.

    ``argv_builder(command)`` returns an absolute executable and bounded argv.
    ``fetch_check(path, deadline_ns)`` runs before publication/return; use
    preflight_gzip_tar for all workflow.export gzip downloads. Absent check means
    byte transport only and must not be used with workflow.safe_extract.
    """

    def __init__(self, argv_builder: Callable[[str], list[str]], deadline_ns: int,
                 limits: Limits = Limits(), *, fetch_check: Callable | None = None):
        if os.name != "posix" or not hasattr(os, "O_NOFOLLOW"):
            raise TransportError("POSIX_TRANSPORT_REQUIRED")
        _deadline(deadline_ns)
        self.argv_builder, self.deadline_ns, self.limits = argv_builder, deadline_ns, limits
        self.fetch_check = fetch_check

    def _end(self, timeout):
        if type(timeout) not in (int, float) or not math.isfinite(timeout) or not 0 < timeout <= 86400:
            raise TransportError("INVALID_TIMEOUT")
        deadline = min(self.deadline_ns, time.monotonic_ns() + int(timeout * 1e9))
        _deadline(deadline)
        return deadline

    def _argv(self, command):
        if not isinstance(command, str) or not command or "\0" in command or len(command.encode()) > 65536:
            raise TransportError("INVALID_COMMAND")
        argv = self.argv_builder(command)
        if (not isinstance(argv, list) or not 1 <= len(argv) <= 128
                or any(not isinstance(a, str) or "\0" in a for a in argv)
                or not Path(argv[0]).is_absolute()
                or sum(len(a.encode()) for a in argv) > 131072):
            raise TransportError("INVALID_TRANSPORT_ARGV")
        return argv

    def _execute(self, command, deadline, *, stdin=None, stdin_path=None, sink=None):
        if stdin is not None and stdin_path is not None:
            raise TransportError("AMBIGUOUS_STDIN")
        if stdin is not None and (not isinstance(stdin, bytes) or len(stdin) > self.limits.stdin_bytes):
            raise TransportError("STDIN_LIMIT")
        source = process = None
        selector = selectors.DefaultSelector()
        captured = {"stdout": bytearray(), "stderr": bytearray()}
        seen = {"stdout": 0, "stderr": 0, "stdin": 0}
        input_identity = None
        input_buffer = b""
        failure = None
        reaped = True
        try:
            if stdin_path is not None:
                source, input_identity = _regular(Path(stdin_path), self.limits.stdin_bytes)
            else:
                source = io.BytesIO(stdin or b"")
            argv = self._argv(command)
            if input_identity is not None and _identity(os.fstat(source.fileno())) != input_identity:
                raise TransportError("STDIN_FILE_CHANGED")
            _deadline(deadline)  # Builder/file setup cannot extend dispatch admission.
            process = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                       stderr=subprocess.PIPE, close_fds=True,
                                       env={"PATH": os.defpath, "LC_ALL": "C"})
            reaped = False
            for stream, event in (("stdout", selectors.EVENT_READ), ("stderr", selectors.EVENT_READ),
                                  ("stdin", selectors.EVENT_WRITE)):
                pipe = getattr(process, stream)
                os.set_blocking(pipe.fileno(), False)
                selector.register(pipe, event, stream)
            while selector.get_map():
                _deadline(deadline)
                events = selector.select(min(.02, max(0, (deadline - time.monotonic_ns()) / 1e9)))
                for key, _ in events:
                    _deadline(deadline)
                    kind = key.data
                    if kind == "stdin":
                        if not input_buffer:
                            input_buffer = source.read(min(65536, self.limits.stdin_bytes - seen[kind] + 1))
                            _deadline(deadline)
                            if len(input_buffer) > self.limits.stdin_bytes - seen[kind]:
                                raise TransportError("STDIN_LIMIT")
                            if not input_buffer:
                                selector.unregister(key.fileobj)
                                key.fileobj.close()
                                continue
                        try:
                            n = os.write(key.fd, input_buffer)
                        except BlockingIOError:
                            continue
                        except BrokenPipeError:
                            raise TransportError("STDIN_NOT_CONSUMED") from None
                        seen[kind] += n
                        input_buffer = input_buffer[n:]
                    else:
                        try:
                            data = os.read(key.fd, 65536)
                        except BlockingIOError:
                            continue
                        if not data:
                            selector.unregister(key.fileobj)
                            key.fileobj.close()
                            continue
                        cap = (self.limits.download_bytes if sink is not None and kind == "stdout"
                               else getattr(self.limits, kind + "_bytes"))
                        kept = data[:max(0, cap - seen[kind])]
                        seen[kind] += len(data)
                        if sink is not None and kind == "stdout":
                            if kept and sink.write(kept) != len(kept):
                                raise TransportError("SHORT_DOWNLOAD_WRITE")
                        else:
                            captured[kind].extend(kept)
                        if seen[kind] > cap:
                            raise TransportError("DOWNLOAD_LIMIT" if sink is not None and kind == "stdout"
                                                 else kind.upper() + "_LIMIT")
                        _deadline(deadline)
            if input_identity is not None and (_identity(os.fstat(source.fileno())) != input_identity
                                               or seen["stdin"] != input_identity[2]):
                raise TransportError("STDIN_FILE_CHANGED")
            _deadline(deadline)
            process.wait(timeout=max(.001, (deadline - time.monotonic_ns()) / 1e9))
            reaped = True
            _deadline(deadline)
        except TransportError as error:
            failure = error.code
        except subprocess.TimeoutExpired:
            failure = "DEADLINE_EXPIRED"
        except (OSError, ValueError):
            failure = "TRANSPORT_IO_FAILURE"
        finally:
            if process is not None:
                # Popen owns this child and handles exit races. No group signalling or
                # recovery from numeric PIDs; the outer guardian owns the local tree.
                if not reaped:
                    try:
                        process.terminate()
                        process.wait(timeout=self.limits.terminate_s)
                        reaped = True
                    except subprocess.TimeoutExpired:
                        try:
                            process.kill()
                            process.wait(timeout=self.limits.cleanup_s)
                            reaped = True
                        except (OSError, subprocess.TimeoutExpired):
                            failure = failure or "LOCAL_CHILD_CLEANUP_UNCONFIRMED"
                    except OSError:
                        failure = failure or "LOCAL_CHILD_CLEANUP_UNCONFIRMED"
                for stream in (process.stdin, process.stdout, process.stderr):
                    stream.close()
            selector.close()
            if source is not None:
                source.close()
        result = Result(process.returncode if process is not None and reaped else 125,
                        bytes(captured["stdout"]), bytes(captured["stderr"]))
        if failure:
            raise TransportError(failure, result=result, child_reaped=reaped)
        return result

    def run(self, command, stdin=None, timeout=600, stdin_path=None):
        """One attempt, with streaming stdin; stdout/stderr caps are independent."""
        return self._execute(command, self._end(timeout), stdin=stdin, stdin_path=stdin_path)

    def fetch(self, remote, local, timeout=3600):
        """Retain failed partial downloads; publish checked bytes without overwrite."""
        deadline = self._end(timeout)
        if not isinstance(remote, str) or not remote or "\0" in remote or len(remote.encode()) > 4096:
            raise TransportError("INVALID_REMOTE_PATH")
        local = Path(local)
        partial = local.with_name(local.name + ".partial-" + uuid.uuid4().hex)
        result = None
        try:
            if local.exists() or local.is_symlink():
                raise TransportError("DOWNLOAD_EXISTS")
            with os.fdopen(os.open(partial, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                                   0o600), "wb", buffering=0) as sink:
                result = self._execute("cat -- " + shlex.quote(remote), deadline, sink=sink)
                sink.flush()
                os.fsync(sink.fileno())
            _deadline(deadline)
            if result.rc != 0:
                raise TransportError("DOWNLOAD_COMMAND_FAILED", result=result)
            identity = _identity(partial.lstat())
            if self.fetch_check is not None:
                try:
                    self.fetch_check(partial, deadline)
                except TransportError:
                    raise
                except Exception:
                    raise TransportError("DOWNLOAD_CHECK_FAILED", result=result) from None
            if _identity(partial.lstat()) != identity:
                raise TransportError("DOWNLOAD_CHANGED_DURING_CHECK")
            _deadline(deadline)
            try:
                os.link(partial, local, follow_symlinks=False)  # atomic no-replace publication
            except FileExistsError:
                raise TransportError("DOWNLOAD_DESTINATION_RACE", result=result) from None
            partial.unlink()
            directory = os.open(local.parent, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(directory)
            finally:
                os.close(directory)
            _deadline(deadline)
            return result
        except TransportError as error:
            error.partial = partial if partial.exists() else None
            raise
        except OSError:
            raise TransportError("DOWNLOAD_IO_FAILURE", result=result,
                                 partial=partial if partial.exists() else None) from None

    def push_tree(self, *_args, **_kwargs):
        raise TransportError("TREE_TRANSFER_UNSUPPORTED_REQUIRE_PINNED_HOST_KIT")

    pull_tree = push_tree


@dataclass(frozen=True)
class TarLimits:
    """Gzip download and decompressed tar limits, including headers and padding."""

    compressed_bytes: int = 8 << 30
    expanded_bytes: int = 16 << 30
    file_bytes: int = 8 << 30
    members: int = 100000
    path_bytes: int = 1024
    metadata_bytes: int = 16 << 20

    def __post_init__(self):
        if (any(not _integer(n, 1, 1 << 40) for n in
                (self.compressed_bytes, self.expanded_bytes, self.file_bytes))
                or not _integer(self.members, 1, 100000)
                or not _integer(self.path_bytes, 1, 4096)
                or not _integer(self.metadata_bytes, 1, 64 << 20)):
            raise TransportError("INVALID_TAR_LIMIT")


@dataclass(frozen=True)
class TarReceipt:
    """Preflight of one owned local file; not archive acceptance or extraction."""

    sha256: str
    compressed_bytes: int
    expanded_bytes: int
    members: int
    file_bytes: int
    identity: tuple


class _Compressed:
    def __init__(self, source, cap, deadline):
        self.source, self.cap, self.deadline = source, cap, deadline
        self.count, self.digest = 0, hashlib.sha256()

    def read(self, size=-1):
        _deadline(self.deadline)
        data = self.source.read(min(65536, self.cap - self.count + 1) if size < 0
                                else min(size, 65536, self.cap - self.count + 1))
        self.count += len(data)
        if self.count > self.cap:
            raise TransportError("TAR_COMPRESSED_LIMIT")
        self.digest.update(data)
        _deadline(self.deadline)
        return data


def preflight_gzip_tar(path: Path, deadline_ns: int, limits: TarLimits = TarLimits()) -> TarReceipt:
    """Stream-check regular files/directories and bounded GNU long-name headers.

    PAX, sparse files, links/devices, duplicate/conflicting paths and nonzero data
    after the two end blocks refuse. GNU tar's zero record padding is allowed.
    No tarfile iterator is used: extension sizes are checked before allocation.
    Extraction must use this unchanged private file inside the caller-owned tree.
    """
    source = None
    try:
        _deadline(deadline_ns)
        source, identity = _regular(Path(path), limits.compressed_bytes)
        compressed = _Compressed(source, limits.compressed_bytes, deadline_ns)
        expanded = count = total = headers = metadata = 0
        paths, ancestors = {}, set()
        pending_name = None
        with gzip.GzipFile(fileobj=compressed, mode="rb") as stream:
            def read(n):
                nonlocal expanded
                _deadline(deadline_ns)
                data = stream.read(n)
                expanded += len(data)
                if expanded > limits.expanded_bytes:
                    raise TransportError("TAR_EXPANDED_LIMIT")
                _deadline(deadline_ns)
                return data

            while True:
                block = read(512)
                if len(block) != 512:
                    raise TransportError("TAR_TRUNCATED")
                if block == bytes(512):
                    if pending_name is not None or read(512) != bytes(512):
                        raise TransportError("TAR_BAD_END")
                    while data := read(65536):
                        if any(data):
                            raise TransportError("TAR_TRAILING_DATA")
                    break
                headers += 1
                if headers > limits.members * 2:
                    raise TransportError("TAR_HEADER_LIMIT")
                member = tarfile.TarInfo.frombuf(block, "utf-8", "strict")
                if member.type == tarfile.GNUTYPE_LONGNAME:
                    if pending_name is not None or not 1 <= member.size <= limits.path_bytes + 1:
                        raise TransportError("TAR_LONG_NAME_LIMIT")
                    data = read((member.size + 511) // 512 * 512)
                    if len(data) != (member.size + 511) // 512 * 512 or data[member.size - 1] != 0:
                        raise TransportError("TAR_LONG_NAME_INVALID")
                    pending_name = data[:member.size - 1].decode("utf-8")
                    continue
                if member.type not in (tarfile.REGTYPE, tarfile.AREGTYPE, tarfile.DIRTYPE):
                    raise TransportError("TAR_TYPE_REFUSED")
                name = pending_name if pending_name is not None else member.name
                pending_name = None
                name = name.rstrip("/") if member.isdir() else name
                parts = name.split("/")
                if (not name or len(name.encode()) > limits.path_bytes or "\\" in name
                        or not name.isprintable()
                        or (len(parts[0]) >= 2 and parts[0][1] == ":")
                        or any(p in ("", ".", "..") for p in parts)):
                    raise TransportError("TAR_PATH_REFUSED")
                if name in paths or any(paths.get("/".join(parts[:i])) == "file" for i in range(1, len(parts))):
                    raise TransportError("TAR_PATH_CONFLICT")
                if not member.isdir() and name in ancestors:
                    raise TransportError("TAR_PATH_CONFLICT")
                prefixes = {"/".join(parts[:i]) for i in range(1, len(parts))}
                metadata += len(name.encode()) + 64
                metadata += sum(len(p.encode()) + 64 for p in prefixes - ancestors)
                if metadata > limits.metadata_bytes:
                    raise TransportError("TAR_METADATA_LIMIT")
                paths[name] = "dir" if member.isdir() else "file"
                ancestors.update(prefixes)
                count += 1
                if count > limits.members:
                    raise TransportError("TAR_MEMBER_LIMIT")
                if member.size < 0 or member.size > limits.file_bytes or (member.isdir() and member.size):
                    raise TransportError("TAR_MEMBER_SIZE")
                total += member.size
                remaining = (member.size + 511) // 512 * 512
                while remaining:
                    data = read(min(65536, remaining))
                    if not data:
                        raise TransportError("TAR_TRUNCATED")
                    remaining -= len(data)
        if _identity(os.fstat(source.fileno())) != identity or _identity(Path(path).lstat()) != identity:
            raise TransportError("TAR_FILE_CHANGED")
        return TarReceipt(compressed.digest.hexdigest(), compressed.count, expanded, count, total, identity)
    except TransportError:
        raise
    except (OSError, ValueError, UnicodeError, tarfile.TarError, EOFError, zlib.error):
        raise TransportError("TAR_INVALID") from None
    finally:
        if source is not None:
            source.close()
