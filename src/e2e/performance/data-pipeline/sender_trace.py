#!/usr/bin/env python3
"""Opt-in host rsync sender intervals, buffered until a joined diagnostic stop.

This is an operator-only diagnostic, not an SSH authorization boundary. The
existing viewer filters and operator SSH identity remain mandatory. It accepts
only an exact predeclared read-only sender command and never records command
lines or protocol bytes. Child stdin/stdout/stderr remain the rsync transport.
Python startup, pin checking and collector IPC cost require native A/A validation.
"""
from array import array
import hashlib
import json
import os
from pathlib import Path
import re
import resource
import signal
import socket
import stat
import struct
import sys
import time

SCHEMA = 'openswarm.viewer-sender-intervals.v1'
FIELDS = ('pid', 'started_ns', 'ended_ns', 'user_ns', 'system_ns',
          'peak_rss', 'input_blocks', 'output_blocks', 'exit_code', 'interrupted')
PACKET = struct.Struct('!' + 'Q' * len(FIELDS))
MAX_RECORDS = 1024
# Exact forms observed from the owned viewer's rsync client. New client forms
# need explicit review; no blanket short-option acceptance and no shell parsing.
SAFE_FLAGS = {'--delete-before', '-g', '-l', '-o', '-p', '-D', '-r', '-t', '-z', '--dirs'}


class Refused(RuntimeError):
    pass


def need(condition, reason):
    if not condition:
        raise Refused(reason)


def private_directory(path):
    path = Path(path).absolute()
    need(path.resolve(strict=True) == path, 'directory is not canonical')
    info = path.stat()
    need(stat.S_ISDIR(info.st_mode) and info.st_uid == os.geteuid()
         and info.st_mode & 0o077 == 0, 'directory is not private and owned')
    return path


def save(path, value):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, 'w') as stream:
        json.dump(value, stream, allow_nan=False)
        stream.write('\n')


def read_pinned(path, digest, maximum):
    need(re.fullmatch('[0-9a-f]{64}', digest) is not None, 'invalid digest')
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        info = os.fstat(fd)
        need(stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid()
             and info.st_mode & 0o022 == 0 and info.st_size <= maximum, 'source type, ownership or bound')
        with os.fdopen(fd, 'rb', closefd=False) as stream:
            raw = stream.read(maximum + 1)
        need(len(raw) == info.st_size and hashlib.sha256(raw).hexdigest() == digest, 'source digest mismatch')
        return raw
    finally:
        os.close(fd)


def validate_sender(argv, root, expected):
    need(type(argv) is list and argv == expected and len(argv) <= 20,
         'sender command differs from frozen command')
    need(argv[:2] == ['--server', '--sender'] and argv[-2:] == ['.', root + '/'],
         'sender operation or root differs')
    need(all(flag in SAFE_FLAGS for flag in argv[2:-2]), 'sender flag refused')
    need(len(set(argv[2:-2])) == len(argv[2:-2]), 'duplicate sender flag')


def configuration(path, digest):
    path = Path(path).absolute()
    private_directory(path.parent)
    config = json.loads(read_pinned(path, digest, 8192))
    need(set(config) == {'schema', 'run_root', 'argv', 'socket', 'rsync_sha256', 'boot_id'}, 'config keys')
    need(config['schema'] == SCHEMA, 'config schema')
    root = config['run_root']
    need(type(root) is str and re.fullmatch(r'/var/lib/openswarm/[a-z0-9][a-z0-9-]{0,63}', root), 'run root namespace')
    need(Path(root).resolve(strict=True) == Path(root), 'run root symlink')
    need(Path(root).stat().st_uid == 0, 'run root owner')
    need(os.geteuid() == 0 and sys.platform == 'linux', 'owned Linux operator required')
    need(Path('/proc/sys/kernel/random/boot_id').read_text().strip() == config['boot_id'], 'host boot changed')
    validate_sender(config['argv'], root, config['argv'])
    sockpath = Path(config['socket'])
    need(sockpath.is_absolute() and sockpath.name == 'sender.sock', 'collector socket name')
    private_directory(sockpath.parent)
    # Hash the actual executable before every launch. This cost is outside the
    # sender interval and must be included in the wrapper's native overhead gate.
    read_pinned(Path('/usr/bin/rsync'), config['rsync_sha256'], 8 << 20)
    return config


def receive(connection, size):
    data = bytearray()
    while len(data) < size:
        block = connection.recv(size - len(data))
        if not block:
            raise Refused('incomplete sender packet')
        data.extend(block)
    return bytes(data)


def run_child(argv, timeout=90):
    """Wait only for the owned child; reap on deadline or operator interruption.

    wait4 accounts for this child, not cumulative children of another process.
    The interval includes spawn and up to one millisecond of exit polling plus
    scheduling delay; it is an enclosing interval, not exact syscall timing.
    SSH encryption is excluded. A private group isolates cancellation. Stop
    handlers only set state so interruption cannot lose a spawned/reaped PID.
    """
    need(0 < timeout <= 90, 'child deadline')
    state = {'stop': False}
    def stop(_sig, _frame):
        state['stop'] = True
    previous = {}
    child_pid = None
    code = None
    usage = None
    interrupted = 0
    started = time.monotonic_ns()
    deadline = time.monotonic() + timeout
    try:
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            previous[sig] = signal.signal(sig, stop)
        child_pid = os.posix_spawn(argv[0], argv, os.environ, setsid=True)
        while True:
            pid, status, cost = os.wait4(child_pid, os.WNOHANG)
            if pid:
                code, usage = os.waitstatus_to_exitcode(status), cost
                break
            if state['stop'] or time.monotonic() >= deadline:
                interrupted = 1
                break
            time.sleep(.001)
    finally:
        try:
            if child_pid is not None and code is None:
                try:
                    os.killpg(child_pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                _, status, usage = os.wait4(child_pid, 0)
                code = os.waitstatus_to_exitcode(status)
        finally:
            for sig, handler in previous.items():
                signal.signal(sig, handler)
    ended = time.monotonic_ns()
    need(child_pid is not None and usage is not None, 'child did not start')
    code = 124 if interrupted else code
    code = 128 - code if code < 0 else code
    row = (child_pid, started, ended, int(usage.ru_utime * 1e9), int(usage.ru_stime * 1e9),
           usage.ru_maxrss, usage.ru_inblock, usage.ru_oublock, code, interrupted)
    return row


def sender(config, argv):
    validate_sender(argv, config['run_root'], config['argv'])
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as channel:
        channel.settimeout(3)
        channel.connect(config['socket'])
        # Reserve a fixed buffer slot before work; a killed wrapper leaves an
        # incomplete transaction, never an unnoticed missing interval.
        channel.sendall(b'S')
        need(receive(channel, 1) == b'Y', 'collector admission refused')
        row = run_child(['/usr/bin/rsync', *argv])
        channel.sendall(PACKET.pack(*row))
        need(receive(channel, 1) == b'Y', 'collector completion refused')
        return row[8]


def collect(directory, *, capacity=MAX_RECORDS, max_seconds=900):
    """One serial viewer sender at a time; fixed numeric memory and no live writes.

    The caller must stop/join the viewer before signalling this collector. A
    signal during a sender transaction invalidates evidence. The final audit must
    also match interval count to local viewer attempts; an absent wrapper cannot
    be inferred from this collector alone. This is not a general metrics daemon.
    """
    need(type(capacity) is int and 1 <= capacity <= MAX_RECORDS, 'collector capacity')
    need(0 < max_seconds <= 900, 'collector deadline')
    directory = private_directory(directory)
    sockpath = directory/'sender.sock'
    need(not sockpath.exists(), 'collector socket already exists')
    data = array('Q', [0]) * (capacity * len(FIELDS))
    count, admitted = 0, 0
    failure = None
    state = {'stop': None}
    def stop(_sig, _frame):
        if state['stop'] is None:
            state['stop'] = 'deadline' if time.monotonic() >= deadline else 'signal'
    previous = {}
    started = time.monotonic_ns()
    cpu_started = time.process_time_ns()
    deadline = time.monotonic() + max_seconds
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    bound = False
    try:
        server.bind(str(sockpath))
        bound = True
        os.chmod(sockpath, 0o600)
        server.listen(1)
        server.settimeout(.1)
        for sig in (signal.SIGTERM, signal.SIGINT):
            previous[sig] = signal.signal(sig, stop)
        save(directory/'ready.json', {'schema': SCHEMA, 'pid': os.getpid(), 'started_ns': started,
                                     'capacity': capacity, 'storage_bytes': len(data) * data.itemsize})
        while state['stop'] is None:
            if time.monotonic() >= deadline:
                state['stop'] = 'deadline'
                break
            try:
                connection, _ = server.accept()
            except socket.timeout:
                continue
            admitted += 1
            admitted_ns = time.monotonic_ns()
            with connection:
                # A transfer has a 90-second owner deadline; give its wrapper a
                # finite grace while retaining a bounded total collector life.
                connection.settimeout(.1)
                transaction_deadline = min(deadline, time.monotonic() + 95)
                def read(size):
                    raw = bytearray()
                    while len(raw) < size:
                        need(state['stop'] is None, 'stopped during sender transaction')
                        need(time.monotonic() < transaction_deadline, 'sender transaction deadline')
                        try:
                            block = connection.recv(size - len(raw))
                        except socket.timeout:
                            continue
                        need(bool(block), 'incomplete sender packet')
                        raw.extend(block)
                    return bytes(raw)
                try:
                    need(read(1) == b'S', 'invalid admission')
                    need(count < capacity, 'collector overflow')
                    connection.sendall(b'Y')
                    raw = read(PACKET.size)
                    row = PACKET.unpack(raw)
                    need(row[0] > 0 and admitted_ns <= row[1] <= row[2] <= time.monotonic_ns()
                         and row[8] <= 255 and row[9] in (0, 1), 'invalid interval')
                    offset = count * len(FIELDS)
                    data[offset:offset + len(FIELDS)] = array('Q', row)
                    count += 1
                    need(state['stop'] is None, 'stopped during sender transaction')
                    connection.sendall(b'Y')
                except (OSError, Refused):
                    failure = failure or 'incomplete_or_invalid_sender'
                    # Refuse future work; continuing would conceal a lost slot.
                    break
    finally:
        server.close()
        if bound:
            sockpath.unlink()
        for sig, handler in previous.items():
            signal.signal(sig, handler)
    if state['stop'] != 'signal':
        failure = failure or 'collector_deadline_or_protocol_failure'
    if admitted != count:
        failure = failure or 'sender_count_mismatch'
    receipt = {'schema': SCHEMA, 'ok': failure is None, 'failure': failure,
               'started_ns': started, 'ended_ns': time.monotonic_ns(),
               'cpu_ns': time.process_time_ns() - cpu_started,
               'peak_rss': resource.getrusage(resource.RUSAGE_SELF).ru_maxrss,
               'peak_rss_unit': 'bytes' if sys.platform == 'darwin' else 'KiB',
               'admitted': admitted, 'completed': count, 'storage_bytes': len(data) * data.itemsize,
               'records': [dict(zip(FIELDS, data[i:i + len(FIELDS)], strict=True))
                           for i in range(0, count * len(FIELDS), len(FIELDS))]}
    save(directory/'trace.json', receipt)
    return 0 if receipt['ok'] else 2


def main():
    import argparse
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    daemon = sub.add_parser('collect')
    daemon.add_argument('--directory', type=Path, required=True)
    daemon.add_argument('--max-seconds', type=float, default=900)
    daemon.add_argument('--capacity', type=int, default=MAX_RECORDS)
    worker = sub.add_parser('sender')
    worker.add_argument('--config', type=Path, required=True)
    worker.add_argument('--config-sha256', required=True)
    worker.add_argument('arguments', nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.command == 'collect':
        return collect(args.directory, max_seconds=args.max_seconds, capacity=args.capacity)
    argv = args.arguments[1:] if args.arguments[:1] == ['--'] else args.arguments
    return sender(configuration(args.config, args.config_sha256), argv)


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except (Refused, OSError, ValueError, TypeError):
        # Never echo raw configuration, argv, exceptions or protocol content.
        sys.stderr.write('sender diagnostic refused\n')
        raise SystemExit(125)
