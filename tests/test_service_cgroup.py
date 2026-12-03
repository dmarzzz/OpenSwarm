import asyncio
import json
import os
from pathlib import Path
import signal
import sys
import time

import pytest

from openswarm.service_cgroup import AGGREGATE_LIMITS, LIMITS, ServiceCgroup, _prepare_parent
from openswarm.service_process import ServiceProcess, process_limits, read_limits, recording_terminal
from openswarm.journal import encode


class Evidence:
    def __init__(self):
        self.events = []

    def event(self, value):
        self.events.append(value)

    def blob(self, name, data):
        pass


@pytest.mark.parametrize('role', ['recorder', 'scorer'])
@pytest.mark.parametrize('ok', [True, False])
def test_recording_terminal_identity_is_process_owned(monkeypatch, role, ok):
    uid = 65013 if role == 'recorder' else 65014
    monkeypatch.setattr(os, 'geteuid', lambda: uid)
    monkeypatch.setattr(os, 'getpid', lambda: 12345)
    value = recording_terminal(role, {'ok': ok, 'kind': 'spoofed', 'uid': 0, 'pid': 1})
    assert value == {'kind': role + '-terminal', 'ok': ok, 'uid': uid, 'pid': 12345}


@pytest.fixture
def cgroup(tmp_path, monkeypatch):
    monkeypatch.setattr('openswarm.service_cgroup.PARENT', tmp_path)
    for name, value in AGGREGATE_LIMITS.items():
        (tmp_path / name).write_text(value)
    (tmp_path / 'cgroup.procs').write_text('')
    path = tmp_path / ('world-' + 'a' * 32)
    path.mkdir()
    for name, value in LIMITS.items():
        (path / name).write_text(value)
    (path / 'cgroup.events').write_text('populated 1\nfrozen 0\n')
    (path / 'cgroup.procs').write_text('123\n')
    (path / 'cgroup.kill').touch()
    monkeypatch.setattr('openswarm.service_cgroup._trusted_path', lambda *a, **k: None)
    return ServiceCgroup(path)


def test_aggregate_budget_is_verified_without_mutating_populated_parent(tmp_path, monkeypatch):
    root = tmp_path / 'cgroup'
    root.mkdir()
    parent = root / 'openswarm-services'
    parent.mkdir()
    (root / 'cgroup.controllers').write_text('cpu memory pids')
    (parent / 'cgroup.procs').write_text('')
    (parent / 'cgroup.events').write_text('populated 0\n')
    monkeypatch.setattr('openswarm.service_cgroup.ROOT', root)
    monkeypatch.setattr('openswarm.service_cgroup.PARENT', parent)
    monkeypatch.setattr('openswarm.service_cgroup._trusted_path', lambda *a, **k: None)
    assert _prepare_parent()['limits'] == AGGREGATE_LIMITS
    (parent / 'cgroup.events').write_text('populated 1\n')
    assert _prepare_parent()['limits'] == AGGREGATE_LIMITS
    (parent / 'memory.max').write_text('max')
    with pytest.raises(RuntimeError, match='aggregate'):
        _prepare_parent()
    assert (parent / 'memory.max').read_text() == 'max'


def test_cgroup_limits_are_read_back_and_identity_cannot_change(cgroup):
    assert cgroup.readback()['limits'] == LIMITS
    (cgroup.path / 'memory.swap.max').write_text('max')
    with pytest.raises(RuntimeError, match='limit readback'):
        cgroup.readback()
    cgroup.identity = (-1, -1)
    with pytest.raises(RuntimeError, match='identity changed'):
        cgroup.empty()


def test_live_cohort_cannot_be_removed_or_claimed_dead(cgroup):
    with pytest.raises(RuntimeError, match='populated'):
        cgroup.remove()
    with pytest.raises(RuntimeError, match='death is unproven'):
        cgroup.kill(timeout=0)
    assert not cgroup.removed and cgroup.stop_proof is None


def test_kill_requires_both_kernel_population_and_member_evidence(cgroup, monkeypatch):
    original = Path.write_text

    def write(path, value, *args, **kwargs):
        result = original(path, value, *args, **kwargs)
        if path == cgroup.path / 'cgroup.kill':
            original(cgroup.path / 'cgroup.events', 'populated 0\nfrozen 0\n')
            original(cgroup.path / 'cgroup.procs', '')
        return result

    monkeypatch.setattr(Path, 'write_text', write)
    proof = cgroup.kill()
    assert proof['cgroup_empty'] and not proof['empty_before_kill']


async def test_close_kills_cohort_after_leader_exit_and_drains_inherited_pipes(monkeypatch):
    class Process:
        pid = 123
        returncode = 0
        stdin = None
        stdout = asyncio.StreamReader()
        stderr = asyncio.StreamReader()

        async def wait(self):
            return self.returncode

    class Cohort:
        removed = False
        calls = 0

        def kill(self):
            self.calls += 1
            # The owned kill closes inherited pipes even though the leader died.
            loop.call_soon_threadsafe(process.stdout.feed_eof)
            loop.call_soon_threadsafe(process.stderr.feed_eof)
            return {'cgroup_empty': True, 'populated': 0, 'empty_before_kill': False}

        def remove(self):
            self.removed = True

    loop = asyncio.get_running_loop()
    process, cohort, evidence = Process(), Cohort(), Evidence()
    signals = []
    monkeypatch.setattr(signal, 'pidfd_send_signal', lambda fd, sig: signals.append((fd, sig)), raising=False)
    monkeypatch.setattr(os, 'close', lambda fd: None)
    monkeypatch.setattr(os, 'killpg', lambda *a: pytest.fail('numeric process groups must not be signalled'))
    child = ServiceProcess('edge', process, evidence, cohort, 77)
    await asyncio.wait_for(child.close(), 1)
    assert child.closed and cohort.removed and cohort.calls == 1
    assert signals == [(77, signal.SIGTERM)]
    assert evidence.events[-1]['cgroup']['cgroup_empty']


async def test_failed_kill_retains_service_ownership(monkeypatch):
    class Process:
        pid = 123
        returncode = 0
        stdin = None
        stdout = asyncio.StreamReader()
        stderr = asyncio.StreamReader()

        async def wait(self):
            return 0

    class Cohort:
        removed = False

        def kill(self):
            raise OSError('injected missing cgroup')

    process = Process()
    process.stdout.feed_eof()
    process.stderr.feed_eof()
    monkeypatch.setattr(signal, 'pidfd_send_signal', lambda *a: None, raising=False)
    child = ServiceProcess('edge', process, Evidence(), Cohort(), 77)
    with pytest.raises(RuntimeError, match='not fully proven'):
        await child.close()
    assert not child.closed and child.pidfd == 77


@pytest.mark.parametrize('failure', ['pidfd', 'attach'])
async def test_failed_start_retains_handle_before_secret_admission(monkeypatch, failure):
    class Process:
        pid = 123
        returncode = None
        stdout = asyncio.StreamReader()
        stderr = asyncio.StreamReader()

        async def wait(self):
            return self.returncode

    process = Process()
    process.stdout.feed_data(encode({'kind': 'service-process-ready', 'role': 'edge', 'pid': 123}))

    class Input:
        writes = []

        def write(self, raw):
            self.writes.append(raw)

        def close(self):
            process.returncode = 1
            process.stdout.feed_eof()
            process.stderr.feed_eof()

    process.stdin = Input()

    class Cohort:
        removed = False

        def attach(self, pid):
            raise OSError('injected attach failure')

        def kill(self):
            return {'cgroup_empty': True, 'populated': 0, 'empty_before_kill': True}

        def remove(self):
            self.removed = True

    cohort = Cohort()

    async def create(*args, **kwargs):
        return process

    def pidfd(pid):
        if failure == 'pidfd':
            raise OSError('injected pidfd failure')
        return 77

    monkeypatch.setattr('openswarm.service_process.sys.platform', 'linux')
    monkeypatch.setattr('openswarm.service_process.os.geteuid', lambda: 0)
    monkeypatch.setattr('openswarm.service_process._process_start_time', lambda pid: '1')
    monkeypatch.setattr('openswarm.service_process.read_status', lambda *a: {})
    monkeypatch.setattr('openswarm.service_process.read_limits', lambda *a: {})
    monkeypatch.setattr(ServiceCgroup, 'create', lambda role: cohort)
    monkeypatch.setattr(asyncio, 'create_subprocess_exec', create)
    monkeypatch.setattr(os, 'pidfd_open', pidfd, raising=False)
    monkeypatch.setattr(os, 'close', lambda fd: None)
    monkeypatch.setattr(signal, 'pidfd_send_signal', lambda *a: None, raising=False)
    owned = []
    with pytest.raises(OSError, match='injected'):
        await ServiceProcess.start('edge', Path('/tmp'), {'secret': 'test-only'}, Evidence(), retain=owned.append)
    assert len(owned) == 1 and owned[0].closed and cohort.removed
    assert not process.stdin.writes


NATIVE = (sys.platform == 'linux' and os.geteuid() == 0
          and os.environ.get('OPENSWARM_TEST_SERVICE_CGROUP') == '1')


@pytest.mark.skipif(not NATIVE, reason='explicit isolated Linux root service-cgroup test required')
async def test_native_cgroup_kills_setsid_descendant_after_leader_exit():
    cohort = ServiceCgroup.create('scorer')
    command = ("import json,subprocess,sys; sys.stdin.readline(); "
               "child=subprocess.Popen([sys.executable,'-c','import time;time.sleep(30)'], "
               "start_new_session=True); print(json.dumps({'child_pid':child.pid}),flush=True)")
    process = await asyncio.create_subprocess_exec(
        sys.executable, '-c', command, user=65014, group=65014, extra_groups=[],
        stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE, start_new_session=True, cwd='/tmp',
        env={'PATH': '/usr/bin:/bin', 'PYTHONDONTWRITEBYTECODE': '1'})
    evidence = Evidence()
    child = ServiceProcess('scorer', process, evidence, cohort, os.pidfd_open(process.pid))
    try:
        cohort.attach(process.pid)
        process.stdin.write(b'go\n')
        await process.stdin.drain()
        process.stdin.close()
        await child.line()
        await child._leader_exit(5)
        assert not cohort.empty(), 'test descendant must still occupy its service cgroup'
        before = time.monotonic()
        await child.close()
        elapsed = time.monotonic() - before
        assert elapsed < 5
        assert child.closed and cohort.removed and not cohort.path.exists()
        assert evidence.events[-1]['cgroup']['empty_before_kill'] is False
        print(json.dumps({'case': 'native-service-descendant-after-leader-exit', 'ok': True,
                          'launch_uid': 65014, 'leader_exit': process.returncode,
                          'cleanup_seconds': elapsed, 'teardown': evidence.events[-1]}))
    finally:
        if not child.closed:
            await child.close()


@pytest.mark.skipif(not NATIVE, reason='explicit isolated Linux root service-cgroup test required')
async def test_native_ready_gate_attaches_before_worker_launch():
    evidence = Evidence()
    child = await ServiceProcess.start('scorer', Path('/tmp'), {'source': '/nonexistent/openswarm-test'}, evidence)
    try:
        assert evidence.events[0]['cgroup']['limits'] == LIMITS
        terminal = await child.line()
        assert terminal['kind'] == 'scorer-terminal' and terminal['ok'] is False
        assert terminal['uid'] == 65014 and terminal['pid'] == child.process.pid
        with pytest.raises(RuntimeError, match='terminate cleanly'):
            await child.finish()
    finally:
        await child.close()
    assert child.closed and evidence.events[-1]['cgroup_removed']
    print(json.dumps({'case': 'native-service-ready-gate', 'ok': True,
                      'startup': evidence.events[0], 'teardown': evidence.events[-1]}))


def test_service_limits_are_verified_before_admission(monkeypatch):
    import resource
    policy = process_limits("edge")
    actual = {getattr(resource, name): (maximum, maximum) for name, maximum in policy.items()}
    monkeypatch.setattr(resource, "prlimit", lambda pid, name: actual[name], raising=False)
    assert read_limits(123, "edge")["RLIMIT_NOFILE"] == {"soft": 4096, "hard": 4096}
    for name in policy:
        key = getattr(resource, name)
        saved = actual[key]
        actual[key] = (saved[0], saved[1] + 1)
        with pytest.raises(RuntimeError, match="limit readback"):
            read_limits(123, "edge")
        actual[key] = saved
