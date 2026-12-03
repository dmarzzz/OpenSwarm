import asyncio
from contextlib import asynccontextmanager
import hashlib
import json

from aiohttp import web
import pytest

from openswarm.models.proxy import ProxyControl


async def test_provisioning_keeps_identity_and_rate_limits_without_money(monkeypatch):
    control = ProxyControl("http://127.0.0.1:4000", "test-only")
    sent = []

    async def post(route, payload):
        assert route == "/key/generate"
        sent.append(payload)
        return {"key": payload["key"]}

    monkeypatch.setattr(control, "_post", post)
    keys = await control.provision("run", ["box/a", "box/b"], "mock", rpm=12, tpm=345, max_parallel=1)
    assert set(keys) == {"box/a", "box/b"} and len(set(keys.values())) == 2
    assert control.pending == keys
    for payload, agent in zip(sent, keys):
        assert payload["metadata"] == {"openswarm_run": "run", "openswarm_agent": agent}
        assert payload["models"] == ["mock"]
        assert (payload["rpm_limit"], payload["tpm_limit"], payload["max_parallel_requests"]) == (12, 345, 1)
        assert "max_budget" not in payload


@pytest.mark.parametrize("agents", [{"box/a": 10}, ["box/a", "box/a"], ["invalid"]])
async def test_provisioning_rejects_old_budgets_and_invalid_identities(agents):
    control = ProxyControl("http://127.0.0.1:1", "test-only")
    with pytest.raises(ValueError, match="agent set"):
        await control.provision("run", agents, "mock")
    assert not control.pending


async def test_lost_generate_and_failed_rollback_retain_ownership_for_cleanup(monkeypatch):
    control = ProxyControl("http://127.0.0.1:4000", "test-only")
    native = set()

    async def fail(route, payload):
        if route == "/key/generate":
            native.add(payload["key"])
        raise TimeoutError("reply unavailable")

    monkeypatch.setattr(control, "_post", fail)

    async def absent(key):
        return key not in native

    monkeypatch.setattr(control, '_key_absent', absent)
    monkeypatch.setattr(control, '_key_rejected', absent)
    with pytest.raises(TimeoutError):
        await control.provision("run", ["box/a"], "mock")
    assert set(control.pending.values()) == native
    with pytest.raises(RuntimeError, match="unreconciled"):
        await control.revoke({})
    with pytest.raises(RuntimeError, match="prior"):
        await control.provision("another", ["box/b"], "mock")

    async def recover(route, payload):
        assert route == "/key/delete"
        native.difference_update(payload["keys"])
        return {}

    monkeypatch.setattr(control, "_post", recover)
    await control.revoke()
    assert not native and not control.pending


async def test_repeated_cancellation_drains_rollback_before_return(monkeypatch):
    control = ProxyControl("http://127.0.0.1:4000", "test-only")
    submitted, deleting, release = asyncio.Event(), asyncio.Event(), asyncio.Event()
    native = set()

    async def post(route, payload):
        if route == "/key/generate":
            native.add(payload["key"])
            submitted.set()
            await asyncio.Event().wait()
        deleting.set()
        await release.wait()
        native.difference_update(payload["keys"])
        return {}

    monkeypatch.setattr(control, "_post", post)

    async def absent(key):
        return key not in native

    monkeypatch.setattr(control, '_key_absent', absent)
    monkeypatch.setattr(control, '_key_rejected', absent)
    task = asyncio.create_task(control.provision("run", ["box/a"], "mock"))
    await submitted.wait()
    task.cancel()
    await deleting.wait()
    task.cancel()
    await asyncio.sleep(0)
    assert not task.done() and native
    release.set()
    with pytest.raises(asyncio.CancelledError):
        await task
    assert not native and not control.pending


@asynccontextmanager
async def proxy_server(handler):
    app = web.Application()
    app.router.add_route('*', '/{path:.*}', handler)
    runner = web.AppRunner(app, access_log=None)
    await runner.setup()
    site = web.TCPSite(runner, '127.0.0.1', 0)
    await site.start()
    try:
        yield 'http://127.0.0.1:' + str(site._server.sockets[0].getsockname()[1])
    finally:
        await runner.cleanup()


async def test_echoed_delete_with_hidden_failure_retains_active_key_and_verifies_others():
    keys = {'box/a': 'sk-' + 'a' * 64, 'box/b': 'sk-' + 'b' * 64}
    hashes = {a: hashlib.sha256(k.encode()).hexdigest() for a, k in keys.items()}
    seen = []

    async def handler(request):
        assert all(key not in request.raw_path for key in keys.values())
        if request.headers['Authorization'] != 'Bearer test-admin':
            assert request.headers['Authorization'] in {'Bearer ' + key for key in keys.values()}
            return web.json_response({'error': {'type': 'token_not_found_in_db'}}, status=401)
        seen.append((request.method, request.path))
        if request.path == '/key/delete':
            return web.json_response({'deleted_keys': list(keys.values()), 'failed_tokens': [hashes['box/a']]})
        assert request.method == 'GET' and request.path == '/key/info'
        token = request.query['key']
        return web.json_response({'key': token, 'info': {'status': 'active' if token == hashes['box/a'] else 'deleted'}})

    async with proxy_server(handler) as origin:
        control = ProxyControl(origin, 'test-admin')
        control._pending.update(keys)
        with pytest.raises(RuntimeError, match='unverified'):
            await control.revoke()
        assert control.pending == {'box/a': keys['box/a']}
        assert seen.count(('GET', '/key/info')) == 2


async def test_lost_delete_reply_then_absent_readback_completes(monkeypatch):
    control = ProxyControl('http://127.0.0.1:4000', 'test-only')
    control._pending['box/a'] = 'sk-' + 'a' * 64

    async def lost(route, payload):
        raise TimeoutError('delete already committed')

    async def absent(key):
        return True

    monkeypatch.setattr(control, '_post', lost)
    monkeypatch.setattr(control, '_key_absent', absent)
    monkeypatch.setattr(control, '_key_rejected', absent)
    assert (await control.revoke())['verified_absent'] == 1
    assert not control.pending


@pytest.mark.parametrize('kind', ['unauthorized', 'unrelated-404', 'wrong-hash', 'active', 'expired', 'revoked',
                                 'malformed', 'oversized', 'duplicate', 'nonfinite', 'redirect'])
async def test_bad_absence_readback_never_releases_ownership(kind):
    key = 'sk-' + 'a' * 64

    async def handler(request):
        if request.path == '/key/delete':
            return web.json_response({'deleted_keys': [key]})
        token = request.query['key']
        if kind == 'unauthorized':
            return web.json_response({'error': 'wrong credential'}, status=403)
        if kind == 'unrelated-404':
            return web.json_response({'error': {'type': 'not_found_error', 'param': 'key', 'code': 404,
                                               'message': 'route unavailable'}}, status=404)
        if kind == 'redirect':
            return web.Response(status=302, headers={'Location': '/other'})
        if kind == 'malformed':
            return web.Response(body=b'{')
        if kind == 'oversized':
            return web.Response(body=b' ' * 65537)
        if kind == 'duplicate':
            return web.Response(body=b'{"key":"x","key":"y","info":{"status":"deleted"}}')
        if kind == 'nonfinite':
            return web.Response(body=b'{"value":1e999}')
        return web.json_response({'key': '0' * 64 if kind == 'wrong-hash' else token,
                                  'info': {'status': kind if kind in {'active', 'expired', 'revoked'} else 'deleted'}})

    async with proxy_server(handler) as origin:
        control = ProxyControl(origin, 'test-only')
        control._pending['box/a'] = key
        with pytest.raises(RuntimeError, match='unverified') as failure:
            await control.revoke()
        assert key not in str(failure.value) and control.pending == {'box/a': key}


async def test_exact_not_found_and_archived_deleted_are_accepted():
    async def handler(request):
        if request.path == '/key/delete':
            return web.json_response({'deleted_keys': []})
        if request.headers['Authorization'] != 'Bearer test-only':
            return web.json_response({'error': {'type': 'token_not_found_in_db'}}, status=401)
        return web.json_response({'error': {'type': 'not_found_error', 'param': 'key', 'code': '404',
                                           'message': 'Key not found in database'}}, status=404)

    async with proxy_server(handler) as origin:
        control = ProxyControl(origin, 'test-only')
        control._pending['box/a'] = 'sk-' + 'c' * 64
        await control.revoke()
        assert not control.pending


@pytest.mark.parametrize('status,kind', [(403, 'route_not_allowed'), (200, None), (401, 'unknown_error')])
async def test_live_table_absence_does_not_hide_cached_authentication(status, kind):
    async def handler(request):
        if request.path == '/key/delete':
            return web.json_response({})
        if request.headers['Authorization'] == 'Bearer test-only':
            return web.json_response({'key': request.query['key'], 'info': {'status': 'deleted'}})
        return web.json_response({'error': {'type': kind}}, status=status)

    async with proxy_server(handler) as origin:
        control = ProxyControl(origin, 'test-only')
        control._pending['box/a'] = 'sk-' + 'a' * 64
        with pytest.raises(RuntimeError, match='unverified'):
            await control.revoke()
        assert control.pending


async def test_readback_cancellation_drains_children_and_retains_unverified_keys(monkeypatch):
    control = ProxyControl('http://127.0.0.1:4000', 'test-only')
    keys = {f'box/a{i}': 'sk-' + str(i) * 64 for i in range(10)}
    control._pending.update(keys)
    entered = asyncio.Event()
    active = 0

    async def deleted(route, payload):
        return {'deleted_keys': payload['keys']}

    async def blocked(key):
        nonlocal active
        active += 1
        entered.set()
        try:
            await asyncio.Event().wait()
        finally:
            active -= 1

    monkeypatch.setattr(control, '_post', deleted)
    monkeypatch.setattr(control, '_key_absent', blocked)
    pending = asyncio.create_task(control.revoke())
    await entered.wait()
    assert active <= 8
    pending.cancel()
    with pytest.raises(asyncio.CancelledError):
        await pending
    assert active == 0 and control.pending == keys


async def test_complete_body_required_even_if_first_chunk_is_valid_json():
    async def handler(request):
        if request.path == '/key/delete':
            return web.json_response({})
        response = web.StreamResponse(headers={'Content-Type': 'application/json'})
        await response.prepare(request)
        await response.write(json.dumps({'key': request.query['key'], 'info': {'status': 'deleted'}}).encode())
        await asyncio.sleep(.01)
        await response.write(b'extra')
        await response.write_eof()
        return response

    async with proxy_server(handler) as origin:
        control = ProxyControl(origin, 'test-only')
        control._pending['box/a'] = 'sk-' + 'a' * 64
        with pytest.raises(RuntimeError, match='unverified'):
            await control.revoke()
        assert control.pending
