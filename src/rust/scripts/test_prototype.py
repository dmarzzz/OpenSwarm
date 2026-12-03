"""Launcher lifecycle tests using real child processes, without Docker or model calls.

    python3.11 -IB -m unittest discover -s src/rust/scripts -p test_prototype.py

The fake CLI proves process ownership, bounded discovery and error cleanup only.
It does not prove a real Docker run or any isolation/security property.
"""

import importlib.util
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location("prototype", Path(__file__).with_name("prototype.py"))
launcher = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(launcher)

FAKE = r"""
import json, os, pathlib, signal, sys, time
mode = os.environ.get("PROTOTYPE_TEST_MODE", "ok")
args = sys.argv[1:]
kind = args[0]
pidfile = pathlib.Path(os.environ["PROTOTYPE_TEST_PIDS"]) / (kind + ".pid")
pidfile.write_text(str(os.getpid()))
def flag(name):
    return pathlib.Path(args[args.index(name) + 1])
def write(path, value):
    path.write_text(json.dumps(value))
if kind == "check":
    if mode == "bad-check":
        print('world.params.endowmnt: unknown parameter; did you mean endowment?', file=sys.stderr, flush=True)
        sys.exit(1)
    print('{"ok":true,"sandbox":"docker"}', flush=True)
    sys.exit(0)
if kind == "provider":
    if mode == "provider-exit":
        sys.exit(3)
    print('{"ok":true,"provider":"127.0.0.1:18790"}', flush=True)
    while True:
        time.sleep(.02)
if kind == "run":
    if mode == "no-plan":
        sys.exit(4)
    if mode == "plan-timeout":
        while True:
            time.sleep(.02)
    runs = flag("--runs")
    run = runs / "owned-run"
    run.mkdir()
    write(run / "config.json", {"agents":["agent-1"]})
    write(run / "plan.json", {"sandbox":{"kind":"docker"}})
    if mode == "duplicate":
        other = runs / "other-run"
        other.mkdir()
        write(other / "config.json", {})
        write(other / "plan.json", {"sandbox":{"kind":"docker"}})
    if mode == "ignore-term":
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
    if mode in ("interrupt", "run-timeout", "collector-fail", "ignore-term"):
        while True:
            time.sleep(.02)
    time.sleep(.15)
    write(run / "manifest.json", {"outcome":{"ok":mode != "run-fail"}})
    sys.exit(8 if mode == "run-fail" else 0)
if kind == "collector":
    if mode == "collector-fail":
        sys.exit(5)
    run = pathlib.Path(args[1])
    while not (run / "manifest.json").exists():
        time.sleep(.02)
    live = run / "live"
    live.mkdir()
    write(live / "row.json", {"state":"sealed", "ok":mode != "run-fail"})
"""


@unittest.skipIf(launcher.tomllib is None, "launcher requires Python 3.11+")
class LauncherTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="openswarm-launcher-")
        self.root = Path(self.temp.name)
        self.binary = self.root / "fake-openswarm"
        self.binary.write_text(f"#!{sys.executable}\n" + FAKE)
        self.binary.chmod(0o700)
        self.spec = self.root / "test.toml"
        self.spec.write_text('[sandbox]\nkind="docker"\n[world]\nduration_s=0.1\n')
        self.pids = self.root / "pids"
        self.pids.mkdir()
        self.runs = self.root / "runs"
        self.runs.mkdir()
        # An older run must neither be selected nor changed by the launcher.
        self.unrelated = self.runs / "unrelated"
        self.unrelated.mkdir()
        (self.unrelated / "config.json").write_text("{}")
        (self.unrelated / "plan.json").write_text("{}")
        self.env = {**os.environ, "PROTOTYPE_TEST_PIDS": str(self.pids)}
        self.commands = []

    def tearDown(self):
        for child in self.commands:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=5)
            if child.stdout:
                child.stdout.close()
        # Assert cleanup first, but reclaim fake processes even if a launcher regression fails.
        for file in self.pids.glob("*.pid"):
            try:
                os.kill(int(file.read_text()), signal.SIGKILL)
            except ProcessLookupError:
                pass
        self.temp.cleanup()

    def argv(self, extra=()):
        return [
            sys.executable,
            "-IB",
            str(Path(launcher.__file__)),
            str(self.spec),
            "--bin",
            str(self.binary),
            "--runs",
            str(self.runs),
            "--startup-timeout",
            "1",
            "--seal-timeout",
            "1",
            "--run-timeout",
            "2",
            "--exit-after-run",
            *extra,
        ]

    def invoke(self, mode="ok", extra=()):
        result = subprocess.run(
            self.argv(extra), env={**self.env, "PROTOTYPE_TEST_MODE": mode}, capture_output=True, text=True, timeout=10
        )
        self.assert_dead()
        self.assertEqual((self.unrelated / "plan.json").read_text(), "{}")
        return result

    def assert_dead(self):
        for file in self.pids.glob("*.pid"):
            with self.assertRaises(ProcessLookupError, msg=f"child survived: {file.stem}"):
                os.kill(int(file.read_text()), 0)

    def session(self):
        return next(self.runs.glob("session-*"))

    def test_sealed_run_owns_private_session_and_stops_provider(self):
        result = self.invoke()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("PROTOTYPING USE ONLY", result.stdout)
        self.assertIn("http://127.0.0.1:18790/v1/host", result.stdout)
        session = self.session()
        self.assertEqual(session.stat().st_mode & 0o777, 0o700)
        state = json.loads((session / "launcher.json").read_text())
        self.assertTrue(state["ok"])
        self.assertFalse(state["securityAcceptance"])
        self.assertEqual(state["run"], "owned-run")
        self.assertEqual(state["forced"], [])
        self.assertTrue((session / "owned-run/manifest.json").is_file())

    def test_run_exit_before_plan_fails_promptly_and_retains_evidence(self):
        result = self.invoke("no-plan")
        self.assertEqual(result.returncode, 1)
        self.assertIn("before publishing its plan", result.stderr)
        self.assertTrue((self.session() / "run.log").is_file())
        self.assertFalse((self.pids / "collector.pid").exists())

    def test_provider_start_failure_never_launches_run(self):
        result = self.invoke("provider-exit")
        self.assertEqual(result.returncode, 1)
        self.assertFalse((self.pids / "run.pid").exists())

    def test_spec_rejection_never_launches_provider(self):
        result = self.invoke("bad-check")
        self.assertEqual(result.returncode, 1)
        self.assertIn("world.params.endowmnt", result.stderr)
        self.assertIn("did you mean endowment", result.stderr)
        self.assertFalse((self.pids / "provider.pid").exists())
        self.assertEqual(list(self.runs.iterdir()), [self.unrelated])

    def test_spec_rejection_does_not_create_the_runs_parent(self):
        absent = self.root / "not-created" / "runs"
        result = self.invoke("bad-check", ("--runs", str(absent)))
        self.assertEqual(result.returncode, 1)
        self.assertFalse(absent.parent.exists())
        self.assertFalse((self.pids / "provider.pid").exists())

    @unittest.skipUnless(os.environ.get("OPENSWARM_BIN"), "set OPENSWARM_BIN for the actual CLI contract")
    def test_actual_cli_parameter_rejection_starts_nothing_and_creates_no_output(self):
        self.spec.write_text(
            'name="bad-parameters"\n[world]\nname="commons"\n'
            '[world.params]\nendowmnt=1\n[agents]\ncount=3\nclient="scripted"\n'
            '[sandbox]\nkind="docker"\nreason="offline acceptance"\n'
        )
        sentinels = self.root / "sentinels"
        sentinels.mkdir()
        started = self.root / "unexpected-provider"
        for name in ("docker", "uv", "python3", "openswarm-world"):
            path = sentinels / name
            path.write_text('#!/bin/sh\nprintf started > "$PROTOTYPE_TEST_STARTED"\nexit 97\n')
            path.chmod(0o700)
        self.env.update(
            PATH=str(sentinels),
            HOME=str(self.root),
            XDG_STATE_HOME=str(self.root / "state"),
            PROTOTYPE_TEST_STARTED=str(started),
        )
        absent = self.root / "not-created" / "runs"
        result = self.invoke(extra=("--bin", os.environ["OPENSWARM_BIN"], "--runs", str(absent)))
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("world.params.endowmnt", result.stderr)
        self.assertIn("endowment", result.stderr)
        self.assertFalse(absent.parent.exists())
        self.assertFalse(started.exists())
        self.assertFalse((self.root / "state").exists())

    def test_failed_run_still_collects_its_terminal_row(self):
        result = self.invoke("run-fail")
        self.assertEqual(result.returncode, 1)
        self.assertTrue((self.session() / "owned-run/live/row.json").is_file())
        self.assertFalse(json.loads((self.session() / "launcher.json").read_text())["ok"])

    def test_multiple_candidates_fail_closed(self):
        result = self.invoke("duplicate")
        self.assertEqual(result.returncode, 1)
        self.assertIn("multiple runs", result.stderr)

    def test_missing_plan_deadline_stops_owned_children(self):
        result = self.invoke("plan-timeout", ("--startup-timeout", "0.2"))
        self.assertEqual(result.returncode, 1)
        self.assertIn("publish its plan before", result.stderr)

    def test_collector_failure_stops_active_run(self):
        result = self.invoke("collector-fail")
        self.assertEqual(result.returncode, 1)
        self.assertIn("collector failed", result.stderr)

    def test_run_deadline_stops_owned_children(self):
        result = self.invoke("run-timeout", ("--run-timeout", "0.2"))
        self.assertEqual(result.returncode, 1)
        self.assertIn("run exceeded its deadline", result.stderr)

    def test_forced_run_shutdown_retains_unverified_teardown_evidence(self):
        result = self.invoke("ignore-term", ("--run-timeout", "0.2", "--shutdown-timeout", "0.2"))
        self.assertEqual(result.returncode, 1)
        self.assertIn("container teardown is unverified", result.stderr)
        self.assertIn("run exceeded its deadline", result.stderr)
        self.assertEqual(json.loads((self.session() / "launcher.json").read_text())["forced"], ["run"])

    def test_sigterm_cleans_active_run_collector_and_provider(self):
        child = subprocess.Popen(
            self.argv(),
            env={**self.env, "PROTOTYPE_TEST_MODE": "interrupt"},
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        self.commands.append(child)
        deadline = time.monotonic() + 5
        while not (self.pids / "collector.pid").exists():
            self.assertIsNone(child.poll())
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.01)
        child.send_signal(signal.SIGTERM)
        output, _ = child.communicate(timeout=5)
        self.assertEqual(child.returncode, 143, output)
        self.assert_dead()
        self.assertTrue(json.loads((self.session() / "launcher.json").read_text())["interrupted"])

    def test_non_docker_spec_starts_nothing(self):
        self.spec.write_text('[sandbox]\nkind="apple"\n')
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(list(self.pids.iterdir()), [])


class BindTests(unittest.TestCase):
    def test_literal_loopback_and_ephemeral_ports(self):
        self.assertEqual(launcher.bind_address("127.0.0.1:0"), "127.0.0.1:0")
        self.assertEqual(launcher.bind_address("[::1]:8790"), "[::1]:8790")
        for address in (
            "0.0.0.0:8790",
            "localhost:8790",
            "user@127.0.0.1:1",
            "127.0.0.1:5/path",
            "127.0.0.1:65536",
            "127.0.0.1",
            "127.0.0.1:-1",
        ):
            with self.subTest(address=address), self.assertRaises(launcher.LaunchError):
                launcher.bind_address(address)


if __name__ == "__main__":
    unittest.main()
