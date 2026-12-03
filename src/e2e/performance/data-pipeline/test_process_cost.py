"""Accounting calibration and owned-process cleanup, with real Linux children."""

import importlib.util
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "process_cost", Path(__file__).with_name("process_cost.py")
)
cost = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cost)

CALIBRATE = r"""
import json,os,sys
def snapshot():
    with open('/proc/self/io','rb') as f: raw=f.read()
    return raw,dict((k,int(v)) for k,v in (line.split(':') for line in raw.decode().splitlines()))
fd=os.open('/dev/zero',os.O_RDONLY)
remaining=int(sys.argv[1])
descendant = len(sys.argv) > 2
if descendant:
    reader,writer=os.pipe()
pid = os.fork() if descendant else 0
if pid:
    os.close(reader)
    before_raw,before=snapshot()
    os.write(writer,b'x')
    os.close(writer)
    os.waitpid(pid, 0)
    remaining=0
elif descendant:
    os.close(writer)
    assert os.read(reader,1)==b'x'
    os.close(reader)
else:
    before_raw,before=snapshot()
while remaining:
    data=os.read(fd,min(65536,remaining))
    assert data
    remaining-=len(data)
os.close(fd)
if descendant and not pid:
    os._exit(0)
after_raw,after=snapshot()
assert after['rchar']-before['rchar']==int(sys.argv[1])+len(before_raw)+int(descendant)
result={'expected_terminal_rchar':after['rchar']+len(after_raw),'read_bytes':int(sys.argv[1])}
os.write(1,json.dumps(result).encode())
os._exit(0)
"""


class ParseTests(unittest.TestCase):
    def test_exact_counter_fields_and_integers(self):
        valid = b"".join(f"{key}: 123\n".encode() for key in sorted(cost.IO_FIELDS))
        self.assertEqual(cost.parse_io(valid), dict.fromkeys(cost.IO_FIELDS, 123))
        for raw in (
            b"",
            valid + b"rchar: 2\n",
            valid.replace(b"rchar: 123", b"rchar: -1"),
            valid + b"unknown: 3\n",
            valid.replace(b"rchar: 123", b"rchar: 1.5"),
            b"x" * 4097,
        ):
            with self.subTest(raw=raw[:80]), self.assertRaises(ValueError):
                cost.parse_io(raw)


@unittest.skipUnless(sys.platform == "linux", "requires real Linux /proc and waitid")
class LinuxAccountingTests(unittest.TestCase):
    def run_child(self, script, *args, timeout=5):
        with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
            result = cost.measure(
                [sys.executable, "-IB", "-c", script, *args],
                stdout=out,
                stderr=err,
                timeout=timeout,
            )
            out.seek(0)
            err.seek(0)
            return result, out.read(), err.read()

    def test_terminal_counters_match_child_report_exactly(self):
        for size in (0, 1 << 20, 8 << 20):
            with self.subTest(size=size):
                result, raw, err = self.run_child(CALIBRATE, str(size))
                self.assertEqual((result["returncode"], err), (0, b""))
                self.assertEqual(result["io"]["rchar"], json.loads(raw)["expected_terminal_rchar"])
                self.assertFalse(result["timed_out"] or result["interrupted"])
                with self.assertRaises(ProcessLookupError):
                    os.kill(result["pid"], 0)

    def test_nonzero_exit_keeps_counters_and_status(self):
        result, _, _ = self.run_child("import os;os._exit(7)")
        self.assertEqual(result["returncode"], 7)
        self.assertEqual(result["io"].keys(), cost.IO_FIELDS)

    def test_waited_for_descendant_reads_are_included(self):
        result, raw, err = self.run_child(CALIBRATE, str(8 << 20), "fork")
        self.assertEqual((result["returncode"], err), (0, b""))
        self.assertEqual(result["io"]["rchar"], json.loads(raw)["expected_terminal_rchar"])

    def test_late_terminal_observation_is_timed_out(self):
        original = cost.os.waitid

        def delayed(*args):
            result = original(*args)
            if result is not None:
                time.sleep(0.1)
            return result

        with patch.object(cost.os, "waitid", side_effect=delayed):
            result, _, _ = self.run_child("pass", timeout=0.08)
        self.assertTrue(result["timed_out"])

    def test_sigterm_interrupt_restores_handlers(self):
        previous = {
            sig: signal.getsignal(sig) for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP)
        }
        with tempfile.TemporaryDirectory() as root:
            ready = Path(root) / "ready"
            cancel = threading.Event()

            def interrupt():
                deadline = time.monotonic() + 3
                while not cancel.wait(0.01) and time.monotonic() < deadline:
                    if ready.exists():
                        os.kill(os.getpid(), signal.SIGTERM)
                        return

            thread = threading.Thread(target=interrupt)
            thread.start()
            try:
                result, _, _ = self.run_child(
                    "import pathlib,sys,time;pathlib.Path(sys.argv[1]).touch();time.sleep(30)",
                    str(ready),
                )
            finally:
                cancel.set()
                thread.join()
        self.assertTrue(result["interrupted"])
        self.assertFalse(result["timed_out"])
        self.assertEqual(result["returncode"], -9)
        self.assertEqual(previous, {sig: signal.getsignal(sig) for sig in previous})

    def test_timeout_stops_live_descendant(self):
        with tempfile.TemporaryDirectory() as root:
            ready = Path(root) / "descendant"
            result, _, _ = self.run_child(
                "import os,pathlib,sys,time;pid=os.fork();"
                "pathlib.Path(sys.argv[1]).write_text(str(pid)) if pid else None;time.sleep(30)",
                str(ready),
                timeout=0.5,
            )
            pid = int(ready.read_text())
            self.assertTrue(result["timed_out"])
            with self.assertRaises(ProcessLookupError):
                os.kill(result["pid"], 0)
            deadline = time.monotonic() + 2
            while True:
                try:
                    state = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0]
                except FileNotFoundError:
                    break
                if state == "Z":
                    break  # Killed, awaiting its new parent's reap.
                self.assertLess(time.monotonic(), deadline, "descendant remains running")
                time.sleep(0.01)

    def test_timeout_kills_and_reaps_owned_child(self):
        result, _, _ = self.run_child("import time;time.sleep(30)", timeout=0.05)
        self.assertTrue(result["timed_out"])
        self.assertEqual(result["returncode"], -9)
        with self.assertRaises(ProcessLookupError):
            os.kill(result["pid"], 0)

    def test_parse_failure_still_reaps_child(self):
        pids = []
        original = subprocess.Popen

        def launch(*args, **kwargs):
            child = original(*args, **kwargs)
            pids.append(child.pid)
            return child

        with (
            patch.object(cost.subprocess, "Popen", side_effect=launch),
            patch.object(cost, "parse_io", side_effect=ValueError("invalid")),
        ):
            with self.assertRaisesRegex(ValueError, "invalid"):
                self.run_child("pass")
        self.assertEqual(len(pids), 1)
        with self.assertRaises(ProcessLookupError):
            os.kill(pids[0], 0)


if __name__ == "__main__":
    unittest.main()
