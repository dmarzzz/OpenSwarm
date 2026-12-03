"""Durable guest-world transcript and independently read replay acknowledgment.

This is an adapter for the separately owned recorder/scorer roles. It never
loads world source. Replay consumes the sealed disk bytes, not live objects.
"""
from __future__ import annotations

import hashlib
from abc import ABC, abstractmethod
import os
from pathlib import Path
import stat

from ..journal import Journal, encode
from . import protocol
from .bundle import canonical, decode, validate
from .service import GuestWorld, TRANSCRIPT_LIMIT

SCHEMA = 'openswarm.world-recording.v1'
ACK_SCHEMA = 'openswarm.world-replay-ack.v1'
FILES = ('arena-config.json', 'world-bundle.json', 'arena-inputs.jsonl',
         'arena-events.jsonl', 'world-transcript.jsonl', 'run.json')


def digest(raw):
    return hashlib.sha256(raw).hexdigest()


class RecordingPort(ABC):
    @abstractmethod
    async def finalize(self, replay_factory):
        """Return a verified acknowledgment and the published final."""


class WorldRecording(RecordingPort):
    def __init__(self, root, bundle, config, guest_identity, exchange, *, read_gid=None):
        self.world = GuestWorld(bundle, config, self.exchange, guest_identity=guest_identity)
        self.transport_exchange = exchange
        self.failed = False
        self.sealed = None
        self.pending = None
        self.requests = 0
        self.projection = None
        self.journal = Journal(Path(root), self.world.config,
            {'schema': SCHEMA, 'live_guest': guest_identity, 'bundle_sha256': self.world.bundle['sha256'],
             'runtime_proof': 'separate required evidence'}, read_gid=read_gid)
        self.stream = None
        try:
            self.journal.write_once('world-bundle.json', decode(bundle))
            self.stream = self.journal._open('world-transcript.jsonl')
            self.journal._sync_directory()
        except BaseException:
            self.close()
            raise

    def _append(self, kind, raw):
        self.journal._write(self.stream, {'kind': kind, 'payload': decode(raw, maximum=protocol.RESPONSE_LIMIT)})
        self.stream.flush()
        os.fsync(self.stream.fileno())

    def _begin(self, raw):
        if self.failed or self.sealed is not None or self.pending is not None:
            raise RuntimeError('world recorder is poisoned, sealed or has an ambiguous request')
        request = decode(raw, maximum=protocol.REQUEST_LIMIT)
        if type(request) is not dict or set(request) != {'protocol', 'id', 'op', 'payload'} \
                or request['protocol'] != protocol.PROTOCOL or type(request['id']) is not int or request['id'] != self.requests + 1:
            raise ValueError('invalid recorded world request')
        if request['op'] == 'init' and self.requests == 0:
            if request['payload'] != {'bundle_sha256': self.world.bundle['sha256'], 'config': self.world.config}:
                raise ValueError('recorded world initialization differs')
        elif request['op'] == 'apply' and self.projection is not None:
            last = self.projection['input']
            protocol.input_record(request['payload'], seq=self.projection['seq'], last_t=last['t'] if last else 0,
                                  state=self.projection['state'], agents=self.world.config['agents'])
        else:
            raise ValueError('world recorder request is out of order')
        # Both the request transcript and authoritative input are durable before
        # any byte is delivered to the guest. An incomplete pair cannot seal.
        self._append('request', raw)
        if request['op'] == 'apply':
            self.journal.input(request['payload'])
        self.pending = raw
        self.requests += 1

    def _complete(self, raw):
        request = decode(self.pending, maximum=protocol.REQUEST_LIMIT)
        clean = protocol.response(raw, request_raw=self.pending, bundle_sha256=self.world.bundle['sha256'],
            agents=self.world.config['agents'], previous_cursor=0 if self.projection is None else self.projection['cursor'],
            expected_input=None if request['op'] == 'init' else request['payload'], teams=self.world.config.get('teams', {}))
        for event in clean['events']:
            self.journal.event(event)
        self._append('response', raw)
        self.journal.sync_events()
        self.projection, self.pending = clean, None

    async def exchange(self, raw):
        try:
            self._begin(raw)
            result = await self.transport_exchange(raw)
            self._complete(result)
            return result
        except BaseException:
            self.failed = True
            raise

    def seal(self):
        """Seal a complete recording, not an accepted score or orchestration result."""
        if self.failed or self.world.failed or self.pending is not None or self.projection is None \
                or self.projection['state'] != 'closed':
            raise RuntimeError('incomplete guest world recording cannot seal')
        if self.sealed is not None:
            return self.sealed
        try:
            self.journal.sync_events()
            self.stream.flush()
            os.fsync(self.stream.fileno())
            files = {name: _file(self.journal.root, name) for name in FILES}
            seal = {'schema': SCHEMA, 'live_guest': self.world.guest_identity,
                    'bundle_sha256': self.world.bundle['sha256'], 'requests': self.requests,
                    'inputs': self.projection['seq'], 'events': self.projection['cursor'],
                    'final_sha256': digest(canonical(self.projection['final'])),
                    'files': {name: {'bytes': len(raw), 'sha256': digest(raw)} for name, raw in files.items()}}
            self.journal.write_once('world-recording.json', seal)
            self.sealed = seal
            return seal
        except BaseException:
            self.failed = True
            raise

    def accept_ack(self, ack):
        """Publish a final only after an independent scorer's exact sealed-prefix ack."""
        try:
            seal = self.seal()
            expected = {'schema': ACK_SCHEMA, 'recording_sha256': digest(encode(seal)),
                        'bundle_sha256': seal['bundle_sha256'], 'live_guest': seal['live_guest'],
                        'inputs': seal['inputs'], 'events': seal['events'], 'final_sha256': seal['final_sha256']}
            if type(ack) is not dict or set(ack) != {*expected, 'replay_guest'} \
                    or any(ack[k] != v or type(ack[k]) is not type(v) for k, v in expected.items()) \
                    or type(ack['replay_guest']) is not str or not ack['replay_guest'] \
                    or ack['replay_guest'] == seal['live_guest']:
                raise ValueError('independent replay acknowledgment does not bind this recording')
            self.journal.write_once('world-replay-ack.json', ack)
            self.journal.finish(self.projection['final'])
            return self.projection['final']
        except BaseException:
            self.failed = True
            raise

    async def finalize(self, replay_factory):
        self.seal()
        fresh = await replay_factory()
        ack = await verify_recording(self.journal.root, fresh)
        return ack, self.accept_ack(ack)

    def close(self):
        if self.stream is not None:
            self.stream.close()
        self.journal.close()


def _file(root, name, *, maximum=TRANSCRIPT_LIMIT):
    """Read only an original regular file under an operator-selected trusted root."""
    root_fd = os.open(root, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        directory = os.fstat(root_fd)
        if directory.st_mode & 0o027:
            raise PermissionError('world recording directory is writable or public')
        fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=root_fd)
        try:
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_uid != directory.st_uid \
                    or info.st_mode & 0o027 or not 0 <= info.st_size <= maximum:
                raise ValueError('world recording is not a bounded private regular file')
            with os.fdopen(fd, 'rb') as handle:
                fd = -1
                raw = handle.read(maximum + 1)
                if len(raw) != info.st_size:
                    raise ValueError('world recording changed while reading')
                return raw
        finally:
            if fd >= 0:
                os.close(fd)
    finally:
        os.close(root_fd)


def _document(raw, maximum=protocol.RESPONSE_LIMIT):
    if not raw.endswith(b'\n'):
        raise ValueError('world recording document is incomplete')
    return decode(raw[:-1], maximum=maximum)


async def verify_recording(root, fresh: GuestWorld):
    """Independent scorer path: verify sealed files, then execute only in fresh guest."""
    seal_raw = _file(root, 'world-recording.json', maximum=8192)
    seal = _document(seal_raw, 8192)
    if type(seal) is not dict or set(seal) != {'schema', 'live_guest', 'bundle_sha256', 'requests',
            'inputs', 'events', 'final_sha256', 'files'} or seal['schema'] != SCHEMA \
            or type(seal['files']) is not dict or set(seal['files']) != set(FILES) \
            or type(seal['live_guest']) is not str or not seal['live_guest'] \
            or any(type(seal[k]) is not int or not 0 <= seal[k] <= 10000000 for k in ('requests', 'inputs', 'events')) \
            or fresh.guest_identity == seal['live_guest'] or fresh.transcript:
        raise ValueError('invalid sealed recording or replay guest identity')
    files = {}
    total = 0
    for name in FILES:
        declared = seal['files'][name]
        if type(declared) is not dict or set(declared) != {'bytes', 'sha256'} \
                or type(declared['bytes']) is not int or not 0 <= declared['bytes'] <= TRANSCRIPT_LIMIT:
            raise ValueError('invalid sealed file declaration')
        raw = _file(root, name)
        total += len(raw)
        if total > TRANSCRIPT_LIMIT or len(raw) != declared['bytes'] or digest(raw) != declared['sha256']:
            raise ValueError('recorded bytes differ from their seal')
        files[name] = raw
    bundle = canonical(_document(files['world-bundle.json']))
    validate(bundle, expected_sha256=seal['bundle_sha256'])
    if fresh.bundle['sha256'] != seal['bundle_sha256'] or fresh.config != _document(files['arena-config.json']):
        raise ValueError('replay guest bundle/config differs from recorded inputs')
    raw_transcript = files['world-transcript.jsonl']
    if not raw_transcript.endswith(b'\n'):
        raise ValueError('recorded transcript is incomplete')
    lines = raw_transcript.splitlines(keepends=True)
    if len(lines) != seal['requests'] * 2 or not 2 <= len(lines) <= 20000:
        raise ValueError('recorded request/response pairing differs')
    inputs, events = bytearray(), bytearray()
    for position in range(0, len(lines), 2):
        request, response = (_document(raw, protocol.RESPONSE_LIMIT + 1024) for raw in lines[position:position + 2])
        if type(request) is not dict or type(response) is not dict \
                or set(request) != {'kind', 'payload'} or set(response) != {'kind', 'payload'} \
                or request['kind'] != 'request' or response['kind'] != 'response':
            raise ValueError('recorded transition envelope differs')
        req_raw, res_raw = canonical(request['payload']), canonical(response['payload'])
        if position == 0:
            await fresh.initialize()
        else:
            record = request['payload']['payload']
            inputs.extend(encode(record))
            await fresh.apply(record)
        if fresh.transcript[-1] != {'request': req_raw, 'response': res_raw}:
            raise ValueError('independent guest replay diverges from recorded transition')
        for event in fresh.projection['events']:
            events.extend(encode(event))
    final = fresh.projection
    if bytes(inputs) != files['arena-inputs.jsonl'] or bytes(events) != files['arena-events.jsonl'] \
            or final['state'] != 'closed' or final['seq'] != seal['inputs'] or final['cursor'] != seal['events'] \
            or digest(canonical(final['final'])) != seal['final_sha256']:
        raise ValueError('independent replay does not match the sealed input/event/final recording')
    return {'schema': ACK_SCHEMA, 'recording_sha256': digest(seal_raw),
            'bundle_sha256': seal['bundle_sha256'], 'live_guest': seal['live_guest'],
            'replay_guest': fresh.guest_identity, 'inputs': final['seq'], 'events': final['cursor'],
            'final_sha256': seal['final_sha256']}
