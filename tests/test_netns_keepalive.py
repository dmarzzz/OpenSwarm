"""Local diagnostic contracts; root/network-namespace proof is explicitly gated."""

import asyncio
from contextlib import asynccontextmanager
import copy
import importlib.util
import json
import math
import os
from pathlib import Path
import platform
import signal
import struct
from types import SimpleNamespace

import aiohttp
from aiohttp import web
import pytest


SCRIPT = Path(__file__).parents[1] / 'src/runtime/litellm/netns_keepalive.py'
spec = importlib.util.spec_from_file_location('keepalive_diagnostic', SCRIPT)
diagnostic = importlib.util.module_from_spec(spec)
spec.loader.exec_module(diagnostic)


@asynccontextmanager
async def endpoints():
    app, accepted = diagnostic.dummy_app()
    runner = web.AppRunner(app, keepalive_timeout=0.08, shutdown_timeout=0.2, access_log=None)
    await runner.setup()
    await web.TCPSite(runner, '127.0.0.1', 0).start()
    try:
        async with aiohttp.ClientSession(
            connector=aiohttp.TCPConnector(limit=1, keepalive_timeout=2),
            timeout=aiohttp.ClientTimeout(total=1), cookie_jar=aiohttp.DummyCookieJar(),
            trust_env=False, trace_configs=[diagnostic.client_trace()]) as client:
            client._retry_connection = False
            yield client, f'http://127.0.0.1:{runner.addresses[0][1]}/dummy', accepted
    finally:
        await runner.cleanup()


async def test_real_stream_then_idle_fin_reconnects_without_retry():
    async with endpoints() as (client, url, accepted):
        first = await diagnostic.post_once(client, url)
        await asyncio.sleep(0.18)
        second = await diagnostic.post_once(client, url)
        assert first['completed'] and second['completed']
        assert first['attempts'] == second['attempts'] == 1
        assert second['connections_created'] == 1 and second['connections_reused'] == 0
        assert len(accepted) == 2 and accepted[0]['peer_port'] != accepted[1]['peer_port']


async def test_real_stream_reuses_live_connection_and_close_control_reconnects():
    async with endpoints() as (client, url, accepted):
        assert (await diagnostic.post_once(client, url))['completed']
        second = await diagnostic.post_once(client, url)
        assert second['completed'] and second['connections_reused'] == 1
        assert accepted[0]['peer_port'] == accepted[1]['peer_port']
    async with endpoints() as (client, url, accepted):
        first = await diagnostic.post_once(client, url, close=True)
        second = await diagnostic.post_once(client, url, close=True)
        assert first['completed'] and second['completed']
        assert second['connections_created'] == 1 and second['connections_reused'] == 0
        assert accepted[0]['peer_port'] != accepted[1]['peer_port']


async def test_connection_reset_is_unknown_and_single_post_attempt():
    count = 0

    async def reset(request):
        nonlocal count
        count += 1
        request.transport.abort()
        return web.Response()

    app = web.Application()
    app.router.add_post('/dummy', reset)
    runner = web.AppRunner(app, access_log=None)
    await runner.setup()
    await web.TCPSite(runner, '127.0.0.1', 0).start()
    try:
        async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=1),
                trace_configs=[diagnostic.client_trace()]) as client:
            client._retry_connection = False
            value = await diagnostic.post_once(client, f'http://127.0.0.1:{runner.addresses[0][1]}/dummy')
        assert count == value['attempts'] == 1
        assert not value['completed'] and value['outcome'] == 'unknown'
        assert value['error_type'] in {'ServerDisconnectedError', 'ClientOSError'}
    finally:
        await runner.cleanup()


def test_timing_defaults_and_scaled_receipt_refuse_nonfinite_or_out_of_bounds():
    assert diagnostic.timing(1) == {'scale': 1, 'scaled': False, 'server_keepalive_seconds': 75,
        'client_keepalive_seconds': 120, 'reuse_after_seconds': 90,
        'request_deadline_seconds': 5, 'case_deadline_seconds': 120}
    assert diagnostic.timing(0.02)['server_keepalive_seconds'] == 1.5
    for invalid in (True, 0, 0.019, 1.01, math.nan, math.inf):
        with pytest.raises(ValueError):
            diagnostic.timing(invalid)


def test_policy_preserves_production_accept_rules_and_no_mock_uid_grant():
    policy = diagnostic.policy()
    assert policy.count(' accept ') == 2
    assert 'priority -150; policy drop;' in policy
    assert 'ct direction reply ct state established,related counter accept' in policy
    assert f'oifname "lo" meta skuid {diagnostic.PROXY_UID} ip daddr 127.0.0.1 tcp dport {diagnostic.PORT}' in policy
    assert str(diagnostic.MOCK_UID) not in policy
    assert 'unaccepted_server_fin' in policy and 'invalid_server_fin' in policy


def test_tcp_parser_never_accepts_application_payload_or_nonfixed_ip_header():
    header = bytearray(54)
    header[12:14] = b'\x08\x00'
    header[14] = 0x45
    header[23] = 6
    header[16:18] = struct.pack('!H', 1500)
    header[34:46] = struct.pack('!HHII', diagnostic.PORT, 33001, 15, 29)
    header[47] = 0x14
    assert diagnostic.tcp_metadata(bytes(header)) == {'source_port': diagnostic.PORT,
        'destination_port': 33001, 'sequence': 15, 'acknowledgment': 29, 'flags': 0x14,
        'ip_wire_bytes': 1500}
    for invalid in (header + b'credential-looking-never-captured', header[:53],
                    header[:14] + b'\x46' + header[15:]):
        with pytest.raises(ValueError):
            diagnostic.tcp_metadata(bytes(invalid))


def counter_values(**values):
    return {name: {'packets': values.get(name, 0), 'bytes': values.get(name, 0) * 60}
            for name in ('reply', 'proxy', 'unaccepted_server_fin', 'invalid_server_fin', 'drop')}


def proven_case():
    return {'case': 'preseal', 'posts': [
        {'completed': True, 'attempts': 1},
        {'completed': False, 'attempts': 1, 'connections_reused': 1, 'errno': 104}],
        'cleanup': {'children_reaped': True, 'owned_table_removed': True,
                    'children': [{'reaped': True}, {'reaped': True}]},
        'tracking': {'before_warm': 0, 'after_warm': 0},
        'tcp': {'overflow': False, 'kernel_dropped': 0,
                'packets': [{'source_port': diagnostic.PORT, 'destination_port': 33001,
                             'seconds': 2.01, 'flags': 4}]},
        'second_dispatch_seconds': 2, 'second_reply_seconds': 2.1,
        'server': {'accepted_posts': 1, 'accepted': [{'peer_port': 33001}]}, 'counters': {
            'warm': counter_values(),
            'idle': counter_values(unaccepted_server_fin=1, invalid_server_fin=1, drop=1),
            'final': counter_values(unaccepted_server_fin=1, invalid_server_fin=1, drop=1, proxy=1)}}


def test_classifier_requires_failed_reuse_dropped_invalid_fin_and_exact_accept_count():
    case = proven_case()
    assert diagnostic.classify(case) == 'untracked-idle-fin-dropped-reuse-reset'
    for mutate in (lambda c: c['tracking'].update(after_warm=1),
                   lambda c: c['server'].update(accepted_posts=2),
                   lambda c: c['posts'][1].update(connections_reused=0),
                   lambda c: c['posts'][1].update(errno=110),
                   lambda c: c['cleanup'].update(children_reaped=False),
                   lambda c: c['cleanup'].update(owned_table_removed=False),
                   lambda c: c['tcp'].update(kernel_dropped=1),
                   lambda c: c['tcp'].update(overflow=True),
                   lambda c: c['tcp'].update(packets=[]),
                   lambda c: c['tcp']['packets'][0].update(seconds=1.5),
                   lambda c: c['tcp']['packets'][0].update(destination_port=33002),
                   lambda c: c['counters']['idle']['invalid_server_fin'].update(packets=0)):
        modified = copy.deepcopy(case)
        mutate(modified)
        assert diagnostic.classify(modified) == 'inconclusive'


def test_early_failure_retains_inconclusive_receipt_without_two_posts():
    for posts in ([], [{'completed': True}]):
        assert diagnostic.classify({'posts': posts, 'error_type': 'OSError'}) == 'inconclusive'


def test_counter_readback_refuses_missing_or_duplicated_rows():
    value = {'nftables': [{'rule': {'table': diagnostic.TABLE, 'comment': name,
                        'expr': [{'counter': count}]}} for name, count in counter_values().items()]}
    assert diagnostic.counters(value) == counter_values()
    with pytest.raises(ValueError):
        diagnostic.counters({'nftables': value['nftables'][:-1]})
    with pytest.raises(ValueError):
        diagnostic.counters({'nftables': value['nftables'] + value['nftables'][:1]})


def test_host_namespace_guard_rejects_before_firewall_work(monkeypatch):
    monkeypatch.setattr(diagnostic.platform, 'system', lambda: 'Linux')
    monkeypatch.setattr(diagnostic.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(diagnostic.os, 'getpid', lambda: 1)
    monkeypatch.setattr(diagnostic.os, 'readlink', lambda path: 'net:[123]' if path.endswith('net') else 'pid:[456]')
    with pytest.raises(ValueError, match='inherited host namespace'):
        diagnostic.namespace_guard('net:[123]', 'pid:[111]')
    with pytest.raises(ValueError, match='inherited host namespace'):
        diagnostic.namespace_guard('net:[111]', 'pid:[456]')


async def test_bounded_child_output_refuses_overflow():
    reader = asyncio.StreamReader()
    reader.feed_data(b'a' * 65)
    reader.feed_eof()
    with pytest.raises(ValueError, match='output limit'):
        await diagnostic.bounded_read(reader, 64)


async def test_reaped_child_never_acquires_or_signals_reused_pid(monkeypatch):
    stderr = asyncio.StreamReader()
    stderr.feed_eof()

    async def waited():
        return 0

    process = SimpleNamespace(pid=1234, returncode=0, stderr=stderr, wait=waited)
    monkeypatch.setattr(diagnostic.Child, '_identity', lambda _: (os.getpid(), 100))

    def forbidden(*args):
        pytest.fail('must never signal or bind an already reaped PID')

    monkeypatch.setattr(diagnostic.os, 'pidfd_open', forbidden, raising=False)
    monkeypatch.setattr(diagnostic.signal, 'pidfd_send_signal', forbidden, raising=False)
    owner = diagnostic.Child(process)
    assert await owner.kill() == {'pid': 1234, 'reaped': True, 'returncode': 0, 'stderr_bytes': 0}


async def test_child_identity_change_after_pidfd_open_never_signals(monkeypatch):
    stderr = asyncio.StreamReader()
    stderr.feed_eof()
    process = SimpleNamespace(pid=1234, returncode=None, stderr=stderr)

    async def waited():
        process.returncode = 0

    process.wait = waited
    identities = iter([(os.getpid(), 100), (os.getpid(), 101)])
    monkeypatch.setattr(diagnostic.Child, '_identity', lambda _: next(identities))
    monkeypatch.setattr(diagnostic.os, 'pidfd_open', lambda pid: 5678, raising=False)
    closed = []
    monkeypatch.setattr(diagnostic.os, 'close', closed.append)

    def forbidden(*args):
        pytest.fail('must not signal changed PID identity')

    monkeypatch.setattr(diagnostic.signal, 'pidfd_send_signal', forbidden, raising=False)
    owner = diagnostic.Child(process)
    assert (await owner.kill())['reaped']
    assert closed == [5678]


async def test_sigterm_enters_async_cleanup_and_restores_original_handlers(monkeypatch):
    started = asyncio.Event()
    drained = False

    async def fake_diagnostic(scale):
        nonlocal drained
        started.set()
        try:
            await asyncio.Future()
        except asyncio.CancelledError:
            await asyncio.sleep(0)
            drained = True
            return {'cancelled': True}

    monkeypatch.setattr(diagnostic, 'diagnostic', fake_diagnostic)
    previous = signal.getsignal(signal.SIGTERM)
    running = asyncio.create_task(diagnostic.managed_diagnostic(0.02))
    await started.wait()
    os.kill(os.getpid(), signal.SIGTERM)
    assert await running == {'cancelled': True}
    assert drained and signal.getsignal(signal.SIGTERM) == previous


@pytest.mark.skipif(os.environ.get('OPENSWARM_RUN_NETNS_DIAGNOSTIC') != '1'
                    or platform.system() != 'Linux' or os.geteuid() != 0,
                    reason='explicit approved native namespace proof only')
async def test_native_namespace_mechanism(tmp_path):
    result = await diagnostic.diagnostic(0.02)
    (tmp_path / 'receipt.json').write_text(json.dumps(result, indent=2))
    assert result['mechanism_reproduced']
    assert all(case['namespace_supervisor']['reaped'] for case in result['cases'])
