"""Kernel mechanisms have opt-in Linux tests; portable fixtures prove no host cleanup."""

from __future__ import annotations

import contextlib
import hashlib
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from performance.supervisor import native_worker as worker

SCRIPT = Path(worker.__file__).resolve()


class ControlTests(unittest.TestCase):
    def test_json_byte_depth_duplicate_and_nonfinite_bounds(self):
        for value in (
            b"{}" * 32769,
            b"[" * 17 + b"0" + b"]" * 17,
            b'{"x":1,"\\u0078":2}',
            b'{"x":NaN}',
        ):
            with self.assertRaises(worker.Refusal):
                worker.parse(value)
        self.assertEqual(worker.parse(b'{"x":"[[[\\"{{{"}'), {"x": '[[["{{{'})

    def test_descriptor_has_its_separate_product_bound(self):
        exact = b'{"payload":"' + b"x" * (worker.MAX_DESCRIPTOR - 14) + b'"}'
        self.assertEqual(len(exact), worker.MAX_DESCRIPTOR)
        self.assertEqual(
            len(worker.parse(exact, worker.MAX_DESCRIPTOR)["payload"]), worker.MAX_DESCRIPTOR - 14
        )
        with self.assertRaisesRegex(worker.Refusal, "JSON_BOUND"):
            worker.parse(exact)
        with self.assertRaisesRegex(worker.Refusal, "JSON_BOUND"):
            worker.parse(exact + b" ", worker.MAX_DESCRIPTOR)

    def test_opaque_process_comm_and_exact_birth(self):
        raw = b"12 (a)\xff z) S " + b"0 " * 18 + b"12345 0\n"
        self.assertEqual(worker.process_birth(raw), 12345)
        with self.assertRaises(worker.Refusal):
            worker.process_birth(raw.replace(b"12345", b"12x"))

    def test_late_child_gate_never_execs(self):
        state = {"mode": "workload", "failure": None, "heartbeat_ns": 0}
        config = {"deadline_ns": 10**12, "heartbeat_ms": 1000000}
        with (
            mock.patch.object(worker, "locked", lambda _: contextlib.nullcontext()),
            mock.patch.object(worker, "load", return_value=(config, state)),
            mock.patch.object(worker, "owner_alive"),
            mock.patch.object(worker.os, "open", return_value=123),
            mock.patch.object(worker.os, "close"),
            mock.patch.object(worker.os, "write"),
            mock.patch.object(worker.os, "read", return_value=b"G"),
            mock.patch.object(worker, "now_ns", return_value=51),
            mock.patch.object(worker.os, "execve") as dispatch,
        ):
            with self.assertRaisesRegex(worker.Refusal, "COMMAND_DEADLINE"):
                worker.child(
                    Path("/unused"), "token", Path("/workload-one"), 123, False, 50, "echo no"
                )
            dispatch.assert_not_called()

    def test_stale_boot_never_opens_or_signals_pid(self):
        with (
            mock.patch.object(worker, "boot_id", return_value="current"),
            mock.patch.object(worker.os, "pidfd_open", create=True) as opened,
        ):
            with self.assertRaisesRegex(worker.Refusal, "STALE_BOOT"):
                worker.signal_identity({"pid": 123, "boot": "prior"}, signal.SIGTERM)
            opened.assert_not_called()

    def test_expired_cleanup_does_not_launch_probe(self):
        with (
            mock.patch.object(worker, "now_ns", return_value=50),
            mock.patch.object(worker, "capture") as capture,
        ):
            result = worker.cleanup_readback({}, 49)
            self.assertFalse(result["available"])
            capture.assert_not_called()

    def test_revoked_marker_closes_workload_even_if_state_write_was_uncertain(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            worker.save(root / "config.json", {"boot": "boot", "token": "a"}, new=True)
            worker.save(
                root / "state.json",
                {"mode": "workload", "failure": None, "heartbeat_ns": 1},
                new=True,
            )
            (root / "revoked.json").write_bytes(b"{")
            with mock.patch.object(worker, "boot_id", return_value="boot"):
                config, state = worker.load(root, "a")
            with self.assertRaisesRegex(worker.Refusal, "WORKLOAD_CLOSED"):
                worker.gate(config, state)

    def test_cli_invalid_lane_and_argument_count_fail_bounded(self):
        for args in (["exec"], ["exec", "/unused", "token", "1", "misspelled", "true"]):
            result = subprocess.run(
                [sys.executable, "-IB", str(SCRIPT), *args], capture_output=True, timeout=3
            )
            self.assertEqual(result.returncode, 125)
            self.assertEqual(
                result.stderr, b"native-worker: control operation failed; claim retained\n"
            )

    def test_torn_owner_records_do_not_skip_remaining_cleanup(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for number in ("001", "002"):
                target = root / "commands" / number
                target.mkdir(parents=True)
                worker.save(
                    target / "group.json", {"controller": False, "retention": False}, new=True
                )
            (root / "commands/001/owner.json").write_bytes(b"{")
            (root / "commands/001/wrapper.json").write_bytes(b"{")
            worker.save(
                root / "commands/002/owner.json",
                {"process": {}, "controller": False, "retention": False},
                new=True,
            )
            state = {"mode": "retention", "failure": "ORIGINAL", "retention_deadline_ns": 100}
            with (
                mock.patch.object(worker, "locked", lambda _: contextlib.nullcontext()),
                mock.patch.object(worker, "load", return_value=({}, state)),
                mock.patch.object(worker, "enter_retention"),
                mock.patch.object(worker, "signal_identity", return_value="sent") as signal,
                mock.patch.object(worker, "kill_group", return_value="killed") as kill,
                mock.patch.object(worker, "helper_shutdown", return_value="sent") as helper,
                mock.patch.object(worker, "cleanup_readback", return_value={"available": False}),
            ):
                worker.cancel_owned(root, "token")
                self.assertEqual(signal.call_count, 1)
                self.assertEqual(kill.call_count, 2)
                helper.assert_called_once()
            receipt = worker.parse(worker.read(root / "cancellation.json"))
            self.assertEqual(receipt["failure"], "ORIGINAL")
            self.assertFalse(receipt["host_reusable"])

    def test_final_stop_continues_after_state_or_cancellation_failure(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            worker.save(root / "config.json", {"token": "token", "boot": "boot"}, new=True)
            target = root / "commands/001"
            target.mkdir(parents=True)
            worker.save(target / "group.json", {}, new=True)
            with (
                mock.patch.object(worker, "boot_id", return_value="boot"),
                mock.patch.object(worker, "locked", lambda _: contextlib.nullcontext()),
                mock.patch.object(worker, "load", side_effect=worker.Refusal("INVALID_JSON")),
                mock.patch.object(worker, "kill_group", return_value="killed") as kill,
                mock.patch.object(worker, "helper_shutdown", return_value="sent") as helper,
            ):
                worker.final_stop(root, "token")
                kill.assert_called_once()
                helper.assert_called_once()
            receipt = worker.parse(worker.read(root / "final-stop.json"))
            self.assertEqual(receipt["cancellation"], "unavailable")
            self.assertFalse(receipt["host_reusable"])


LINUX = sys.platform == "linux" and os.environ.get("PERF_NATIVE_LINUX") == "1"


@unittest.skipUnless(LINUX, "requires explicit owned Linux cgroup test environment")
class LinuxControlTests(unittest.TestCase):
    def setUp(self):
        worker.prerequisites()
        self.temp = tempfile.TemporaryDirectory(prefix="perf-native-kernel-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.root.chmod(0o700)
        self.claim = self.root / "claim"
        self.token = os.urandom(32).hex()
        self.processes = []
        self.addCleanup(self.cleanup)

    def cleanup(self):
        if self.claim.exists() and (self.claim / "config.json").exists():
            with contextlib.suppress(Exception):
                worker.final_stop(self.claim, self.token)
        for process in self.processes:
            if process.poll() is None:
                process.terminate()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=3)
            for stream in (process.stdout, process.stderr):
                if stream:
                    stream.close()
        if self.claim.exists():
            for path in (self.claim / "commands").glob("*/group.json"):
                with contextlib.suppress(Exception):
                    Path(worker.parse(worker.read(path))["cgroup"]).rmdir()

    def start(self, ttl_ms=1000, heartbeat_ms=10000, retention_ms=2000):
        config = {
            "host": "owned-linux",
            "lease": "lease",
            "trial": "trial",
            "run": "test-run",
            "token": self.token,
            "boot": worker.boot_id(),
            "host_key_sha256": "a" * 64,
            "config_sha256": "b" * 64,
            "manifest_sha256": "c" * 64,
            "cleanup_sha256": hashlib.sha256(b"absent").hexdigest(),
            "deadline_ns": worker.now_ns() + ttl_ms * 1000000,
            "retention_ms": retention_ms,
            "heartbeat_ms": heartbeat_ms,
            "output_bytes": 65536,
            "download_bytes": 1048576,
            "file_bytes": 1048576,
        }
        worker.claim_host(self.claim, config)
        self.watcher = subprocess.Popen(
            [sys.executable, "-IB", str(SCRIPT), "watch", str(self.claim), self.token],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        self.processes.append(self.watcher)
        deadline = time.monotonic() + 2
        while not (self.claim / "owner.json").exists() and time.monotonic() < deadline:
            time.sleep(0.005)
        self.assertTrue((self.claim / "owner.json").exists())
        return config

    def command(self, command, timeout_ms=10000, lane="workload"):
        process = subprocess.Popen(
            [
                sys.executable,
                "-IB",
                str(SCRIPT),
                "exec",
                str(self.claim),
                self.token,
                str(timeout_ms),
                lane,
                command,
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        self.processes.append(process)
        return process

    def finish(self, process):
        out, err = process.communicate(timeout=8)
        return process.returncode, out, err

    def test_owned_cgroup_tree_ttl_retention_and_no_renewal(self):
        self.start(ttl_ms=2000, retention_ms=2000)
        command = f'exec {sys.executable} -c \'import subprocess,time; subprocess.Popen(["sleep","30"]); print("started",flush=True); time.sleep(30)\''
        code, out, _ = self.finish(self.command(command))
        self.assertNotEqual(code, 0)
        self.assertIn(b"started", out)
        config, state = worker.load(self.claim, self.token)
        self.assertEqual(state["mode"], "retention")
        self.assertEqual(state["failure"], "WORKLOAD_TTL_EXPIRED")
        with self.assertRaises(worker.Refusal):
            worker.heartbeat(self.claim, self.token)
        self.assertNotEqual(self.finish(self.command("echo forbidden"))[0], 0)
        self.assertEqual(
            self.finish(self.command("printf retained", lane="retention"))[:2], (0, b"retained")
        )
        self.watcher.wait(timeout=5)
        self.assertNotEqual(self.finish(self.command("echo too-late", lane="retention"))[0], 0)
        self.assertTrue(self.claim.exists())
        for record in (self.claim / "commands").glob("*/group.json"):
            group = Path(worker.parse(worker.read(record))["cgroup"])
            self.assertFalse(group.exists() and (group / "cgroup.procs").read_text().strip())

    def test_heartbeat_loss_revokes_live_command(self):
        self.start(ttl_ms=5000, heartbeat_ms=1000)
        code, out, _ = self.finish(self.command("printf started; exec sleep 30"))
        self.assertEqual(out, b"started")
        self.assertNotEqual(code, 0)
        self.assertEqual(worker.load(self.claim, self.token)[1]["failure"], "SUPERVISOR_LOST")

    def test_lost_launcher_ack_stays_owned_until_ttl(self):
        self.start(ttl_ms=2000)
        process = self.command("exec sleep 30")
        deadline = time.monotonic() + 1
        while (
            not list((self.claim / "commands").glob("*/owner.json")) and time.monotonic() < deadline
        ):
            time.sleep(0.005)
        self.assertTrue(list((self.claim / "commands").glob("*/owner.json")))
        process.kill()
        process.wait(timeout=2)
        self.watcher.wait(timeout=5)
        self.assertEqual(worker.load(self.claim, self.token)[1]["failure"], "WORKLOAD_TTL_EXPIRED")
        for record in (self.claim / "commands").glob("*/group.json"):
            group = Path(worker.parse(worker.read(record))["cgroup"])
            self.assertFalse(group.exists() and (group / "cgroup.procs").read_text().strip())
        self.assertTrue(self.claim.exists())

    def test_stale_birth_and_replaced_cgroup_never_cancel_other_owner(self):
        self.start(ttl_ms=5000)
        child = subprocess.Popen(["sleep", "30"])
        self.processes.append(child)
        fd = os.pidfd_open(child.pid)
        try:
            record = worker.identity(child.pid)
        finally:
            os.close(fd)
        record["start_ticks"] += 1
        with self.assertRaisesRegex(worker.Refusal, "STALE_PROCESS"):
            worker.signal_identity(record, signal.SIGTERM)
        self.assertIsNone(child.poll())
        group = Path("/sys/fs/cgroup") / ("test-" + self.token[:16])
        group.mkdir()
        found = group.stat()
        record = {"cgroup": str(group), "cgroup_dev": found.st_dev, "cgroup_ino": found.st_ino}
        group.rmdir()
        group.mkdir()
        try:
            self.assertNotEqual(group.stat().st_ino, record["cgroup_ino"])
            with self.assertRaisesRegex(worker.Refusal, "STALE_CGROUP"):
                worker.kill_group(record)
        finally:
            group.rmdir()

    def test_prep_failure_enters_retention_and_preserves_original_exception(self):
        self.start(ttl_ms=5000)
        original = OSError("injected owned pipe failure")
        with (
            mock.patch.object(worker.os, "pipe", side_effect=original),
            mock.patch.object(worker, "kill_group", side_effect=OSError("cleanup failure")),
        ):
            with self.assertRaises(OSError) as raised:
                worker.execute(self.claim, self.token, "true", 1000)
        self.assertIs(raised.exception, original)
        self.assertEqual(worker.load(self.claim, self.token)[1]["failure"], "COMMAND_INTERRUPTED")
        result = worker.parse(worker.read(self.claim / "commands/001/result.json"))
        self.assertEqual(result["failure"], "COMMAND_INTERRUPTED")

    def test_overflow_revokes_work_but_download_has_its_separate_ceiling(self):
        self.start(ttl_ms=5000)
        command = f"exec {sys.executable} -c 'import os; os.write(1,b\"x\"*131072)'"
        code, output, _ = self.finish(self.command(command))
        self.assertNotEqual(code, 0)
        self.assertLessEqual(len(output), 65536)
        self.assertEqual(worker.load(self.claim, self.token)[1]["failure"], "COMMAND_OUTPUT_BOUND")
        code, output, _ = self.finish(self.command(command, lane="download"))
        self.assertEqual(code, 0)
        self.assertEqual(output, b"x" * 131072)
        self.assertEqual(worker.load(self.claim, self.token)[1]["failure"], "COMMAND_OUTPUT_BOUND")

    def test_live_command_detects_dead_owner_and_preserves_claim(self):
        self.start(ttl_ms=5000)
        process = self.command("exec sleep 30")
        deadline = time.monotonic() + 2
        while (
            not list((self.claim / "commands").glob("*/owner.json")) and time.monotonic() < deadline
        ):
            time.sleep(0.005)
        self.assertTrue(list((self.claim / "commands").glob("*/owner.json")))
        self.watcher.kill()
        self.watcher.wait(timeout=2)
        self.assertNotEqual(self.finish(process)[0], 0)
        self.assertEqual(worker.load(self.claim, self.token)[1]["failure"], "OWNER_LOST")
        self.assertTrue(self.claim.exists())

    def test_owner_loss_during_preexec_receipt_prevents_command(self):
        self.start(ttl_ms=5000)
        marker = self.root / "forbidden"
        save = worker.save

        def lose_owner(path, value, **kwargs):
            save(path, value, **kwargs)
            if path.name == "owner.json" and path.parent.parent.name == "commands":
                self.watcher.kill()
                self.watcher.wait(timeout=2)

        with mock.patch.object(worker, "save", side_effect=lose_owner):
            with self.assertRaisesRegex(worker.Refusal, "OWNER_LOST"):
                worker.execute(self.claim, self.token, "touch " + str(marker), 1000)
        self.assertFalse(marker.exists())
        self.assertEqual(worker.load(self.claim, self.token)[1]["failure"], "OWNER_LOST")

    def test_lost_launcher_ack_still_obeys_short_command_deadline(self):
        self.start(ttl_ms=5000)
        process = self.command("exec sleep 30", timeout_ms=500)
        deadline = time.monotonic() + 1
        while (
            not list((self.claim / "commands").glob("*/owner.json")) and time.monotonic() < deadline
        ):
            time.sleep(0.005)
        self.assertTrue(list((self.claim / "commands").glob("*/owner.json")))
        process.kill()
        process.wait(timeout=2)
        self.watcher.wait(timeout=5)
        self.assertEqual(worker.load(self.claim, self.token)[1]["failure"], "COMMAND_DEADLINE")
        for record in (self.claim / "commands").glob("*/group.json"):
            self.assertTrue(worker.group_empty(worker.parse(worker.read(record))))

    def test_sealed_config_read_and_changed_permissions(self):
        path = self.root / "config.json"
        path.write_bytes(b'{"ledger":{"max_calls":3}}')
        path.chmod(0o444)
        self.assertEqual(worker.sealed_config(path), path.read_bytes())
        large = b'{"payload":"' + b"x" * 100000 + b'"}'
        path.chmod(0o600)
        path.write_bytes(large)
        path.chmod(0o444)
        self.assertEqual(worker.sealed_config(path, worker.MAX_DESCRIPTOR), large)
        with self.assertRaisesRegex(worker.Refusal, "CONFIG_CHANGED"):
            worker.sealed_config(path)
        path.chmod(0o644)
        with self.assertRaisesRegex(worker.Refusal, "CONFIG_NOT_SEALED"):
            worker.sealed_config(path)

    def test_redirected_background_child_cannot_hide_behind_successful_parent(self):
        self.start(ttl_ms=5000)
        code, _, _ = self.finish(self.command("sleep 30 >/dev/null 2>&1 & exit 0"))
        self.assertNotEqual(code, 0)
        self.assertEqual(
            worker.load(self.claim, self.token)[1]["failure"], "COMMAND_DESCENDANTS_REMAIN"
        )
        record = worker.parse(worker.read(self.claim / "commands/001/group.json"))
        deadline = time.monotonic() + 2
        while not worker.group_empty(record) and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertTrue(worker.group_empty(record))


if __name__ == "__main__":
    unittest.main()
