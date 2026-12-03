"""Privileged readback of the pinned native proxy's private Prisma listener.

Prisma's Python client uses a separate HTTP query engine as well as PostgreSQL.
The engine chooses an ephemeral port. Grant only the verified socket, and repeat
this readback with ``expected=proof`` immediately before admitting guests. A
restart invalidates the proof; callers must fail closed, never widen the grant.
Root-owned provisioning and the kernel's proc/cgroup views are trusted here.
"""

import hashlib
import os
from pathlib import Path
import stat
import subprocess
import sys


SERVICE = 'openswarm-model-proxy.service'
ENGINE = Path('/opt/openswarm/models/prisma/query-engine')
PROXY_UID = 65012
CONTROL_GROUP = '/system.slice/' + SERVICE


class DeploymentError(RuntimeError):
    """The live deployment does not match its operator-owned contract."""


def _read(path, limit=65536):
    with path.open('rb') as handle:
        value = handle.read(limit + 1)
    if len(value) > limit:
        raise DeploymentError('deployment readback exceeds its bound')
    return value.decode('ascii')


def _systemd():
    result = subprocess.run(
        ['/usr/bin/systemctl', 'show', SERVICE, '-p', 'MainPID', '-p', 'User',
         '-p', 'ControlGroup', '-p', 'ActiveState'],
        check=True, capture_output=True, text=True, timeout=5,
    )
    if len(result.stdout) > 4096:
        raise DeploymentError('oversized systemd readback')
    return dict(line.split('=', 1) for line in result.stdout.splitlines())


def _identity(proc, pid, uid, group):
    directory = proc / str(pid)
    rows = dict(line.split(':', 1) for line in _read(directory / 'status').splitlines()
                if ':' in line)
    if rows.get('Uid', '').split() != [str(uid)] * 4:
        raise DeploymentError('proxy process UID mismatch')
    if _read(directory / 'cgroup').strip() != '0::' + group:
        raise DeploymentError('proxy process cgroup mismatch')
    # comm may contain spaces and parentheses; fields after its final ')' start
    # at field 3. Field 22 is the start time, which disambiguates PID reuse.
    fields = _read(directory / 'stat').rsplit(')', 1)[1].split()
    return int(fields[19])


def _trusted_engine(path, owner_uid):
    if not path.is_absolute():
        raise DeploymentError('engine path must be absolute')
    for item in [*reversed(path.parents), path]:
        info = item.lstat()
        wanted = stat.S_ISREG if item == path else stat.S_ISDIR
        if not wanted(info.st_mode) or info.st_uid != owner_uid or info.st_mode & 0o022:
            raise DeploymentError('engine path is not immutable operator-owned storage')
    descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    try:
        info = os.fstat(descriptor)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != owner_uid or info.st_mode & 0o022:
            raise DeploymentError('engine file changed during readback')
        digest = hashlib.sha256()
        with os.fdopen(descriptor, 'rb', closefd=False) as handle:
            for chunk in iter(lambda: handle.read(1 << 20), b''):
                digest.update(chunk)
        after = os.fstat(descriptor)
        if (info.st_size, info.st_mtime_ns, info.st_ctime_ns) != (
                after.st_size, after.st_mtime_ns, after.st_ctime_ns):
            raise DeploymentError('engine file changed during hashing')
        return (info.st_dev, info.st_ino), digest.hexdigest()
    finally:
        os.close(descriptor)


def _inspect_engine(proc, cgroups, engine, systemd, *, uid=PROXY_UID, owner_uid=0):
    """Internal injectable readback for fake-kernel regression tests."""
    if (systemd.get('ActiveState') != 'active' or systemd.get('User') != str(uid)
            or systemd.get('ControlGroup') != CONTROL_GROUP):
        raise DeploymentError('proxy service identity mismatch')
    main_pid = int(systemd['MainPID'])
    if main_pid <= 0:
        raise DeploymentError('proxy service has no live main process')
    group = cgroups / CONTROL_GROUP.lstrip('/') / 'cgroup.procs'
    members = {int(value) for value in _read(group, 8192).split()}
    if main_pid not in members or len(members) > 256 or any(pid <= 0 for pid in members):
        raise DeploymentError('proxy service process membership mismatch')
    main_start = _identity(proc, main_pid, uid, CONTROL_GROUP)
    file_identity, digest = _trusted_engine(engine, owner_uid)
    candidates = []
    for pid in members:
        try:
            target = os.readlink(proc / str(pid) / 'exe')
        except FileNotFoundError:
            continue
        if target == str(engine):
            candidates.append(pid)
    if len(candidates) != 1:
        raise DeploymentError('expected exactly one pinned Prisma query engine')
    pid = candidates[0]
    directory = proc / str(pid)
    start = _identity(proc, pid, uid, CONTROL_GROUP)
    executable = (directory / 'exe').stat()
    if (executable.st_dev, executable.st_ino) != file_identity:
        raise DeploymentError('running engine differs from provisioned engine')
    sockets = set()
    descriptors = list((directory / 'fd').iterdir())
    if len(descriptors) > 4096:
        raise DeploymentError('too many engine descriptors')
    for descriptor in descriptors:
        try:
            target = os.readlink(descriptor)
        except FileNotFoundError:
            continue
        if target.startswith('socket:[') and target.endswith(']'):
            sockets.add(target[8:-1])
    listeners = []
    for family in ('tcp', 'tcp6'):
        for line in _read(directory / 'net' / family, 4 << 20).splitlines()[1:]:
            fields = line.split()
            if len(fields) < 10:
                raise DeploymentError('malformed kernel TCP readback')
            if fields[3] == '0A' and fields[9] in sockets:
                listeners.append((family, fields[1], fields[9]))
    if len(listeners) != 1 or listeners[0][0] != 'tcp':
        raise DeploymentError('expected one IPv4 engine listener')
    address, encoded_port = listeners[0][1].split(':')
    port = int(encoded_port, 16)
    if address != '0100007F' or not 1024 <= port <= 65535:
        raise DeploymentError('engine listener must bind exactly 127.0.0.1')
    if (_identity(proc, pid, uid, CONTROL_GROUP) != start
            or _identity(proc, main_pid, uid, CONTROL_GROUP) != main_start
            or pid not in {int(value) for value in _read(group, 8192).split()}):
        raise DeploymentError('proxy restarted during readback')
    final = engine.lstat()
    if (final.st_dev, final.st_ino) != file_identity:
        raise DeploymentError('provisioned engine changed during readback')
    return {'service': SERVICE, 'uid': uid, 'cgroup': CONTROL_GROUP,
            'main_pid': main_pid, 'main_start_ticks': main_start,
            'engine_pid': pid, 'engine_start_ticks': start,
            'engine_path': str(engine), 'engine_sha256': digest,
            'engine_device': file_identity[0], 'engine_inode': file_identity[1],
            'host': '127.0.0.1', 'port': port, 'socket_inode': listeners[0][2]}


def inspect_prisma_engine(*, expected=None):
    """Return a nonsecret, JSON-safe socket proof, or fail closed.

    Requires Linux root to inspect the separate service UID. ``expected`` is a
    previous returned dict; exact equality is required. This is instantaneous
    evidence, not a lifetime lock: a subsequent service restart requires a new
    operator admission cycle; the existing grant remains limited to its old port.
    """
    if sys.platform != 'linux' or os.geteuid() != 0:
        raise DeploymentError('Prisma engine readback requires Linux root')
    try:
        metadata = _systemd()
        proof = _inspect_engine(Path('/proc'), Path('/sys/fs/cgroup'), ENGINE, metadata)
        if _systemd() != metadata:
            raise DeploymentError('proxy service changed during readback')
        if expected is not None and expected != proof:
            raise DeploymentError('proxy engine changed since network admission')
        return proof
    except (OSError, ValueError, KeyError, IndexError, subprocess.SubprocessError) as error:
        raise DeploymentError('cannot verify the native Prisma engine') from error
