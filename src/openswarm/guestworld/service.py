"""Async host adapter; all bundle execution belongs to an owned guest transport."""
from __future__ import annotations

import asyncio
import copy
import hashlib

from . import protocol
from .bundle import canonical, validate

TRANSCRIPT_LIMIT = 64 << 20


class GuestWorld:
    """Serialized, fail-closed world exchange with no host extension imports.

    exchange is an async callable owned by the guest runtime, not bundle code.
    The caller persists the returned transcript and owns guest kill/teardown.
    No score is verified merely because this adapter accepted a projection.
    """
    def __init__(self, bundle: bytes, configuration: dict, exchange, *, guest_identity: str):
        if type(guest_identity) is not str or not guest_identity:
            raise ValueError('world guest identity must come from its owned provider handle')
        self.guest_identity = guest_identity
        self.bundle = validate(bundle)
        self.config = protocol.config(configuration, self.bundle['manifest']['name'])
        self.exchange = exchange
        self.lock = asyncio.Lock()
        self.failed = False
        self.projection = None
        self.transcript = []
        self.bytes = 0
        self.verified = False

    async def _call(self, operation, payload, expected_input):
        if self.failed:
            raise RuntimeError('guest world is poisoned; terminate its cohort')
        number = len(self.transcript) + 1
        raw = protocol.request(number, operation, payload)
        try:
            # The root broker independently bounds the pipe deadline. Cancellation
            # is ambiguous delivery and poisons this handle; never retry the input.
            async with asyncio.timeout(6):
                answer = await self.exchange(raw)
            clean = protocol.response(answer, request_raw=raw, bundle_sha256=self.bundle['sha256'],
                agents=self.config['agents'], previous_cursor=0 if self.projection is None else self.projection['cursor'],
                expected_input=expected_input, teams=self.config.get('teams', {}))
            if self.bytes + len(raw) + len(answer) > TRANSCRIPT_LIMIT:
                raise OverflowError('world transcript exceeds its run bound')
            if expected_input is None and clean['state'] != 'waiting':
                raise ValueError('initial world is not waiting')
            if expected_input is not None and expected_input['k'] == 'close' and clean['state'] != 'closed':
                raise ValueError('world did not close')
            self.transcript.append({'request': raw, 'response': answer})
            self.bytes += len(raw) + len(answer)
            self.projection = clean
            return copy.deepcopy(clean)
        except BaseException:
            self.failed = True
            raise

    async def initialize(self):
        async with self.lock:
            if self.projection is not None:
                raise ValueError('guest world already initialized')
            return await self._call('init', {'bundle_sha256': self.bundle['sha256'], 'config': self.config}, None)

    async def apply(self, record):
        async with self.lock:
            if self.projection is None:
                raise ValueError('initialize the guest world first')
            previous = self.projection['input']
            clean = protocol.input_record(record, seq=self.projection['seq'],
                last_t=0 if previous is None else previous['t'], state=self.projection['state'], agents=self.config['agents'])
            return await self._call('apply', clean, clean)

    def view(self, agent):
        if self.failed or self.projection is None:
            raise RuntimeError('guest world has no healthy projection')
        if agent not in self.config['agents']:
            raise PermissionError('unknown world participant')
        return copy.deepcopy(self.projection['views'][agent])

    async def verify_with(self, fresh):
        """Compare a separate fresh guest, never replay its claimed output as input."""
        if self.failed or self.projection is None or self.projection['state'] != 'closed' \
                or fresh is self or fresh.guest_identity == self.guest_identity or fresh.transcript or fresh.bundle['sha256'] != self.bundle['sha256'] \
                or fresh.config != self.config:
            raise ValueError('verification requires a closed run and an independent fresh guest')
        await fresh.initialize()
        for item in self.transcript[1:]:
            record = protocol.decode(item['request'], maximum=protocol.REQUEST_LIMIT)['payload']
            await fresh.apply(record)
        if len(fresh.transcript) != len(self.transcript) or any(
                left != right for left, right in zip(self.transcript, fresh.transcript, strict=True)):
            raise ValueError('fresh guest replay diverges from the recorded world')
        self.verified = True
        digest = hashlib.sha256()
        for item in self.transcript:
            for key in ('request', 'response'):
                digest.update(len(item[key]).to_bytes(8, 'big'))
                digest.update(item[key])
        return {'protocol': protocol.PROTOCOL, 'verified': True,
                'bundle_sha256': self.bundle['sha256'], 'transcript_sha256': digest.hexdigest(),
                'transitions': len(self.transcript) - 1, 'final': copy.deepcopy(self.projection['final']),
                'live_guest': self.guest_identity, 'replay_guest': fresh.guest_identity,
                'scope': 'replay through distinct provider identities; confinement and teardown evidence are separate'}

    def record(self):
        """Bounded canonical JSON data for the recorder, with no executable objects."""
        return canonical({'protocol': protocol.PROTOCOL, 'bundle_sha256': self.bundle['sha256'],
            'config': self.config, 'verified': self.verified, 'transcript': [
                {key: protocol.decode(raw, maximum=protocol.RESPONSE_LIMIT) for key, raw in item.items()}
                for item in self.transcript]})
