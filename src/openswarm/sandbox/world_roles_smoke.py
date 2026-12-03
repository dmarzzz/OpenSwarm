"""Actual UID-separated world/recorder/scorer with two dedicated no-NIC guests.

This fixture launches no participant agent or model call. The mixed CLI journey
is a separate gate; here root verifies role identities, durable replay and death.
"""
from __future__ import annotations

import argparse
import asyncio
import hashlib
import json
import os
from pathlib import Path
import secrets

from ..capacity import inspect_capacity
from ..evidence import RunEvidence
from ..guestworld.bundle import SCHEMA, canonical
from ..guestworld.host_worker import PROTOCOL
from ..guestworld.roles import WorldBroker
from ..guestworld.rpc import RpcClient, RpcLost
from ..models.deployment import inspect_prisma_engine
from ..onebox import service_directories
from ..service_process import ServiceProcess, UIDS
from ..services import WorldRemote
from .firecracker import Artifact, FirecrackerProvider, SandboxSpec
from .network import EgressGrant, HostEgress
from .world import WorldTransport
from .world_smoke import FIXTURE


async def run(manifest_path):
    manifest = json.loads(Path(manifest_path).read_text())
    artifacts = {k: Artifact(Path(v['path']), v['sha256']) for k, v in manifest['artifacts'].items()}
    provider = FirecrackerProvider(artifacts['firecracker'], artifacts['jailer'])
    engine = inspect_prisma_engine()
    fence = HostEgress(tuple(EgressGrant(uid, '127.0.0.1', port) for uid, port in
        ((65011, 4000), (65011, 5432), (65012, 8000), (65012, 5432), (65012, engine['port']))))
    token = secrets.token_hex(5)
    root = Path('/opt/openswarm') / ('world-roles-' + token)
    directories = service_directories(root)
    evidence = RunEvidence(root / 'evidence')
    receipt = {'schema': 'openswarm.world-roles-smoke.v1', 'model_calls': 0, 'participant_guests': 0,
               'root': str(root), 'guests': [], 'checks': {}, 'errors': [], 'terminals': {}}
    receipt['capacity'] = inspect_capacity(2)
    handles, transports, children = [], [], []
    bootstrap_death_proven = True
    broker = None
    bundle = canonical({'schema': SCHEMA, 'manifest': {'name': 'fixture-world', 'entry': 'task:Fixture', 'api': 1},
                        'files': {'task.py': FIXTURE}})
    config = {'task': 'fixture-world', 'agents': ['box/one', 'box/two'], 'durationS': 10,
              'standingsEveryS': 1, 'params': {'mode': 'normal'}}
    try:
        receipt['fence'] = fence.seal()
        for index in range(2):
            spec = SandboxSpec('world-role-' + str(index) + '-' + token, artifacts['kernel'], artifacts['rootfs'],
                               uid=246000 + index, gid=246000 + index, guest_cid=620 + index,
                               memory_mib=512, host_memory_mib=768)
            try:
                handle = provider.bootstrap(spec, host_egress=fence)
            except BaseException as error:
                if any('Cleanup not fully proven' in note for note in getattr(error, '__notes__', [])):
                    bootstrap_death_proven = False
                raise
            handles.append(handle)
            runtime = provider.runtime_control(handle)
            item = {'vm_id': spec.vm_id}
            receipt['guests'].append(item)
            item['confinement'] = runtime.prepare()
            transport = WorldTransport(runtime)
            transports.append(transport)
            item['admission'] = transport.start(bundle, deadline_s=120)
        broker_path = root / 'broker.sock'
        broker = WorldBroker(broker_path, transports[0], transports[1], evidence)
        await broker.start()
        spec = {'protocol': PROTOCOL, 'bundle': json.loads(bundle), 'config': config,
            'live_guest': transports[0].identity, 'replay_guest': transports[1].identity,
            'broker_socket': str(broker_path), 'world_socket': str(directories['world'] / 'world.sock'),
            'recorder_socket': str(directories['recorder'] / 'record.sock'),
            'scorer_socket': str(directories['scorer'] / 'score.sock'),
            'record_root': str(directories['recorder'] / 'record'),
            'access': [{'uid': 0, 'agents': config['agents'], 'administrative': True}]}
        for role in ('recorder', 'scorer', 'world'):
            child = await ServiceProcess.start(role, directories[role], spec, evidence,
                                               worker_kind='guest-world', retain=children.append)
            ready = await child.line()
            if ready.get('kind') != 'guest-world-' + role + '-ready' or ready.get('uid') != UIDS[role]:
                raise RuntimeError('guest-world role readiness differs')
        remote = WorldRemote(Path(spec['world_socket']), server_uid=UIDS['world'], agents=config['agents'])
        await remote.open()
        await remote.act('box/one', {'a': 'move'})
        await asyncio.sleep(.04)
        for _ in range(5):
            await remote.view('box/one')
        final = await remote.finish('role fixture complete')
        if final['scores'] != {'box/one': 3, 'box/two': 2}:
            raise RuntimeError('role fixture score differs')
        receipt['final'] = final
        # Root is not one of the recorder's RPC capabilities. This checks
        # denial before any caller-provided acknowledgment can be considered.
        try:
            await RpcClient(spec['recorder_socket'], UIDS['recorder']).call('accept', {'ack': {}})
        except RpcLost:
            receipt['checks']['ungranted_uid_ack_refused'] = True
        else:
            raise RuntimeError('ungranted UID could send a recorder acknowledgment')
        for child in reversed(children):
            child.signal()
            terminal = await child.line()
            if terminal.get('kind') != 'guest-world-' + child.role + '-terminal' \
                    or terminal.get('uid') != UIDS[child.role] or terminal.get('ok') is not True:
                raise RuntimeError('guest-world role terminal is unverified')
            receipt['terminals'][child.role] = terminal
            await child.finish()
        acks = [r['ack'] for r in receipt['terminals'].values()]
        if not acks or any(a != acks[0] for a in acks):
            raise RuntimeError('host role acknowledgments differ')
        record = Path(spec['record_root'])
        receipt['recording'] = {'path': str(record), 'files': {}}
        for name in ('world-recording.json', 'world-replay-ack.json', 'arena-final.json'):
            path = record / name
            info = path.stat()
            if info.st_uid != UIDS['recorder'] or info.st_gid != UIDS['scorer'] or info.st_mode & 0o777 != 0o640:
                raise RuntimeError('recorded result ownership/read-only group differs')
            receipt['recording']['files'][name] = {'uid': info.st_uid, 'gid': info.st_gid, 'mode': oct(info.st_mode & 0o777),
                                                  'sha256': hashlib.sha256(path.read_bytes()).hexdigest()}
        receipt['checks']['three_roles_exact_ack'] = True
        receipt['checks']['recorder_owns_scorer_reads_final'] = True
    except BaseException as error:
        receipt['errors'].append(type(error).__name__ + ': ' + str(error))
    finally:
        # Stop world admission, then scorer, then recorder. Every handle was
        # retained before launch could fail. Drain root exchanges before guests.
        for child in reversed(children):
            try:
                await child.close()
            except BaseException as error:
                receipt['errors'].append('service cleanup: ' + type(error).__name__)
        if broker is not None:
            try:
                await broker.close()
                receipt['broker'] = broker.summary()
            except BaseException as error:
                receipt['errors'].append('broker cleanup: ' + type(error).__name__)
        for index, transport in enumerate(transports):
            try:
                result = await transport.close()
                receipt['guests'][index]['cohort'] = {k: v for k, v in result.items() if k not in {'stdout', 'stderr'}}
                receipt['guests'][index]['wipe'] = transport.runtime.wipe_scratch()
            except BaseException as error:
                receipt['errors'].append('cohort cleanup: ' + type(error).__name__)
        for index, handle in enumerate(handles):
            try:
                receipt['guests'][index]['teardown'] = provider.stop(handle)
            except BaseException as error:
                receipt['errors'].append('VMM cleanup: ' + type(error).__name__)
        if bootstrap_death_proven and all(child.closed for child in children) and not provider._active:
            try:
                receipt['fence_release'] = fence.release()
            except BaseException as error:
                receipt['errors'].append('fence cleanup: ' + type(error).__name__)
        evidence.close()
    receipt['ok'] = not receipt['errors'] and receipt['checks'].get('three_roles_exact_ack', False)
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('manifest', type=Path)
    args = parser.parse_args()
    if os.geteuid() != 0:
        raise PermissionError('role proof requires the isolated root supervisor')
    result = asyncio.run(run(args.manifest))
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0 if result['ok'] else 1


if __name__ == '__main__':
    raise SystemExit(main())
