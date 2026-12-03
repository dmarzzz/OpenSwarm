"""Explicit memory admission for the pinned single-host mock deployment.

The calculation is pure. Linux inspection adds actual hard-cap readback and
MemAvailable headroom. Host/kernel overhead remains a reserve, not a promise
that OOM is impossible or an estimate of agent performance.
"""

from pathlib import Path
import subprocess
import sys

MIB = 1 << 20
GUEST_MEMORY_BYTES = 768 * MIB
SERVICE_ROLES = ('world', 'edge', 'recorder', 'scorer', 'runner')
SERVICE_LEAF_MEMORY_BYTES = 768 * MIB
SERVICE_AGGREGATE_BYTES = len(SERVICE_ROLES) * SERVICE_LEAF_MEMORY_BYTES
PROXY_MEMORY_BYTES = 1024 * MIB
MOCK_MEMORY_BYTES = 1024 * MIB
POSTGRES_MEMORY_BYTES = 1024 * MIB
HOST_RESERVE_BYTES = 2048 * MIB
CGROUP_ROOT = Path('/sys/fs/cgroup')
SERVICE_PARENT = CGROUP_ROOT / 'openswarm-services'


class CapacityError(RuntimeError):
    def __init__(self, message, proof=None):
        super().__init__(message)
        self.proof = proof


def calculate_capacity(agents, *, total_bytes, available_bytes, tracked_anonymous_bytes=0,
                       world_guests=0):
    """Return a JSON-safe decision, without inspecting or changing the host.

    Subtract only current anonymous allocations of the modeled persistent
    services from the additional headroom required. File cache may already be
    counted by MemAvailable, so subtracting memory.current would double-count it.
    Guests must not yet have launched when this admission decision is taken.
    """
    if type(agents) is not int or not 1 <= agents <= 50:
        raise ValueError('capacity supports one to fifty guests')
    if type(world_guests) is not int or world_guests not in {0, 2}:
        raise ValueError('guest worlds reserve both live and independent replay VMs')
    for name, value in (('total', total_bytes), ('available', available_bytes),
                        ('tracked anonymous', tracked_anonymous_bytes)):
        if type(value) is not int or not 0 <= value <= 1 << 60:
            raise ValueError('invalid ' + name + ' byte count')
    tracked_cap = SERVICE_AGGREGATE_BYTES + PROXY_MEMORY_BYTES + MOCK_MEMORY_BYTES + POSTGRES_MEMORY_BYTES
    if not total_bytes or available_bytes > total_bytes or tracked_anonymous_bytes > tracked_cap:
        raise ValueError('inconsistent capacity inputs')
    components = {'guests': agents * GUEST_MEMORY_BYTES, 'proxy': PROXY_MEMORY_BYTES,
                  'mock_provider': MOCK_MEMORY_BYTES, 'services': SERVICE_AGGREGATE_BYTES,
                  'postgres': POSTGRES_MEMORY_BYTES, 'host_reserve': HOST_RESERVE_BYTES}
    if world_guests:
        components.update(live_world=GUEST_MEMORY_BYTES, replay_world=GUEST_MEMORY_BYTES)
    required = sum(components.values())
    additional = required - tracked_anonymous_bytes
    checks = {'total_budget_fits': required <= total_bytes,
              'available_headroom_fits': additional <= available_bytes}
    return {'schema': 'openswarm.capacity.v1', 'ok': all(checks.values()), 'agents': agents,
            'world_guests': world_guests, 'guest_memory_bytes': GUEST_MEMORY_BYTES, 'components_bytes': components,
            'required_bytes': required, 'required_available_bytes': additional,
            'total_bytes': total_bytes, 'available_bytes': available_bytes,
            'tracked_anonymous_bytes': tracked_anonymous_bytes, 'checks': checks,
            'assumptions': ['Guest VMMs have not launched yet.',
                            'Kernel, privileged orchestrator and unrelated host work share the 2 GiB reserve.',
                            'Admission reserves headroom; it does not guarantee absence of host OOM.']}


def _read(path, maximum=65536):
    with path.open('rb') as handle:
        value = handle.read(maximum + 1)
    if len(value) > maximum:
        raise CapacityError('capacity readback exceeds its bound')
    return value.decode('ascii')


def _memory_group(path, cap):
    actual = {name: _read(path / name).strip() for name in ('memory.max', 'memory.swap.max')}
    if actual != {'memory.max': str(cap), 'memory.swap.max': '0'}:
        raise CapacityError('required service memory/swap hard cap is absent or differs',
                            {'path': str(path), 'expected_memory_bytes': cap, 'actual': actual})
    stats = dict(line.split() for line in _read(path / 'memory.stat').splitlines())
    anonymous = int(stats['anon'])
    if not 0 <= anonymous <= cap:
        raise CapacityError('service anonymous memory exceeds its admitted cap')
    return {'path': str(path), 'memory_max_bytes': cap, 'memory_swap_max_bytes': 0,
            'anonymous_bytes': anonymous, 'current_bytes': int(_read(path / 'memory.current')),
            'peak_bytes': int(_read(path / 'memory.peak'))}


def _service_memory(service, cap):
    output = subprocess.run(['/usr/bin/systemctl', 'show', service, '-p', 'ActiveState',
                             '-p', 'MainPID', '-p', 'ControlGroup'], check=True,
                            capture_output=True, text=True, timeout=5).stdout
    if len(output) > 4096:
        raise CapacityError('oversized service identity readback')
    fields = dict(line.split('=', 1) for line in output.splitlines())
    group = fields['ControlGroup']
    if (fields['ActiveState'] != 'active' or not group.startswith('/system.slice/')
            or '..' in Path(group).parts or int(fields['MainPID']) <= 0):
        raise CapacityError('required bounded service is not active')
    path = CGROUP_ROOT / group.lstrip('/')
    if fields['MainPID'] not in _read(path / 'cgroup.procs').split():
        raise CapacityError('bounded service main PID is outside its cgroup')
    return {'service': service, 'main_pid': int(fields['MainPID']), **_memory_group(path, cap)}


def inspect_capacity(agents, *, world_guests=0):
    """Read the Linux deployment and return admission proof, or raise.

    This is read-only and must precede guest creation. Proxy, mock and PostgreSQL
    need the exact configured 1 GiB hard cap and zero swap. The aggregate service
    cap is applied automatically by ServiceProcess before its first admission;
    any existing service parent must already have that cap and be empty.
    """
    if sys.platform != 'linux':
        raise CapacityError('worker capacity inspection requires Linux')
    try:
        memory = dict(line.split(':', 1) for line in _read(Path('/proc/meminfo')).splitlines())

        def kib(name):
            value, unit = memory[name].split()
            if unit != 'kB':
                raise CapacityError('unexpected kernel memory unit')
            return int(value) * 1024

        services = [_service_memory(name, cap) for name, cap in (
            ('openswarm-model-proxy.service', PROXY_MEMORY_BYTES),
            ('openswarm-model-mock.service', MOCK_MEMORY_BYTES),
            ('postgresql@16-main.service', POSTGRES_MEMORY_BYTES))]
        aggregate = {'path': str(SERVICE_PARENT), 'memory_max_bytes': SERVICE_AGGREGATE_BYTES,
                     'memory_swap_max_bytes': 0, 'state': 'enforced-before-first-service-admission',
                     'anonymous_bytes': 0}
        if SERVICE_PARENT.exists():
            events = dict(line.split() for line in _read(SERVICE_PARENT / 'cgroup.events').splitlines())
            if events.get('populated') != '0' or _read(SERVICE_PARENT / 'cgroup.procs').strip():
                raise CapacityError('prior service cohort remains populated')
            aggregate = {**_memory_group(SERVICE_PARENT, SERVICE_AGGREGATE_BYTES), 'state': 'verified-empty'}
        proof = calculate_capacity(agents, total_bytes=kib('MemTotal'), available_bytes=kib('MemAvailable'),
            world_guests=world_guests,
            tracked_anonymous_bytes=sum(value['anonymous_bytes'] for value in services) + aggregate['anonymous_bytes'])
        proof['service_caps'] = services
        proof['aggregate_service_cap'] = aggregate
        if not proof['ok']:
            raise CapacityError('worker lacks the admitted memory budget or available headroom', proof)
        return proof
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        raise CapacityError('cannot verify worker capacity') from error


def inspect_guest_world_capacity(agents):
    """Mixed admission: agents plus a live-world VM and a fresh replay VM."""
    return inspect_capacity(agents, world_guests=2)
