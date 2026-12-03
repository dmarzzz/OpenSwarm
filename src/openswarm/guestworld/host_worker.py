"""Fixed unprivileged guest-world host roles, launched only by ServiceProcess."""
from __future__ import annotations

import asyncio
import os
from pathlib import Path
import signal
import sys

from ..journal import encode
from ..replay import _decode
from ..services import Access, WorldService
from .bundle import canonical
from .roles import BrokerExchange, RecorderRole, RemoteRecording, ScorerRole, WORLD_UID, RECORDER_UID, SCORER_UID
from .sequencer import GuestWorldSequencer
from .service import GuestWorld

PROTOCOL = 'openswarm.guest-world-services.v1'
UIDS = {'world': WORLD_UID, 'recorder': RECORDER_UID, 'scorer': SCORER_UID}


def validate_spec(spec, role):
    fields = {'protocol', 'bundle', 'config', 'live_guest', 'replay_guest', 'broker_socket',
              'recorder_socket', 'scorer_socket', 'world_socket', 'record_root', 'access'}
    if role not in UIDS or os.geteuid() != UIDS[role] or type(spec) is not dict or set(spec) != fields \
            or spec['protocol'] != PROTOCOL or spec['live_guest'] == spec['replay_guest'] \
            or any(type(spec[k]) is not str or not 1 <= len(spec[k]) <= 128 for k in ('live_guest', 'replay_guest')):
        raise ValueError('invalid guest-world service launch identity')
    for field in ('broker_socket', 'recorder_socket', 'scorer_socket', 'world_socket', 'record_root'):
        if type(spec[field]) is not str or not Path(spec[field]).is_absolute():
            raise ValueError('guest-world service paths must be absolute')
    if type(spec['access']) is not list:
        raise ValueError('guest-world access must be explicit')
    access = {}
    for item in spec['access']:
        if type(item) is not dict or set(item) != {'uid', 'agents', 'administrative'} \
                or type(item['uid']) is not int or item['uid'] < 0 or item['uid'] in access \
                or type(item['agents']) is not list or any(type(a) is not str for a in item['agents']) \
                or type(item['administrative']) is not bool:
            raise ValueError('invalid guest-world service capability')
        access[item['uid']] = Access(frozenset(item['agents']), item['administrative'])
    return canonical(spec['bundle']), access


async def serve(spec, role):
    bundle, access = validate_spec(spec, role)
    stopped = asyncio.Event()
    loop = asyncio.get_running_loop()
    for signum in (signal.SIGTERM, signal.SIGINT):
        loop.add_signal_handler(signum, stopped.set)
    service = seq = ticker = None
    try:
        if role == 'recorder':
            service = RecorderRole(spec['recorder_socket'], spec['record_root'], bundle, spec['config'],
                                   spec['live_guest'], spec['replay_guest'], read_gid=SCORER_UID)
        elif role == 'scorer':
            fresh = GuestWorld(bundle, spec['config'], BrokerExchange(spec['broker_socket'], spec['replay_guest']),
                               guest_identity=spec['replay_guest'])
            service = ScorerRole(spec['scorer_socket'], spec['record_root'], spec['recorder_socket'], fresh)
        else:
            recording = RemoteRecording(bundle, spec['config'], spec['live_guest'], spec['replay_guest'],
                                        spec['broker_socket'], spec['recorder_socket'], spec['scorer_socket'])
            seq = GuestWorldSequencer(recording, lambda: None)
            # Health is available before world.open. Participant network probes
            # must not start the finite world workload during serial preflight.
            service = WorldService(seq, Path(spec['world_socket']), access)
        await service.start()
        print(encode({'kind': 'guest-world-' + role + '-ready', 'uid': os.geteuid(),
                      'pid': os.getpid(), 'protocol': PROTOCOL}).decode(), end='', flush=True)
        if seq is not None:
            async def tick():
                while not stopped.is_set():
                    await seq.tick()
                    await asyncio.sleep(.025)
            ticker = asyncio.create_task(tick())
            stopping = asyncio.create_task(stopped.wait())
            try:
                done, _ = await asyncio.wait((ticker, stopping), return_when=asyncio.FIRST_COMPLETED)
                if ticker in done:
                    await ticker
            finally:
                stopping.cancel()
                await asyncio.gather(stopping, return_exceptions=True)
        else:
            await stopped.wait()
    finally:
        if ticker is not None:
            ticker.cancel()
            await asyncio.gather(ticker, return_exceptions=True)
        if service is not None:
            await service.close()
        if seq is not None:
            await seq.drain()
        for signum in (signal.SIGTERM, signal.SIGINT):
            loop.remove_signal_handler(signum)
    if role == 'world':
        ok, ack = seq.finished and not seq.failed, seq.ack
    else:
        ok = service.accepted is not None and not (service.recording.failed if role == 'recorder' else service.failed)
        ack = service.accepted if role == 'recorder' else (service.accepted or {}).get('ack')
    return {'kind': 'guest-world-' + role + '-terminal', 'uid': os.geteuid(), 'pid': os.getpid(),
            'ok': ok, 'ack': ack}


def main(role):
    try:
        raw = sys.stdin.buffer.readline((1 << 20) + 1)
        if len(raw) > 1 << 20 or not raw.endswith(b'\n'):
            raise ValueError('guest-world service launch frame is incomplete')
        result = asyncio.run(serve(_decode(raw), role))
        print(encode(result).decode(), end='', flush=True)
        return 0 if result['ok'] else 1
    except BaseException as error:
        print(encode({'kind': 'guest-world-' + role + '-terminal', 'ok': False,
                      'uid': os.geteuid(), 'error': type(error).__name__}).decode(), end='', flush=True)
        return 1
