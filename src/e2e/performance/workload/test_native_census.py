"""Portable captured-proc checks; actual Linux census proof is retained separately."""
from __future__ import annotations

import os
from pathlib import Path
import tempfile
import time
import unittest
from unittest.mock import patch

import native_census as census


def process(root, pid=123, uid=2006, birth=900):
    path = root / str(pid)
    path.mkdir()
    # stat fields 3..22: state plus 18 intervening fields, then starttime.
    (path / "stat").write_text(f"{pid} (fixture (name)) S " + "0 " * 18 + str(birth) + "\n")
    (path / "status").write_text(f"Name:\tfixture\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n")
    (path / "cgroup").write_text("0::/user.slice/user-2006.slice\n")
    return path


class CensusTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.proc = self.root / "proc"
        self.proc.mkdir()
        self.roles = {"coordinator": 2006, "observer": 2007}

    def scan(self):
        return census.scan_processes(self.proc, self.roles, time.monotonic_ns() + 1_000_000_000)

    def test_selected_roles_and_absence(self):
        process(self.proc)
        process(self.proc, 124, 2007)
        other = process(self.proc, 125, 0)
        # Unselected processes expose no cgroup/command detail.
        (other / "cgroup").unlink()
        rows, count = self.scan()
        self.assertEqual(count, 3)
        self.assertEqual([(r["pid"], r["roles"]) for r in rows],
                         [(123, ["coordinator"]), (124, ["observer"])])
        rows, count = census.scan_processes(self.proc, {"coordinator": 3000, "observer": 3001},
                                             time.monotonic_ns() + 1_000_000_000)
        self.assertEqual((rows, count), ([], 3))

    def test_selected_pid_reuse_and_uid_change_refuse(self):
        directory = process(self.proc)
        original = census._read
        for changed_path, changed in (("stat", b"123 (fixture) S " + b"0 " * 18 + b"901"),
                                      ("status", b"Uid:\t0\t0\t0\t0\n")):
            calls = 0
            def read(path, limit=census.MAX_READ):
                nonlocal calls
                raw, info = original(path, limit)
                if path == directory / changed_path:
                    calls += 1
                    if calls == 2:
                        raw = changed
                return raw, info
            with self.subTest(path=changed_path), patch.object(census, "_read", side_effect=read):
                with self.assertRaisesRegex(census.CensusError, "PROCESS_IDENTITY_CHANGED"):
                    self.scan()

    def test_missing_symlink_and_invalid_fields_are_unknown(self):
        directory = process(self.proc)
        (directory / "status").unlink()
        with self.assertRaises(FileNotFoundError):
            self.scan()
        (directory / "status").symlink_to(directory / "cgroup")
        with self.assertRaises(OSError):
            self.scan()
        (directory / "status").unlink()
        (directory / "status").write_text("Uid: 2006 2006 2006\n")
        with self.assertRaisesRegex(census.CensusError, "INVALID_UIDS"):
            self.scan()

    def test_enumeration_and_time_bounds_refuse(self):
        process(self.proc)
        with patch.object(census, "MAX_PIDS", 0), self.assertRaisesRegex(census.CensusError, "PID_CENSUS_BOUND"):
            self.scan()
        with self.assertRaisesRegex(census.CensusError, "PID_CENSUS_BOUND"):
            census.scan_processes(self.proc, self.roles, time.monotonic_ns() - 1)

    def test_selected_output_bound_refuses(self):
        process(self.proc)
        with patch.object(census, "MAX_MATCHES", 0), self.assertRaisesRegex(census.CensusError, "CENSUS_OUTPUT_BOUND"):
            self.scan()

    def test_read_actual_bytes_bound(self):
        path = self.root / "large"
        path.write_bytes(b"0123456789")
        with self.assertRaisesRegex(census.CensusError, "UNSAFE_FILE"):
            census._read(path, 9)

    def test_fresh_key_empty_and_absence_rules(self):
        # Portable mechanics only: use actual files with simulated protected root
        # ownership. Real root-owned paths are separately exercised on Linux.
        actual = os.fstat
        def protected(fd):
            info = actual(fd)
            fields = list(info)
            fields[0] &= ~0o022
            fields[4] = 0
            return os.stat_result(fields)
        key = self.root / "controller.authorized_keys"
        with patch.object(census.os, "fstat", side_effect=protected):
            self.assertTrue(census.controller_keys_empty(key)["controllerKeysEmpty"])
            key.write_bytes(b"")
            self.assertTrue(census.controller_keys_empty(key)["controllerKeysEmpty"])
            key.write_bytes(b"\n")
            self.assertFalse(census.controller_keys_empty(key)["controllerKeysEmpty"])
            key.unlink()
            key.symlink_to(self.root / "absent")
            with self.assertRaises(OSError):
                census.controller_keys_empty(key)
            with self.assertRaises(FileNotFoundError):
                census.controller_keys_empty(self.root / "missing-parent/key")

    def test_untrusted_parent_and_file_refuse(self):
        actual = os.fstat
        def foreign(fd):
            fields = list(actual(fd))
            fields[4] = 999
            return os.stat_result(fields)
        with patch.object(census.os, "fstat", side_effect=foreign):
            with self.assertRaisesRegex(census.CensusError, "KEY_PARENT_UNTRUSTED"):
                census.controller_keys_empty(self.root / "key")
