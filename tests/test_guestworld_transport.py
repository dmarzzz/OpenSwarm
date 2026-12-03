import asyncio
from types import SimpleNamespace

import pytest

from openswarm.guestworld.bundle import SCHEMA, canonical
from openswarm.sandbox.firecracker import SandboxError
from openswarm.sandbox.network import HostEgress
from openswarm.sandbox.runtime import GuestRuntime
from openswarm.sandbox.world import WorldTransport


BUNDLE = canonical({'schema': SCHEMA, 'manifest': {'name': 'fixture-world', 'entry': 'task:Fixture', 'api': 1},
                    'files': {'task.py': 'raise RuntimeError("never imported")'}})


@pytest.fixture
def runtime(monkeypatch):
    fence = object.__new__(HostEgress)
    monkeypatch.setattr(HostEgress, 'verify', lambda self: {'test': True})
    handle = SimpleNamespace(spec=SimpleNamespace(vm_id='world-test'), network_owner=None,
                             network_lease=None, host_egress=fence)
    r = GuestRuntime(object(), handle)
    r.proof = {'test': True}

    def request(op, *args, **kwargs):
        if op == 'WORLDPUT':
            return {'kind': 'world-ingress', 'bytes': int(args[0]) + len(bytes.fromhex(args[1]))}
        if op == 'WORLDSTART':
            return {'kind': 'world-started', 'uid': 1000, 'no_nic': True,
                    'bundle_readonly': True, 'proc_status_verified': True}
        raise AssertionError(op)

    r._request = request
    return r


def test_world_start_retains_exclusive_handle_before_ambiguous_reply(runtime):
    previous = runtime._request
    observed = []

    def request(op, *args, **kwargs):
        if op == 'WORLDSTART':
            observed.append(runtime._active)
            raise SandboxError('lost start reply')
        return previous(op, *args, **kwargs)

    runtime._request = request
    transport = WorldTransport(runtime)
    with pytest.raises(SandboxError):
        transport.start(BUNDLE)
    assert observed == [transport.episode] and transport.episode is runtime._active
    assert runtime._episodes[transport.episode.episode_id] is transport.episode
    assert transport.failed


def test_world_refuses_nic_and_live_agent_cohort(runtime):
    runtime.handle.network_lease = object()
    with pytest.raises(SandboxError, match='no-NIC'):
        WorldTransport(runtime).start(BUNDLE)
    runtime.handle.network_lease = None
    runtime._active = object()
    with pytest.raises(SandboxError, match='fresh'):
        WorldTransport(runtime).start(BUNDLE)


def test_world_response_chunk_identity_is_checked_and_poisoned(runtime):
    transport = WorldTransport(runtime)
    transport.start(BUNDLE)

    def request(op, *args, **kwargs):
        if op == 'WORLDSTEP':
            return {'kind': 'world-response', 'untrusted_bytes': 10}
        return {'kind': 'untrusted-world-chunk', 'offset': 99, 'data_hex': '61' * 10}

    runtime._request = request
    with pytest.raises(SandboxError, match='chunk'):
        transport._exchange(b'{}')
    assert transport.failed


async def test_cancellation_drains_owned_operation_before_cohort_collection(runtime, monkeypatch):
    transport = WorldTransport(runtime)
    transport.start(BUNDLE)
    entered, release = asyncio.Event(), asyncio.Event()
    order = []

    async def to_thread(function, *args):
        if function == transport._exchange:
            entered.set()
            await release.wait()
            order.append('request drained')
            return b'{}'
        return function(*args)

    def finish(episode):
        assert episode is transport.episode
        order.append('cohort killed and output collected')
        return {'cohort_empty': True}

    monkeypatch.setattr(asyncio, 'to_thread', to_thread)
    runtime.finish_episode = finish
    exchange = asyncio.create_task(transport.exchange(b'{}'))
    await entered.wait()
    exchange.cancel()
    with pytest.raises(asyncio.CancelledError):
        await exchange
    closing = asyncio.create_task(transport.close())
    await asyncio.sleep(0)
    assert not closing.done() and not order
    release.set()
    assert await closing == {'cohort_empty': True}
    assert order == ['request drained', 'cohort killed and output collected']
    assert transport.failed
