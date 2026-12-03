#!/usr/bin/env python3
"""Diagnostic launcher for the pinned viewer, with a joined native mirror.

The native filters and two-second copy-then-sleep cadence stay unchanged. Only
an explicitly configured sender wrapper is added to the rsync command. Local
numeric attempt records reconcile the host collector after the viewer stops.
No production viewer source or public endpoint is modified.
"""
from array import array
import base64
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import select
import signal
import stat
import subprocess
import threading
import time

FIELDS = ('start_ns', 'end_ns', 'exit_code')
MAX_RECORDS = 1024
MAX_STDERR = 4096


class Refused(RuntimeError):
    pass


def sender_command(directory, config_sha256):
    if not re.fullmatch(r'/opt/openswarm-metrics-trace/[a-z0-9][a-z0-9-]{0,63}', directory):
        raise Refused('sender directory namespace')
    if not re.fullmatch('[0-9a-f]{64}', config_sha256):
        raise Refused('sender configuration digest')
    return (f'/usr/bin/python3 -IB {directory}/sender_trace.py sender '
            f'--config {directory}/config.json --config-sha256 {config_sha256} --')


def load_viewer(path, digest):
    # Trusted operator source and dependencies must be pinned by the enclosing
    # kit/preflight. Hash and execute the same main-file bytes without reopening.
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_size > 1 << 20:
            raise Refused('viewer source type or size')
        with os.fdopen(fd, 'rb', closefd=False) as stream:
            raw = stream.read((1 << 20) + 1)
        if len(raw) != info.st_size or hashlib.sha256(raw).hexdigest() != digest:
            raise Refused('viewer source digest')
    finally:
        os.close(fd)
    spec = importlib.util.spec_from_loader('diagnostic_viewer', loader=None)
    module = importlib.util.module_from_spec(spec)
    module.__file__ = str(path)
    exec(compile(raw, str(path), 'exec'), module.__dict__)
    return module


def run_transfer(argv, *, timeout=100, diagnostics=None):
    """Own rsync and its ordinary SSH descendants across failure cleanup.

    Drain stderr without blocking the sender, retaining at most 4 KiB. Never
    await EOF after the direct child exits: a descendant can inherit the pipe.
    A timeout happens while the direct child is still owned/unreaped, allowing
    cancellation of its new process group before reaping. Normal completion
    still requires the operator's independent no-sender readback.
    """
    child = subprocess.Popen(argv, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                             start_new_session=True)
    retained = bytearray()
    observed = 0
    eof = False
    def drain():
        nonlocal observed, eof
        try:
            block = os.read(child.stderr.fileno(), 65536)
        except BlockingIOError:
            return False
        if not block:
            eof = True
            return False
        observed += len(block)
        retained.extend(block[:max(0, MAX_STDERR - len(retained))])
        return True
    try:
        os.set_blocking(child.stderr.fileno(), False)
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return 124
            if child.poll() is not None:
                break
            if eof:
                time.sleep(min(.01, remaining))
            elif select.select([child.stderr], [], [], min(.05, remaining))[0]:
                drain()
        # Bound final draining even if a surviving descendant writes forever.
        # Host/local sender census, not pipe EOF, proves transport cleanup.
        for _ in range(16):
            if not drain():
                break
        # A late terminal observation or drain must not turn a missed deadline
        # into successful evidence, even when the child has already exited.
        return 124 if time.monotonic() >= deadline else child.returncode
    finally:
        if child.returncode is None:
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            child.wait()
        child.stderr.close()
        if diagnostics is not None:
            diagnostics.update(stderr_base64=base64.b64encode(retained).decode('ascii'),
                               stderr_bytes_observed=observed, stderr_eof=eof,
                               stderr_truncated=observed > MAX_STDERR or not eof)


def install(module, command=None, *, capacity=MAX_RECORDS):
    if type(capacity) is not int or not 1 <= capacity <= MAX_RECORDS:
        raise Refused('mirror capacity')
    original = module.Remote
    mirrors = []

    class Mirror(original):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, **kwargs)
            if not self.native or self.interval != 2.0 or mirrors:
                raise Refused('one native mirror at the normal cadence required')
            self.stop_event = threading.Event()
            self.records = array('Q', [0]) * (capacity * len(FIELDS))
            self.count = 0
            self.failure = None
            self.failed_transfer = None
            mirrors.append(self)

        def run(self):
            root = self.remote_root.rstrip('/')
            dst = self.cache / Path(root).name
            try:
                dst.mkdir(parents=True, exist_ok=True)
                rules = []
                for rule in self.NATIVE_FILTER:
                    rules += ['--filter', rule]
                argv = ['rsync', '-az', '--delete', *rules]
                if command is not None:
                    argv += ['--rsync-path=' + command]
                argv += [f'{self.host}:{root}/', str(dst)]
                while not self.stop_event.is_set():
                    if self.count == capacity:
                        self.failure = 'mirror_capacity'
                        break
                    started = time.monotonic_ns()
                    diagnostics = {}
                    code = run_transfer(argv, diagnostics=diagnostics)
                    code = 128 - code if code < 0 else code
                    if code == 124:
                        self.failure = 'mirror_deadline'
                    ended = time.monotonic_ns()
                    offset = self.count * len(FIELDS)
                    self.records[offset:offset + len(FIELDS)] = array('Q', (started, ended, code))
                    self.count += 1
                    if code != 0:
                        self.failed_transfer = {'index': self.count - 1, **diagnostics}
                        self.failure = self.failure or 'mirror_transfer_failed'
                        break
                    if self.ok is not True:
                        module.log('diagnostic mirror connected')
                    self.ok = True
                    self.stop_event.wait(self.interval)
            except BaseException:
                self.failure = self.failure or 'mirror_failure'

        def snapshot(self):
            if self.is_alive():
                raise Refused('mirror still running')
            return {'complete': self.failure is None, 'failure': self.failure,
                    'failed_transfer': self.failed_transfer,
                    'storage_bytes': len(self.records) * self.records.itemsize,
                    'records': [dict(zip(FIELDS, self.records[i:i + len(FIELDS)], strict=True))
                                for i in range(0, self.count * len(FIELDS), len(FIELDS))]}

    module.Remote = Mirror
    return mirrors


def main():
    import argparse
    import sys
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--viewer-source', type=Path, required=True)
    parser.add_argument('--viewer-sha256', required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--sender-directory')
    parser.add_argument('--sender-config-sha256')
    parser.add_argument('arguments', nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = None
    if args.sender_directory or args.sender_config_sha256:
        if not (args.sender_directory and args.sender_config_sha256):
            raise Refused('both sender inputs required')
        command = sender_command(args.sender_directory, args.sender_config_sha256)
    output = args.output.absolute()
    parent = output.parent
    if parent.resolve(strict=True) != parent or parent.stat().st_uid != os.geteuid() or parent.stat().st_mode & 0o077:
        raise Refused('private owned output parent required')
    if output.exists():
        raise Refused('output exists')
    module = load_viewer(args.viewer_source, args.viewer_sha256)
    mirrors = install(module, command)
    servers = []
    original = module.Server
    class Server(original):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, **kwargs)
            servers.append(self)
    module.Server = Server
    stopping = False
    def stop(_sig, _frame):
        nonlocal stopping
        if not stopping:
            stopping = True
            raise KeyboardInterrupt()
    previous = {}
    failure = None
    try:
        for sig in (signal.SIGTERM, signal.SIGINT):
            previous[sig] = signal.signal(sig, stop)
        argv = args.arguments[1:] if args.arguments[:1] == ['--'] else args.arguments
        if argv[:1] != ['serve'] or '--native' not in argv:
            raise Refused('native serve command required')
        sys.argv = [str(args.viewer_source), *argv]
        module.main()
    except KeyboardInterrupt:
        pass
    except BaseException:
        failure = 'viewer_failed'
    finally:
        # The finite rsync timeout bounds join. A live remote wrapper has its
        # own 90s deadline; later host readback must prove no sender remains.
        for mirror in mirrors:
            mirror.stop_event.set()
        for mirror in mirrors:
            mirror.join(timeout=102)
        for server in servers:
            server.server_close()
        for sig, handler in previous.items():
            signal.signal(sig, handler)
    records = [mirror.snapshot() for mirror in mirrors]
    ok = stopping and len(records) == 1 and records[0]['complete'] and failure is None
    receipt = {'schema': 'openswarm.viewer-attempts.v1', 'ok': ok,
               'failure': failure, 'profile': command is not None,
               'sender_config_sha256': args.sender_config_sha256,
               'viewer_sha256': args.viewer_sha256, 'mirrors': records}
    fd = os.open(output, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, 'w') as stream:
        json.dump(receipt, stream, allow_nan=False)
        stream.write('\n')
    return 0 if ok else 2


if __name__ == '__main__':
    raise SystemExit(main())
