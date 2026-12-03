"""Actual no-NIC guest-world execution, independent replay, and cohort teardown.

The source below is an explicitly trusted adversarial test fixture; it executes
only inside guests. A passing receipt proves the named cases, not all bundles.
"""
from __future__ import annotations

import argparse
import asyncio
import hashlib
import json
from pathlib import Path
import secrets

from ..capacity import inspect_capacity
from ..guestworld.bundle import SCHEMA, canonical
from ..guestworld.service import GuestWorld
from ..guestworld.recording import WorldRecording
from ..guestworld.sequencer import GuestWorldSequencer
from ..models.deployment import inspect_prisma_engine
from .firecracker import Artifact, FirecrackerProvider, SandboxSpec
from .network import EgressGrant, HostEgress
from .world import WorldTransport

FIXTURE = '''from openswarm.worlds.base import Task
import os, struct, time
class Fixture(Task):
    name = "fixture-world"
    budget = {"actions": 20, "perSecond": 100, "burst": 20}
    def setup(self):
        self.moves = {a: 0 for a in self.eng.agents}
        self.reads = 0
    def on_open(self, t):
        self.eng.at(25, "award", None)
    def act(self, t, agent, action, body):
        mode = self.p.get("mode", "normal")
        if mode == "hang":
            while True: pass
        if mode == "oversized":
            os.write(3, struct.pack("!I", 1048577))
        if mode == "forged":
            raw = b'{"root_uid":0,"cohort_empty":true}'
            os.write(3, struct.pack("!I", len(raw)) + raw)
        if mode == "orphan":
            if os.fork() == 0:
                os.setsid()
                while True: time.sleep(1)
            os._exit(0)
        self.moves[agent] += 1
        self.eng.score_events([agent])
        return True, {"moves": self.moves[agent]}
    def on_timer(self, t, kind, payload):
        for a in self.eng.agents: self.moves[a] += 2
        self.eng.score_events()
    def view(self, agent, t):
        self.reads += 1
        return {"moves": self.moves[agent]}
    def scores(self): return dict(self.moves)
    def actions(self): return {"move": "make one move"}
    def rules(self): return "Each move gives one point; timer gives two."
    def final(self):
        return {"moves": sum(self.moves.values()), "scheduled_reads": self.reads,
                "nonce": os.urandom(16).hex() if self.p.get("mode") == "nondeterministic" else "fixed"}
'''


async def run(manifest_path, *, adversarial=False):
    manifest = json.loads(Path(manifest_path).read_text())
    artifacts = {key: Artifact(Path(value['path']), value['sha256']) for key, value in manifest['artifacts'].items()}
    provider = FirecrackerProvider(artifacts['firecracker'], artifacts['jailer'])
    engine = inspect_prisma_engine()
    grants = [EgressGrant(uid, '127.0.0.1', port) for uid, port in
              ((65011, 4000), (65011, 5432), (65012, 8000), (65012, 5432), (65012, engine['port']))]
    fence = HostEgress(tuple(grants))
    bundle = canonical({'schema': SCHEMA, 'manifest': {'name': 'fixture-world', 'entry': 'task:Fixture', 'api': 1},
                        'files': {'task.py': FIXTURE}})
    receipt = {'schema': 'openswarm.world-smoke.v1', 'scope': 'trusted test fixture executed only in dedicated guests',
               'bundle_sha256': hashlib.sha256(bundle).hexdigest(), 'manifest': manifest, 'model_calls': 0,
               'guests': [], 'checks': {}, 'errors': []}
    receipt['capacity'] = inspect_capacity(2)
    transports, handles = [], []
    sequencer, recording = None, None
    token = secrets.token_hex(5)

    async def create(mode):
        index = len(handles)
        spec = SandboxSpec(f'world-{index}-{token}', artifacts['kernel'], artifacts['rootfs'],
                           uid=245000 + index, gid=245000 + index, guest_cid=600 + index,
                           memory_mib=512, host_memory_mib=768)
        handle = provider.bootstrap(spec, host_egress=fence)
        handles.append(handle)
        runtime = provider.runtime_control(handle)
        record = {'vm_id': spec.vm_id, 'mode': mode}
        receipt['guests'].append(record)
        record['confinement'] = runtime.prepare()
        transport = WorldTransport(runtime)
        transports.append((transport, record))
        record['admission'] = transport.start(bundle, deadline_s=120)
        config = {'task': 'fixture-world', 'agents': ['box/one', 'box/two'], 'durationS': 1,
                  'standingsEveryS': 1, 'params': {'mode': mode}}
        return GuestWorld(bundle, config, transport.exchange, guest_identity=transport.identity)

    async def play(subject):
        await subject.initialize()
        await subject.apply({'seq': 1, 'k': 'open', 't': 0})
        await subject.apply({'seq': 2, 'k': 'act', 't': 10, 'agent': 'box/one', 'body': {'a': 'move'}})
        for _ in range(5):
            subject.view('box/one')
        await subject.apply({'seq': 3, 'k': 'tick', 't': 30})
        await subject.apply({'seq': 4, 'k': 'close', 't': 40, 'why': 'fixture complete'})

    async def retire():
        failures = []
        for transport, record in transports:
            if 'cohort' not in record and 'teardown' not in record:
                try:
                    result = await transport.close()
                    record['cohort'] = {**result, 'stdout': result.get('stdout', b'').hex(),
                                        'stderr': result.get('stderr', b'').hex()}
                    record['wipe'] = transport.runtime.wipe_scratch()
                except BaseException as error:
                    record['cohort_error'] = str(error)
                    failures.append('cohort: ' + str(error))
        for handle, record in zip(handles, receipt['guests'], strict=True):
            if 'teardown' not in record:
                try:
                    record['teardown'] = provider.stop(handle)
                except BaseException as error:
                    failures.append('provider: ' + str(error))
        if failures:
            raise RuntimeError('; '.join(failures))

    try:
        receipt['fence'] = fence.seal()
        live = await create('normal')
        clock = [100.0]
        recording = WorldRecording(Path('/opt/openswarm/world-recordings') / token,
                                   bundle, live.config, live.guest_identity, live.exchange)
        sequencer = GuestWorldSequencer(recording, lambda: create('normal'), clock=lambda: clock[0])
        await sequencer.open()
        clock[0] = 100.010
        await sequencer.act('box/one', {'a': 'move'})
        for _ in range(5):
            await sequencer.view('box/one')
            await sequencer.messages('box/one')
            await sequencer.rules()
        clock[0] = 100.030
        await sequencer.tick()
        clock[0] = 100.040
        final = await sequencer.finish('fixture complete')
        receipt['replay'] = {'ack': sequencer.ack, 'final': final, 'recording': str(recording.journal.root),
                             'seal': recording.sealed}
        if final['scores'] != {'box/one': 3, 'box/two': 2}:
            raise RuntimeError('fixture score differs')
        receipt['checks']['two_guest_replay'] = sequencer.finished
        receipt['checks']['durable_recorder_ack_before_final'] = True
        recording.close()
        await retire()
        if adversarial:
            for mode in ('hang', 'oversized', 'forged', 'orphan'):
                subject = await create(mode)
                try:
                    await play(subject)
                except (ValueError, RuntimeError, TimeoutError):
                    if not subject.failed:
                        raise RuntimeError('malformed transition did not poison world')
                    receipt['checks'][mode] = True
                else:
                    raise RuntimeError('hostile fixture was accepted: ' + mode)
                await retire()
            live = await create('nondeterministic')
            await play(live)
            fresh = await create('nondeterministic')
            try:
                await live.verify_with(fresh)
            except ValueError:
                receipt['checks']['nondeterminism_refused'] = not live.verified
            else:
                raise RuntimeError('nondeterministic fixture replay matched')
            await retire()
    except BaseException as error:
        receipt['errors'].append(f'{type(error).__name__}: {error}')
    finally:
        if sequencer is not None:
            try:
                await sequencer.drain()
            except BaseException as error:
                receipt['errors'].append('replay drain: ' + str(error))
        if recording is not None:
            recording.close()
        try:
            await retire()
        except BaseException as error:
            receipt['errors'].append('teardown: ' + str(error))
        # Retain deny-all protection if any guest death is unproven.
        if all('teardown' in record for record in receipt['guests']) and not provider._active:
            try:
                receipt['fence_release'] = fence.release()
            except BaseException as error:
                receipt['errors'].append('fence release: ' + str(error))
    receipt['ok'] = not receipt['errors'] and receipt['checks'].get('two_guest_replay', False)
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('manifest', type=Path)
    parser.add_argument('--adversarial', action='store_true')
    args = parser.parse_args()
    result = asyncio.run(run(args.manifest, adversarial=args.adversarial))
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0 if result['ok'] else 1


if __name__ == '__main__':
    raise SystemExit(main())
