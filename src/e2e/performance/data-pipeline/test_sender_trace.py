"""Bounded sender protocol, cancellation and frozen command contract tests."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest

spec = importlib.util.spec_from_file_location('sender_trace', Path(__file__).with_name('sender_trace.py'))
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


class Contracts(unittest.TestCase):
    def test_exact_readonly_sender_command(self):
        root = '/var/lib/openswarm/owned-test'
        expected = ['--server', '--sender', '-r', '-t', '-z', '.', root + '/']
        m.validate_sender(expected.copy(), root, expected)
        for changed in (expected + ['--remove-source-files'],
                        ['--server', '-r', '.', root + '/'],
                        expected[:-1] + ['/other/'],
                        ['--server', '--sender', '-rtz', '.', root + '/']):
            with self.subTest(changed=changed), self.assertRaises(m.Refused):
                m.validate_sender(changed, root, expected)
        for flag in ('--remove-source-files', '--daemon', '--files-from=/private', '-e', '-s'):
            unsafe = ['--server', '--sender', flag, '.', root + '/']
            with self.subTest(flag=flag), self.assertRaisesRegex(m.Refused, '^sender flag refused$'):
                m.validate_sender(unsafe, root, unsafe)

    def test_pin_rejects_changed_bytes_symlink_writable_and_oversize(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            path = root/'source'
            path.write_bytes(b'owned-source')
            digest = hashlib.sha256(path.read_bytes()).hexdigest()
            self.assertEqual(m.read_pinned(path, digest, 64), b'owned-source')
            with self.assertRaisesRegex(m.Refused, '^source digest mismatch$'):
                m.read_pinned(path, '0' * 64, 64)
            with self.assertRaises(m.Refused):
                m.read_pinned(path, digest, 1)
            link = root/'link'
            link.symlink_to(path)
            with self.assertRaises(OSError):
                m.read_pinned(link, digest, 64)
            path.chmod(0o666)
            with self.assertRaises(m.Refused):
                m.read_pinned(path, digest, 64)

    def test_child_exit_cpu_identity_and_reaping(self):
        row = m.run_child([sys.executable, '-IB', '-c', 'sum(range(100000));raise SystemExit(7)'])
        self.assertEqual(row[8:], (7, 0))
        self.assertGreater(row[0], 0)
        self.assertLessEqual(row[1], row[2])
        self.assertGreater(row[3] + row[4], 0)
        with self.assertRaises(ChildProcessError):
            os.waitpid(row[0], os.WNOHANG)

    def test_child_deadline_kills_and_reaps_only_owned_group(self):
        previous = {sig: signal.getsignal(sig) for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP)}
        row = m.run_child([sys.executable, '-IB', '-c', 'import time;time.sleep(30)'], timeout=.05)
        self.assertEqual(row[8:], (124, 1))
        self.assertLess(row[2] - row[1], 2_000_000_000)
        with self.assertRaises(ProcessLookupError):
            os.kill(row[0], 0)
        with self.assertRaises(ChildProcessError):
            os.waitpid(row[0], os.WNOHANG)
        for sig, handler in previous.items():
            self.assertEqual(signal.getsignal(sig), handler)

    def test_spawn_failure_restores_handlers(self):
        previous = {sig: signal.getsignal(sig) for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP)}
        with self.assertRaises(FileNotFoundError):
            m.run_child(['/nonexistent/owned-test'])
        for sig, handler in previous.items():
            self.assertEqual(signal.getsignal(sig), handler)


class Collector(unittest.TestCase):
    def setUp(self):
        # Darwin Unix sockets have a short path limit; /tmp resolves to /private/tmp.
        self.tmp = tempfile.TemporaryDirectory(prefix='osw-sender-', dir='/tmp')
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name).resolve()

    def start(self, capacity=4, seconds=10):
        child = subprocess.Popen([sys.executable, '-IB', m.__file__, 'collect',
            '--directory', str(self.root), '--capacity', str(capacity),
            '--max-seconds', str(seconds)], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        def cleanup():
            if child.poll() is None:
                child.kill()
            child.communicate(timeout=3)
        self.addCleanup(cleanup)
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            try:
                ready = json.loads((self.root/'ready.json').read_text())
                self.assertEqual(ready['pid'], child.pid)
                return child
            except (FileNotFoundError, json.JSONDecodeError):
                if child.poll() is not None:
                    self.fail(f'collector exited before ready: {child.communicate()}')
                time.sleep(.005)
        self.fail('collector readiness deadline')

    def connect(self):
        connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        connection.settimeout(2)
        connection.connect(str(self.root/'sender.sock'))
        self.addCleanup(connection.close)
        return connection

    def record(self, connection, *, bad_time=False):
        connection.sendall(b'S')
        self.assertEqual(m.receive(connection, 1), b'Y')
        now = time.monotonic_ns()
        row = (os.getpid(), 0 if bad_time else now, now, 12, 13, 14, 0, 0, 0, 0)
        raw = m.PACKET.pack(*row)
        # Exercise partial stream frames without assuming one recv per send.
        connection.sendall(raw[:7])
        connection.sendall(raw[7:])
        if not bad_time:
            self.assertEqual(m.receive(connection, 1), b'Y')
        return row

    def finish(self, child, *, stop=True):
        if stop:
            child.send_signal(signal.SIGTERM)
        stdout, stderr = child.communicate(timeout=3)
        self.assertEqual((stdout, stderr), (b'', b''))
        self.assertFalse((self.root/'sender.sock').exists())
        self.assertEqual((self.root/'trace.json').stat().st_mode & 0o777, 0o600)
        return json.loads((self.root/'trace.json').read_text())

    def test_exact_records_fixed_storage_no_live_evidence_writes(self):
        child = self.start(capacity=3)
        expected = []
        for _ in range(3):
            with self.connect() as connection:
                expected.append(dict(zip(m.FIELDS, self.record(connection), strict=True)))
            self.assertFalse((self.root/'trace.json').exists())
        receipt = self.finish(child)
        self.assertEqual(child.returncode, 0)
        self.assertTrue(receipt['ok'])
        self.assertEqual(receipt['records'], expected)
        self.assertEqual((receipt['admitted'], receipt['completed']), (3, 3))
        self.assertEqual(receipt['storage_bytes'], 3 * len(m.FIELDS) * 8)

    def test_overflow_refuses_admission_and_invalidates_all_evidence(self):
        child = self.start(capacity=1)
        with self.connect() as connection:
            self.record(connection)
        with self.connect() as connection:
            connection.sendall(b'S')
            self.assertEqual(connection.recv(1), b'')
        receipt = self.finish(child, stop=False)
        self.assertEqual(child.returncode, 2)
        self.assertFalse(receipt['ok'])
        self.assertEqual((receipt['admitted'], receipt['completed']), (2, 1))

    def test_missing_completion_cannot_be_silently_dropped(self):
        child = self.start()
        with self.connect() as connection:
            connection.sendall(b'S')
            self.assertEqual(m.receive(connection, 1), b'Y')
        receipt = self.finish(child, stop=False)
        self.assertEqual(child.returncode, 2)
        self.assertFalse(receipt['ok'])
        self.assertEqual((receipt['admitted'], receipt['completed']), (1, 0))

    def test_timestamp_before_admission_refused(self):
        child = self.start()
        with self.connect() as connection:
            self.record(connection, bad_time=True)
            self.assertEqual(connection.recv(1), b'')
        receipt = self.finish(child, stop=False)
        self.assertEqual(child.returncode, 2)
        self.assertEqual(receipt['completed'], 0)

    def test_signal_during_transaction_is_failed_and_bounded(self):
        child = self.start()
        connection = self.connect()
        connection.sendall(b'S')
        self.assertEqual(m.receive(connection, 1), b'Y')
        receipt = self.finish(child)
        self.assertEqual(child.returncode, 2)
        self.assertFalse(receipt['ok'])
        self.assertEqual(receipt['admitted'], 1)
        self.assertEqual(receipt['completed'], 0)

    def test_deadline_is_not_clean_stop(self):
        child = self.start(seconds=.1)
        receipt = self.finish(child, stop=False)
        self.assertEqual(child.returncode, 2)
        self.assertFalse(receipt['ok'])


if __name__ == '__main__':
    unittest.main()
