"""Execute the shell split with owned tool fixtures; no host registration occurs."""
import os
import re
from pathlib import Path
import shlex
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[2] / "native/bootstrap.sh"


class PrepareBootstrap(unittest.TestCase):
    def test_prepare_seals_without_enabling_or_starting_units(self):
        with tempfile.TemporaryDirectory(prefix="osw-bootstrap-") as name:
            root = Path(name)
            tools = root / "bin"
            tools.mkdir()
            work = root / "work"
            calls = root / "calls"
            registration = root / "registration.toml"
            registration.write_text('run_id = "fixture"\n[roles.coordinator]\nuser = "osw-fixture"\n')
            programs = {
                "id": "echo 0",
                "uname": "echo Linux",
                "mktemp": f"mkdir -p {shlex.quote(str(work))}; echo {shlex.quote(str(work))}",
                "openswarm": ':',
                "systemd-tmpfiles": ':',
                "chattr": ':',
                "systemctl": 'case "$1" in show) echo inactive;; esac',
            }
            for tool, body in programs.items():
                path = tools / tool
                path.write_text('#!/bin/sh\nprintf "%s\\n" "' + tool + ' $*" >> "$CALLS"\n' + body + '\n')
                path.chmod(0o700)
            env = {**os.environ, "PATH": str(tools) + os.pathsep + os.environ["PATH"],
                   "OPENSWARM": str(tools / "openswarm"), "CALLS": str(calls), "OPENSWARM_SETUP_PROFILE": "1"}
            prepared = subprocess.run(["/bin/sh", str(SCRIPT), str(registration), "--prepare-only"],
                                      env=env, capture_output=True, timeout=5)
            self.assertEqual(prepared.returncode, 0, prepared.stderr)
            seen = calls.read_text().splitlines()
            self.assertIn("openswarm native register --input " + str(registration), seen)
            self.assertIn("systemctl daemon-reload", seen)
            self.assertFalse(any(line.startswith(("systemctl enable", "systemctl start")) for line in seen))
            self.assertIn(b"services not started", prepared.stdout)
            self.assertFalse(work.exists(), "owned temporary account file is removed")
            spans = re.findall(rb"OSW_SETUP_V1 ([a-z.-]+) ([0-9]+) (ok|failed)", prepared.stderr)
            self.assertEqual([s[0] for s in spans], [b"bootstrap.accounts-plan", b"bootstrap.accounts-apply",
                             b"bootstrap.register", b"bootstrap.tmpfiles", b"bootstrap.daemon-reload",
                             b"bootstrap.descriptor-protect"])
            self.assertTrue(all(s[2] == b"ok" for s in spans))
            self.assertNotIn(b"OSW_SETUP_V1", prepared.stdout)
            calls.write_text("")
            ordinary = subprocess.run(["/bin/sh", str(SCRIPT), str(registration)],
                                      env=env, capture_output=True, timeout=5)
            self.assertNotEqual(ordinary.returncode, 0, "fixture inactive service refuses readiness")
            self.assertIn("systemctl enable --now openswarm-fixture.target", calls.read_text().splitlines())
            self.assertRegex(ordinary.stderr, rb"OSW_SETUP_V1 bootstrap.readiness [0-9]+ failed")
            self.assertFalse(work.exists(), "failure still removes owned temporary files")
            # A disconnected diagnostic reader cannot kill registration with SIGPIPE.
            def closed_stderr():
                process = subprocess.Popen(["/bin/sh", str(SCRIPT), str(registration), "--prepare-only"],
                                           env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                process.stderr.close()
                process.stderr = None
                stdout, _ = process.communicate(timeout=10)
                return process.returncode, stdout
            status, stdout = closed_stderr()
            self.assertEqual(status, 0)
            self.assertIn(b"services not started", stdout)
            original = (tools / "openswarm").read_text()
            (tools / "openswarm").write_text(original + 'if [ "$2" = register ]; then exit 7; fi\n')
            status, _ = closed_stderr()
            self.assertEqual(status, 7, "failed registration keeps its original status despite the closed pipe")
            self.assertFalse(work.exists())
            (tools / "openswarm").write_text(original)
            # Diagnostics are optional: unavailable Python must not prevent sealing.
            (tools / "python3").write_text('#!/bin/sh\necho clock-called >> "$CALLS"\nexit 127\n')
            (tools / "python3").chmod(0o700)
            no_clock = subprocess.run(["/bin/sh", str(SCRIPT), str(registration), "--prepare-only"],
                                      env=env, capture_output=True, timeout=5)
            self.assertEqual(no_clock.returncode, 0, no_clock.stderr)
            self.assertNotIn(b"OSW_SETUP_V1", no_clock.stderr)
            calls.write_text("")
            disabled = subprocess.run(["/bin/sh", str(SCRIPT), str(registration), "--prepare-only"],
                                      env={**env, "OPENSWARM_SETUP_PROFILE": "0"}, capture_output=True, timeout=5)
            self.assertEqual(disabled.returncode, 0, disabled.stderr)
            self.assertNotIn(b"OSW_SETUP_V1", disabled.stderr)
            self.assertNotIn("clock-called", calls.read_text())
            calls.write_text("")
            invalid = subprocess.run(["/bin/sh", str(SCRIPT), str(registration), "--unknown"],
                                     env=env, capture_output=True, timeout=5)
            self.assertNotEqual(invalid.returncode, 0)
            self.assertEqual(calls.read_text(), "")
