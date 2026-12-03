import hashlib
import importlib.util
from pathlib import Path
import types

import pytest

RUNTIME = Path(__file__).parents[1] / 'src/runtime/litellm'


def load(name):
    spec = importlib.util.spec_from_file_location(name, RUNTIME / f'{name}.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@pytest.fixture
def patcher(monkeypatch):
    patch = load('patch_transport')
    source = ('class AsyncHTTPHandler:\n'
              '    async def post(self):\n'
              '        try:\n            return await self.client.send()\n'
              + patch.RETRY + '\n'
              '    async def patch(self):\n'
              '        try:\n            return await self.client.send()\n'
              + patch.RETRY).encode()
    result = source.replace(patch.RETRY.encode(), patch.RAISE.encode(), 1)
    monkeypatch.setattr(patch, 'BEFORE_SHA256', hashlib.sha256(source).hexdigest())
    monkeypatch.setattr(patch, 'AFTER_SHA256', hashlib.sha256(result).hexdigest())
    return patch, source, result


def test_only_post_retry_removed_with_original_exception_preserved(patcher):
    patch, source, result = patcher
    assert patch.patched_bytes(source, patch.VERSION) == result
    assert result.count(patch.RETRY.encode()) == 1  # Other methods untouched.
    assert patch.patched_bytes(result, patch.VERSION) == result


@pytest.mark.parametrize('mutation', ['source', 'version', 'result'])
def test_unknown_source_version_or_result_rejected(patcher, monkeypatch, mutation):
    patch, source, _ = patcher
    version = patch.VERSION
    if mutation == 'source':
        source += b'\n'
    elif mutation == 'version':
        version = '1.105.1'
    else:
        monkeypatch.setattr(patch, 'AFTER_SHA256', '0' * 64)
    with pytest.raises(ValueError):
        patch.patched_bytes(source, version)


def test_install_is_atomic_read_back_idempotent_and_preserves_mode(patcher, tmp_path):
    patch, source, result = patcher
    target = tmp_path / 'handler.py'
    target.write_bytes(source)
    target.chmod(0o640)
    original = target.stat().st_ino
    with pytest.raises(ValueError, match='not installed'):
        patch.install(target, patch.VERSION, check=True)
    assert target.read_bytes() == source
    receipt = patch.install(target, patch.VERSION)
    assert target.read_bytes() == result and target.stat().st_ino != original
    assert target.stat().st_mode & 0o777 == 0o640
    installed = target.stat().st_ino
    assert patch.install(target, patch.VERSION, check=True) == receipt
    assert patch.install(target, patch.VERSION) == receipt
    assert target.stat().st_ino == installed
    assert receipt['installed_sha256'] == patch.AFTER_SHA256
    assert not list(tmp_path.glob('.transport-patch-*'))


@pytest.mark.parametrize('kind', ['symlink', 'hardlink'])
def test_install_rejects_linked_target(patcher, tmp_path, kind):
    patch, source, _ = patcher
    original = tmp_path / 'original'
    original.write_bytes(source)
    target = tmp_path / 'handler.py'
    if kind == 'symlink':
        target.symlink_to(original)
    else:
        target.hardlink_to(original)
    with pytest.raises(ValueError, match='regular file'):
        patch.install(target, patch.VERSION)
    assert original.read_bytes() == source


@pytest.fixture
def native_identity(monkeypatch):
    native = load('native')
    user = types.SimpleNamespace(pw_name='openswarm-proxy', pw_uid=65012, pw_gid=65012,
                                 pw_dir='/nonexistent', pw_shell='/usr/sbin/nologin')
    group = types.SimpleNamespace(gr_name='openswarm-proxy', gr_gid=65012, gr_mem=[])
    monkeypatch.setattr(native.pwd, 'getpwnam', lambda _: user)
    monkeypatch.setattr(native.pwd, 'getpwuid', lambda _: user)
    monkeypatch.setattr(native.grp, 'getgrnam', lambda _: group)
    monkeypatch.setattr(native.grp, 'getgrgid', lambda _: group)
    monkeypatch.setattr(native.os, 'getgrouplist', lambda *_: [65012])
    monkeypatch.setattr(native, 'locked_password', lambda _: True)
    monkeypatch.setattr(native, 'run', lambda *a, **kw: pytest.fail('must not mutate existing user'))
    return native, user, group


def test_native_existing_account_readback(native_identity):
    native, _, _ = native_identity
    result = native.user('openswarm-proxy', 65012)
    assert result['uid'] == result['gid'] == 65012
    assert result['supplementary_groups'] == [] and result['locked']


@pytest.mark.parametrize('field,value', [('pw_gid', 995), ('pw_uid', 995),
    ('pw_shell', '/bin/sh'), ('pw_dir', '/home/proxy'), ('pw_name', 'other')])
def test_native_rejects_existing_identity_mismatch(native_identity, field, value):
    native, user, _ = native_identity
    setattr(user, field, value)
    with pytest.raises(RuntimeError, match='identity mismatch'):
        native.user('openswarm-proxy', 65012)


@pytest.mark.parametrize('kind', ['unlocked', 'supplementary', 'members', 'group'])
def test_native_rejects_unlocked_or_shared_account(native_identity, monkeypatch, kind):
    native, _, group = native_identity
    if kind == 'unlocked':
        monkeypatch.setattr(native, 'locked_password', lambda _: False)
    elif kind == 'supplementary':
        monkeypatch.setattr(native.os, 'getgrouplist', lambda *_: [65012, 27])
    elif kind == 'members':
        group.gr_mem = ['other']
    else:
        group.gr_gid = 995
    with pytest.raises(RuntimeError, match='identity mismatch'):
        native.user('openswarm-proxy', 65012)
