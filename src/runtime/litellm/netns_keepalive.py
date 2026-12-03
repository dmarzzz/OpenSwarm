"""Disposable Linux conntrack/HTTP keepalive diagnostic; no provider traffic.

Run with the pinned native model interpreter, as root, in an approved window:
  python netns_keepalive.py --output receipt.json [--scale 0.02]

Each case owns a fresh network/PID namespace, two numeric-UID processes and at
most two dummy POSTs. The default 75/120-second keepalives match the pinned mock
and LiteLLM aiohttp session. Scaling is explicit evidence, not production timing.
No host nft rules, network links, service configuration or credentials are read.
Only fixed TCP headers enter the packet observer; no packet payload is captured.
"""

import argparse
import asyncio
import ctypes
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import select
import signal
import socket
import struct
import sys
import time

import aiohttp
from aiohttp import web


PINNED_AIOHTTP = '3.14.3'
PORT, PROXY_UID, MOCK_UID = 18000, 65012, 65016
CASES = ('preseal', 'tracked', 'fresh-close')
TABLE = 'osw_keepalive_diagnostic'
MAX_OUTPUT = 256 * 1024
MAX_PACKETS = 512
DUMMY_STREAM = b'data: {"dummy":1}\n\ndata: [DONE]\n\n'
CLEAN_ENV = {'PATH': '/usr/sbin:/usr/bin:/sbin:/bin', 'LANG': 'C',
             'PYTHONDONTWRITEBYTECODE': '1', 'PYTHONUNBUFFERED': '1'}


class NamespaceCommandError(ValueError):
    def __init__(self, tool, code, diagnostic):
        self.facts = {'tool': tool, 'returncode': code, 'diagnostic': diagnostic}
        super().__init__('fixed namespace command failed')


def timing(scale):
    if isinstance(scale, bool) or not math.isfinite(scale) or not 0.02 <= scale <= 1:
        raise ValueError('scale must be finite and between 0.02 and 1')
    return {'scale': scale, 'scaled': scale != 1, 'server_keepalive_seconds': 75 * scale,
            'client_keepalive_seconds': 120 * scale, 'reuse_after_seconds': 90 * scale,
            'request_deadline_seconds': 5, 'case_deadline_seconds': 90 * scale + 30}


def policy():
    # Same accepting predicates, priority and default as sandbox.network.egress_policy.
    # Extra rules have counters only; none grant the mock UID outbound access.
    return f'''table inet {TABLE} {{
 chain output {{
  type filter hook output priority -150; policy drop;
  ct direction reply ct state established,related counter accept comment "reply"
  oifname "lo" meta skuid {PROXY_UID} ip daddr 127.0.0.1 tcp dport {PORT} counter accept comment "proxy"
  ip daddr 127.0.0.1 tcp sport {PORT} tcp flags & fin != 0 counter comment "unaccepted_server_fin"
  ct state invalid ip daddr 127.0.0.1 tcp sport {PORT} tcp flags & fin != 0 counter comment "invalid_server_fin"
  counter drop comment "drop"
 }}
}}
'''


def counters(document):
    result = {}
    for entry in document['nftables']:
        rule = entry.get('rule', {})
        if rule.get('table') != TABLE:
            continue
        values = [value['counter'] for value in rule['expr'] if 'counter' in value]
        if len(values) != 1 or rule.get('comment') in result:
            raise ValueError('unexpected counter readback')
        result[rule['comment']] = values[0]
    if set(result) != {'reply', 'proxy', 'unaccepted_server_fin', 'invalid_server_fin', 'drop'}:
        raise ValueError('missing counter readback')
    for value in result.values():
        if set(value) != {'packets', 'bytes'} or any(type(v) is not int or v < 0 for v in value.values()):
            raise ValueError('invalid counter readback')
    return result


def tcp_metadata(frame):
    """Parse precisely the fixed header captured by the kernel, never content."""
    if len(frame) != 54 or frame[12:14] != b'\x08\x00' or frame[14] != 0x45 or frame[23] != 6:
        raise ValueError('not a fixed IPv4 TCP header')
    source, destination, sequence, acknowledgment = struct.unpack('!HHII', frame[34:46])
    if PORT not in (source, destination):
        raise ValueError('unrelated port')
    return {'source_port': source, 'destination_port': destination,
            'sequence': sequence, 'acknowledgment': acknowledgment,
            'flags': frame[47], 'ip_wire_bytes': struct.unpack('!H', frame[16:18])[0]}


class HeaderCapture:
    def __init__(self):
        self.socket = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(3))
        try:
            self.socket.bind(('lo', 0))
            # cBPF accepts only IPv4 (without IP options) TCP to/from our port,
            # and returns at most Ethernet14 + IPv4 20 + TCP 20 bytes. Application
            # data cannot cross this kernel boundary even if recv size changes.
            instructions = [(0x28, 0, 0, 12), (0x15, 0, 10, 0x0800),
                            (0x30, 0, 0, 14), (0x15, 0, 8, 0x45),
                            (0x30, 0, 0, 23), (0x15, 0, 6, 6),
                            (0x28, 0, 0, 34), (0x15, 3, 0, PORT),
                            (0x28, 0, 0, 36), (0x15, 1, 0, PORT),
                            (0x06, 0, 0, 0), (0x06, 0, 0, 54), (0x06, 0, 0, 0)]

            class Filter(ctypes.Structure):
                _fields_ = [('code', ctypes.c_ushort), ('jt', ctypes.c_ubyte),
                            ('jf', ctypes.c_ubyte), ('k', ctypes.c_uint32)]

            class Program(ctypes.Structure):
                _fields_ = [('length', ctypes.c_ushort), ('filters', ctypes.POINTER(Filter))]

            array = (Filter * len(instructions))(*(Filter(*item) for item in instructions))
            program = Program(len(instructions), array)
            self.socket.setsockopt(socket.SOL_SOCKET, 26, bytes(program))  # SO_ATTACH_FILTER
            self.socket.setblocking(False)
        except BaseException:
            self.socket.close()
            raise
        self.started = time.monotonic()
        self.items = []
        self.overflow = False
        self.task = asyncio.create_task(self._read())

    async def _read(self):
        loop = asyncio.get_running_loop()
        while True:
            frame = await loop.sock_recv(self.socket, 54)
            if len(self.items) >= MAX_PACKETS:
                self.overflow = True
                continue
            self.items.append({'seconds': round(time.monotonic() - self.started, 6),
                               **tcp_metadata(frame)})

    async def close(self):
        self.task.cancel()
        try:
            await self.task
        except asyncio.CancelledError:
            pass
        finally:
            try:
                received, dropped = struct.unpack('II', self.socket.getsockopt(263, 6, 8))
            finally:
                self.socket.close()
        return {'capture': 'kernel-cBPF-fixed-54-byte-headers', 'max_packets': MAX_PACKETS,
                'overflow': self.overflow, 'kernel_received': received,
                'kernel_dropped': dropped, 'packets': self.items}


async def bounded_read(reader, bound):
    data = bytearray()
    while chunk := await reader.read(min(16384, bound + 1 - len(data))):
        data.extend(chunk)
        if len(data) > bound:
            raise ValueError('child output limit')
    return bytes(data)


class Child:
    """Exact pidfd ownership; no process-group signaling or PID rediscovery."""
    def __init__(self, process):
        self.process = process
        self.pidfd = None
        # asyncio may already have reaped a short-lived command. Never open and
        # signal whatever now occupies that PID. Retain only a still-owned child
        # and check its start ticks again after acquiring the pidfd.
        try:
            before = self._identity()
            if process.returncode is None and before[0] == os.getpid():
                fd = os.pidfd_open(process.pid)
                try:
                    if self._identity() == before and process.returncode is None:
                        self.pidfd = fd
                    else:
                        os.close(fd)
                except BaseException:
                    os.close(fd)
                    raise
        except (FileNotFoundError, ProcessLookupError):
            pass
        self.stderr = asyncio.create_task(bounded_read(process.stderr, 8192))

    def _identity(self):
        fields = Path(f'/proc/{self.process.pid}/stat').read_text().rpartition(') ')[2].split()
        return int(fields[1]), int(fields[19])  # parent PID, start ticks

    async def ask(self, command):
        self.process.stdin.write((json.dumps(command) + '\n').encode())
        async with asyncio.timeout(7):
            await self.process.stdin.drain()
            line = await self.process.stdout.readline()
        if len(line) > 8192:
            raise ValueError('child message limit')
        value = json.loads(line)
        if not isinstance(value, dict) or value.get('error'):
            raise ValueError('child command failed')
        return value

    async def kill(self):
        try:
            if self.pidfd is not None:
                try:
                    signal.pidfd_send_signal(self.pidfd, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            async with asyncio.timeout(5):
                await self.process.wait()
                error = await self.stderr
            return {'pid': self.process.pid, 'reaped': self.process.returncode is not None,
                    'returncode': self.process.returncode, 'stderr_bytes': len(error)}
        finally:
            if self.pidfd is not None:
                os.close(self.pidfd)


async def command(*argv, data=None):
    process = await asyncio.create_subprocess_exec(*argv, stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE, env=CLEAN_ENV)
    owner = Child(process)
    try:
        process.stdin.write(data or b'')
        await process.stdin.drain()
        process.stdin.close()
        async with asyncio.timeout(5):
            output = await bounded_read(process.stdout, 65536)
            await process.wait()
        if process.returncode:
            # These are only our fixed ip/nft commands with no request data,
            # credentials, external paths or HTTP payload in their arguments.
            error = await owner.stderr
            raise NamespaceCommandError(argv[0], process.returncode, error.decode('utf8', 'replace')[:2048])
        return output
    finally:
        await owner.kill()


async def input_messages():
    reader = asyncio.StreamReader(limit=8192)
    transport, _ = await asyncio.get_running_loop().connect_read_pipe(
        lambda: asyncio.StreamReaderProtocol(reader), sys.stdin.buffer)
    try:
        while line := await reader.readline():
            if len(line) > 8192:
                raise ValueError('input message limit')
            yield json.loads(line)
    finally:
        transport.close()


def emit(value):
    print(json.dumps(value, sort_keys=True, separators=(',', ':')), flush=True)


def dummy_app():
    accepted = []
    app = web.Application(client_max_size=64)

    async def dummy(request):
        if await request.read() != b'{"dummy":true}':
            raise web.HTTPBadRequest()
        if len(accepted) >= 2:
            raise web.HTTPTooManyRequests()
        accepted.append({'peer_port': request.transport.get_extra_info('peername')[1],
                         'accepted_at': time.monotonic()})
        response = web.StreamResponse(headers={'Content-Type': 'text/event-stream'})
        await response.prepare(request)
        await response.write(DUMMY_STREAM[:19])
        await asyncio.sleep(0.01)
        await response.write(DUMMY_STREAM[19:])
        await response.write_eof()
        return response

    app.router.add_post('/dummy', dummy)
    return app, accepted


async def server_role(seconds):
    app, accepted = dummy_app()
    runner = web.AppRunner(app, keepalive_timeout=seconds, shutdown_timeout=0.2, access_log=None)
    await runner.setup()
    await web.TCPSite(runner, '127.0.0.1', PORT).start()
    try:
        async for message in input_messages():
            if message != {'op': 'stats'}:
                raise ValueError('unexpected server command')
            emit({'accepted_posts': len(accepted), 'accepted': accepted,
                  'uid': os.getuid(), 'pid': os.getpid()})
    finally:
        await runner.cleanup()


def client_trace():
    trace = aiohttp.TraceConfig()

    async def created(_session, context, _params):
        context.trace_request_ctx['connections_created'] += 1

    async def reused(_session, context, _params):
        context.trace_request_ctx['connections_reused'] += 1

    trace.on_connection_create_end.append(created)
    trace.on_connection_reuseconn.append(reused)
    return trace


async def post_once(client, url, close=False):
    facts = {'attempts': 1, 'connections_created': 0, 'connections_reused': 0,
             'connection_close': close, 'completed': False, 'outcome': 'unknown'}
    try:
        async with client.post(url, data=b'{"dummy":true}',
                               headers={'Connection': 'close'} if close else {},
                               trace_request_ctx=facts) as response:
            data = await response.content.read(1024)
            # Require full EOF; a short first network chunk is not completion.
            while not response.content.at_eof() and len(data) <= 1024:
                data += await response.content.read(1025 - len(data))
            facts['status'] = response.status
            facts['completed'] = (response.status == 200 and data == DUMMY_STREAM
                                  and response.content.at_eof())
            if facts['completed']:
                facts['outcome'] = 'dummy-response-complete'
    except (aiohttp.ClientError, asyncio.TimeoutError, OSError) as error:
        facts['error_type'] = type(error).__name__
        facts['errno'] = getattr(error, 'errno', None)
    return facts


async def client_role(seconds):
    async with aiohttp.ClientSession(connector=aiohttp.TCPConnector(limit=1, keepalive_timeout=seconds),
        cookie_jar=aiohttp.DummyCookieJar(), trust_env=False, trace_configs=[client_trace()],
        timeout=aiohttp.ClientTimeout(total=5)) as client:
        # Pinned aiohttp's retry switch is private; refuse a changed contract.
        # POST is already non-idempotent, but explicit false makes this proof's
        # no-retry contract independent of the idempotent-method allowlist.
        if not hasattr(client, '_retry_connection'):
            raise ValueError('pinned client retry switch absent')
        client._retry_connection = False
        count = 0
        async for message in input_messages():
            if message not in ({'op': 'post', 'close': False}, {'op': 'post', 'close': True}) or count >= 2:
                raise ValueError('unexpected client command')
            count += 1
            emit({**await post_once(client, f'http://127.0.0.1:{PORT}/dummy', message['close']),
                  'uid': os.getuid(), 'pid': os.getpid()})


def count_tracked():
    return int(Path('/proc/sys/net/netfilter/nf_conntrack_count').read_text())


def namespace_guard(parent_net, parent_pid):
    if platform.system() != 'Linux' or os.geteuid() != 0 or os.getpid() != 1:
        raise ValueError('worker must be root PID1 in a new Linux namespace')
    current = {name: os.readlink(f'/proc/self/ns/{name}') for name in ('net', 'pid')}
    if current['net'] == parent_net or current['pid'] == parent_pid:
        raise ValueError('refusing inherited host namespace')
    if aiohttp.__version__ != PINNED_AIOHTTP:
        raise ValueError('diagnostic requires pinned native aiohttp')
    return current


def classify(case):
    """Conservative comparison; failed client outcome remains unknown in receipt."""
    try:
        first, second = case['posts']
        cap = case['tcp']
        warm, idle, final = (case['counters'][name] for name in ('warm', 'idle', 'final'))
        if (case.get('error_type') or not first['completed']
            or not case['cleanup']['children_reaped'] or not case['cleanup']['owned_table_removed']
            or len(case['cleanup']['children']) != 2
            or cap['overflow'] or cap['kernel_dropped'] or not cap['packets']
            or first['attempts'] != 1 or second['attempts'] != 1):
            return 'inconclusive'
        if case['case'] == 'preseal':
            if (case['tracking']['before_warm'] == case['tracking']['after_warm'] == 0
                and case['server']['accepted_posts'] == 1 and not second['completed']
                and second['connections_reused'] == 1
                and second.get('errno') == 104
                and idle['invalid_server_fin']['packets'] > warm['invalid_server_fin']['packets']
                and final['proxy']['packets'] > idle['proxy']['packets']
                and any(p['source_port'] == PORT
                        and p['destination_port'] == case['server']['accepted'][0]['peer_port']
                        and case['second_dispatch_seconds'] <= p['seconds'] <= case['second_reply_seconds']
                        and p['flags'] & 4 for p in cap['packets'])):
                return 'untracked-idle-fin-dropped-reuse-reset'
        elif (second['completed'] and case['server']['accepted_posts'] == 2
              and second['connections_created'] == 1 and second['connections_reused'] == 0
              and idle['unaccepted_server_fin']['packets'] == 0):
            if case['case'] == 'tracked' and case['tracking']['after_warm'] > 0:
                return 'tracked-idle-close-reconnects'
            if case['case'] == 'fresh-close' and first['connection_close'] and second['connection_close']:
                return 'explicit-close-reconnects'
    except (KeyError, IndexError, TypeError, ValueError):
        pass
    return 'inconclusive'


async def namespace_case(args):
    namespaces = namespace_guard(args.parent_net, args.parent_pid)
    settings = timing(args.scale)
    result = {'case': args.case, 'timing': settings, 'namespace': namespaces,
              'aiohttp': aiohttp.__version__, 'kernel': platform.release(), 'posts': [],
              'counters': {}, 'policy_sha256': hashlib.sha256(policy().encode()).hexdigest(),
              'policy_text': policy(), 'processes': [], 'tracking': {}}
    children, capture = [], None
    sealed = False
    try:
        result['phase'] = 'loopback'
        await command('ip', 'link', 'set', 'lo', 'up')
        # Acquire then release this namespace's conntrack hooks before warmup.
        # This loads the module/sysctls but must leave no flow tracking active.
        result['phase'] = 'tracking-hook-probe'
        await command('nft', '-f', '-', data=(f'table inet {TABLE} {{\n chain probe {{\n '
            'type filter hook output priority -150; policy accept;\n '
            'ct state established counter\n }\n}\n').encode())
        await command('nft', 'delete', 'table', 'inet', TABLE)
        result['phase'] = 'initial-tracking-readback'
        result['tracking']['tcp_loose'] = int(Path('/proc/sys/net/netfilter/nf_conntrack_tcp_loose').read_text())
        if result['tracking']['tcp_loose'] != 1 or count_tracked() != 0:
            raise ValueError('unexpected initial conntrack state')
        result['phase'] = 'header-observer'
        capture = HeaderCapture()
        result['phase'] = 'endpoint-launch'
        for role, uid, keepalive in [('server', MOCK_UID, settings['server_keepalive_seconds']),
                                     ('client', PROXY_UID, settings['client_keepalive_seconds'])]:
            process = await asyncio.create_subprocess_exec(sys.executable, str(Path(__file__).resolve()),
                '--role', role, '--keepalive', str(keepalive), user=uid, group=uid, extra_groups=(),
                stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE, env=CLEAN_ENV, limit=8193)
            children.append(Child(process))
            result['processes'].append({'role': role, 'pid': process.pid, 'uid': uid})
        server, client = children
        result['phase'] = 'server-ready'
        initial = await server.ask({'op': 'stats'})
        if initial['uid'] != MOCK_UID or initial['pid'] != server.process.pid or initial['accepted_posts']:
            raise ValueError('server identity mismatch')

        async def seal():
            nonlocal sealed
            # Retain ownership before dispatch, including failed/lost replies.
            sealed = True
            await command('nft', '-f', '-', data=policy().encode())

        async def read_counters():
            return counters(json.loads(await command('nft', '-j', 'list', 'table', 'inet', TABLE)))

        async def post():
            value = await client.ask({'op': 'post', 'close': args.case == 'fresh-close'})
            if value.get('uid') != PROXY_UID or value.get('pid') != client.process.pid:
                raise ValueError('client identity mismatch')
            return value

        if args.case == 'tracked':
            await seal()
        result['phase'] = 'warm-post'
        result['tracking']['before_warm'] = count_tracked()
        result['posts'].append(await post())
        warmed = time.monotonic()
        result['tracking']['after_warm'] = count_tracked()
        if not sealed:
            result['phase'] = 'seal'
            await seal()
        result['counters']['warm'] = await read_counters()
        result['phase'] = 'idle'
        await asyncio.sleep(max(0, settings['reuse_after_seconds'] - (time.monotonic() - warmed)))
        result['observed_idle_seconds'] = time.monotonic() - warmed
        result['counters']['idle'] = await read_counters()
        result['phase'] = 'second-post'
        result['second_dispatch_seconds'] = time.monotonic() - capture.started
        result['posts'].append(await post())
        result['second_reply_seconds'] = time.monotonic() - capture.started
        result['server'] = await server.ask({'op': 'stats'})
        result['counters']['final'] = await read_counters()
        result['phase'] = 'complete'
    except Exception as error:
        result['error_type'] = type(error).__name__
        if isinstance(error, NamespaceCommandError):
            result['command_failure'] = error.facts
    finally:
        cleanup = []
        for child in reversed(children):
            try:
                cleanup.append(await child.kill())
            except Exception as error:
                cleanup.append({'reaped': False, 'error_type': type(error).__name__})
        result['cleanup'] = {'children': cleanup, 'children_reaped': all(c['reaped'] for c in cleanup)}
        if capture:
            try:
                result['tcp'] = await capture.close()
            except Exception as error:
                result['capture_error_type'] = type(error).__name__
        if sealed:
            try:
                await command('nft', 'delete', 'table', 'inet', TABLE)
                result['cleanup']['owned_table_removed'] = True
            except Exception as error:
                result['cleanup']['table_error_type'] = type(error).__name__
    result['classification'] = classify(result)
    return result


async def bind_namespace_pid1(supervisor, parent_net, parent_pid):
    """Retain the supervisor's exact child before work; never rediscover to kill."""
    children = Path(f'/proc/{supervisor.pid}/task/{supervisor.pid}/children')
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        try:
            listed = children.read_text().split()
        except FileNotFoundError:
            listed = []
        if len(listed) > 1:
            raise ValueError('unexpected namespace supervisor children')
        if listed:
            pid = int(listed[0])
            fd = os.pidfd_open(pid)
            try:
                net = os.readlink(f'/proc/{pid}/ns/net')
                pidns = os.readlink(f'/proc/{pid}/ns/pid')
                status = Path(f'/proc/{pid}/status').read_text()
                nested = [row.split()[1:] for row in status.splitlines() if row.startswith('NSpid:')]
                if (children.read_text().split() != [str(pid)] or net == parent_net
                        or pidns == parent_pid or len(nested) != 1 or nested[0][-1] != '1'):
                    raise ValueError('namespace child identity mismatch')
                return fd, {'host_pid': pid, 'net': net, 'pid': pidns}
            except BaseException:
                os.close(fd)
                raise
        if supervisor.returncode is not None:
            break
        await asyncio.sleep(0.005)
    raise ValueError('namespace PID1 ownership not established')


async def pidfd_exited(fd):
    poller = select.poll()
    poller.register(fd, select.POLLIN)
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        if poller.poll(0):
            return True
        await asyncio.sleep(0.01)
    return False


async def launch_case(case, scale):
    parent_net, parent_pid = (os.readlink(f'/proc/self/ns/{name}') for name in ('net', 'pid'))
    process = await asyncio.create_subprocess_exec('unshare', '--net', '--pid', '--fork',
        '--mount-proc', '--kill-child=KILL', sys.executable, str(Path(__file__).resolve()),
        '--namespace-worker', '--case', case, '--scale', str(scale),
        '--parent-net', parent_net, '--parent-pid', parent_pid,
        stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE, env=CLEAN_ENV)
    owner = Child(process)
    output = asyncio.create_task(bounded_read(process.stdout, MAX_OUTPUT))
    result = {'case': case, 'classification': 'inconclusive'}
    namespace_fd, namespace_identity = None, None
    try:
        namespace_fd, namespace_identity = await bind_namespace_pid1(process, parent_net, parent_pid)
        async with asyncio.timeout(timing(scale)['case_deadline_seconds']):
            raw = await output
            await process.wait()
        if process.returncode != 0:
            raise ValueError('namespace worker failed')
        value = json.loads(raw)
        if (value.get('case') != case or value.get('namespace') != {
                name: namespace_identity[name] for name in ('net', 'pid')}):
            raise ValueError('namespace result mismatch')
        result = value
    except (Exception, asyncio.CancelledError) as error:
        result['launcher_error_type'] = type(error).__name__
    finally:
        # unshare's --kill-child plus PID namespace PID1 death kills every
        # descendant. Signal only our exact supervisor, then reap and drain.
        async def finish():
            try:
                result['namespace_supervisor'] = await owner.kill()
                if namespace_fd is not None:
                    result['namespace_pid1'] = {**namespace_identity,
                                               'exited': await pidfd_exited(namespace_fd)}
            finally:
                if namespace_fd is not None:
                    os.close(namespace_fd)

        cleanup = asyncio.create_task(finish())
        while True:
            try:
                await asyncio.shield(cleanup)
                break
            except asyncio.CancelledError:
                continue
        output.cancel()
        await asyncio.gather(output, return_exceptions=True)
    if not result.get('namespace_pid1', {}).get('exited') or not result['namespace_supervisor']['reaped']:
        result['classification'] = 'inconclusive'
    return result


async def diagnostic(scale):
    if platform.system() != 'Linux' or os.geteuid() != 0:
        raise ValueError('native diagnostic requires Linux root')
    if aiohttp.__version__ != PINNED_AIOHTTP:
        raise ValueError('use the pinned native model Python (aiohttp 3.14.3)')
    settings = timing(scale)
    results = []
    for case in CASES:
        results.append(await launch_case(case, scale))
        if results[-1].get('launcher_error_type') or results[-1].get('error_type'):
            break
    expected = ['untracked-idle-fin-dropped-reuse-reset', 'tracked-idle-close-reconnects',
                'explicit-close-reconnects']
    reproduced = [value['classification'] for value in results] == expected
    return {'schema': 'openswarm.keepalive-conntrack-diagnostic.v1',
            'mechanism_reproduced': reproduced, 'timing': settings, 'cases': results,
            'scope': 'dummy aiohttp streams in disposable network/PID namespaces; no LiteLLM process',
            'source_sha256': hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
            'external_requests': 0, 'model_requests': 0, 'automatic_retries': 0,
            'host_firewall_modified': False}


async def managed_diagnostic(scale):
    # SIGTERM must enter the same owned-child cleanup as Ctrl-C. In particular,
    # killing the outer Python process must not orphan its unshare supervisor.
    loop = asyncio.get_running_loop()
    task = asyncio.current_task()
    previous = {sig: signal.getsignal(sig) for sig in (signal.SIGINT, signal.SIGTERM)}
    for sig in previous:
        loop.add_signal_handler(sig, task.cancel)
    try:
        return await diagnostic(scale)
    finally:
        for sig, handler in previous.items():
            loop.remove_signal_handler(sig)
            signal.signal(sig, handler)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output', type=Path)
    parser.add_argument('--scale', type=float, default=1)
    parser.add_argument('--namespace-worker', action='store_true', help=argparse.SUPPRESS)
    parser.add_argument('--case', choices=CASES, help=argparse.SUPPRESS)
    parser.add_argument('--parent-net', help=argparse.SUPPRESS)
    parser.add_argument('--parent-pid', help=argparse.SUPPRESS)
    parser.add_argument('--role', choices=('server', 'client'), help=argparse.SUPPRESS)
    parser.add_argument('--keepalive', type=float, help=argparse.SUPPRESS)
    args = parser.parse_args()
    timing(args.scale)
    if args.role:
        if os.getuid() != (MOCK_UID if args.role == 'server' else PROXY_UID):
            raise ValueError('wrong diagnostic UID')
        asyncio.run((server_role if args.role == 'server' else client_role)(args.keepalive))
    elif args.namespace_worker:
        if args.case is None or not args.parent_net or not args.parent_pid:
            raise ValueError('missing namespace identity')
        emit(asyncio.run(namespace_case(args)))
    else:
        if args.output is None:
            parser.error('--output is required')
        value = asyncio.run(managed_diagnostic(args.scale))
        # Exclusive create: never overwrite earlier evidence.
        with args.output.open('x') as target:
            json.dump(value, target, indent=2, sort_keys=True)
            target.write('\n')
            target.flush()
            os.fsync(target.fileno())
        print(json.dumps({'mechanism_reproduced': value['mechanism_reproduced'],
                          'receipt': str(args.output.resolve())}))
        return 0 if value['mechanism_reproduced'] else 1
    return 0


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except Exception as error:
        # Never dump arbitrary subprocess stdout, HTTP bodies or environment.
        print(json.dumps({'error_type': type(error).__name__}), file=sys.stderr)
        raise SystemExit(2)
