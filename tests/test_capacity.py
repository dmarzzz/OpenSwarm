from pathlib import Path

import pytest

from openswarm import capacity
from openswarm.capacity import CapacityError, MIB, calculate_capacity, inspect_capacity
from openswarm.service_process import UIDS


def test_three_guest_run_cannot_claim_four_gib_worst_case_capacity():
    proof = calculate_capacity(3, total_bytes=4096 * MIB, available_bytes=4000 * MIB)
    assert proof['required_bytes'] == 11264 * MIB
    assert proof['ok'] is False and not proof['checks']['total_budget_fits']
    assert proof['components_bytes']['mock_provider'] == 1024 * MIB
    assert proof['components_bytes']['services'] == 5 * 768 * MIB
    assert set(capacity.SERVICE_ROLES) == set(UIDS)


def test_fifty_guests_fit_sixty_four_gib_with_explicit_service_and_host_budgets():
    proof = calculate_capacity(50, total_bytes=65536 * MIB, available_bytes=62000 * MIB,
                               tracked_anonymous_bytes=800 * MIB)
    assert proof['ok'] and proof['required_bytes'] == 47360 * MIB
    assert proof['required_available_bytes'] == 46560 * MIB


def test_existing_load_fails_available_headroom_even_when_total_memory_fits():
    proof = calculate_capacity(50, total_bytes=65536 * MIB, available_bytes=45000 * MIB,
                               tracked_anonymous_bytes=800 * MIB)
    assert proof['checks']['total_budget_fits']
    assert not proof['checks']['available_headroom_fits'] and not proof['ok']


def test_guest_world_capacity_reserves_both_independent_vms():
    proof = calculate_capacity(50, total_bytes=65536 * MIB, available_bytes=62000 * MIB,
                               world_guests=2)
    assert proof['ok'] and proof['required_bytes'] == 48896 * MIB
    assert proof['components_bytes']['live_world'] == 768 * MIB
    assert proof['components_bytes']['replay_world'] == 768 * MIB
    for value in (1, 3, True):
        with pytest.raises(ValueError, match='both'):
            calculate_capacity(3, total_bytes=65536 * MIB, available_bytes=65536 * MIB,
                               world_guests=value)


def test_exact_byte_boundaries_and_anonymous_credit():
    required = calculate_capacity(3, total_bytes=65536 * MIB, available_bytes=65536 * MIB)['required_bytes']
    assert calculate_capacity(3, total_bytes=required, available_bytes=required)['ok']
    assert not calculate_capacity(3, total_bytes=required - 1, available_bytes=required - 1)['ok']
    assert not calculate_capacity(3, total_bytes=required, available_bytes=required - 1)['ok']
    assert calculate_capacity(3, total_bytes=required, available_bytes=required - 1,
                              tracked_anonymous_bytes=1)['ok']


@pytest.mark.parametrize('agents,total,available,anonymous', [
    (True, 10, 10, 0), (0, 10, 10, 0), (51, 10, 10, 0), (3, True, 1, 0),
    (3, 0, 0, 0), (3, 10, 11, 0), (3, 10, -1, 0), (3, 10, 10, True),
    (3, 10, 10, 1 << 60),
])
def test_capacity_rejects_invalid_or_inconsistent_inputs(agents, total, available, anonymous):
    with pytest.raises(ValueError):
        calculate_capacity(agents, total_bytes=total, available_bytes=available,
                           tracked_anonymous_bytes=anonymous)


@pytest.fixture
def inspected_host(tmp_path, monkeypatch):
    monkeypatch.setattr(capacity.sys, 'platform', 'linux')
    monkeypatch.setattr(capacity, 'SERVICE_PARENT', tmp_path / 'not-created-yet')
    original = capacity._read

    def read(path, maximum=65536):
        if path == Path('/proc/meminfo'):
            return 'MemTotal: 67108864 kB\nMemAvailable: 63488000 kB\n'
        return original(path, maximum)

    monkeypatch.setattr(capacity, '_read', read)
    groups = {}

    def service(name, cap):
        path = tmp_path / name
        if not path.exists():
            path.mkdir()
            for key, value in {'memory.max': str(cap), 'memory.swap.max': '0',
                               'memory.stat': 'anon 104857600\nfile 734003200\n',
                               'memory.current': '838860800', 'memory.peak': '900000000'}.items():
                (path / key).write_text(value)
        groups[name] = path
        return {'service': name, 'main_pid': 123, **capacity._memory_group(path, cap)}

    monkeypatch.setattr(capacity, '_service_memory', service)
    return groups


def test_inspection_credits_only_anon_and_labels_uncreated_parent_as_pending(inspected_host):
    proof = inspect_capacity(50)
    assert proof['ok']
    assert proof['tracked_anonymous_bytes'] == 300 * MIB
    assert proof['aggregate_service_cap']['state'] == 'enforced-before-first-service-admission'
    assert len(proof['service_caps']) == 3


@pytest.mark.parametrize('service,field,value', [
    ('postgresql@16-main.service', 'memory.max', 'max'),
    ('openswarm-model-proxy.service', 'memory.max', str(2048 * MIB)),
    ('openswarm-model-mock.service', 'memory.swap.max', 'max'),
])
def test_inspection_refuses_missing_or_different_hard_caps(inspected_host, service, field, value):
    inspect_capacity(3)
    (inspected_host[service] / field).write_text(value)
    with pytest.raises(CapacityError, match='hard cap') as caught:
        inspect_capacity(3)
    assert caught.value.proof['actual'][field] == value


def test_inspection_refuses_prior_live_cohorts(inspected_host, monkeypatch, tmp_path):
    parent = tmp_path / 'services'
    parent.mkdir()
    (parent / 'cgroup.events').write_text('populated 1\n')
    monkeypatch.setattr(capacity, 'SERVICE_PARENT', parent)
    with pytest.raises(CapacityError, match='prior service cohort'):
        inspect_capacity(3)


def test_inspection_preserves_budget_refusal_proof(inspected_host, monkeypatch):
    original = capacity._read

    def read(path, maximum=65536):
        if path == Path('/proc/meminfo'):
            return 'MemTotal: 4009872 kB\nMemAvailable: 2746352 kB\n'
        return original(path, maximum)

    monkeypatch.setattr(capacity, '_read', read)
    with pytest.raises(CapacityError, match='budget') as caught:
        inspect_capacity(3)
    assert caught.value.proof['required_bytes'] == 11264 * MIB
    assert caught.value.proof['ok'] is False
