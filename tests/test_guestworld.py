"""Contract tests. Fake exchanges are not evidence of guest isolation."""
import asyncio
import copy
import hashlib
from pathlib import Path

import pytest

from openswarm.guestworld.bundle import MAX_BUNDLE, SCHEMA, canonical, decode, pack, validate
from openswarm.guestworld.protocol import PROTOCOL, response
from openswarm.guestworld.service import GuestWorld


MANIFEST = {'name': 'fixture-world', 'entry': 'task:Fixture', 'api': 1}
BUNDLE = canonical({'schema': SCHEMA, 'manifest': MANIFEST,
                    'files': {'task.py': 'raise RuntimeError("must never execute on the host")\n'}})
CONFIG = {'task': 'fixture-world', 'agents': ['box/one'], 'durationS': 1}


class FakeExchange:
    def __init__(self):
        self.mutate = lambda item: item
        self.calls = []

    async def __call__(self, raw):
        self.calls.append(raw)
        req = decode(raw)
        record = None if req['op'] == 'init' else req['payload']
        seq = 0 if record is None else record['seq']
        state = 'waiting' if record is None else 'closed' if record['k'] == 'close' else 'open'
        p = {'input': record, 'seq': seq, 'cursor': seq, 'state': state,
             'views': {'box/one': {'you': 'box/one', 'cursor': seq, 'state': state}},
             'mail': {'box/one': {'messages': [], 'received': 0, 'evicted': 0}},
             'changed': [] if record is None else [['*', 'closed' if state == 'closed' else 'mine', seq]],
             'events': [] if record is None else [{'n': seq, 'seq': seq, 't': record['t'],
                                                  'actor': 'arena', 'kind': 'task.post', 'data': {}}],
             'description': {}, 'result': {'ok': True} if record and record['k'] == 'act' else None, 'next_timer': None,
             'final': None if state != 'closed' else {'state': 'closed', 'inputs': seq, 'events': seq,
                                                    'scores': {'box/one': 2}}}
        answer = {'protocol': PROTOCOL, 'id': req['id'], 'request_sha256': hashlib.sha256(raw).hexdigest(),
                  'bundle_sha256': hashlib.sha256(BUNDLE).hexdigest(), 'projection': p}
        return canonical(self.mutate(answer))


def world(identity='fake-1', exchange=None):
    return GuestWorld(BUNDLE, CONFIG, exchange or FakeExchange(), guest_identity=identity)


async def closed_world():
    result = world()
    await result.initialize()
    await result.apply({'seq': 1, 'k': 'open', 't': 0})
    await result.apply({'seq': 2, 'k': 'act', 't': 10, 'agent': 'box/one', 'body': {'a': 'move'}})
    await result.apply({'seq': 3, 'k': 'close', 't': 20, 'why': 'test complete'})
    return result


def test_pack_is_digest_stable_and_never_imports_source(tmp_path):
    (tmp_path / 'task.py').write_text('raise RuntimeError("host execution bug")\n')
    first = pack(tmp_path, MANIFEST)
    assert first == pack(tmp_path, MANIFEST)
    assert validate(first)['sha256'] == hashlib.sha256(first).hexdigest()


def test_pack_refuses_links_and_directories(tmp_path):
    (tmp_path / 'task.py').symlink_to(Path(__file__))
    with pytest.raises(OSError):
        pack(tmp_path, MANIFEST)
    (tmp_path / 'task.py').unlink()
    (tmp_path / 'task.py').mkdir()
    with pytest.raises(ValueError):
        pack(tmp_path, MANIFEST)


@pytest.mark.parametrize('raw', [b'{"a":1,"a":2}', b'{"a":1e999}', b'{"a":NaN}',
                                b' {"a":1}', b'[' * 1000 + b'0' + b']' * 1000,
                                b'"' + b'x' * MAX_BUNDLE + b'"'])
def test_strict_bounded_json(raw):
    with pytest.raises(ValueError):
        decode(raw)


@pytest.mark.parametrize('filename', ['../task.py', '/task.py', 'a/task.py', 'task.so', 'task.py\x00'])
def test_bundle_refuses_archive_style_paths(filename):
    value = decode(BUNDLE)
    value['files'][filename] = ''
    with pytest.raises(ValueError):
        validate(canonical(value))


def test_bundle_digest_mismatch_and_unknown_manifest_fail():
    with pytest.raises(ValueError, match='digest'):
        validate(BUNDLE, expected_sha256='0' * 64)
    value = decode(BUNDLE)
    value['manifest']['command'] = '/bin/sh'
    with pytest.raises(ValueError):
        validate(canonical(value))


async def test_live_reads_never_call_bundle_and_cannot_mutate_cached_projection():
    exchange = FakeExchange()
    subject = world(exchange=exchange)
    await subject.initialize()
    view = subject.view('box/one')
    view['you'] = 'other/agent'
    assert subject.view('box/one')['you'] == 'box/one'
    assert len(exchange.calls) == 1
    with pytest.raises(PermissionError):
        subject.view('other/agent')


async def test_complete_fresh_replay_and_no_verification_from_one_guest():
    subject = await closed_world()
    assert not subject.verified
    with pytest.raises(ValueError, match='independent'):
        await subject.verify_with(world())
    proof = await subject.verify_with(world('fake-2'))
    assert proof['verified'] and proof['final']['scores'] == {'box/one': 2}
    assert decode(subject.record(), maximum=1 << 20)['verified']


async def test_replay_divergence_never_marks_score_verified():
    subject = await closed_world()
    exchange = FakeExchange()

    def diverge(answer):
        if answer['projection']['final']:
            answer['projection']['final']['scores']['box/one'] = 99
        return answer

    exchange.mutate = diverge
    with pytest.raises(ValueError, match='diverges'):
        await subject.verify_with(world('fake-2', exchange))
    assert not subject.verified


@pytest.mark.parametrize('change', ['id', 'digest', 'event', 'identity', 'nan', 'read-state', 'unknown'])
async def test_bad_response_poisoning_is_atomic(change):
    exchange = FakeExchange()
    subject = world(exchange=exchange)
    await subject.initialize()
    previous = copy.deepcopy(subject.projection)

    def mutate(answer):
        if change == 'id':
            answer['id'] = 999
        elif change == 'digest':
            answer['bundle_sha256'] = '0' * 64
        elif change == 'event':
            answer['projection']['events'][0]['seq'] = 0
        elif change == 'identity':
            answer['projection']['views']['box/one']['you'] = 'other/agent'
        elif change == 'nan':
            answer['projection']['result'] = float('inf')
        elif change == 'read-state':
            answer['projection']['state'] = 'waiting'
        else:
            answer['extra'] = 'not in protocol'
        return answer

    exchange.mutate = mutate
    with pytest.raises(ValueError):
        await subject.apply({'seq': 1, 'k': 'open', 't': 0})
    assert subject.failed and subject.projection == previous and len(subject.transcript) == 1
    with pytest.raises(RuntimeError, match='poisoned'):
        await subject.apply({'seq': 1, 'k': 'open', 't': 0})


async def test_bad_input_is_rejected_before_transport_without_poisoning():
    exchange = FakeExchange()
    subject = world(exchange=exchange)
    await subject.initialize()
    with pytest.raises(ValueError):
        await subject.apply({'seq': 2, 'k': 'open', 't': 0})
    assert len(exchange.calls) == 1 and not subject.failed


async def test_ambiguous_cancel_poisoned_and_never_retried():
    entered = asyncio.Event()

    async def hanging(raw):
        entered.set()
        await asyncio.Event().wait()

    subject = world(exchange=hanging)
    task = asyncio.create_task(subject.initialize())
    await entered.wait()
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    assert subject.failed and not subject.verified
    with pytest.raises(RuntimeError, match='poisoned'):
        await subject.initialize()


async def test_response_bounds_enforced_before_any_projection_is_accepted():
    exchange = FakeExchange()
    req = canonical({'protocol': PROTOCOL, 'id': 1, 'op': 'init', 'payload': {}})
    answer = decode(await exchange(req))
    answer['projection']['views']['box/one']['text'] = 'x' * 65536
    with pytest.raises(ValueError, match='world view'):
        response(canonical(answer), request_raw=req, bundle_sha256=hashlib.sha256(BUNDLE).hexdigest(),
                 agents=['box/one'], previous_cursor=0, expected_input=None)


@pytest.mark.parametrize('change', ['mail-count', 'mail-identity', 'wake-identity', 'wake-cursor', 'action-result'])
async def test_cached_mail_and_wake_data_cannot_escape_protocol(change):
    exchange = FakeExchange()
    subject = world(exchange=exchange)
    await subject.initialize()
    await subject.apply({'seq': 1, 'k': 'open', 't': 0})

    def mutate(answer):
        p = answer['projection']
        if change == 'mail-count':
            p['mail']['box/one']['received'] = 1
        elif change == 'mail-identity':
            p['mail']['box/one'] = {'received': 1, 'evicted': 0, 'messages': [
                {'n': 1, 'from': 'foreign/agent', 'channel': 'public', 'untrustedText': 'text'}]}
        elif change == 'wake-identity':
            p['changed'] = [['foreign/agent', 'mine', 1]]
        elif change == 'wake-cursor':
            p['changed'] = [['box/one', 'mine', p['cursor'] + 1]]
        else:
            p['result'] = {'ok': 1}
        return answer

    exchange.mutate = mutate
    with pytest.raises(ValueError):
        await subject.apply({'seq': 2, 'k': 'act', 't': 1, 'agent': 'box/one', 'body': {'a': 'move'}})
    assert subject.failed and subject.projection['seq'] == 1
