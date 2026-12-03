"""Two real Nanocodex cohorts per guest, separated by a measured parked interval.

Requires the separately selected wake-notes-v1 local mock fixture. It never
changes the mock deployment, provider configuration, or the production runner.
Root injects two explicitly recorded public messages as the sole wake stimulus.
"""
from __future__ import annotations

import argparse
import asyncio
from dataclasses import asdict
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import time
import traceback
import uuid

import aiohttp

from ..agents import world_prompt
from ..capacity import GUEST_MEMORY_BYTES, MIB, inspect_capacity
from ..evidence import RunEvidence
from ..guest_executor import _drain, _rpc
from ..models.deployment import inspect_prisma_engine
from ..models.policy import ModelPolicy
from ..models.proxy import ProxyControl
from ..onebox import acquire, operator_credentials, preflight, retained_teardown, scorer_read_access, service_directories
from ..replay import _decode, _lines, check
from ..runner import Policy
from ..runner_worker import PROTOCOL as RUNNER_PROTOCOL
from ..runtime_broker import RuntimeBroker
from ..service_process import ServiceProcess, UIDS
from ..services import PROTOCOL, WorldRemote
from .firecracker import Artifact, FirecrackerProvider, SandboxSpec, _trusted_path
from .network import EgressGrant, HostEgress, HostNetwork

SCENARIO = 'wake-notes-v1'
AGENTS = ('box/a0', 'box/a1')
STIMULUS = {'a': 'say', 'to': 'public', 'text': SCENARIO}


def source_inventory(package=None):
    """Bind the proof to the entire fixed package used by all service children."""
    package = Path(package) if package is not None else Path(__file__).resolve().parents[1]
    return {path.relative_to(package).as_posix(): hashlib.sha256(path.read_bytes()).hexdigest()
            for path in sorted(package.rglob('*.py'))}


def service_message(child, value, kind, *, require_ok=False):
    if type(value) is not dict or value.get('kind') != kind \
            or type(value.get('uid')) is not int or value['uid'] != UIDS[child.role] \
            or type(value.get('pid')) is not int or value['pid'] != child.process.pid \
            or require_ok and value.get('ok') is not True:
        raise RuntimeError('service acknowledgment identity or result differs')
    return value


def world_config(seed):
    # All initial units arrive at open. No automatic cursor-changing timer can
    # occur before the fixed 180-second close, including during either episode.
    return {'task': 'market', 'agents': list(AGENTS), 'seed': seed, 'durationS': 180,
            'standingsEveryS': 180, 'params': {'unitsPerAgent': 1, 'shiftAt': 1},
            'channels': {'topology': 'none', 'public': True, 'messageBudget': 1}}


def require_cohorts(summary, episode):
    if set(summary) != set(AGENTS):
        raise RuntimeError('broker agent identities differ')
    for value in summary.values():
        last = value.get('last')
        if value.get('started') != episode or value.get('completed') != episode \
                or value.get('active') is not None or value.get('busy') or value.get('failed') \
                or value.get('stopped') or not last or last.get('cohort_empty') is not True \
                or last.get('output_truncated') or last['outcome']['state'] != 'exited' \
                or last['outcome']['exit_code'] != 0:
            raise RuntimeError('root-owned cohort completion differs')


def require_ledger(value, attempts):
    rows, run = value['attempts'], value['run']
    if len(rows) != attempts or value['pending'] != 0 or run['blocked'] \
            or any(row['state'] != 'terminal' or row['kind'] != 'usage_verified' for row in rows) \
            or any(sum(row['agent'] == agent for row in rows) != attempts // 2 for agent in AGENTS):
        raise RuntimeError('native mock accounting is incomplete or differs')
    return value


def ledger_snapshot(run_id):
    """Read-only peer-authenticated SQL; never acquire the edge ledger's lock.

    A fixed local postgres UID query uses the Unix socket, no secret or model
    endpoint. The bounded subquery and statement timeout cap output and work.
    """
    if not re.fullmatch(r'wake-[0-9a-f]{12}', run_id):
        raise ValueError('invalid proof run identity')
    sql = """SELECT json_build_object('run',
      (SELECT json_build_object('blocked',blocked)
       FROM openswarm_usage_v2.openswarm_model_runs WHERE run_id='%s'),
      'pending',(SELECT count(*) FROM openswarm_usage_v2.openswarm_model_attempts WHERE run_id='%s' AND state!='terminal'),
      'attempts',COALESCE((SELECT json_agg(row_to_json(t) ORDER BY attempt_id) FROM
       (SELECT attempt_id,agent,state,kind FROM openswarm_usage_v2.openswarm_model_attempts
        WHERE run_id='%s' ORDER BY attempt_id LIMIT 33) t),'[]'::json));""" % (run_id, run_id, run_id)
    result = subprocess.run(['/usr/sbin/runuser', '--user', 'postgres', '--', '/usr/bin/psql',
        '--host=/var/run/postgresql', '--dbname=openswarm_models', '--no-psqlrc', '--tuples-only',
        '--no-align', '--set=ON_ERROR_STOP=1', '--command', sql], capture_output=True, timeout=8,
        env={'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8',
             'PGOPTIONS': '-c default_transaction_read_only=on -c statement_timeout=3000'})
    if result.returncode or len(result.stdout) > 16384:
        raise RuntimeError('bounded read-only ledger observation failed')
    return _decode(result.stdout)


def note_proof(raw, episode, previous=None):
    if type(raw) is not bytes or len(raw) > 1024:
        raise ValueError('note exceeds its proof bound')
    value = _decode(raw)
    fields = {'schema', 'nonce', 'episode'} | ({'previous_sha256'} if episode == 2 else set())
    if type(value) is not dict or set(value) != fields or value['schema'] != 'openswarm.wake-note.v1' \
            or type(value['episode']) is not int or value['episode'] != episode \
            or type(value['nonce']) is not str or not re.fullmatch('[0-9a-f]{32}', value['nonce']):
        raise ValueError('collected guest note is invalid')
    if episode == 2:
        first = note_proof(previous, 1)
        if value['nonce'] != first['nonce'] or value['previous_sha256'] != first['sha256']:
            raise ValueError('guest note did not preserve the first episode bytes')
    return {**value, 'sha256': hashlib.sha256(raw).hexdigest(), 'bytes': len(raw)}


class ProofRuntime:
    """Observe exact root-dispatched recipes without changing the runner policy."""
    def __init__(self, runtime):
        self.runtime = runtime
        self.launches = []
        self.first_nonce = None
        self.wake_allowed = False

    def __getattr__(self, name):
        return getattr(self.runtime, name)

    def start_episode(self, argv, environment, **bounds):
        number = len(self.launches) + 1
        if number > 2 or list(argv[:2]) != ['/usr/local/bin/nanocodex', 'run']:
            raise RuntimeError('unexpected native proof recipe')
        prompt = argv[2]
        context = _decode(prompt.split('Current context follows as JSON:\n', 1)[1])
        if set(context) != {'rules', 'view'} or prompt != world_prompt(context['rules'], context['view']):
            raise RuntimeError('fresh episode prompt is not exactly rules and current view')
        if number == 2:
            if not self.wake_allowed or self.first_nonce is None \
                    or self.first_nonce in json.dumps([argv, environment]) \
                    or not any(m.get('untrustedText') == SCENARIO for m in context['view'].get('messages', [])):
                raise RuntimeError('second recipe lacks wake evidence or contains previous nonce')
        self.launches.append({'episode': number, 'host_monotonic_ns': time.monotonic_ns(),
                              'prompt_sha256': hashlib.sha256(prompt.encode()).hexdigest(),
                              'cursor': context['view']['cursor'], 'fresh_world_context_only': True,
                              'previous_nonce_absent': number == 2})
        return self.runtime.start_episode(argv, environment, **bounds)


def runner_parked(path, cursor):
    rows = _lines(path)
    waits = {row['event']['agent']: row['event'] for row in rows
             if row['event'].get('kind') == 'runner.wait' and row['event'].get('phase') == 'change'}
    return set(waits) == set(AGENTS) and all(value['cursor'] == cursor for value in waits.values())


async def mock_health(expected_hashes):
    async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=3)) as client:
        async with client.get('http://127.0.0.1:8000/health') as response:
            raw = await response.content.read(8193)
            if response.status != 200 or len(raw) > 8192:
                raise RuntimeError('mock health readback failed')
    value = _decode(raw)
    if value.get('mock') is not True or value.get('scenario') != SCENARIO \
            or value.get('source_sha256') != expected_hashes:
        raise RuntimeError('explicit wake fixture and source hashes are not deployed')
    return value


def verify_recording(recorded):
    replay = check(recorded)
    inputs = _lines(recorded / 'arena-inputs.jsonl')
    if not replay['ok'] or [row['k'] for row in inputs] != ['open', 'act', 'act', 'close'] \
            or [(row['agent'], row['body']) for row in inputs[1:3]] != [(a, STIMULUS) for a in AGENTS]:
        raise RuntimeError('replay or the sole controlled wake inputs differ')
    return {'replay': replay, 'controlled_stimulus_inputs': inputs[1:3]}


async def run(manifest_path, operator_path, parent, hashes, *, parked_seconds=4):
    if os.geteuid() != 0 or type(parked_seconds) not in {int, float} or not 3 <= parked_seconds <= 30:
        raise ValueError('wake proof requires Linux root and a 3–30 second parked interval')
    capacity = inspect_capacity(2)
    _trusted_path(parent)
    health = await mock_health(hashes)  # No fixture mutation and no model call.
    credentials = operator_credentials(operator_path)
    engine = inspect_prisma_engine()
    manifest = _decode(Path(manifest_path).read_bytes())
    artifacts = {k: Artifact(Path(v['path']), v['sha256']) for k, v in manifest['artifacts'].items()}
    run_id = 'wake-' + uuid.uuid4().hex[:12]
    root = parent / run_id
    directories = service_directories(root)
    evidence = RunEvidence(root / 'host')
    receipt = {'schema': 'openswarm.wake-smoke.v1', 'run_id': run_id, 'root': str(root),
               'scope': 'two actual guests; local deterministic mock; host-injected wake stimulus',
               'external_model_calls': 0, 'capacity': capacity, 'mock_before': health,
               'manifest': manifest, 'agents': list(AGENTS), 'config': world_config(run_id),
               'sources_sha256': source_inventory(), 'services': {},
               'errors': [], 'checks': {}, 'notes': {}, 'teardown': []}
    policy = ModelPolicy('gpt-6-luna', ('gpt-6-luna',))
    attempt_limits = {agent: 10000 for agent in AGENTS}
    control = ProxyControl(credentials['OPENSWARM_PROXY_URL'], credentials['LITELLM_MASTER_KEY'])
    provider = FirecrackerProvider(artifacts['firecracker'], artifacts['jailer'])
    network = HostNetwork()
    fence = HostEgress(tuple(EgressGrant(uid, '127.0.0.1', port) for uid, port in
        ((65011, 4000), (65011, 5432), (65012, 8000), (65012, 5432), (65012, engine['port']))))
    handles, leases, children, runtimes = [], [], [], {}
    world = edge = recorder = runner = remote = broker = None
    guests_dead = True
    socket = directories['world'] / 'world.sock'
    journal, recorded = directories['world'] / 'journal', directories['recorder'] / 'journal'

    async def start(role, spec, **kwargs):
        child = await acquire(ServiceProcess.start(role, directories[role], spec, evidence,
            retain=children.append, **kwargs), lambda _: None)
        # ServiceProcess already checked this PID's kernel UID, privileges,
        # limits and cgroup and durably retained its service-start evidence.
        receipt['services'][role] = {'pid': child.process.pid, 'uid': UIDS[role], 'messages': {}}
        return child

    async def acknowledged(child, kind, *, timeout=30, require_ok=False):
        value = service_message(child, await child.line(timeout=timeout), kind, require_ok=require_ok)
        receipt['services'][child.role]['messages'][kind] = value
        evidence.event({'kind': 'wake.service-acknowledgment', 'role': child.role, 'message': value})
        return value

    async def collect(episode, first=None):
        require_cohorts(broker.summary(), episode)
        values = {}
        for agent in AGENTS:
            # A fresh privileged STOP receipt precedes every file read, even
            # though the retained broker completion already proved FINISH.
            proof = await _rpc(runtimes[agent].stop)
            if proof.get('cohort_empty') is not True:
                raise RuntimeError('guest cohort not empty before note collection')
            evidence.event({'kind': 'wake.cohort-empty', 'agent': agent, 'episode': episode, 'proof': proof})
            raw = await _rpc(runtimes[agent].collect_file, 'notes.md', max_bytes=1024)
            result = note_proof(raw, episode, first[agent] if first else None)
            evidence.blob(agent.replace('/', '-') + '-notes-' + str(episode) + '.json', raw)
            receipt['notes'].setdefault(agent, []).append(result)
            values[agent] = raw
            if episode == 1:
                runtimes[agent].first_nonce = result['nonce']
        require_cohorts(broker.summary(), episode)
        return values

    async def snapshot():
        summary = broker.summary()
        require_cohorts(summary, 1)
        views = {agent: await remote.view(agent) for agent in AGENTS}
        if any(v['state'] != 'open' for v in views.values()) or len({v['cursor'] for v in views.values()}) != 1:
            raise RuntimeError('parked world state or cursor differs')
        ledger = require_ledger(await _rpc(ledger_snapshot, run_id), 6)
        value = {'host_monotonic_ns': time.monotonic_ns(), 'cursor': views[AGENTS[0]]['cursor'],
                 'broker': summary, 'ledger': ledger}
        evidence.event({'kind': 'wake.parked-snapshot', **value})
        return value

    async def cleanup():
        nonlocal guests_dead
        stopped = set()
        for child in children:
            if child.role == 'runner':
                try:
                    await child.close()
                except Exception as error:
                    receipt['errors'].append('runner-stop:' + type(error).__name__)
        if broker is not None:
            try:
                await broker.close()
            except Exception as error:
                receipt['errors'].append('broker-stop:' + type(error).__name__)
        for agent, handle in handles:
            try:
                proof = retained_teardown(provider, handle)
                if proof is None:
                    await _rpc(provider.runtime_control(handle).stop)
                else:
                    stopped.add(handle.spec.vm_id)
                    receipt['teardown'].append({'agent': agent, **proof})
                    if proof.get('guest_cohort_proof') is not True:
                        raise RuntimeError('emergency host-only death')
            except Exception as error:
                receipt['errors'].append('cohort-stop:' + type(error).__name__)
                if handle.spec.vm_id not in stopped:
                    try:
                        proof = await _rpc(provider.emergency_stop, handle)
                        stopped.add(handle.spec.vm_id)
                        receipt['teardown'].append({'agent': agent, **proof})
                    except Exception:
                        guests_dead = False
        finished = False
        if remote is not None:
            try:
                receipt['final'] = await remote.finish('wake proof participants stopped')
                finished = True
            except Exception as error:
                receipt['errors'].append('world-finish:' + type(error).__name__)
        if edge is not None:
            try:
                edge.signal()
                receipt['models'] = await acknowledged(edge, 'edge-service-terminal', timeout=45, require_ok=True)
                await edge.finish()
                accounting = _decode((directories['edge'] / 'evidence/model-accounting.json').read_bytes())
                require_ledger(accounting, 12)
                if accounting.get('reconciled') is not True or receipt['models'].get('ok') is not True:
                    raise RuntimeError('model reconciliation failed')
                receipt['checks']['twelve_actual_proxy_attempts_reconciled'] = True
                receipt['model_accounting_sha256'] = hashlib.sha256(
                    (directories['edge'] / 'evidence/model-accounting.json').read_bytes()).hexdigest()
            except Exception as error:
                receipt['errors'].append('models:' + type(error).__name__)
        if recorder is not None and finished:
            try:
                receipt['recorder'] = await acknowledged(recorder, 'recorder-terminal', timeout=15, require_ok=True)
                await recorder.finish()
                scorer_read_access(recorded)
                scorer = await start('scorer', {'source': str(recorded)})
                receipt['scorer'] = await acknowledged(scorer, 'scorer-terminal', require_ok=True)
                await scorer.finish()
                receipt['recording'] = verify_recording(recorded)
                receipt['checks']['exact_replay_and_only_controlled_stimulus'] = True
            except Exception as error:
                receipt['errors'].append('record-score:' + type(error).__name__)
        for child in reversed(children):
            if child is world:
                try:
                    child.signal()
                    receipt['world_terminal'] = await acknowledged(child, 'world-service-terminal', require_ok=True)
                    await child.finish()
                except Exception as error:
                    receipt['errors'].append('world-terminal:' + type(error).__name__)
            try:
                await child.close()
            except Exception as error:
                receipt['errors'].append('service-stop:' + type(error).__name__)
        for agent, handle in reversed(handles):
            if handle.spec.vm_id in stopped:
                continue
            try:
                evidence.event({'kind': 'wake.scratch-wiped', 'agent': agent,
                                'proof': await _rpc(provider.runtime_control(handle).wipe_scratch)})
            except Exception as error:
                receipt['errors'].append('scratch-wipe:' + type(error).__name__)
            try:
                receipt['teardown'].append({'agent': agent, **await _rpc(provider.stop, handle)})
            except Exception as error:
                guests_dead = False
                receipt['errors'].append('guest-stop:' + type(error).__name__)
        if guests_dead:
            for lease in network.owned_leases:
                try:
                    await _rpc(network.release, lease)
                except Exception as error:
                    receipt['errors'].append('network-stop:' + type(error).__name__)
        if fence._active and guests_dead and all(c.closed for c in children) and not network.owned_leases:
            try:
                receipt['fence_release'] = await _rpc(fence.release)
            except Exception as error:
                receipt['errors'].append('fence-stop:' + type(error).__name__)
        if fence._active or not guests_dead or any(not c.closed for c in children) or network.owned_leases:
            receipt['errors'].append('privileged cleanup remains unproven')
        if not fence._active:
            try:
                await control.revoke()
                if control.pending:
                    raise RuntimeError('virtual key ownership unresolved')
                receipt['virtual_keys_revoked'] = True
            except Exception as error:
                receipt['errors'].append('key-revocation:' + type(error).__name__)

    try:
        keys = await control.provision(run_id, list(AGENTS), policy.alias)
        for i, agent in enumerate(AGENTS):
            await acquire(asyncio.to_thread(network.provision, run_id + '-' + str(i), 245000 + i,
                                            230 + i, 18786), leases.append)
        world = await start('world', {'protocol': PROTOCOL, 'socket': str(socket), 'run_dir': str(journal),
            'world': world_config(run_id), 'record_gid': UIDS['recorder'], 'access': [
                {'uid': uid, 'agents': list(AGENTS), 'administrative': uid == 0}
                for uid in (0, UIDS['edge'], UIDS['runner'])],
            'metadata': {'runtime': 'firecracker', 'models': SCENARIO, 'run_id': run_id}}, recorder_group=True)
        await acknowledged(world, 'world-service-ready')
        remote = WorldRemote(socket, server_uid=UIDS['world'], agents=AGENTS)
        recorder = await start('recorder', {'source': str(journal), 'destination': str(recorded), 'timeout': 360})
        edge = await start('edge', {'protocol': 'openswarm.edge-worker.v1', 'world_socket': str(socket),
            'world_uid': UIDS['world'], 'peers': {lease.guest_ip: agent for lease, agent in zip(leases, AGENTS)},
            'listen_host': '0.0.0.0', 'port': 18786, 'evidence_dir': str(directories['edge'] / 'evidence'),
            'models': {'dsn': credentials['EDGE_DATABASE_URL'], 'run_id': run_id, 'max_attempts': 100000,
                'agents': attempt_limits, 'policy': asdict(policy), 'proxy_url': credentials['OPENSWARM_PROXY_URL'],
                'virtual_keys': keys}})
        await acknowledged(edge, 'edge-service-ready')
        for i, (agent, lease) in enumerate(zip(AGENTS, leases)):
            spec = SandboxSpec(lease.vm_id, artifacts['kernel'], artifacts['rootfs'], uid=245000+i,
                               gid=245000+i, guest_cid=700+i, memory_mib=512,
                               host_memory_mib=GUEST_MEMORY_BYTES // MIB)
            try:
                handle = await acquire(asyncio.to_thread(provider.bootstrap, spec, network_owner=network,
                    network_lease=lease, host_egress=fence), lambda h, a=agent: handles.append((a, h)))
            except BaseException as error:
                if any('Cleanup not fully proven' in note for note in getattr(error, '__notes__', [])):
                    guests_dead = False
                raise
            runtime = provider.runtime_control(handle)
            await _rpc(runtime.wait_ready)
            await preflight(runtime, evidence, agent)
            runtimes[agent] = ProofRuntime(runtime)
        receipt['fence'] = await _rpc(fence.seal)
        await _rpc(inspect_prisma_engine, expected=engine)
        runner_policy = Policy(max_episodes=2, episode_seconds=60)
        broker = RuntimeBroker(root / 'runtime.sock', runtimes, evidence, policy=runner_policy)
        await acquire(broker.start(), lambda _: None)
        await remote.open()
        runner = await start('runner', {'protocol': RUNNER_PROTOCOL, 'world_socket': str(socket),
            'world_uid': UIDS['world'], 'broker_socket': str(broker.path),
            'participants': [{'agent': agent, 'edge_address': lease.host_ip, 'edge_port': lease.edge_port}
                             for agent, lease in zip(AGENTS, leases)], 'policy': asdict(runner_policy),
            'model': policy.alias, 'evidence_dir': str(directories['runner'] / 'evidence'), 'open_world': False})
        await acknowledged(runner, 'runner-service-ready')
        async with asyncio.timeout(80):
            while True:
                values = broker.summary()
                if any(v['failed'] or v['started'] > 1 for v in values.values()):
                    raise RuntimeError('first cohorts failed or woke without stimulus')
                if all(v['completed'] == 1 and not v['busy'] for v in values.values()):
                    cursor = (await remote.view(AGENTS[0]))['cursor']
                    if runner_parked(directories['runner'] / 'evidence/host-events.jsonl', cursor):
                        break
                await asyncio.sleep(.1)
        first = await collect(1)
        if len({note_proof(raw, 1)['nonce'] for raw in first.values()}) != 2:
            raise RuntimeError('guest-generated note nonces are not independent')
        # FINISH has settled the HTTP calls, but proxy spend-log reconciliation
        # can lag a few seconds. No new guest runs are permitted while it drains.
        async with asyncio.timeout(15):
            while True:
                try:
                    initial = await snapshot()
                    break
                except RuntimeError:
                    await asyncio.sleep(.2)
        samples = [initial]
        deadline = time.monotonic() + parked_seconds
        while time.monotonic() < deadline:
            await asyncio.sleep(min(.5, max(0, deadline - time.monotonic())))
            value = await snapshot()
            if value['cursor'] != initial['cursor'] or value['ledger'] != initial['ledger']:
                raise RuntimeError('world or model attempts changed while parked')
            samples.append(value)
        elapsed = (samples[-1]['host_monotonic_ns'] - initial['host_monotonic_ns']) / 1e9
        if elapsed < parked_seconds:
            raise RuntimeError('parked interval was not measured in full')
        receipt['parked'] = {'seconds': elapsed, 'samples': samples}
        receipt['checks']['empty_cohorts_no_attempts_or_cursor_change_while_parked'] = True
        # Neither root nor the mock inserts prior transcript/nonce into a new
        # prompt. The wrapper verifies the exact rules+current-view recipe.
        for runtime in runtimes.values():
            runtime.wake_allowed = True
        receipt['stimulus'] = []
        for agent in AGENTS:
            evidence.event({'kind': 'wake.controlled-host-stimulus', 'agent': agent, 'action': STIMULUS,
                            'authority': 'root proof fixture; not a native agent decision'})
            result = await remote.act(agent, STIMULUS)
            if result.get('ok') is not True:
                raise RuntimeError('controlled wake stimulus refused')
            receipt['stimulus'].append({'agent': agent, 'action': STIMULUS, 'result': result})
        terminal = await acknowledged(runner, 'runner-service-terminal', timeout=80, require_ok=True)
        await runner.finish()
        if terminal.get('ok') is not True or terminal.get('uid') != UIDS['runner'] \
                or terminal.get('pid') != runner.process.pid \
                or sorted(terminal.get('participants', []), key=lambda p: p['agent']) != [
                    {'agent': agent, 'ok': True, 'episodes': 2, 'reason': 'episodes-exhausted'} for agent in AGENTS]:
            raise RuntimeError('runner two-episode terminal differs')
        require_cohorts(broker.summary(), 2)
        await collect(2, first)
        receipt['runner'], receipt['broker'] = terminal, broker.summary()
        receipt['launches'] = {agent: runtime.launches for agent, runtime in runtimes.items()}
        receipt['checks']['two_fresh_native_episodes_notes_preserved'] = True
    except BaseException as error:
        # Launch records and upstream exceptions may contain scoped secrets.
        receipt['errors'].append(type(error).__name__)
        receipt['failure_location'] = [{'file': Path(frame.filename).name, 'line': frame.lineno,
                                       'function': frame.name} for frame in traceback.extract_tb(error.__traceback__)]
    finally:
        try:
            await _drain(asyncio.create_task(cleanup()))
        except BaseException as error:
            receipt['errors'].append('cleanup:' + type(error).__name__)
        receipt['ok'] = not receipt['errors'] and len(receipt['checks']) == 4
        evidence.document('receipt.json', receipt)
        evidence.close()
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('manifest', type=Path)
    parser.add_argument('operator', type=Path)
    parser.add_argument('output_parent', type=Path)
    parser.add_argument('mock_hashes', type=Path, help='Expected deployed mock source SHA256 map')
    parser.add_argument('--parked-seconds', type=float, default=4)
    args = parser.parse_args()
    fd = os.open('/run/openswarm-onebox.lock', os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'w'):
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        loop = asyncio.new_event_loop()
        task = loop.create_task(run(args.manifest, args.operator, args.output_parent,
                                   _decode(args.mock_hashes.read_bytes()), parked_seconds=args.parked_seconds))
        for signum in (signal.SIGINT, signal.SIGTERM):
            loop.add_signal_handler(signum, task.cancel)
        try:
            result = loop.run_until_complete(task)
        finally:
            loop.close()
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0 if result['ok'] else 1


if __name__ == '__main__':
    raise SystemExit(main())
