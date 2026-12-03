"""Diagnostic viewer command preservation, shutdown and real local CLI tests."""
import base64
import hashlib
import http.client
import importlib.util
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location('viewer_trace', Path(__file__).with_name('viewer_trace.py'))
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)
VIEWER = Path(__file__).resolve().parents[3]/'viewer/tap/osviz.py'


class Mirror(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix='osw-viz-trace-')
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name).resolve()
        self.viewer = m.load_viewer(VIEWER, hashlib.sha256(VIEWER.read_bytes()).hexdigest())

    def mirror(self, command=None, capacity=4):
        instances = m.install(self.viewer, command, capacity=capacity)
        mirror = self.viewer.Remote('owned-host', '/var/lib/openswarm/owned-run', self.root, native=True)
        self.assertEqual(instances, [mirror])
        return mirror

    def test_actual_viewer_filters_and_destination_preserved_in_both_states(self):
        for profiled in (False, True):
            with self.subTest(profiled=profiled):
                self.viewer = m.load_viewer(VIEWER, hashlib.sha256(VIEWER.read_bytes()).hexdigest())
                command = m.sender_command('/opt/openswarm-metrics-trace/owned', 'a' * 64) if profiled else None
                mirror = self.mirror(command)
                calls = []
                def run(argv, **kwargs):
                    calls.append((argv, kwargs))
                    mirror.stop_event.set()
                    return 0
                with mock.patch.object(m, 'run_transfer', side_effect=run):
                    mirror.start()
                    mirror.join(2)
                expected = ['rsync', '-az', '--delete']
                for rule in self.viewer.Remote.NATIVE_FILTER:
                    expected += ['--filter', rule]
                if command:
                    expected += ['--rsync-path=' + command]
                expected += ['owned-host:/var/lib/openswarm/owned-run/', str(self.root/'owned-run')]
                self.assertEqual(calls, [(expected, {'diagnostics': {}})])
                snapshot = mirror.snapshot()
                self.assertTrue(snapshot['complete'])
                self.assertEqual(len(snapshot['records']), 1)

    def test_stop_waits_for_inflight_copy_and_admits_no_next_copy(self):
        mirror = self.mirror()
        entered, release = threading.Event(), threading.Event()
        def run(argv, **kwargs):
            entered.set()
            if not release.wait(2):
                raise AssertionError('test release deadline')
            return 0
        with mock.patch.object(m, 'run_transfer', side_effect=run) as call:
            mirror.start()
            try:
                self.assertTrue(entered.wait(2))
                mirror.stop_event.set()
                with self.assertRaisesRegex(m.Refused, '^mirror still running$'):
                    mirror.snapshot()
            finally:
                release.set()
                mirror.join(2)
        self.assertEqual(call.call_count, 1)
        self.assertTrue(mirror.snapshot()['complete'])

    def test_failed_transfer_and_timeout_remain_failed_evidence(self):
        for timeout in (False, True):
            with self.subTest(timeout=timeout):
                self.viewer = m.load_viewer(VIEWER, hashlib.sha256(VIEWER.read_bytes()).hexdigest())
                mirror = self.mirror()
                with mock.patch.object(m, 'run_transfer', return_value=124 if timeout else 23):
                    mirror.start()
                    mirror.join(2)
                snapshot = mirror.snapshot()
                self.assertFalse(snapshot['complete'])
                self.assertEqual(snapshot['records'][0]['exit_code'], 124 if timeout else 23)
                self.assertEqual(snapshot['failed_transfer']['index'], 0)

    def test_failed_transfer_retains_bounded_binary_diagnostics(self):
        diagnostics = {}
        payload = b'vanished controller-run.rc.tmp\n\xff'
        code = m.run_transfer([sys.executable, '-IB', '-c',
            f'import os; os.write(2, {payload!r}); raise SystemExit(24)'], diagnostics=diagnostics)
        self.assertEqual(code, 24)
        self.assertEqual(base64.b64decode(diagnostics['stderr_base64']), payload)
        self.assertEqual(diagnostics['stderr_bytes_observed'], len(payload))
        self.assertTrue(diagnostics['stderr_eof'])
        self.assertFalse(diagnostics['stderr_truncated'])

    def test_stderr_flood_is_drained_and_retention_bounded(self):
        diagnostics = {}
        code = m.run_transfer([sys.executable, '-IB', '-c',
            'import os; [os.write(2, b"x" * 4096) for _ in range(1024)]'],
            timeout=5, diagnostics=diagnostics)
        self.assertEqual(code, 0)
        self.assertEqual(base64.b64decode(diagnostics['stderr_base64']), b'x' * m.MAX_STDERR)
        self.assertEqual(diagnostics['stderr_bytes_observed'], 4 << 20)
        self.assertTrue(diagnostics['stderr_truncated'])
        self.assertTrue(diagnostics['stderr_eof'])

    def test_terminal_observation_after_deadline_remains_timeout(self):
        original = subprocess.Popen.poll
        def delayed_poll(child):
            time.sleep(.1)
            return original(child)
        with mock.patch.object(subprocess.Popen, 'poll', delayed_poll):
            code = m.run_transfer([sys.executable, '-IB', '-c', 'pass'], timeout=.01)
        self.assertEqual(code, 124)

    def test_inherited_stderr_does_not_delay_direct_child_completion(self):
        identity = self.root/'pipe-holder.json'
        script = ('import json,os,time\n'
                  'pid=os.fork()\n'
                  'if pid == 0:\n'
                  f' with open({str(identity)!r}, "w") as f: json.dump(os.getpid(),f)\n'
                  ' time.sleep(10)\n'
                  'else:\n'
                  f' while not os.path.exists({str(identity)!r}): time.sleep(.001)\n')
        diagnostics = {}
        started = time.monotonic()
        try:
            code = m.run_transfer([sys.executable, '-IB', '-c', script], timeout=2,
                                  diagnostics=diagnostics)
            self.assertEqual(code, 0)
            self.assertLess(time.monotonic() - started, 2)
            self.assertFalse(diagnostics['stderr_eof'])
            self.assertTrue(diagnostics['stderr_truncated'])
        finally:
            if identity.exists():
                try:
                    os.kill(json.loads(identity.read_text()), signal.SIGKILL)
                except ProcessLookupError:
                    pass

    def test_capacity_fails_before_an_unrecorded_transfer(self):
        mirror = self.mirror(capacity=1)
        with mock.patch.object(m, 'run_transfer', return_value=0) as call, mock.patch.object(mirror.stop_event, 'wait', return_value=False):
            mirror.start()
            mirror.join(2)
        self.assertEqual(call.call_count, 1)
        self.assertEqual(mirror.snapshot()['failure'], 'mirror_capacity')

    def test_transfer_timeout_cancels_owned_transport_descendant(self):
        # The direct process waits for its transport child, as rsync does for
        # SSH. Its descendant installs a TERM-ignoring sleep. Killing the whole
        # owned session must stop both, without any captured-output dependency.
        identity = self.root/'descendant.json'
        script = self.root/'transport.py'
        script.write_text("""import json,os,signal,time
pid = os.fork()
if pid == 0:
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    with open(""" + repr(str(identity)) + """, 'w') as out:
        json.dump({'pid': os.getpid(), 'group': os.getpgrp()}, out)
    while True: time.sleep(1)
os.waitpid(pid, 0)
""")
        self.assertEqual(m.run_transfer([sys.executable, '-IB', str(script)], timeout=.3), 124)
        record = json.loads(identity.read_text())
        self.assertNotEqual(record['group'], os.getpgrp())
        # Zombies are no longer executing. Their reaping belongs to the OS after
        # the group leader is killed; the launcher reaps its own direct child.
        deadline = time.monotonic() + 2
        while True:
            result = subprocess.run(['/bin/ps', '-o', 'stat=', '-p', str(record['pid'])],
                                    capture_output=True, text=True, check=False)
            if result.returncode == 1 or result.stdout.strip().startswith('Z'):
                break
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.005)
        with self.assertRaises(ChildProcessError):
            os.waitpid(record['group'], os.WNOHANG)

    def test_shell_characters_and_unowned_path_refused(self):
        for directory in ('/tmp/owned', '/opt/openswarm-metrics-trace/owned;id', '/opt/openswarm-metrics-trace/../secret', '/opt/openswarm-metrics-trace/a b'):
            with self.assertRaises(m.Refused):
                m.sender_command(directory, 'a' * 64)
        with self.assertRaises(m.Refused):
            m.sender_command('/opt/openswarm-metrics-trace/owned', 'x' * 64)

    def test_native_and_cadence_required(self):
        m.install(self.viewer)
        for native, interval in ((False, 2), (True, 1)):
            with self.assertRaises(m.Refused):
                self.viewer.Remote('owned-host', '/var/lib/openswarm/owned-run', self.root, interval=interval, native=native)

    def test_local_cli_serves_real_viewer_and_joins_stubbed_transfer(self):
        # Only the transport executable is a stub. The pinned viewer, HTTP
        # endpoint, signal stop and launcher receipt are exercised as processes.
        tap = self.root/'tap'
        tap.mkdir()
        for name in ('osviz.py', 'archiveproxy.py', 'v1proxy.py'):
            shutil.copyfile(VIEWER.parent/name, tap/name)
        binary = self.root/'bin'
        binary.mkdir()
        shim = binary/'rsync'
        shim.write_text('#!/bin/sh\nexit 0\n')
        shim.chmod(0o700)
        source = tap/'osviz.py'
        output = self.root/'attempts.json'
        stderr = (self.root/'viewer.log').open('w+')
        self.addCleanup(stderr.close)
        # Port0 is assigned by the OS. The actual bound address is available by
        # intercepting only the Server log in a source-identical imported module
        # in unit tests; here reserve/release an ephemeral port for the CLI.
        import socket
        with socket.socket() as reserve:
            reserve.bind(('127.0.0.1', 0))
            port = reserve.getsockname()[1]
        child = subprocess.Popen([sys.executable, '-IB', m.__file__, '--viewer-source', str(source),
            '--viewer-sha256', hashlib.sha256(source.read_bytes()).hexdigest(), '--output', str(output),
            '--', 'serve', '--ssh', 'owned-stub', '--native', '--remote-root', '/var/lib/openswarm/owned-run',
            '--port', str(port)], stdout=subprocess.DEVNULL, stderr=stderr,
            env={'PATH': str(binary) + ':/usr/bin:/bin', 'OSVIZ_GHOST_ROOT': str(self.root/'ghost')})
        def cleanup():
            if child.poll() is None:
                child.kill()
            child.wait(timeout=3)
        self.addCleanup(cleanup)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            try:
                conn = http.client.HTTPConnection('127.0.0.1', port, timeout=.2)
                conn.request('GET', '/api/where')
                response = conn.getresponse()
                where = json.loads(response.read())
                conn.close()
                self.assertEqual(response.status, 200)
                self.assertEqual(where['kind'], 'ssh')
                break
            except OSError:
                if child.poll() is not None:
                    stderr.seek(0)
                    self.fail('viewer exited before readiness: ' + stderr.read())
                time.sleep(.01)
        else:
            self.fail('viewer readiness deadline')
        self.assertFalse(output.exists())
        child.send_signal(signal.SIGTERM)
        self.assertEqual(child.wait(timeout=5), 0)
        receipt = json.loads(output.read_text())
        self.assertTrue(receipt['ok'])
        self.assertFalse(receipt['profile'])
        self.assertEqual(len(receipt['mirrors'][0]['records']), 1)


if __name__ == '__main__':
    unittest.main()
