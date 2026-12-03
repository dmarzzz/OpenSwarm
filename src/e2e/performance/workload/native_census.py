#!/usr/bin/env python3
"""Read-only Linux session-role/key census after stop/export and controller close.

Run as root through the existing pinned root SSH connection. This complements
cleanup_check.py; it cannot establish VM cleanup, archive idle or host deletion.
No environment, command line, public-key bytes or file contents are emitted.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import sys
import time

MAX_PIDS = 65536
MAX_READ = 256 << 10
MAX_MATCHES = 1024
MAX_CGROUP_BYTES = 256 << 10


class CensusError(ValueError):
    pass


def require(ok, code):
    if not ok:
        raise CensusError(code)


def pairs(items):
    out = {}
    for k, v in items:
        require(k not in out, "DUPLICATE_FIELD")
        out[k] = v
    return out


def _read(path, limit=MAX_READ):
    """No-follow every component. Proc pseudo-files have size zero, so bound actual bytes."""
    require(path.is_absolute() and ".." not in path.parts, "INVALID_PATH")
    parent = os.open("/", os.O_RDONLY | os.O_DIRECTORY)
    try:
        for part in path.parts[1:-1]:
            child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
            os.close(parent)
            parent = child
        fd = os.open(path.name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
    finally:
        os.close(parent)
    try:
        before = os.fstat(fd)
        require(stat.S_ISREG(before.st_mode) and before.st_size <= limit, "UNSAFE_FILE")
        parts, size = [], 0
        while True:
            block = os.read(fd, min(65536, limit + 1 - size))
            if not block:
                break
            size += len(block)
            require(size <= limit, "FILE_BOUND")
            parts.append(block)
        after = os.fstat(fd)
        require((before.st_dev, before.st_ino, before.st_size, before.st_mtime_ns, before.st_ctime_ns) ==
                (after.st_dev, after.st_ino, after.st_size, after.st_mtime_ns, after.st_ctime_ns), "FILE_CHANGED")
        return b"".join(parts), after
    finally:
        os.close(fd)


def _birth(raw, pid):
    end = raw.rfind(b")")
    require(raw.startswith(str(pid).encode() + b" (") and end > 0, "INVALID_STAT")
    fields = raw[end + 2:].split()
    require(len(fields) >= 20 and fields[19].isdigit(), "INVALID_STARTTIME")
    return int(fields[19])


def _uids(raw):
    fields = [line.split()[1:] for line in raw.splitlines() if line.startswith(b"Uid:")]
    require(len(fields) == 1 and len(fields[0]) == 4 and all(v.isdigit() for v in fields[0]), "INVALID_UIDS")
    return tuple(int(v) for v in fields[0])


def scan_processes(proc: Path, role_uids: dict, deadline_ns: int):
    """Selected-UID process readback. An unreadable entry or a selected-process identity race is unknown, not empty.

    The private proc argument supports captured-kernel tests; production calls
    only /proc. No recursive discovery or process signaling occurs.
    """
    pids = []
    with os.scandir(proc) as entries:
        count = 0
        for entry in entries:
            count += 1
            require(count <= MAX_PIDS + 4096 and time.monotonic_ns() < deadline_ns, "PID_CENSUS_BOUND")
            name = entry.name
            if name.isascii() and name.isdecimal():
                pids.append(int(name))
                require(len(pids) <= MAX_PIDS, "PID_CENSUS_BOUND")
    rows = []
    group_bytes = 0
    selected = set(role_uids.values())
    for pid in sorted(pids):
        require(time.monotonic_ns() < deadline_ns, "CENSUS_DEADLINE")
        directory = proc / str(pid)
        before = _birth(_read(directory / "stat", 8192)[0], pid)
        first = _uids(_read(directory / "status", 65536)[0])
        if not selected.intersection(first):
            # Unselected processes are checked only at their first UID read.
            # This bounded walk is not an atomic process snapshot.
            continue
        require(len(rows) < MAX_MATCHES, "CENSUS_OUTPUT_BOUND")
        group = _read(directory / "cgroup", min(65536, MAX_CGROUP_BYTES - group_bytes))[0]
        group_bytes += len(group)
        require(b"\x00" not in group, "INVALID_CGROUP")
        second = _uids(_read(directory / "status", 65536)[0])
        after = _birth(_read(directory / "stat", 8192)[0], pid)
        require(before == after and first == second, "PROCESS_IDENTITY_CHANGED")
        rows.append({"pid": pid, "startTicks": before, "uids": list(first),
                     "roles": sorted(k for k, uid in role_uids.items() if uid in first),
                     "cgroup": group.decode("utf-8")})
    require(time.monotonic_ns() < deadline_ns, "CENSUS_DEADLINE")
    return rows, len(pids)


def controller_keys_empty(path: Path):
    """Fresh single-run host only: an empty protected file or safely proven absence.

    Inspect each parent via open descriptors before resolving the final name.
    Missing parents, symlinks, unreadable files and writable ownership are unknown.
    No public-key material is returned or retained.
    """
    require(path.is_absolute() and ".." not in path.parts, "INVALID_PATH")
    parent = os.open("/", os.O_RDONLY | os.O_DIRECTORY)
    try:
        for part in path.parts[1:-1]:
            child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
            os.close(parent)
            parent = child
            info = os.fstat(parent)
            require(info.st_uid == 0 and info.st_mode & 0o022 == 0, "KEY_PARENT_UNTRUSTED")
        try:
            fd = os.open(path.name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
        except FileNotFoundError:
            return {"filePresent": False, "controllerKeysEmpty": True}
        try:
            info = os.fstat(fd)
            require(stat.S_ISREG(info.st_mode) and info.st_uid == 0 and
                    info.st_mode & 0o022 == 0 and info.st_nlink == 1, "KEY_FILE_UNTRUSTED")
            # Read a byte as well as checking size; a nonempty file never counts as revoked.
            empty = info.st_size == 0 and os.read(fd, 1) == b""
            after = os.fstat(fd)
            require((info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns) ==
                    (after.st_ino, after.st_size, after.st_mtime_ns, after.st_ctime_ns), "KEY_FILE_CHANGED")
            return {"filePresent": True, "controllerKeysEmpty": empty}
        finally:
            os.close(fd)
    finally:
        os.close(parent)


def collect(run_id: str, deployment_sha256: str, expected_boot_id: str):
    require(sys.platform == "linux" and os.geteuid() == 0, "ROOT_LINUX_REQUIRED")
    require(re.fullmatch(r"[a-z][a-z0-9-]{0,22}[a-z0-9]", run_id), "INVALID_RUN_ID")
    require(re.fullmatch(r"[0-9a-f]{64}", deployment_sha256), "INVALID_DIGEST")
    require(re.fullmatch(r"[0-9a-f-]{36}", expected_boot_id), "INVALID_BOOT_ID")
    started = time.monotonic_ns()
    deadline = started + 10_000_000_000
    boot = Path("/proc/sys/kernel/random/boot_id")
    require(_read(boot, 128)[0].decode().strip() == expected_boot_id, "BOOT_MISMATCH")
    deployment = Path("/etc/openswarm/deployments") / run_id / "deployment.json"
    raw, info = _read(deployment)
    require(info.st_uid == 0 and info.st_mode & 0o222 == 0 and
            hashlib.sha256(raw).hexdigest() == deployment_sha256, "DEPLOYMENT_PIN_MISMATCH")
    desc = json.loads(raw, object_pairs_hook=pairs)
    require(desc.get("run_id") == run_id, "DEPLOYMENT_RUN_MISMATCH")
    roles = {r: desc["roles"][r]["uid"] for r in ("coordinator", "observer")}
    require(all(type(uid) is int and 0 < uid < 2**32 for uid in roles.values()) and
            len(set(roles.values())) == 2, "INVALID_ROLE_UIDS")
    rows, scanned = scan_processes(Path("/proc"), roles, deadline)
    revoked = controller_keys_empty(Path("/etc/openswarm/ssh/controller.authorized_keys"))
    require(_read(boot, 128)[0].decode().strip() == expected_boot_id, "BOOT_CHANGED")
    final, _ = _read(deployment)
    require(final == raw, "DEPLOYMENT_CHANGED")
    ended = time.monotonic_ns()
    require(ended <= deadline, "CENSUS_DEADLINE")
    return {"scope": "bounded post-stop/close session UID census and empty controller-key readback; no VM/archive/cloud claim",
            "runId": run_id, "bootId": expected_boot_id, "deploymentSha256": deployment_sha256,
            "roleUids": roles, "startMonoNs": started, "endMonoNs": ended, "scannedPids": scanned,
            "processes": rows, "revocation": revoked, "sessionRolesAbsent": not rows,
            "complete": True, "ok": not rows and revoked["controllerKeysEmpty"]}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for field in ("run-id", "deployment-sha256", "boot-id"):
        parser.add_argument("--" + field, required=True)
    args = parser.parse_args()
    try:
        receipt = collect(args.run_id, args.deployment_sha256, args.boot_id)
        print(json.dumps(receipt, sort_keys=True))
        raise SystemExit(0 if receipt["ok"] else 2)
    except (OSError, ValueError, KeyError, TypeError, RecursionError) as error:
        print(json.dumps({"complete": False, "ok": False, "errorType": type(error).__name__,
                          "code": str(error) if isinstance(error, CensusError) else "CENSUS_UNAVAILABLE"}))
        raise SystemExit(2) from None
