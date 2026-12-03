"""Separate world, recorder, scorer and narrowly scoped root broker roles."""
from __future__ import annotations

import asyncio
import copy
import hashlib
import os

from ..journal import encode
from . import protocol
from .bundle import canonical, decode
from .recording import ACK_SCHEMA, RecordingPort, WorldRecording, verify_recording
from .rpc import RpcClient, RpcServer
from .service import GuestWorld

WORLD_UID, RECORDER_UID, SCORER_UID = 65010, 65013, 65014


class WorldBroker:
    """Root owns two prepared transports; each role can exchange with only one."""
    def __init__(self, path, live, replay, evidence=None):
        if os.geteuid() != 0 or live.identity == replay.identity:
            raise PermissionError('world broker requires root-owned independent guests')
        self.owned = {WORLD_UID: live, SCORER_UID: replay}
        self.locks = {uid: asyncio.Lock() for uid in self.owned}
        self.calls = dict.fromkeys(self.owned, 0)
        self.evidence = evidence
        self.server = RpcServer(path, {uid: frozenset({'exchange'}) for uid in self.owned},
                                self.dispatch, abandoned=self.abandoned)

    async def abandoned(self, uid):
        self.owned[uid].failed = True

    async def dispatch(self, uid, operation, payload):
        if uid not in self.owned or operation != 'exchange' or set(payload) != {'request'}:
            raise PermissionError('world runtime capability differs')
        request = payload['request']
        raw = canonical(request)
        decode(raw, maximum=protocol.REQUEST_LIMIT)
        if type(request) is not dict or set(request) != {'protocol', 'id', 'op', 'payload'} \
                or request['protocol'] != protocol.PROTOCOL or type(request['id']) is not int \
                or not 1 <= request['id'] <= 10000 or request['op'] not in {'init', 'apply'} \
                or type(request['payload']) is not dict:
            raise ValueError('invalid bounded world transition')
        lock, transport = self.locks[uid], self.owned[uid]
        if lock.locked() or transport.failed:
            raise RuntimeError('owned world transport is busy or failed')
        async with lock:
            if request['id'] != self.calls[uid] + 1 or (self.calls[uid] == 0) != (request['op'] == 'init'):
                raise ValueError('world broker request is repeated or out of order')
            self.calls[uid] += 1
            if self.evidence is not None:
                self.evidence.event({'kind': 'world-broker-exchange', 'uid': uid,
                    'guest': transport.identity, 'request_sha256': hashlib.sha256(raw).hexdigest()})
            result = await transport.exchange(raw)
            return {'guest': transport.identity, 'response': decode(result, maximum=protocol.RESPONSE_LIMIT)}

    async def start(self):
        await self.server.start()
        return self

    async def close(self):
        # Provider and cohort ownership remain with the root supervisor. Drain
        # accepted exchanges before it kills or collects either cohort.
        await self.server.close()

    def summary(self):
        return {str(uid): {'guest': transport.identity, 'requests': self.calls[uid],
                          'failed': transport.failed} for uid, transport in self.owned.items()}


class BrokerExchange:
    def __init__(self, path, identity):
        self.client, self.identity = RpcClient(path, 0), identity

    async def __call__(self, raw):
        result = await self.client.call('exchange', {'request': decode(raw, maximum=protocol.REQUEST_LIMIT)})
        if type(result) is not dict or set(result) != {'guest', 'response'} or result['guest'] != self.identity:
            raise ValueError('root world identity readback differs')
        return canonical(result['response'])


class RecorderRole:
    def __init__(self, path, root, bundle, config, live_identity, replay_identity, *, read_gid=None):
        async def never_execute(raw):
            raise RuntimeError('recorder has no guest execution capability')

        if live_identity == replay_identity:
            raise ValueError('recorder requires independent pinned guest identities')
        self.recording = WorldRecording(root, bundle, config, live_identity, never_execute, read_gid=read_gid)
        self.replay_identity = replay_identity
        self.accepted = None
        self.lock = asyncio.Lock()
        self.server = RpcServer(path,
            {WORLD_UID: frozenset({'begin', 'complete', 'seal'}), SCORER_UID: frozenset({'accept'})}, self.dispatch)

    async def dispatch(self, uid, operation, payload):
        permitted = {WORLD_UID: {'begin', 'complete', 'seal'}, SCORER_UID: {'accept'}}
        if uid not in permitted or operation not in permitted[uid]:
            raise PermissionError('recorder capability differs')
        if self.lock.locked():
            raise RuntimeError('recorder is busy')
        async with self.lock:
            r = self.recording
            if r.failed:
                raise RuntimeError('recorder is poisoned')
            try:
                if operation == 'begin' and set(payload) == {'request'}:
                    raw = canonical(payload['request'])
                    r._begin(raw)
                    return {'request_sha256': hashlib.sha256(raw).hexdigest()}
                if operation == 'complete' and set(payload) == {'response'}:
                    raw = canonical(payload['response'])
                    r._complete(raw)
                    return {'response_sha256': hashlib.sha256(raw).hexdigest()}
                if operation == 'seal' and not payload:
                    return copy.deepcopy(r.seal())
                if operation == 'accept' and set(payload) == {'ack'}:
                    ack = payload['ack']
                    if type(ack) is not dict or ack.get('replay_guest') != self.replay_identity:
                        raise ValueError('scorer acknowledgment has a foreign guest identity')
                    final = r.accept_ack(ack)
                    self.accepted = copy.deepcopy(ack)
                    return {'ack': self.accepted, 'final': copy.deepcopy(final)}
                raise ValueError('invalid recorder message')
            except BaseException:
                r.failed = True
                raise

    async def start(self):
        await self.server.start()
        return self

    async def close(self):
        await self.server.close()
        self.recording.close()


class ScorerRole:
    def __init__(self, path, recording_root, recorder_path, fresh):
        self.root, self.fresh = recording_root, fresh
        self.recorder = RpcClient(recorder_path, RECORDER_UID)
        self.lock = asyncio.Lock()
        self.failed, self.accepted = False, None
        self.server = RpcServer(path, {WORLD_UID: frozenset({'verify'})}, self.dispatch, seconds=22)

    async def dispatch(self, uid, operation, payload):
        if uid != WORLD_UID or operation != 'verify' or payload:
            raise PermissionError('scorer capability differs')
        if self.lock.locked() or self.failed or self.accepted is not None:
            raise RuntimeError('scorer is busy, failed or already used')
        async with self.lock:
            try:
                async with asyncio.timeout(20):
                    ack = await verify_recording(self.root, self.fresh)
                    result = await self.recorder.call('accept', {'ack': ack})
                    if type(result) is not dict or set(result) != {'ack', 'final'} or result['ack'] != ack \
                            or result['final'] != self.fresh.projection['final']:
                        raise ValueError('recorder accepted a foreign result')
                    self.accepted = result
                    return copy.deepcopy(result)
            except BaseException:
                self.failed = True
                raise

    async def start(self):
        await self.server.start()
        return self

    async def close(self):
        await self.server.close()


class RemoteRecording(RecordingPort):
    """World UID has no write access to the authoritative recording directory."""
    def __init__(self, bundle, config, live_identity, replay_identity, broker_path, recorder_path, scorer_path):
        self.failed, self.sealed = False, None
        self.replay_identity = replay_identity
        self.recorder = RpcClient(recorder_path, RECORDER_UID)
        self.scorer = RpcClient(scorer_path, SCORER_UID, seconds=25)
        self.broker = BrokerExchange(broker_path, live_identity)
        self.world = GuestWorld(bundle, config, self.exchange, guest_identity=live_identity)

    async def exchange(self, raw):
        try:
            if self.failed:
                raise RuntimeError('remote recording is poisoned')
            begin = await self.recorder.call('begin', {'request': decode(raw, maximum=protocol.REQUEST_LIMIT)})
            if begin != {'request_sha256': hashlib.sha256(raw).hexdigest()}:
                raise ValueError('recorder durable input acknowledgment differs')
            answer = await self.broker(raw)
            complete = await self.recorder.call('complete', {'response': decode(answer, maximum=protocol.RESPONSE_LIMIT)})
            if complete != {'response_sha256': hashlib.sha256(answer).hexdigest()}:
                raise ValueError('recorder durable response acknowledgment differs')
            return answer
        except BaseException:
            self.failed = True
            raise

    async def finalize(self, replay_factory):
        # replay_factory is unused: only the independently authenticated scorer
        # possesses the replay broker capability and recorder acceptance grant.
        try:
            if self.failed or self.world.projection is None or self.world.projection['state'] != 'closed':
                raise RuntimeError('remote recording cannot finish')
            seal = await self.recorder.call('seal', {})
            result = await self.scorer.call('verify', {})
            p = self.world.projection
            ack = {'schema': ACK_SCHEMA, 'recording_sha256': hashlib.sha256(encode(seal)).hexdigest(),
                'bundle_sha256': self.world.bundle['sha256'], 'live_guest': self.world.guest_identity,
                'replay_guest': self.replay_identity, 'inputs': p['seq'], 'events': p['cursor'],
                'final_sha256': hashlib.sha256(canonical(p['final'])).hexdigest()}
            if type(result) is not dict or set(result) != {'ack', 'final'} or result['ack'] != ack \
                    or result['final'] != p['final']:
                raise ValueError('independent scorer result differs')
            self.sealed = seal
            return copy.deepcopy(ack), copy.deepcopy(result['final'])
        except BaseException:
            self.failed = True
            raise
