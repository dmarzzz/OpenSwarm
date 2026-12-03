#!/usr/bin/env python3
"""Bounded, opt-in timing of the pinned incremental exporter's render path.

Diagnostic only. ``install`` leaves a disabled exporter untouched. Enabled calls
preserve the exporter's RLock and _render implementation; only numeric timing and
success fields are retained. No disk/network I/O occurs in the recorder. The
caller owns HTTP admission/shutdown and may export a snapshot only after all
request workers have joined. Native instrumentation overhead is not established
by the unit tests or this module's CPU measurements.
"""
from __future__ import annotations

from array import array
import hashlib
import importlib.util
import os
from pathlib import Path
import stat
import threading
import time

SCHEMA = 'openswarm.metrics-render-intervals.v1'
FIELDS = ('thread', 'start_ns', 'acquired_ns', 'end_ns', 'cpu_start_ns',
          'cpu_acquired_ns', 'cpu_end_ns', 'ok', 'lock_acquired')
MAX_RECORDS = 4096
MAX_SOURCE = 1 << 20
U64_MAX = (1 << 64) - 1


class Refused(RuntimeError):
    """Fixed diagnostic refusal; never includes arbitrary input or exceptions."""


def load_pinned(source: Path, expected_sha256: str):
    """Load exactly the supplied regular-file bytes, with no reopen race.

    The operator must own the trusted source and its parent directories. The hash
    is required even for trusted code; this loader does not sandbox Python.
    """
    if len(expected_sha256) != 64 or any(c not in '0123456789abcdef' for c in expected_sha256):
        raise Refused('invalid source digest')
    fd = os.open(source, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_size > MAX_SOURCE:
            raise Refused('source type or size')
        with os.fdopen(fd, 'rb', closefd=False) as stream:
            raw = stream.read(MAX_SOURCE + 1)
        if len(raw) != info.st_size or hashlib.sha256(raw).hexdigest() != expected_sha256:
            raise Refused('source digest mismatch')
    finally:
        os.close(fd)
    spec = importlib.util.spec_from_loader('pinned_metrics_exporter', loader=None)
    module = importlib.util.module_from_spec(spec)
    module.__file__ = str(source)
    exec(compile(raw, str(source), 'exec'), module.__dict__)
    if not all(hasattr(module, name) for name in ('render', '_render', '_LOCK')):
        raise Refused('unsupported exporter interface')
    return module


class Recorder:
    """Fixed storage; overflow invalidates evidence without breaking requests.

    CPU fields are current-thread CPU. They exclude child processes such as the
    Firecracker census, HTTP encoding/writes and recorder bookkeeping. Wall spans
    include syscall/scheduling waits. Cross-thread samples must not be summed as
    disjoint wall time. Absolute CLOCK_MONOTONIC timestamps use the host timebase.
    """
    def __init__(self, capacity: int = MAX_RECORDS):
        if type(capacity) is not int or not 1 <= capacity <= MAX_RECORDS:
            raise Refused('record capacity outside bound')
        self.capacity = capacity
        self._data = array('Q', [0]) * (capacity * len(FIELDS))
        self._mutex = threading.Lock()
        self._count = 0
        self._active = 0
        self._overflow = False
        self._invalid = False
        self._sealed = False

    @property
    def storage_bytes(self):
        return len(self._data) * self._data.itemsize

    def _begin(self):
        with self._mutex:
            if self._sealed:
                # The caller violated post-join ownership. Preserve exporter
                # behavior, but invalidate any later attempt to use the trace.
                self._invalid = True
            self._active += 1

    def _finish(self, values):
        with self._mutex:
            self._active -= 1
            valid = (len(values) == len(FIELDS)
                     and all(type(v) is int and 0 <= v <= U64_MAX for v in values)
                     and values[1] <= values[2] <= values[3]
                     and values[4] <= values[5] <= values[6]
                     and values[7] in (0, 1) and values[8] in (0, 1))
            if not valid:
                self._invalid = True
                return
            if self._count == self.capacity or self._sealed:
                self._overflow = True
                return
            start = self._count * len(FIELDS)
            self._data[start:start + len(FIELDS)] = array('Q', values)
            self._count += 1

    def snapshot(self):
        """Seal and copy after externally joined workers; never called in a scrape.

        Refusal is explicit for overflow, active calls or invalid timing. A caller
        must also guarantee no future render can start before exporting the copy.
        The recorder cannot enforce another component's request admission policy.
        """
        with self._mutex:
            if self._active:
                raise Refused('render calls still active')
            if self._overflow or self._invalid:
                raise Refused('incomplete or invalid render trace')
            self._sealed = True
            rows = [dict(zip(FIELDS, self._data[i:i + len(FIELDS)], strict=True))
                    for i in range(0, self._count * len(FIELDS), len(FIELDS))]
            return {'schema': SCHEMA, 'capacity': self.capacity, 'records': rows,
                    'storage_bytes': self.storage_bytes, 'complete': True,
                    'clock': 'CLOCK_MONOTONIC', 'cpu_scope': 'current thread only'}


def install(module, *, enabled: bool, capacity: int = MAX_RECORDS):
    """Instrument only an explicitly pinned exporter with the reviewed interface.

    The production render is ``with _LOCK: return _render()``. This preserves that
    lock's ownership across the entire render, including reentrant run_metrics
    calls. The original exception propagates unchanged; exceptions are never
    formatted or retained. No state is persisted when profiling is disabled.
    """
    if type(enabled) is not bool:
        raise Refused('explicit boolean profile state required')
    if not enabled:
        return None
    if getattr(module, '_metrics_interval_recorder', None) is not None:
        raise Refused('exporter already instrumented')
    recorder = Recorder(capacity)

    def measured_render():
        recorder._begin()
        start = acquired = end = time.monotonic_ns()
        cpu_start = cpu_acquired = cpu_end = time.thread_time_ns()
        ok = locked = 0
        try:
            with module._LOCK:
                acquired = time.monotonic_ns()
                cpu_acquired = time.thread_time_ns()
                locked = 1
                try:
                    result = module._render()
                    ok = 1
                    return result
                finally:
                    cpu_end = time.thread_time_ns()
                    end = time.monotonic_ns()
        finally:
            if not locked:
                # Includes a refused/interrupted lock acquisition, without
                # retaining the exception or pretending a render occurred.
                acquired = end = time.monotonic_ns()
                cpu_acquired = cpu_end = time.thread_time_ns()
            recorder._finish((threading.get_native_id(), start, acquired, end,
                              cpu_start, cpu_acquired, cpu_end, ok, locked))

    module.render = measured_render
    module._metrics_interval_recorder = recorder
    return recorder


def serve(module, *, output: Path, source_sha256: str, enabled: bool,
          port: int, max_seconds: float):
    """Diagnostic service with joined request accounting and post-stop export.

    Both profile states use this same wrapper. Its lifecycle bookkeeping is
    additional to the production server and needs its own native validity check.
    Binding stays loopback-only. No profile file is written while requests run.
    A deadline, unfinished worker or trace overflow produces refused evidence.
    """
    import http.server
    import json
    import resource
    import signal
    import sys

    if not 0 <= port <= 65535 or not 0 < max_seconds <= 900:
        raise Refused('server bounds')
    output = output.absolute()
    parent = output.parent
    if parent.resolve() != parent or not parent.is_dir():
        raise Refused('output parent must be a real directory')
    info = parent.stat()
    if info.st_uid != os.geteuid() or info.st_mode & 0o077:
        raise Refused('output parent must be private and owned')
    output.mkdir(mode=0o700)

    def save(name, value):
        fd = os.open(output/name, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, 'w') as stream:
            json.dump(value, stream, allow_nan=False)
            stream.write('\n')

    trace = install(module, enabled=enabled)
    stop = threading.Event()
    state = {'reason': None}

    class Server(http.server.ThreadingHTTPServer):
        def __init__(self, *args):
            self.workers = 0
            self.worker_condition = threading.Condition()
            super().__init__(*args)

        def process_request(self, request, client_address):
            with self.worker_condition:
                self.workers += 1
            try:
                super().process_request(request, client_address)
            except BaseException:
                with self.worker_condition:
                    self.workers -= 1
                    self.worker_condition.notify_all()
                raise

        def process_request_thread(self, *args):
            try:
                super().process_request_thread(*args)
            finally:
                with self.worker_condition:
                    self.workers -= 1
                    self.worker_condition.notify_all()

        def joined(self):
            with self.worker_condition:
                return self.worker_condition.wait_for(lambda: self.workers == 0, timeout=5)

    server = Server(('127.0.0.1', port), module.Handler)
    started = time.monotonic_ns()
    cpu_started = time.process_time_ns()
    deadline = started + int(max_seconds * 1_000_000_000)

    def request_stop(signum, _frame):
        if state['reason'] is None:
            state['reason'] = 'deadline' if time.monotonic_ns() >= deadline else 'signal'
        stop.set()

    ready = {'schema': SCHEMA, 'pid': os.getpid(), 'source_sha256': source_sha256,
             'profile': enabled, 'port': server.server_address[1], 'started_ns': started,
             'max_seconds': max_seconds, 'request_thread_tracking': True}
    previous = {}
    error = None
    try:
        for sig in (signal.SIGTERM, signal.SIGINT):
            previous[sig] = signal.signal(sig, request_stop)
        save('ready.json', ready)
        # A finite accept timeout lets the main thread own admission and stop;
        # no helper can deadlock shutdown before serve_forever has started.
        server.timeout = 0.1
        try:
            while not stop.is_set():
                if time.monotonic_ns() >= deadline:
                    state['reason'] = 'deadline'
                    break
                server.handle_request()
        except BaseException:
            error = 'server_failure'
    finally:
        server.server_close()
        joined = server.joined()
        for sig, handler in previous.items():
            signal.signal(sig, handler)
    if not joined:
        error = error or 'request_workers_not_joined'
    if state['reason'] != 'signal':
        error = error or 'service_deadline'
    snapshot = None
    if trace is not None and joined:
        try:
            snapshot = trace.snapshot()
        except Refused:
            error = error or 'trace_refused'
    ended = time.monotonic_ns()
    self_usage = resource.getrusage(resource.RUSAGE_SELF)
    child_usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    receipt = {'schema': SCHEMA, 'ok': error is None, 'failure': error,
               'source_sha256': source_sha256, 'profile': enabled,
               'started_ns': started, 'ended_ns': ended,
               'process_cpu_ns': time.process_time_ns() - cpu_started,
               'child_user_s': child_usage.ru_utime, 'child_system_s': child_usage.ru_stime,
               'process_peak_rss': self_usage.ru_maxrss,
               'process_peak_rss_unit': 'bytes' if sys.platform == 'darwin' else 'KiB',
               'request_workers_joined': joined,
               'intervals': snapshot}
    save('trace.json', receipt)
    return 0 if receipt['ok'] else 2


def main():
    import argparse
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--source', type=Path, required=True)
    parser.add_argument('--source-sha256', required=True)
    parser.add_argument('--profile', choices=('on', 'off'), required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--port', type=int, default=9101)
    parser.add_argument('--max-seconds', type=float, default=600)
    args = parser.parse_args()
    module = load_pinned(args.source, args.source_sha256)
    return serve(module, output=args.output, source_sha256=args.source_sha256,
                 enabled=args.profile == 'on', port=args.port, max_seconds=args.max_seconds)


if __name__ == '__main__':
    raise SystemExit(main())
