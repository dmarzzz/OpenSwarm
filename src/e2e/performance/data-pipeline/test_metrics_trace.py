"""Behavior, concurrency, privacy and fixed-storage tests for render attribution."""
import concurrent.futures
import hashlib
import http.client
import importlib.util
import json
from pathlib import Path
import tempfile
import signal
import socket
import subprocess
import sys
import time
import threading
from types import SimpleNamespace
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location('metrics_trace', Path(__file__).with_name('metrics_trace.py'))
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


def exporter(fn):
    module = SimpleNamespace(_LOCK=threading.RLock(), _render=fn)
    def render():
        with module._LOCK:
            return module._render()
    module.render = render
    return module


class Trace(unittest.TestCase):
    def test_disabled_is_identity_and_allocates_no_recorder(self):
        module = exporter(lambda: object())
        original = module.render
        with mock.patch.object(m, 'Recorder', side_effect=AssertionError('allocated')):
            self.assertIsNone(m.install(module, enabled=False))
        self.assertIs(module.render, original)
        self.assertFalse(hasattr(module, '_metrics_interval_recorder'))

    def test_preserves_result_identity_and_retains_no_payload(self):
        secret = 'private-payload-must-never-appear'
        result = {'opaque': secret}
        module = exporter(lambda: result)
        trace = m.install(module, enabled=True)
        with mock.patch('builtins.open', side_effect=AssertionError('file write')):
            self.assertIs(module.render(), result)
        snapshot = trace.snapshot()
        self.assertNotIn(secret, json.dumps(snapshot))
        row = snapshot['records'][0]
        self.assertEqual((row['ok'], row['lock_acquired']), (1, 1))
        self.assertLessEqual(row['start_ns'], row['acquired_ns'])
        self.assertLessEqual(row['acquired_ns'], row['end_ns'])
        self.assertLessEqual(row['cpu_start_ns'], row['cpu_acquired_ns'])
        self.assertLessEqual(row['cpu_acquired_ns'], row['cpu_end_ns'])
        self.assertEqual(set(row), set(m.FIELDS))
        self.assertTrue(all(type(value) is int for value in row.values()))

    def test_preserves_exact_failure_and_releases_lock(self):
        failure = ValueError('secret-error-detail')
        module = exporter(mock.Mock(side_effect=failure))
        trace = m.install(module, enabled=True)
        with self.assertRaises(ValueError) as seen:
            module.render()
        self.assertIs(seen.exception, failure)
        # Another thread must be able to acquire the same lock after failure.
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            def acquire():
                acquired = module._LOCK.acquire(timeout=1)
                if acquired:
                    module._LOCK.release()
                return acquired
            self.assertTrue(pool.submit(acquire).result(timeout=2))
        snapshot = trace.snapshot()
        self.assertEqual(snapshot['records'][0]['ok'], 0)
        self.assertNotIn('secret-error-detail', json.dumps(snapshot))

    def test_lock_wait_separate_from_render_without_sleeps(self):
        entered, may_acquire = threading.Event(), threading.Event()
        actual = threading.RLock()
        class ControlledLock:
            def __enter__(self):
                entered.set()
                if not may_acquire.wait(2):
                    raise AssertionError('acquire deadline')
                return actual.__enter__()
            def __exit__(self, *args):
                return actual.__exit__(*args)
        module = exporter(lambda: 'ok')
        module._LOCK = ControlledLock()
        trace = m.install(module, enabled=True)
        ticks = iter([100, 900, 950])
        cpu = iter([10, 12, 32])
        with mock.patch.object(m.time, 'monotonic_ns', side_effect=lambda: next(ticks)), mock.patch.object(m.time, 'thread_time_ns', side_effect=lambda: next(cpu)):
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                future = pool.submit(module.render)
                try:
                    self.assertTrue(entered.wait(2))
                    with self.assertRaisesRegex(m.Refused, '^render calls still active$'):
                        trace.snapshot()
                finally:
                    may_acquire.set()
                self.assertEqual(future.result(timeout=2), 'ok')
        row = trace.snapshot()['records'][0]
        self.assertEqual(row['acquired_ns'] - row['start_ns'], 800)
        self.assertEqual(row['end_ns'] - row['acquired_ns'], 50)
        self.assertEqual(row['cpu_end_ns'] - row['cpu_acquired_ns'], 20)

    def test_reentrant_calls_keep_serialized_state(self):
        state = {'value': 0}
        module = exporter(None)
        def render():
            with module._LOCK:
                state['value'] += 1
                return state['value']
        module._render = render
        trace = m.install(module, enabled=True, capacity=128)
        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
            values = list(pool.map(lambda _: module.render(), range(128)))
        self.assertEqual(sorted(values), list(range(1, 129)))
        rows = trace.snapshot()['records']
        self.assertEqual(len(rows), 128)
        self.assertTrue(all(row['ok'] == 1 for row in rows))
        ordered = sorted(rows, key=lambda row: row['acquired_ns'])
        self.assertTrue(all(a['end_ns'] <= b['acquired_ns'] for a, b in zip(ordered, ordered[1:])))

    def test_overflow_invalidates_evidence_but_preserves_requests(self):
        failure = RuntimeError('original')
        module = exporter(lambda: 17)
        trace = m.install(module, enabled=True, capacity=2)
        initial = trace.storage_bytes
        for _ in range(20):
            self.assertEqual(module.render(), 17)
        module._render = mock.Mock(side_effect=failure)
        with self.assertRaises(RuntimeError) as seen:
            module.render()
        self.assertIs(seen.exception, failure)
        self.assertEqual(trace.storage_bytes, initial)
        with self.assertRaisesRegex(m.Refused, '^incomplete or invalid render trace$'):
            trace.snapshot()

    def test_late_call_invalidates_future_snapshot_without_breaking_request(self):
        module = exporter(lambda: 42)
        trace = m.install(module, enabled=True)
        module.render()
        trace.snapshot()
        self.assertEqual(module.render(), 42)
        with self.assertRaisesRegex(m.Refused, '^incomplete or invalid render trace$'):
            trace.snapshot()

    def test_clock_regression_invalidates_without_changing_result(self):
        module = exporter(lambda: 42)
        trace = m.install(module, enabled=True)
        with mock.patch.object(m.time, 'monotonic_ns', side_effect=[100, 90, 95]):
            self.assertEqual(module.render(), 42)
        with self.assertRaisesRegex(m.Refused, '^incomplete or invalid render trace$'):
            trace.snapshot()

    def test_refused_lock_preserves_exception_and_records_no_render(self):
        failure = InterruptedError('private')
        class Lock:
            def __enter__(self):
                raise failure
            def __exit__(self, *_):
                raise AssertionError('not entered')
        module = exporter(mock.Mock(side_effect=AssertionError('must not render')))
        module._LOCK = Lock()
        trace = m.install(module, enabled=True)
        with self.assertRaises(InterruptedError) as seen:
            module.render()
        self.assertIs(seen.exception, failure)
        row = trace.snapshot()['records'][0]
        self.assertEqual((row['ok'], row['lock_acquired']), (0, 0))
        module._render.assert_not_called()

    def test_capacity_and_double_install_refused(self):
        for capacity in [0, -1, 4097, True, 1.5]:
            with self.subTest(capacity=capacity), self.assertRaises(m.Refused):
                m.Recorder(capacity)
        module = exporter(lambda: 1)
        trace = m.install(module, enabled=True)
        self.assertLessEqual(trace.storage_bytes, 4096 * 9 * 8)
        with self.assertRaisesRegex(m.Refused, '^exporter already instrumented$'):
            m.install(module, enabled=True)

    def test_pinned_loader_refuses_wrong_bytes_symlink_and_nonregular_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = root/'exporter.py'
            path.write_text('import threading\n_LOCK=threading.RLock()\n_render=lambda: 42\ndef render():\n with _LOCK: return _render()\n')
            digest = hashlib.sha256(path.read_bytes()).hexdigest()
            self.assertEqual(m.load_pinned(path, digest).render(), 42)
            with self.assertRaisesRegex(m.Refused, '^source digest mismatch$'):
                m.load_pinned(path, '0' * 64)
            link = root/'link.py'
            link.symlink_to(path)
            with self.assertRaises(OSError):
                m.load_pinned(link, digest)
            with self.assertRaisesRegex(m.Refused, '^source type or size$'):
                m.load_pinned(root, digest)


class Service(unittest.TestCase):
    SOURCE = """import http.server, threading
_LOCK = threading.RLock()
def _render(): return 'metric 1\\n'
def render():
    with _LOCK: return _render()
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == '/overflow':
            for _ in range(4097): render()
        body = render().encode()
        self.send_response(200)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *args): pass
"""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix='osw-metrics-service-')
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name).resolve()
        self.source = self.root/'exporter.py'
        self.source.write_text(self.SOURCE)
        self.digest = hashlib.sha256(self.source.read_bytes()).hexdigest()

    def start(self, profile=True, seconds=20):
        output = self.root/'evidence'
        child = subprocess.Popen([sys.executable, '-IB', m.__file__,
            '--source', str(self.source), '--source-sha256', self.digest,
            '--profile', 'on' if profile else 'off', '--output', str(output),
            '--port', '0', '--max-seconds', str(seconds)],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        def cleanup():
            if child.poll() is None:
                child.kill()
            child.communicate(timeout=5)
        self.addCleanup(cleanup)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            try:
                ready = json.loads((output/'ready.json').read_text())
                break
            except (FileNotFoundError, json.JSONDecodeError):
                if child.poll() is not None:
                    self.fail(f'service exited before readiness: {child.communicate()}')
                time.sleep(.005)
        else:
            self.fail('service readiness deadline')
        self.assertEqual(ready['pid'], child.pid)
        self.assertEqual(ready['profile'], profile)
        self.assertEqual(ready['source_sha256'], self.digest)
        self.assertFalse((output/'trace.json').exists())
        return child, output, ready['port']

    def finish(self, child, output, *, stop=True):
        if stop:
            child.send_signal(signal.SIGTERM)
        stdout, stderr = child.communicate(timeout=8)
        self.assertEqual((stdout, stderr), (b'', b''))
        receipt = json.loads((output/'trace.json').read_text())
        self.assertEqual(receipt['source_sha256'], self.digest)
        self.assertGreaterEqual(receipt['ended_ns'], receipt['started_ns'])
        self.assertGreaterEqual(receipt['process_cpu_ns'], 0)
        self.assertEqual((output.stat().st_mode & 0o777), 0o700)
        self.assertEqual(((output/'trace.json').stat().st_mode & 0o777), 0o600)
        return receipt

    def request(self, port, path='/metrics'):
        connection = http.client.HTTPConnection('127.0.0.1', port, timeout=2)
        try:
            connection.request('GET', path)
            response = connection.getresponse()
            return response.status, response.read()
        finally:
            connection.close()

    def test_http_profile_on_and_off_exact_output_and_post_stop_trace(self):
        for profile in (True, False):
            with self.subTest(profile=profile):
                child, output, port = self.start(profile)
                for _ in range(3):
                    self.assertEqual(self.request(port), (200, b'metric 1\n'))
                self.assertFalse((output/'trace.json').exists())
                receipt = self.finish(child, output)
                self.assertEqual(child.returncode, 0)
                self.assertTrue(receipt['ok'])
                self.assertTrue(receipt['request_workers_joined'])
                if profile:
                    self.assertEqual(len(receipt['intervals']['records']), 3)
                else:
                    self.assertIsNone(receipt['intervals'])
                output.rename(self.root/f'evidence-{profile}')

    def test_deadline_is_failed_evidence(self):
        child, output, _ = self.start(seconds=.2)
        receipt = self.finish(child, output, stop=False)
        self.assertEqual(child.returncode, 2)
        self.assertFalse(receipt['ok'])
        self.assertEqual(receipt['failure'], 'service_deadline')

    def test_overflow_preserves_http_but_refuses_evidence(self):
        child, output, port = self.start()
        self.assertEqual(self.request(port, '/overflow'), (200, b'metric 1\n'))
        receipt = self.finish(child, output)
        self.assertEqual(child.returncode, 2)
        self.assertEqual(receipt['failure'], 'trace_refused')
        self.assertIsNone(receipt['intervals'])

    def test_unfinished_http_worker_refuses_complete_trace(self):
        child, output, port = self.start()
        connection = socket.create_connection(('127.0.0.1', port), timeout=2)
        self.addCleanup(connection.close)
        # Leave the first accepted connection awaiting final request headers.
        connection.sendall(b'GET /metrics HTTP/1.1\r\nExpect: 100-continue\r\n')
        # A complete second request confirms server admission remains active.
        self.assertEqual(self.request(port), (200, b'metric 1\n'))
        receipt = self.finish(child, output)
        self.assertEqual(child.returncode, 2)
        self.assertEqual(receipt['failure'], 'request_workers_not_joined')
        self.assertFalse(receipt['request_workers_joined'])
        self.assertIsNone(receipt['intervals'])

    def test_signal_during_join_cannot_turn_deadline_into_success(self):
        # Hold a render until the listener has closed on its deadline, send a
        # late stop signal, then release the worker. No sleep establishes order.
        gate = self.root/'release'
        entered = self.root/'entered'
        replacement = f"""def _render():
    from pathlib import Path
    import time
    Path({str(entered)!r}).touch()
    deadline = time.monotonic() + 5
    while not Path({str(gate)!r}).exists():
        if time.monotonic() > deadline: raise RuntimeError('test gate deadline')
        time.sleep(.005)
    return 'metric 1\\n'
"""
        self.source.write_text(self.SOURCE.replace("def _render(): return 'metric 1\\n'", replacement))
        self.digest = hashlib.sha256(self.source.read_bytes()).hexdigest()
        child, output, port = self.start(seconds=.5)
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            response = pool.submit(self.request, port)
            try:
                deadline = time.monotonic() + 3
                while not entered.exists():
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(.005)
                while True:
                    try:
                        probe = socket.create_connection(('127.0.0.1', port), timeout=.05)
                        probe.close()
                    except ConnectionRefusedError:
                        break
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(.005)
                child.send_signal(signal.SIGTERM)
            finally:
                gate.touch()
            self.assertEqual(response.result(timeout=3), (200, b'metric 1\n'))
        receipt = self.finish(child, output, stop=False)
        self.assertEqual(child.returncode, 2)
        self.assertEqual(receipt['failure'], 'service_deadline')
        self.assertTrue(receipt['request_workers_joined'])

    def test_startup_write_failure_restores_signals_and_closes_socket(self):
        import http.server
        original = http.server.ThreadingHTTPServer
        instances = []
        class Observed(original):
            def __init__(self, *args):
                super().__init__(*args)
                instances.append(self)
        signals = {sig: signal.getsignal(sig) for sig in (signal.SIGTERM, signal.SIGINT)}
        module = m.load_pinned(self.source, self.digest)
        with mock.patch.object(http.server, 'ThreadingHTTPServer', Observed), mock.patch.object(json, 'dump', side_effect=OSError('owned test')):
            with self.assertRaisesRegex(OSError, '^owned test$'):
                m.serve(module, output=self.root/'failed', source_sha256=self.digest,
                        enabled=True, port=0, max_seconds=1)
        self.assertEqual(instances[0].socket.fileno(), -1)
        for sig, handler in signals.items():
            self.assertEqual(signal.getsignal(sig), handler)


if __name__ == '__main__':
    unittest.main()
