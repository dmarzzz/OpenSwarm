"""Fail-closed kernel readback contract; real Linux proof is a separate gate."""

import os
from pathlib import Path
from types import SimpleNamespace

import pytest

from openswarm.models import deployment


@pytest.fixture
def live_tree(tmp_path, monkeypatch):
    proc = tmp_path / 'proc'
    groups = tmp_path / 'cgroup'
    engine = tmp_path / 'models' / 'prisma' / 'query-engine'
    engine.parent.mkdir(parents=True)
    engine.write_bytes(b'a pinned test engine')
    engine.chmod(0o755)
    group_file = groups / deployment.CONTROL_GROUP.lstrip('/') / 'cgroup.procs'
    group_file.parent.mkdir(parents=True)
    group_file.write_text('101\n102\n')
    for pid in (101, 102):
        path = proc / str(pid)
        path.mkdir(parents=True)
        (path / 'status').write_text('Uid:\t65012\t65012\t65012\t65012\n')
        (path / 'cgroup').write_text('0::' + deployment.CONTROL_GROUP + '\n')
        (path / 'stat').write_text(f'{pid} (a name (with) parens) S ' + '0 ' * 18 + '12345 0\n')
    (proc / '101/exe').symlink_to('/usr/bin/python3')
    (proc / '102/exe').symlink_to(engine)
    (proc / '102/fd').mkdir()
    (proc / '102/fd/8').symlink_to('socket:[777]')
    (proc / '102/net').mkdir()
    (proc / '102/net/tcp').write_text('header\n0: 0100007F:D6DB 00000000:0000 0A 0 0 0 0 0 777\n')
    (proc / '102/net/tcp6').write_text('header\n')
    metadata = {'MainPID': '101', 'User': '65012', 'ActiveState': 'active',
                'ControlGroup': deployment.CONTROL_GROUP}
    # Test directories live under writable /tmp (and a nonroot developer home).
    # Present only their ancestor metadata as operator-owned for this fake tree.
    original = Path.lstat

    def lstat(path):
        info = original(path)
        if path in engine.parents:
            return SimpleNamespace(st_mode=info.st_mode & ~0o022, st_uid=os.getuid())
        return info

    monkeypatch.setattr(Path, 'lstat', lstat)

    def inspect():
        return deployment._inspect_engine(proc, groups, engine, metadata, owner_uid=os.getuid())

    return SimpleNamespace(proc=proc, groups=groups, engine=engine,
                           metadata=metadata, inspect=inspect, group_file=group_file)


def test_exact_owned_listener_proof_has_no_secrets(live_tree):
    proof = live_tree.inspect()
    assert proof['host'] == '127.0.0.1' and proof['port'] == 55003
    assert proof['uid'] == 65012 and proof['engine_pid'] == 102
    assert proof['engine_start_ticks'] == 12345
    assert len(proof['engine_sha256']) == 64
    assert live_tree.inspect() == proof


@pytest.mark.parametrize('change', ['uid', 'cgroup', 'wildcard', 'ipv6', 'extra_listener',
                                   'duplicate_engine', 'writable_engine', 'wrong_service',
                                   'missing_main', 'deleted_engine'])
def test_untrusted_or_ambiguous_engine_fails(live_tree, change):
    tree = live_tree
    if change == 'uid':
        (tree.proc / '102/status').write_text('Uid: 0 0 0 0\n')
    elif change == 'cgroup':
        (tree.proc / '102/cgroup').write_text('0::/another.service\n')
    elif change == 'wildcard':
        path = tree.proc / '102/net/tcp'
        path.write_text(path.read_text().replace('0100007F', '00000000'))
    elif change == 'ipv6':
        (tree.proc / '102/net/tcp').write_text('header\n')
        (tree.proc / '102/net/tcp6').write_text('header\n0: ' + '0' * 32 + ':D6DB 0:0 0A 0 0 0 0 0 777\n')
    elif change == 'extra_listener':
        (tree.proc / '102/fd/9').symlink_to('socket:[778]')
        path = tree.proc / '102/net/tcp'
        path.write_text(path.read_text() + '1: 0100007F:D6DC 0:0 0A 0 0 0 0 0 778\n')
    elif change == 'duplicate_engine':
        (tree.proc / '101/exe').unlink()
        (tree.proc / '101/exe').symlink_to(tree.engine)
    elif change == 'writable_engine':
        tree.engine.chmod(0o777)
    elif change == 'wrong_service':
        tree.metadata['ControlGroup'] = '/another.service'
    elif change == 'missing_main':
        tree.group_file.write_text('102\n')
    elif change == 'deleted_engine':
        (tree.proc / '102/exe').unlink()
        (tree.proc / '102/exe').symlink_to(str(tree.engine) + ' (deleted)')
    with pytest.raises(deployment.DeploymentError):
        tree.inspect()


def test_admission_recheck_rejects_restarts_and_port_changes(live_tree, monkeypatch):
    monkeypatch.setattr(deployment.sys, 'platform', 'linux')
    monkeypatch.setattr(deployment.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(deployment, '_systemd', lambda: live_tree.metadata)
    original = deployment._inspect_engine
    monkeypatch.setattr(deployment, '_inspect_engine', lambda *args: original(
        live_tree.proc, live_tree.groups, live_tree.engine, live_tree.metadata,
        owner_uid=os.getuid()))
    proof = deployment.inspect_prisma_engine()
    assert deployment.inspect_prisma_engine(expected=proof) == proof
    path = live_tree.proc / '102/stat'
    path.write_text(path.read_text().replace('12345', '12346'))
    with pytest.raises(deployment.DeploymentError, match='changed since network admission'):
        deployment.inspect_prisma_engine(expected=proof)


def test_parent_symlink_is_not_operator_owned_storage(live_tree, monkeypatch):
    original = Path.lstat

    def lstat(path):
        info = original(path)
        if path == live_tree.engine.parent:
            return SimpleNamespace(st_mode=0o120755, st_uid=os.getuid())
        return info

    monkeypatch.setattr(Path, 'lstat', lstat)
    with pytest.raises(deployment.DeploymentError, match='operator-owned'):
        live_tree.inspect()
