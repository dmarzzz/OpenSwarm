"""Durability and guest replay contract tests; no fake transport isolation claim."""
import asyncio
import json
import os
from pathlib import Path
import tempfile

import pytest

from openswarm.guestworld.bundle import decode
from openswarm.guestworld.recording import WorldRecording, verify_recording
from openswarm.guestworld.sequencer import GuestWorldSequencer
from openswarm.journal import EvidenceLimit
from openswarm.sequencer import RunClosed
from openswarm.services import Access, WorldRemote, WorldService
from test_guestworld import BUNDLE, CONFIG, FakeExchange, world


def subject(tmp_path, *, exchange=None, replay_factory=None, **kwargs):
    recording = WorldRecording(tmp_path / 'recording', BUNDLE, CONFIG, 'live-guest', exchange or FakeExchange())

    async def fresh():
        return world('replay-guest')

    return GuestWorldSequencer(recording, replay_factory or fresh, **kwargs)


async def closed_recording(tmp_path):
    seq = subject(tmp_path, clock=lambda: 100)
    await seq.open()
    await seq.act('box/one', {'a': 'move'})
    await seq.world.apply({'seq': 3, 'k': 'close', 't': 20, 'why': 'complete'})
    seq.recording.seal()
    return seq


async def test_inputs_are_durable_before_guest_dispatch_and_final_requires_replay(tmp_path):
    exchange = FakeExchange()
    seen = []

    async def inspect(raw):
        req = decode(raw)
        root = tmp_path / 'recording'
        transcript = [json.loads(line) for line in (root / 'world-transcript.jsonl').read_bytes().splitlines()]
        assert transcript[-1] == {'kind': 'request', 'payload': req}
        if req['op'] == 'apply':
            assert json.loads((root / 'arena-inputs.jsonl').read_bytes().splitlines()[-1]) == req['payload']
        assert not (root / 'arena-final.json').exists()
        seen.append(req['op'])
        return await exchange(raw)

    seq = subject(tmp_path, exchange=inspect, clock=lambda: 100)
    try:
        await seq.open()
        assert await seq.act('box/one', {'a': 'move'}) == {'ok': True}
        final = await seq.finish()
        assert final['scores'] == {'box/one': 2}
        assert seen == ['init', 'apply', 'apply', 'apply']
        assert (await seq.health())['replay_verified']
        assert json.loads((seq.recording.journal.root / 'arena-final.json').read_bytes()) == final
        assert seq.ack == await verify_recording(seq.recording.journal.root, world('third-guest')) | {'replay_guest': 'replay-guest'}
    finally:
        seq.recording.close()


@pytest.mark.parametrize('name', ['world-transcript.jsonl', 'arena-inputs.jsonl', 'arena-events.jsonl', 'world-bundle.json'])
async def test_sealed_file_corruption_or_truncation_never_accepts_final(tmp_path, name):
    seq = await closed_recording(tmp_path)
    try:
        path = seq.recording.journal.root / name
        raw = path.read_bytes()
        path.write_bytes(raw[:-1])
        with pytest.raises(ValueError, match='seal'):
            await verify_recording(seq.recording.journal.root, world('replay-guest'))
        assert not (path.parent / 'arena-final.json').exists()
    finally:
        seq.recording.close()


async def test_independent_replay_divergence_prevents_final(tmp_path):
    exchange = FakeExchange()

    def diverge(answer):
        if answer['projection']['final']:
            answer['projection']['final']['scores']['box/one'] += 1
        return answer

    exchange.mutate = diverge

    async def fresh():
        return world('replay-guest', exchange)

    seq = subject(tmp_path, replay_factory=fresh)
    try:
        await seq.open()
        with pytest.raises(ValueError, match='diverges'):
            await seq.finish()
        assert seq.failed and not seq.finished
        assert not (seq.recording.journal.root / 'arena-final.json').exists()
        with pytest.raises(RunClosed):
            await seq.view('box/one')
    finally:
        seq.recording.close()


async def test_fake_ack_cannot_bind_another_recording_and_poison_cannot_retry(tmp_path):
    seq = await closed_recording(tmp_path)
    try:
        ack = await verify_recording(seq.recording.journal.root, world('replay-guest'))
        bad = {**ack, 'recording_sha256': '0' * 64}
        with pytest.raises(ValueError, match='bind'):
            seq.recording.accept_ack(bad)
        with pytest.raises(RuntimeError, match='incomplete'):
            seq.recording.accept_ack(ack)
        assert not (seq.recording.journal.root / 'arena-final.json').exists()
    finally:
        seq.recording.close()


async def test_request_fsync_failure_never_dispatches_or_publishes(tmp_path, monkeypatch):
    exchange = FakeExchange()
    seq = subject(tmp_path, exchange=exchange)
    try:
        monkeypatch.setattr(os, 'fsync', lambda fd: (_ for _ in ()).throw(OSError('disk failed')))
        with pytest.raises(OSError, match='disk failed'):
            await seq.open()
        assert not exchange.calls and seq.failed
        assert not (seq.recording.journal.root / 'arena-final.json').exists()
    finally:
        seq.recording.close()


async def test_evidence_cap_fails_before_next_dispatch(tmp_path):
    exchange = FakeExchange()
    seq = subject(tmp_path, exchange=exchange)
    try:
        await seq.open()
        count = len(exchange.calls)
        seq.recording.journal.cap = seq.recording.journal.used
        with pytest.raises(EvidenceLimit):
            await seq.act('box/one', {'a': 'move'})
        assert seq.failed and len(exchange.calls) == count
        assert not (seq.recording.journal.root / 'arena-final.json').exists()
    finally:
        seq.recording.close()


async def test_final_publication_sync_failure_has_no_completed_result(tmp_path, monkeypatch):
    seq = await closed_recording(tmp_path)
    try:
        ack = await verify_recording(seq.recording.journal.root, world('replay-guest'))
        original = seq.recording.journal._sync_directory

        def fail_final():
            if (seq.recording.journal.root / 'arena-final.json').exists():
                raise OSError('final publication failed')
            original()

        monkeypatch.setattr(seq.recording.journal, '_sync_directory', fail_final)
        with pytest.raises(OSError, match='publication'):
            seq.recording.accept_ack(ack)
        assert seq.recording.failed and not (seq.recording.journal.root / 'arena-final.json').exists()
    finally:
        seq.recording.close()


async def test_input_cancellation_retains_incomplete_pair_and_poison(tmp_path):
    entered = asyncio.Event()

    async def blocked(raw):
        entered.set()
        await asyncio.Event().wait()

    seq = subject(tmp_path, exchange=blocked)
    try:
        pending = asyncio.create_task(seq.open())
        await entered.wait()
        pending.cancel()
        with pytest.raises(asyncio.CancelledError):
            await pending
        assert seq.failed and seq.recording.pending is not None
        with pytest.raises(RuntimeError, match='incomplete'):
            seq.recording.seal()
    finally:
        seq.recording.close()


async def test_finish_disconnect_does_not_abandon_replay_or_publish_early(tmp_path):
    entered, proceed = asyncio.Event(), asyncio.Event()

    async def fresh():
        entered.set()
        await proceed.wait()
        return world('replay-guest')

    seq = subject(tmp_path, replay_factory=fresh)
    try:
        await seq.open()
        pending = asyncio.create_task(seq.finish())
        await entered.wait()
        pending.cancel()
        with pytest.raises(asyncio.CancelledError):
            await pending
        assert not seq.finished and not (seq.recording.journal.root / 'arena-final.json').exists()
        proceed.set()
        assert (await seq.drain())['state'] == 'closed'
        assert seq.finished
    finally:
        seq.recording.close()


async def test_clock_order_timer_waits_and_cached_reads(tmp_path):
    clock = [100.0]
    exchange = FakeExchange()
    exchange.mutate = lambda a: {**a, 'projection': {**a['projection'], 'next_timer':
        25 if a['projection']['seq'] == 1 else None}}
    seq = subject(tmp_path, exchange=exchange, clock=lambda: clock[0])
    try:
        await seq.open()
        with pytest.raises(RunClosed, match='already'):
            await seq.open()
        assert seq.epoch == 100
        for _ in range(4):
            await seq.view('box/one')
            await seq.rules()
            await seq.messages('box/one')
        assert len(exchange.calls) == 2
        clock[0] = 100.010
        await seq.tick()
        assert len(exchange.calls) == 2
        waiter = asyncio.create_task(seq.wait('box/one', 1, ['mine'], .5))
        clock[0] = 100.030
        await seq.tick()
        assert (await waiter)['cursor'] == 2
        clock[0] = 99
        await asyncio.gather(*[seq.act('box/one', {'a': 'move'}) for _ in range(3)])
        inputs = [json.loads(line) for line in (seq.recording.journal.root / 'arena-inputs.jsonl').read_bytes().splitlines()]
        assert [r['seq'] for r in inputs] == [1, 2, 3, 4, 5]
        assert [r['k'] for r in inputs] == ['open', 'tick', 'act', 'act', 'act']
        assert [r['t'] for r in inputs] == sorted(r['t'] for r in inputs)
    finally:
        seq.recording.close()


async def test_host_quota_and_identity_reject_before_dispatch(tmp_path):
    exchange = FakeExchange()
    seq = subject(tmp_path, exchange=exchange, max_actions=1)
    try:
        await seq.open()
        with pytest.raises(PermissionError):
            await seq.act('unknown/agent', {'a': 'move'})
        await seq.act('box/one', {'a': 'move'})
        with pytest.raises(OverflowError):
            await seq.act('box/one', {'a': 'move'})
        assert len(exchange.calls) == 3 and not seq.failed
    finally:
        seq.recording.close()


async def test_world_service_real_socket_roundtrip_uses_guest_sequencer(tmp_path):
    seq = subject(tmp_path)
    with tempfile.TemporaryDirectory(prefix='osw-', dir='/tmp') as directory:
        path = Path(directory).resolve() / 'world.sock'
        service = WorldService(seq, path, {os.geteuid(): Access(frozenset(CONFIG['agents']), True)})
        await service.start()
        remote = WorldRemote(path, server_uid=os.geteuid(), agents=CONFIG['agents'])
        try:
            await remote.open()
            assert (await remote.view('box/one'))['you'] == 'box/one'
            assert (await remote.act('box/one', {'a': 'move'}))['ok']
            assert (await remote.finish())['scores'] == {'box/one': 2}
            assert seq.finished
        finally:
            await service.close()
            seq.recording.close()


async def test_replay_reader_rejects_symlink_and_same_guest(tmp_path):
    seq = await closed_recording(tmp_path)
    try:
        with pytest.raises(ValueError, match='identity'):
            await verify_recording(seq.recording.journal.root, world('live-guest'))
        target = seq.recording.journal.root / 'arena-inputs.jsonl'
        replacement = tmp_path / 'copied'
        replacement.write_bytes(target.read_bytes())
        target.unlink()
        target.symlink_to(replacement)
        with pytest.raises(OSError):
            await verify_recording(seq.recording.journal.root, world('replay-guest'))
    finally:
        seq.recording.close()
