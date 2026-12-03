"""Proof-contract tests. These are not native isolation or paid-model results."""
import asyncio
import copy
import importlib.util
import hashlib
import json
from pathlib import Path
import subprocess
import sys
from types import SimpleNamespace

import pytest

from openswarm.agents import nanocodex_episode, world_prompt
from openswarm.journal import Journal
from openswarm.runner import EpisodeResult, Policy, run_participant
from openswarm.sandbox.wake_smoke import (AGENTS, SCENARIO, STIMULUS, ProofRuntime, ledger_snapshot,
    note_proof, require_cohorts, require_ledger, service_message, source_inventory, verify_recording, world_config)
from openswarm.service_process import UIDS
from openswarm.sequencer import Sequencer


def mock_wake():
    path = Path(__file__).parents[1] / 'src/runtime/litellm/mock_wake.py'
    spec = importlib.util.spec_from_file_location('wake_fixture_test', path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@pytest.mark.parametrize('role', ['world', 'edge', 'runner', 'recorder', 'scorer'])
def test_acknowledgments_require_exact_launch_identity(role):
    child = SimpleNamespace(role=role, process=SimpleNamespace(pid=12345))
    kind = role + ('-terminal' if role in {'recorder', 'scorer'} else '-service-ready')
    correct = {'kind': kind, 'uid': UIDS[role], 'pid': 12345, 'ok': True}
    assert service_message(child, correct, kind, require_ok=True) == correct
    for field, replacement in [('kind', 'wrong-role-terminal'), ('uid', 0), ('pid', 12346),
                               ('pid', True), ('ok', False)]:
        with pytest.raises(RuntimeError, match='identity or result'):
            service_message(child, {**correct, field: replacement}, kind, require_ok=True)
    for field in ('kind', 'uid', 'pid'):
        missing = {key: value for key, value in correct.items() if key != field}
        with pytest.raises(RuntimeError, match='identity or result'):
            service_message(child, missing, kind)


def test_source_inventory_binds_broker_runner_and_cleanup_to_actual_source_bytes():
    inventory = source_inventory()
    package = Path(__file__).parents[1] / 'src/openswarm'
    assert set(inventory) == {path.relative_to(package).as_posix() for path in package.rglob('*.py')}
    for name in ('runner.py', 'runner_worker.py', 'runtime_broker.py', 'service_process.py',
                 'onebox.py', 'sandbox/wake_smoke.py', 'sandbox/runtime.py', 'sandbox/firecracker.py'):
        assert inventory[name] == hashlib.sha256((package / name).read_bytes()).hexdigest()


def test_trusted_note_program_preserves_original_nonce_and_exact_digest(tmp_path):
    # Only this pinned trusted fixture is run locally for file-format testing;
    # the actual proof requires the same program executed by confined native CLI.
    source = mock_wake().NOTE_PROGRAM.replace("'/work/notes.md'", repr(str(tmp_path / 'notes.md')))
    subprocess.run([sys.executable, '-c', source, '1'], check=True, capture_output=True)
    first = (tmp_path / 'notes.md').read_bytes()
    initial = note_proof(first, 1)
    subprocess.run([sys.executable, '-c', source, '2'], check=True, capture_output=True)
    second = note_proof((tmp_path / 'notes.md').read_bytes(), 2, first)
    assert second['nonce'] == initial['nonce']
    assert second['previous_sha256'] == initial['sha256']
    # A third/repeated episode cannot manufacture another successful phase2.
    assert subprocess.run([sys.executable, '-c', source, '2'], capture_output=True).returncode != 0


def test_note_fixture_refuses_symlink_and_wrong_prior_bytes(tmp_path):
    target = tmp_path / 'target'
    target.write_text('untouched')
    (tmp_path / 'notes.md').symlink_to(target)
    source = mock_wake().NOTE_PROGRAM.replace("'/work/notes.md'", repr(str(tmp_path / 'notes.md')))
    for phase in ('1', '2'):
        assert subprocess.run([sys.executable, '-c', source, phase], capture_output=True).returncode != 0
    assert target.read_text() == 'untouched'
    first = json.dumps({'schema': 'openswarm.wake-note.v1', 'nonce': 'a'*32, 'episode': 1}).encode()
    second = json.dumps({'schema': 'openswarm.wake-note.v1', 'nonce': 'b'*32, 'episode': 2,
                         'previous_sha256': note_proof(first, 1)['sha256']}).encode()
    with pytest.raises(ValueError, match='preserve'):
        note_proof(second, 2, first)


class Runtime:
    def __init__(self):
        self.calls = []
    def start_episode(self, *args, **kwargs):
        self.calls.append((args, kwargs))
        return len(self.calls)


def recipe(view, rules='fixed rules'):
    value = nanocodex_episode('172.30.0.1', 8000, world_prompt(rules, view))
    return value.argv, dict(value.environment)


def test_root_recipe_observer_refuses_unprompted_wake_and_prior_nonce_history():
    native = Runtime()
    observed = ProofRuntime(native)
    observed.start_episode(*recipe({'state': 'open', 'cursor': 3}))
    observed.first_nonce = 'a' * 32
    view = {'state': 'open', 'cursor': 4, 'messages': [{'untrustedText': SCENARIO}]}
    with pytest.raises(RuntimeError, match='wake evidence'):
        observed.start_episode(*recipe(view))
    observed.wake_allowed = True
    with pytest.raises(RuntimeError, match='nonce'):
        observed.start_episode(*recipe(view, 'old note: ' + observed.first_nonce))
    assert observed.start_episode(*recipe(view)) == 2
    assert observed.launches[1]['previous_nonce_absent'] is True
    assert len(native.calls) == 2
    with pytest.raises(RuntimeError, match='unexpected'):
        observed.start_episode(*recipe(view))


def summary():
    return {a: {'started': 1, 'completed': 1, 'active': None, 'busy': False, 'failed': False,
                'stopped': False, 'last': {'cohort_empty': True, 'output_truncated': False,
                                         'outcome': {'state': 'exited', 'exit_code': 0}}} for a in AGENTS}


@pytest.mark.parametrize('mutate', [
    lambda value: value.update(active='episode-unknown'),
    lambda value: value.update(started=2),
    lambda value: value.update(busy=True),
    lambda value: value['last'].update(cohort_empty=False),
    lambda value: value['last']['outcome'].update(exit_code=1),
])
def test_park_gate_never_accepts_missing_privileged_completion(mutate):
    values = summary()
    require_cohorts(values, 1)
    mutate(values[AGENTS[0]])
    with pytest.raises(RuntimeError, match='cohort'):
        require_cohorts(values, 1)


def test_unknown_usage_or_new_attempt_cannot_be_called_idle():
    value = {'pending': 0, 'run': {'blocked': False}, 'attempts': [
        {'attempt_id': str(i), 'agent': a, 'state': 'terminal', 'kind': 'usage_verified'}
        for a in AGENTS for i in range(3)]}
    require_ledger(value, 6)
    changed = copy.deepcopy(value)
    changed['attempts'][0]['kind'] = 'usage_unknown'
    with pytest.raises(RuntimeError, match='accounting'):
        require_ledger(changed, 6)
    value['attempts'].append(value['attempts'][0])
    with pytest.raises(RuntimeError, match='accounting'):
        require_ledger(value, 6)


def test_ledger_observer_is_read_only_local_peer_query_without_live_owner_lock(monkeypatch):
    def invoke(argv, **kwargs):
        assert argv[:3] == ['/usr/sbin/runuser', '--user', 'postgres']
        assert '--host=/var/run/postgresql' in argv
        assert 'default_transaction_read_only=on' in kwargs['env']['PGOPTIONS']
        assert 'LIMIT 33' in argv[-1] and 'advisory' not in argv[-1]
        assert kwargs['timeout'] == 8
        return subprocess.CompletedProcess(argv, 0, b'{"run":{},"attempts":[]}', b'')
    monkeypatch.setattr(subprocess, 'run', invoke)
    assert ledger_snapshot('wake-' + 'a'*12)['attempts'] == []
    with pytest.raises(ValueError):
        ledger_snapshot("wake-'; DROP TABLE test")


@pytest.mark.parametrize('extra_input', [False, True])
async def test_existing_runner_wakes_only_on_recorded_stimulus_and_replays(tmp_path, extra_input):
    config = world_config('contract-test')
    journal = Journal(tmp_path / 'record', config, {'runtime': 'unconfined-policy-unit-test'})
    world = Sequencer(config, journal)
    calls = {a: [] for a in AGENTS}
    events = []
    async def execute(agent, value):
        calls[agent].append(value)
        return EpisodeResult(agent.replace('/', '-') + str(len(calls[agent])), True, 0, False, False, 1)
    tasks = []
    try:
        await world.open()
        for agent in AGENTS:
            tasks.append(asyncio.create_task(run_participant(world, agent,
                lambda value, a=agent: execute(a, value), events.append,
                edge_address='172.30.0.1', edge_port=8000, policy=Policy(max_episodes=2))))
        async with asyncio.timeout(2):
            while not all(world.waiters.get(a) == 1 for a in AGENTS):
                await asyncio.sleep(.005)
        before = (await world.view(AGENTS[0]))['cursor']
        await asyncio.sleep(.03)
        assert [len(calls[a]) for a in AGENTS] == [1, 1]
        assert (await world.view(AGENTS[0]))['cursor'] == before
        for agent in AGENTS:
            assert (await world.act(agent, STIMULUS))['ok']
        terminal = await asyncio.wait_for(asyncio.gather(*tasks), 2)
        assert all(row['episodes'] == 2 for row in terminal)
        if extra_input:
            await world.act(AGENTS[0], {'a': 'cancel'})
        await world.finish('proof complete')
        if extra_input:
            with pytest.raises(RuntimeError, match='sole controlled wake inputs'):
                verify_recording(tmp_path / 'record')
        else:
            proof = verify_recording(tmp_path / 'record')
            assert proof['replay']['inputs'] == 4
        assert all('wake-notes-v1' in calls[a][1].argv[2] for a in AGENTS)
    finally:
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        journal.close()
