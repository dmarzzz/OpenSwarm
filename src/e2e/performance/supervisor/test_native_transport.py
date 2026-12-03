"""Real local transport processes and adversarial streamed gzip-tar inputs.

The injected child is a benign SSH stand-in, not a native/remote cleanup proof.
Every launched child remains directly owned and is reaped, including failures.
"""

from dataclasses import replace
import gzip
import hashlib
import io
import os
from pathlib import Path
import sys
import tarfile
import tempfile
import time
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.supervisor.native_transport import (
    BoundedSSH, Limits, TarLimits, TransportError, preflight_gzip_tar,
)


CHILD = r'''
import hashlib,os,signal,sys,time
from pathlib import Path
mode,pidfile,payload=sys.argv[1:]
Path(pidfile).write_text(str(os.getpid()))
if mode == 'echo':
    body=sys.stdin.buffer.read()
    print(str(len(body)) + ':' + hashlib.sha256(body).hexdigest())
    print('bounded diagnostic',file=sys.stderr)
elif mode == 'copy':
    with open(payload,'rb') as source:
        while b:=source.read(65536): os.write(1,b)
elif mode in ('stdout','stderr'):
    os.write(1 if mode=='stdout' else 2,b'x'*8192)
    time.sleep(10)
elif mode == 'stall':
    signal.signal(signal.SIGTERM,signal.SIG_IGN)
    time.sleep(10)
elif mode == 'closed-stall':
    os.close(0);os.close(1);os.close(2)
    time.sleep(10)
elif mode == 'close-stdin':
    os.close(0)
    time.sleep(10)
elif mode == 'exit':
    os.write(1,b'partial');os.write(2,b'refused');sys.exit(7)
'''


@unittest.skipUnless(os.name == "posix", "requires POSIX pipes and owned subprocesses")
class TransportTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="perf-transport-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.pid = self.root / "pid"
        self.commands = []
        self.limits = Limits(stdout_bytes=1024, stderr_bytes=512, stdin_bytes=1 << 20,
                             download_bytes=4096, terminate_s=.05, cleanup_s=1)

    def remote(self, mode="echo", *, payload="", seconds=3, limits=None, checker=None):
        def builder(command):
            self.commands.append(command)
            return [sys.executable, "-I", "-c", CHILD, mode, str(self.pid), str(payload)]
        return BoundedSSH(builder, time.monotonic_ns() + int(seconds * 1e9),
                          limits or self.limits, fetch_check=checker)

    def absent(self):
        self.assertTrue(self.pid.is_file(), "transport actually launched")
        with self.assertRaises(ProcessLookupError):
            os.kill(int(self.pid.read_text()), 0)

    def refused(self, call, code):
        with self.assertRaises(TransportError) as raised:
            call()
        self.assertEqual(raised.exception.code, code)
        return raised.exception

    def test_streams_bytes_and_regular_file_stdin_without_logging_them(self):
        secret = b"PRIVATE_INPUT_SENTINEL" * 4096
        source = self.root / "private"
        source.write_bytes(secret)
        source.chmod(0o600)
        result = self.remote().run("trusted command", stdin_path=source)
        self.assertEqual(result.text.strip(), f"{len(secret)}:{hashlib.sha256(secret).hexdigest()}")
        self.assertEqual(result.err, b"bounded diagnostic\n")
        self.assertNotIn("PRIVATE_INPUT", repr(result))
        self.assertEqual(self.commands, ["trusted command"])
        self.absent()
        self.assertEqual(self.remote().run("again", stdin=b"abc").rc, 0)
        self.absent()

    def test_nonzero_exit_preserves_bounded_result_without_retry(self):
        result = self.remote("exit").run("trusted")
        self.assertEqual((result.rc, result.out, result.err), (7, b"partial", b"refused"))
        self.assertEqual(len(self.commands), 1)
        self.absent()

    def test_stdin_mutation_during_admission_refuses_before_launch(self):
        source = self.root / "stdin"
        source.write_bytes(b"first")
        def builder(_):
            source.write_bytes(b"changed")
            return [sys.executable, "-c", "raise SystemExit('must not run')"]
        remote = BoundedSSH(builder, time.monotonic_ns() + 1_000_000_000, self.limits)
        self.refused(lambda: remote.run("trusted", stdin_path=source), "STDIN_FILE_CHANGED")
        self.assertFalse(self.pid.exists())

    def test_each_output_cap_cancels_and_reaps_child(self):
        for stream, cap in (("stdout", 1024), ("stderr", 512)):
            with self.subTest(stream=stream):
                error = self.refused(lambda: self.remote(stream).run("trusted"), stream.upper() + "_LIMIT")
                self.assertEqual(len(getattr(error.result, "out" if stream == "stdout" else "err")), cap)
                self.assertTrue(error.child_reaped)
                self.absent()

    def test_deadline_kills_term_ignoring_child_and_does_not_retry(self):
        started = time.monotonic()
        error = self.refused(lambda: self.remote("stall", seconds=.3).run("trusted"), "DEADLINE_EXPIRED")
        self.assertLess(time.monotonic() - started, 2)
        self.assertTrue(error.child_reaped)
        self.assertEqual(len(self.commands), 1)
        self.absent()

    def test_operation_timeout_is_no_later_than_absolute_deadline(self):
        self.refused(lambda: self.remote("stall").run("trusted", timeout=.2), "DEADLINE_EXPIRED")
        self.absent()

    def test_closed_pipes_do_not_make_a_running_child_complete(self):
        self.refused(lambda: self.remote("closed-stall", seconds=.3).run("trusted"), "DEADLINE_EXPIRED")
        self.absent()

    def test_broken_stdin_never_reports_success(self):
        error = self.refused(lambda: self.remote("close-stdin").run("trusted", stdin=b"x" * (1 << 20)),
                             "STDIN_NOT_CONSUMED")
        self.assertTrue(error.child_reaped)
        self.absent()

    def test_delayed_builder_does_not_dispatch_past_deadline(self):
        def builder(_):
            time.sleep(.08)
            return [sys.executable, "-c", "raise SystemExit('must not run')"]
        remote = BoundedSSH(builder, time.monotonic_ns() + 20_000_000, self.limits)
        self.refused(lambda: remote.run("trusted"), "DEADLINE_EXPIRED")
        self.assertFalse(self.pid.exists())

    def test_oversized_or_nonregular_stdin_refuses_before_launch(self):
        source = self.root / "large"
        source.write_bytes(b"x" * 100)
        remote = self.remote(limits=replace(self.limits, stdin_bytes=99))
        self.refused(lambda: remote.run("trusted", stdin_path=source), "INPUT_FILE_INVALID_OR_TOO_LARGE")
        self.refused(lambda: remote.run("trusted", stdin=b"x" * 100), "STDIN_LIMIT")
        os.mkfifo(self.root / "fifo")
        self.refused(lambda: remote.run("trusted", stdin_path=self.root / "fifo"), "INPUT_FILE_INVALID_OR_TOO_LARGE")
        (self.root / "link").symlink_to(source)
        self.refused(lambda: remote.run("trusted", stdin_path=self.root / "link"), "TRANSPORT_IO_FAILURE")
        self.assertFalse(self.commands)

    def test_preflight_before_success_and_atomic_download(self):
        source = self.root / "remote"
        source.write_bytes(make_tar([(tarfile.TarInfo("record/facts.jsonl"), b"{}\n")]))
        destination = self.root / "evidence.tar.gz"
        checks = []
        def checked(path, deadline):
            self.assertFalse(destination.exists())
            checks.append(preflight_gzip_tar(path, deadline))
        self.assertEqual(self.remote("copy", payload=source, checker=checked).fetch("/remote/a b", destination).rc, 0)
        self.assertEqual(destination.read_bytes(), source.read_bytes())
        self.assertEqual(destination.stat().st_mode & 0o777, 0o600)
        self.assertEqual(checks[0].sha256, hashlib.sha256(source.read_bytes()).hexdigest())
        self.assertEqual(self.commands, ["cat -- '/remote/a b'"])
        self.absent()

    def test_failed_download_keeps_capped_partial_not_destination(self):
        source, destination = self.root / "source", self.root / "evidence.tar.gz"
        source.write_bytes(b"x" * 4097)
        error = self.refused(lambda: self.remote("copy", payload=source).fetch("/remote", destination), "DOWNLOAD_LIMIT")
        self.assertFalse(destination.exists())
        self.assertEqual(error.partial.stat().st_size, 4096)
        self.assertTrue(error.child_reaped)
        self.absent()

    def test_nonzero_or_failed_preflight_never_publishes_download(self):
        destination = self.root / "evidence.tar.gz"
        error = self.refused(lambda: self.remote("exit").fetch("/remote", destination), "DOWNLOAD_COMMAND_FAILED")
        self.assertEqual(error.partial.read_bytes(), b"partial")
        source = self.root / "bad"
        source.write_bytes(b"not gzip")
        error = self.refused(lambda: self.remote("copy", payload=source, checker=preflight_gzip_tar).fetch(
            "/remote", destination), "TAR_INVALID")
        self.assertEqual(error.partial.read_bytes(), b"not gzip")
        self.assertFalse(destination.exists())
        self.absent()

    def test_existing_download_and_tree_copy_refuse(self):
        destination = self.root / "exists"
        destination.write_bytes(b"old evidence")
        remote = self.remote()
        self.refused(lambda: remote.fetch("/remote", destination), "DOWNLOAD_EXISTS")
        self.refused(lambda: remote.push_tree(self.root, "/remote"), "TREE_TRANSFER_UNSUPPORTED_REQUIRE_PINNED_HOST_KIT")
        self.assertEqual(destination.read_bytes(), b"old evidence")
        self.assertFalse(self.commands)

    def test_changed_or_late_download_check_cannot_publish(self):
        source = self.root / "source"
        source.write_bytes(b"original")
        destination = self.root / "download"
        def mutate(path, _deadline):
            path.write_bytes(b"changed")
        self.refused(lambda: self.remote("copy", payload=source, checker=mutate).fetch("/remote", destination),
                     "DOWNLOAD_CHANGED_DURING_CHECK")
        self.assertFalse(destination.exists())
        def delay(_path, _deadline):
            time.sleep(.2)
        self.refused(lambda: self.remote("copy", payload=source, checker=delay, seconds=.15).fetch("/remote", destination),
                     "DEADLINE_EXPIRED")
        self.assertFalse(destination.exists())
        self.absent()

    def test_publication_race_preserves_other_file_and_checked_partial(self):
        source, destination = self.root / "source", self.root / "download"
        source.write_bytes(b"original")
        def compete(_path, _deadline):
            destination.write_bytes(b"other retained evidence")
        error = self.refused(lambda: self.remote("copy", payload=source, checker=compete).fetch("/remote", destination),
                             "DOWNLOAD_DESTINATION_RACE")
        self.assertEqual(destination.read_bytes(), b"other retained evidence")
        self.assertEqual(error.partial.read_bytes(), b"original")
        self.absent()

    def test_checker_exception_is_bounded_and_keeps_partial(self):
        source, destination = self.root / "source", self.root / "download"
        source.write_bytes(b"original")
        def broken(_path, _deadline):
            raise RuntimeError("PRIVATE_INPUT_SENTINEL")
        error = self.refused(lambda: self.remote("copy", payload=source, checker=broken).fetch("/remote", destination),
                             "DOWNLOAD_CHECK_FAILED")
        self.assertNotIn("PRIVATE_INPUT", repr(error))
        self.assertEqual(error.partial.read_bytes(), b"original")
        self.assertFalse(destination.exists())
        self.absent()

    def test_keyboard_interrupt_still_reaps_owned_child(self):
        original = __import__('selectors').DefaultSelector.select
        def interrupt(selector, timeout=None):
            events = original(selector, timeout)
            if self.pid.exists():
                raise KeyboardInterrupt
            return events
        with mock.patch('selectors.DefaultSelector.select', interrupt):
            with self.assertRaises(KeyboardInterrupt):
                self.remote("stall").run("trusted")
        self.absent()


def make_tar(members, format=tarfile.GNU_FORMAT):
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w", format=format) as archive:
        for info, body in members:
            info.size = len(body)
            archive.addfile(info, io.BytesIO(body))
    return gzip.compress(out.getvalue(), mtime=0)


class TarTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="perf-tar-")
        self.addCleanup(self.temp.cleanup)
        self.path = Path(self.temp.name) / "evidence.tar.gz"

    def check(self, payload, limits=TarLimits()):
        self.path.write_bytes(payload)
        return preflight_gzip_tar(self.path, time.monotonic_ns() + 2_000_000_000, limits)

    def refused(self, payload, code, limits=TarLimits()):
        with self.assertRaises(TransportError) as caught:
            self.check(payload, limits)
        self.assertEqual(caught.exception.code, code)
        self.assertNotIn("PRIVATE_MEMBER", str(caught.exception))

    def test_regular_directory_and_gnu_long_name_match_existing_extract(self):
        directory = tarfile.TarInfo("record/")
        directory.type = tarfile.DIRTYPE
        long = "record/" + "a" * 130 + "/facts.jsonl"
        data = make_tar([(directory, b""), (tarfile.TarInfo(long), b"{}\n")])
        result = self.check(data)
        self.assertEqual((result.members, result.file_bytes), (2, 3))
        self.assertEqual(result.sha256, hashlib.sha256(data).hexdigest())
        self.assertEqual(result.compressed_bytes, len(data))
        # Exercise the existing extraction implementation only after preflight.
        sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "host"))
        from oswhost.workflow import safe_extract
        target = self.path.parent / "tree"
        safe_extract(self.path, target)
        self.assertEqual((target / long).read_bytes(), b"{}\n")

    def test_unsafe_paths_and_links_devices_sparse_are_refused(self):
        for name in ("/PRIVATE_MEMBER", "../PRIVATE_MEMBER", "a/../b", "a//b", "a\\b", "a/./b", "a\nb", "C:/bad"):
            self.refused(make_tar([(tarfile.TarInfo(name), b"x")]), "TAR_PATH_REFUSED")
        for kind in (tarfile.SYMTYPE, tarfile.LNKTYPE, tarfile.CHRTYPE, tarfile.BLKTYPE,
                     tarfile.FIFOTYPE, tarfile.GNUTYPE_SPARSE):
            member = tarfile.TarInfo("PRIVATE_MEMBER")
            member.type = kind
            member.linkname = "somewhere"
            self.refused(make_tar([(member, b"")]), "TAR_TYPE_REFUSED")

    def test_duplicate_and_parent_file_conflicts(self):
        for names in (("a", "a"), ("a", "a/b"), ("a/b", "a")):
            self.refused(make_tar([(tarfile.TarInfo(n), b"x") for n in names]), "TAR_PATH_CONFLICT")

    def test_pax_extension_is_refused_before_large_body_allocation(self):
        extension = tarfile.TarInfo("PRIVATE_MEMBER")
        extension.type = tarfile.XHDTYPE
        extension.size = 1 << 30
        self.refused(gzip.compress(extension.tobuf(format=tarfile.GNU_FORMAT)), "TAR_TYPE_REFUSED")

    def test_member_expansion_metadata_and_compressed_limits(self):
        pair = make_tar([(tarfile.TarInfo("a"), b"x"), (tarfile.TarInfo("b"), b"x")])
        self.refused(pair, "TAR_MEMBER_LIMIT", replace(TarLimits(), members=1))
        self.refused(pair, "TAR_EXPANDED_LIMIT", replace(TarLimits(), expanded_bytes=1024))
        self.refused(pair, "TAR_METADATA_LIMIT", replace(TarLimits(), metadata_bytes=100))
        self.refused(pair, "INPUT_FILE_INVALID_OR_TOO_LARGE", replace(TarLimits(), compressed_bytes=len(pair)-1))
        self.refused(make_tar([(tarfile.TarInfo("a"), b"x" * 100)]), "TAR_MEMBER_SIZE", replace(TarLimits(), file_bytes=99))

    def test_crc_truncation_checksum_and_nonzero_tail(self):
        valid = make_tar([(tarfile.TarInfo("a"), b"x")])
        self.refused(valid[:-5], "TAR_INVALID")
        crc = bytearray(valid)
        crc[-8] ^= 1
        self.refused(bytes(crc), "TAR_INVALID")
        raw = bytearray(gzip.decompress(valid))
        raw[0] ^= 1
        self.refused(gzip.compress(raw), "TAR_INVALID")
        self.refused(gzip.compress(gzip.decompress(valid) + b"hidden"), "TAR_TRAILING_DATA")
        self.refused(gzip.compress(gzip.decompress(valid)[:512]), "TAR_TRUNCATED")

    def test_expired_preflight_does_not_read(self):
        self.path.write_bytes(b"not gzip")
        with self.assertRaises(TransportError) as raised:
            preflight_gzip_tar(self.path, time.monotonic_ns() - 1)
        self.assertEqual(raised.exception.code, "DEADLINE_EXPIRED")


if __name__ == "__main__":
    unittest.main()
