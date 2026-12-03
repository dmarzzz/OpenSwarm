"""Execute registration's finalization shell against owned, unprivileged fixtures."""
import hashlib
import json
import os
import subprocess
import sys

from test_host import Harness, REAL_SPEC, SECRET, workflow
from oswhost.remote import Result


FINALIZE = r"controller\.authorized_keys.*sha256sum /etc/openswarm/deployments"


class RegisterFinalize(Harness):
    def shell_fixture(self, name, fail_at=0):
        root = self.tmp / name
        root.mkdir()
        tools = root / "tools"
        tools.mkdir()
        journal = root / "commands.jsonl"
        authorized = root / "etc/openswarm/ssh/controller.authorized_keys"
        authorized.parent.mkdir(parents=True)
        stub = f"#!{sys.executable}\n" + """import hashlib, json, os, pathlib, sys
journal = pathlib.Path(os.environ['FINALIZE_JOURNAL'])
previous = journal.read_text().splitlines() if journal.exists() else []
name = pathlib.Path(sys.argv[0]).name
with journal.open('a') as sink:
    sink.write(json.dumps([name, *sys.argv[1:]]) + '\\n')
if len(previous) + 1 == int(os.environ['FINALIZE_FAIL_AT']):
    print('injected finalization failure', file=sys.stderr)
    sys.exit(61)
if name == 'cat':
    sys.stdout.buffer.write(sys.stdin.buffer.read())
elif name == 'sha256sum':
    print(hashlib.sha256(pathlib.Path(sys.argv[1]).read_bytes()).hexdigest(), sys.argv[1])
else:
    print('ordinary setup output')
"""
        for command in ("install", "cat", "chmod", "usermod", "sshd", "systemctl", "sha256sum"):
            path = tools / command
            path.write_text(stub)
            path.chmod(0o700)
        calls = []

        def shell(command, stdin):
            calls.append((command, stdin))
            for prefix in ("/etc/openswarm", "/etc/ssh", "/root/openswarm-host", "/var/lib/openswarm"):
                command = command.replace(prefix, str(root / prefix.lstrip("/")))
            result = subprocess.run(
                ["/bin/sh", "-c", command], input=stdin, capture_output=True, timeout=10,
                env=dict(os.environ, PATH=str(tools) + os.pathsep + os.environ["PATH"],
                         FINALIZE_JOURNAL=str(journal), FINALIZE_FAIL_AT=str(fail_at)))
            return Result(result.returncode, result.stdout, result.stderr)

        return root, authorized, journal, calls, shell

    def test_each_failed_command_stops_finalization_without_success_receipt(self):
        expected = ["install", "cat", "chmod", "install", "usermod", "sshd", "systemctl",
                    "install", "install", "install", "sha256sum"]
        for fail_at in range(1, len(expected) + 1):
            with self.subTest(fail_at=fail_at):
                _, _, journal, calls, shell = self.shell_fixture(f"failure-{fail_at}", fail_at)
                run = self.make(run_id=f"t-finalize-{fail_at}", overrides=[(FINALIZE, shell)])
                workflow.phase(run, "setup")
                workflow.step(run, "prepare")
                failure = self.refuses("remote-failed", workflow.step, run, "register")
                self.assertIn("controller finalization exited 61", str(failure))
                self.assertEqual(len(calls), 1)
                observed = [json.loads(line)[0] for line in journal.read_text().splitlines()]
                self.assertEqual(observed, expected[:fail_at])
                self.assertFalse(run.ok("register"))
                self.assertTrue((run.keys / "controller_ed25519.pub").exists())

    def test_finalization_preserves_stdin_descriptor_receipt_and_prior_key_checks(self):
        key = self.tmp / "provider.key"
        key.write_bytes(SECRET)
        key.chmod(0o600)
        for prepare_only in (False, True):
            with self.subTest(prepare_only=prepare_only):
                root, authorized, journal, calls, shell = self.shell_fixture(f"success-{prepare_only}")
                run = self.make(run_id=f"t-success-{int(prepare_only)}", spec=REAL_SPEC, key=key,
                                overrides=[(FINALIZE, shell)])
                descriptor = root / f"etc/openswarm/deployments/{run.id}/deployment.json"
                descriptor.parent.mkdir(parents=True)
                descriptor.write_bytes(b'{"fixture":"sealed descriptor"}\n')
                workflow.phase(run, "setup")
                workflow.step(run, "prepare")
                result = (workflow.register_prepared(run) if prepare_only
                          else workflow.step(run, "register"))["data"]
                expected = {"descriptor": f"/etc/openswarm/deployments/{run.id}/deployment.json",
                            "descriptor_sha256": hashlib.sha256(descriptor.read_bytes()).hexdigest(),
                            "sealed_provider_key": "root:openswarm-gateway 440",
                            "staged_key_removed": True, "controller": "openswarm-controller",
                            "controller_sudo": False}
                if prepare_only:
                    expected.update(registration_state="prepared", services_activated=False)
                self.assertEqual(result, expected)
                self.assertEqual(len(calls), 1)
                public_key = (run.keys / "controller_ed25519.pub").read_text().strip()
                expected_stdin = f"restrict,pty {public_key}\n".encode()
                self.assertEqual(calls[0][1], expected_stdin)
                self.assertEqual(authorized.read_bytes(), expected_stdin)
                self.assertNotIn(public_key, calls[0][0])
                observed = [json.loads(line) for line in journal.read_text().splitlines()]
                self.assertEqual(len(observed), 11)
                self.assertEqual(observed[2], ["chmod", "0644", str(authorized)])
                self.assertEqual(observed[4], ["usermod", "-s", "/bin/sh", "openswarm-controller"])
                self.assertEqual(observed[5], ["sshd", "-t"])
                self.assertEqual(observed[6], ["systemctl", "reload", "ssh"])
                self.assertEqual(observed[-1], ["sha256sum", str(descriptor)])
                final_index = next(i for i, call in enumerate(self.worker.calls) if call.command == calls[0][0])
                prior = self.worker.calls[final_index - 2:final_index]
                self.assertTrue(prior[0].command.startswith("rm -f "))
                self.assertTrue(prior[1].command.startswith("stat -c "))
                self.assertEqual(self.worker.calls[final_index].user, "root")
