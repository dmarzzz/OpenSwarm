"""Role capability contracts; actual Linux UID isolation is a separate proof."""
import asyncio
import os
from pathlib import Path
import tempfile
import sys

import pytest

from openswarm.guestworld.bundle import canonical, decode
from openswarm.guestworld.roles import (RecorderRole, RemoteRecording, ScorerRole, WorldBroker,
                                       WORLD_UID, RECORDER_UID, SCORER_UID)
from openswarm.guestworld.rpc import RpcClient, RpcLost, RpcServer
from openswarm.guestworld.sequencer import GuestWorldSequencer
from openswarm.guestworld.service import GuestWorld
from openswarm.service_process import ServiceProcess
from test_guestworld import BUNDLE, CONFIG, FakeExchange


class FakeTransport:
    def __init__(self, identity):
        self.identity, self.failed = identity, False
        self.exchange = FakeExchange()


class DirectClient:
    def __init__(self, dispatch, uid):
        self.dispatch, self.uid = dispatch, uid

    async def call(self, op, value):
        return await self.dispatch(self.uid, op, value)


def chain(tmp_path, monkeypatch):
    live, replay = FakeTransport('live'), FakeTransport('replay')
    with monkeypatch.context() as patch:
        patch.setattr(os, 'geteuid', lambda: 0)
        broker = WorldBroker(tmp_path / 'broker.sock', live, replay)

    async def exchange(uid, raw):
        result = await broker.dispatch(uid, 'exchange', {'request': decode(raw)})
        return canonical(result['response'])

    recorder = RecorderRole(tmp_path / 'recorder.sock', tmp_path / 'record', BUNDLE, CONFIG, 'live', 'replay')
    fresh = GuestWorld(BUNDLE, CONFIG, lambda raw: exchange(SCORER_UID, raw), guest_identity='replay')
    scorer = ScorerRole(tmp_path / 'scorer.sock', tmp_path / 'record', tmp_path / 'recorder.sock', fresh)
    scorer.recorder = DirectClient(recorder.dispatch, SCORER_UID)
    recording = RemoteRecording(BUNDLE, CONFIG, 'live', 'replay', tmp_path / 'broker.sock',
                                tmp_path / 'recorder.sock', tmp_path / 'scorer.sock')
    recording.recorder = DirectClient(recorder.dispatch, WORLD_UID)
    recording.scorer = DirectClient(scorer.dispatch, WORLD_UID)
    recording.broker = lambda raw: exchange(WORLD_UID, raw)
    seq = GuestWorldSequencer(recording, lambda: None, clock=lambda: 100)
    return seq, broker, recorder, scorer, live, replay


async def test_role_pipeline_durable_ack_and_independent_replay(tmp_path, monkeypatch):
    seq, broker, recorder, scorer, live, replay = chain(tmp_path, monkeypatch)
    try:
        await seq.open()
        await seq.act('box/one', {'a': 'move'})
        assert (await seq.finish())['scores'] == {'box/one': 2}
        assert seq.ack == recorder.accepted == scorer.accepted['ack']
        assert len(live.exchange.calls) == len(replay.exchange.calls) == 4
        assert broker.summary()[str(WORLD_UID)]['requests'] == 4
        assert (tmp_path / 'record/arena-final.json').is_file()
    finally:
        await recorder.close()


async def test_waiting_health_and_ticks_do_not_start_world(tmp_path, monkeypatch):
    seq, broker, recorder, scorer, live, replay = chain(tmp_path, monkeypatch)
    try:
        assert (await seq.health())['state'] == 'waiting'
        for _ in range(4):
            await seq.tick()
        assert not live.exchange.calls and not replay.exchange.calls
        assert not seq.failed and recorder.recording.pending is None
        await seq.open()
        assert len(live.exchange.calls) == 2 and not replay.exchange.calls
    finally:
        await recorder.close()


@pytest.mark.parametrize('role,kind', [('edge', 'guest-world'), ('runner', 'guest-world'),
                                      ('world', 'arbitrary-module'), ('recorder', 'openswarm.models')])
async def test_worker_variant_cannot_select_an_arbitrary_role_or_module(tmp_path, monkeypatch, role, kind):
    monkeypatch.setattr(os, 'geteuid', lambda: 0)
    monkeypatch.setattr(sys, 'platform', 'linux')
    with pytest.raises(ValueError):
        await ServiceProcess.start(role, tmp_path, {}, None, worker_kind=kind)


async def test_world_cannot_publish_final_or_select_replay_guest(tmp_path, monkeypatch):
    seq, broker, recorder, scorer, live, replay = chain(tmp_path, monkeypatch)
    try:
        await seq.open()
        for uid in (WORLD_UID, RECORDER_UID, 0):
            with pytest.raises(PermissionError):
                await recorder.dispatch(uid, 'accept', {'ack': {}})
        for uid in (RECORDER_UID, 0):
            with pytest.raises(PermissionError):
                await broker.dispatch(uid, 'exchange', {'request': {}})
        with pytest.raises(PermissionError):
            await broker.dispatch(WORLD_UID, 'START', {})
        with pytest.raises(PermissionError):
            await scorer.dispatch(RECORDER_UID, 'verify', {})
        assert not (tmp_path / 'record/arena-final.json').exists()
        assert not replay.exchange.calls
        assert not recorder.recording.failed
    finally:
        await recorder.close()


async def test_root_broker_cannot_repeat_or_skip_an_owned_world_request(tmp_path, monkeypatch):
    seq, broker, recorder, scorer, live, replay = chain(tmp_path, monkeypatch)
    try:
        await seq.open()
        request = decode(live.exchange.calls[0])
        with pytest.raises(ValueError, match='repeated or out of order'):
            await broker.dispatch(WORLD_UID, 'exchange', {'request': request})
        assert len(live.exchange.calls) == 2
        assert broker.calls[WORLD_UID] == 2
    finally:
        await recorder.close()


async def test_lost_recorder_begin_prevents_guest_dispatch(tmp_path, monkeypatch):
    seq, broker, recorder, scorer, live, replay = chain(tmp_path, monkeypatch)
    original = seq.recording.recorder.call

    async def lost(op, value):
        await original(op, value)
        raise RpcLost('lost committed begin')

    seq.recording.recorder.call = lost
    try:
        with pytest.raises(RpcLost):
            await seq.open()
        assert recorder.recording.pending is not None and seq.failed
        assert not live.exchange.calls and not replay.exchange.calls
        with pytest.raises(RuntimeError):
            recorder.recording.seal()
    finally:
        await recorder.close()


async def test_scorer_divergence_cannot_publish_final(tmp_path, monkeypatch):
    seq, broker, recorder, scorer, live, replay = chain(tmp_path, monkeypatch)

    def differ(answer):
        if answer['projection']['final']:
            answer['projection']['final']['scores']['box/one'] += 1
        return answer

    replay.exchange.mutate = differ
    try:
        await seq.open()
        with pytest.raises(ValueError, match='diverges'):
            await seq.finish()
        assert scorer.failed and seq.failed and recorder.accepted is None
        assert not (tmp_path / 'record/arena-final.json').exists()
    finally:
        await recorder.close()


async def test_exact_recorder_replay_identity_is_required(tmp_path, monkeypatch):
    seq, broker, recorder, scorer, live, replay = chain(tmp_path, monkeypatch)
    try:
        await seq.open()
        with pytest.raises(ValueError, match='foreign'):
            await recorder.dispatch(SCORER_UID, 'accept', {'ack': {'replay_guest': 'other'}})
        assert recorder.recording.failed
        assert not (tmp_path / 'record/arena-final.json').exists()
    finally:
        await recorder.close()


async def test_private_rpc_real_socket_authenticates_owner_and_operation():
    called = []

    async def dispatch(uid, operation, payload):
        called.append((uid, operation, payload))
        return {'answer': payload}

    with tempfile.TemporaryDirectory(prefix='osw-', dir='/tmp') as directory:
        path = Path(directory).resolve() / 'host.sock'
        server = RpcServer(path, {os.geteuid(): frozenset({'echo'})}, dispatch)
        await server.start()
        try:
            client = RpcClient(path, os.geteuid())
            assert await client.call('echo', {'a': 1}) == {'answer': {'a': 1}}
            with pytest.raises(RpcLost):
                await client.call('accept', {})
            with pytest.raises((PermissionError, RpcLost)):
                await RpcClient(path, os.geteuid() + 1).call('echo', {})
            assert len(called) == 1
        finally:
            await server.close()


async def test_disconnected_rpc_drains_dispatched_work_before_close():
    entered, proceed, finished = asyncio.Event(), asyncio.Event(), asyncio.Event()
    abandoned = []

    async def dispatch(uid, operation, payload):
        entered.set()
        await proceed.wait()
        finished.set()
        return {}

    async def lost(uid):
        abandoned.append(uid)

    with tempfile.TemporaryDirectory(prefix='osw-', dir='/tmp') as directory:
        path = Path(directory).resolve() / 'host.sock'
        server = RpcServer(path, {os.geteuid(): frozenset({'call'})}, dispatch, abandoned=lost)
        await server.start()
        client = asyncio.create_task(RpcClient(path, os.geteuid()).call('call', {}))
        await entered.wait()
        client.cancel()
        with pytest.raises(asyncio.CancelledError):
            await client
        await asyncio.sleep(0)
        closing = asyncio.create_task(server.close())
        await asyncio.sleep(0)
        assert not closing.done() and not finished.is_set()
        closing.cancel()
        await asyncio.sleep(0)
        closing.cancel()
        await asyncio.sleep(0)
        assert not closing.done()
        proceed.set()
        await closing
        assert finished.is_set() and abandoned == [os.geteuid()]
