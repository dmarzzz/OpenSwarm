"""Root-owned cgroup v2 cohorts for fixed host service roles.

Children cannot move themselves out: neither the fresh leaf nor its ancestors
are delegated to service UIDs. A successful stop requires kernel populated=0,
not merely a dead leader. The object retains ownership on failed cleanup.
"""

import os
from pathlib import Path
import re
import sys
import time
import uuid

from .sandbox.firecracker import _trusted_path
from .capacity import SERVICE_AGGREGATE_BYTES, SERVICE_LEAF_MEMORY_BYTES, SERVICE_ROLES

ROOT = Path('/sys/fs/cgroup')
PARENT = ROOT / 'openswarm-services'
LIMITS = {'cpu.max': '100000 100000', 'memory.max': str(SERVICE_LEAF_MEMORY_BYTES),
          'memory.swap.max': '0', 'memory.oom.group': '1', 'pids.max': '128'}
AGGREGATE_LIMITS = {'cpu.max': f'{len(SERVICE_ROLES) * 100000} 100000',
                    'memory.max': str(SERVICE_AGGREGATE_BYTES), 'memory.swap.max': '0',
                    'memory.oom.group': '1', 'pids.max': str(len(SERVICE_ROLES) * 128)}


def _parent_readback():
    _trusted_path(PARENT, directory=True)
    if (PARENT / 'cgroup.procs').read_text().strip():
        raise RuntimeError('service cgroup parent must contain no direct processes')
    actual = {name: (PARENT / name).read_text().strip() for name in AGGREGATE_LIMITS}
    if actual != AGGREGATE_LIMITS:
        raise RuntimeError('aggregate service cgroup limits differ')
    return {'path': str(PARENT), 'limits': actual, 'roles': list(SERVICE_ROLES)}


def _prepare_parent():
    _trusted_path(ROOT, directory=True)
    if not {'cpu', 'memory', 'pids'} <= set((ROOT / 'cgroup.controllers').read_text().split()):
        raise RuntimeError('service cgroup controllers unavailable')
    (ROOT / 'cgroup.subtree_control').write_text('+cpu +memory +pids')
    PARENT.mkdir(mode=0o755, exist_ok=True)
    _trusted_path(PARENT, directory=True)
    if (PARENT / 'cgroup.procs').read_text().strip():
        raise RuntimeError('service cgroup parent must contain no processes')
    events = dict(line.split() for line in (PARENT / 'cgroup.events').read_text().splitlines())
    if events.get('populated') == '0':
        for name, value in AGGREGATE_LIMITS.items():
            (PARENT / name).write_text(value)
    elif events.get('populated') != '1':
        raise RuntimeError('aggregate service population evidence missing')
    # Never change limits under existing services. Every later role verifies
    # the same parent budget before receiving its own launch configuration.
    proof = _parent_readback()
    (PARENT / 'cgroup.subtree_control').write_text('+cpu +memory +pids')
    return proof


class ServiceCgroup:
    def __init__(self, path):
        self.path = path
        info = path.lstat()
        self.identity = (info.st_dev, info.st_ino)
        self.removed = False
        self.stop_proof = None

    @classmethod
    def create(cls, role):
        if sys.platform != 'linux' or os.geteuid() != 0 or role not in SERVICE_ROLES:
            raise RuntimeError('service cgroups require Linux root and a fixed role')
        _prepare_parent()
        path = PARENT / (role + '-' + uuid.uuid4().hex)
        path.mkdir(mode=0o755)
        cohort = cls(path)
        try:
            for name, value in LIMITS.items():
                (path / name).write_text(value)
            cohort.readback()
            return cohort
        except BaseException as error:
            try:
                cohort.remove()
            except Exception as cleanup_error:
                error.add_note('Service cgroup cleanup unverified: ' + type(cleanup_error).__name__)
            raise

    def _owned(self):
        if self.removed:
            raise RuntimeError('service cgroup has already been removed')
        _trusted_path(self.path, directory=True)
        info = self.path.lstat()
        if (info.st_dev, info.st_ino) != self.identity:
            raise RuntimeError('service cgroup identity changed')

    def readback(self):
        self._owned()
        actual = {name: (self.path / name).read_text().strip() for name in LIMITS}
        if actual != LIMITS:
            raise RuntimeError('service cgroup limit readback differs')
        if not (self.path / 'cgroup.kill').exists():
            raise RuntimeError('kernel lacks service cgroup.kill')
        return {'path': str(self.path), 'limits': actual, 'aggregate': _parent_readback()}

    def attach(self, pid):
        if type(pid) is not int or pid <= 0:
            raise ValueError('invalid service leader PID')
        self._owned()
        (self.path / 'cgroup.procs').write_text(str(pid))
        expected = '/' + str(self.path.relative_to(ROOT))
        if (Path('/proc') / str(pid) / 'cgroup').read_text().strip() != '0::' + expected:
            raise RuntimeError('service leader cgroup attachment differs')
        if str(pid) not in (self.path / 'cgroup.procs').read_text().split():
            raise RuntimeError('service leader missing from assigned cgroup')
        return self.readback()

    def empty(self):
        self._owned()
        raw = (self.path / 'cgroup.events').read_text()
        if len(raw) > 4096:
            raise RuntimeError('oversized service cgroup events')
        events = dict(line.split() for line in raw.splitlines())
        if events.get('populated') not in {'0', '1'}:
            raise RuntimeError('missing service cgroup population evidence')
        return events['populated'] == '0' and not (self.path / 'cgroup.procs').read_text().strip()

    def kill(self, timeout=5):
        self._owned()
        was_empty = self.empty()
        (self.path / 'cgroup.kill').write_text('1')
        deadline = time.monotonic() + timeout
        while not self.empty():
            if time.monotonic() >= deadline:
                raise RuntimeError('service cgroup death is unproven')
            time.sleep(.02)
        self.stop_proof = {'path': str(self.path), 'populated': 0,
                           'cgroup_empty': True, 'empty_before_kill': was_empty}
        return dict(self.stop_proof)

    def remove(self):
        if self.removed:
            return
        if not self.empty():
            raise RuntimeError('refusing to remove populated service cgroup')
        # No recursive deletion: unexpected nested groups remain for inspection.
        if not re.fullmatch(r'(world|edge|recorder|scorer|runner)-[0-9a-f]{32}', self.path.name):
            raise RuntimeError('invalid owned service cgroup leaf')
        self.path.rmdir()
        self.removed = True
