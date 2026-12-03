"""Offline snapshot lifecycle tests: real legacy dispatch with mocked owned I/O."""
import argparse
import importlib.util
import json
from pathlib import Path
import tempfile
import types
import unittest
from unittest import mock

from test_quota_diagnostic import Fixture

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("helper_quota_snapshot_tested", HERE / "snapshot_adapter.py")
snapshot = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(snapshot)
q = snapshot.quota


class Snapshot(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.f = Fixture(Path(self.temp.name), module=q)
        self.addCleanup(self.f.close)
        self.variants_path, self.variants = self.f.collection()
        self.cloud = self.f.root / "cloud"
        patch = mock.patch.object(snapshot, "CLOUD_ROOT", self.cloud)
        patch.start()
        self.addCleanup(patch.stop)
        self.run = types.SimpleNamespace(id=snapshot.BUILDER, root=self.cloud / snapshot.BUILDER,
                                         keys=self.cloud / snapshot.BUILDER / "keys",
                                         provider=types.SimpleNamespace(snapshots=lambda: []))
        self.run.keys.mkdir(parents=True)
        for name in ("config.json", "resources.json", "lease.json", "keys/known_hosts"):
            (self.run.root / name).write_text("{}")
        self.host = {"kernel": "6.8.0-142-generic", "machine": "x86_64", "cpus": 16, "kvm": True,
                     "boot_id": "new-boot", "deployments": [], "processes": [], "memory": "MemTotal: 64GiB"}
        self.copy_dir = self.f.root / "copy"
        self.copy_dir.mkdir()
        self.copy_path = self.make_copy()
        self.args = argparse.Namespace(lease=snapshot.BUILDER, cloud_root=self.cloud, devops=self.f.root / "devops",
                                       variants=self.variants_path, copy_receipt=self.copy_path,
                                       output=self.f.root / "snapshot.json", boot_id="new-boot")
        self.events = []
        self.state = {"empty": True, "build_processes": []}
        self.secret_empty = True
        self.verify_failure = False
        self.seal_failure = False
        self.live = mock.Mock()
        owner = self

        class Bake:
            def __init__(self, *_):
                owner.events.append("bake")

            def seal_and_power_off(self, run):
                owner.events.append("seal")
                if owner.seal_failure:
                    raise snapshot.legacy.Refused("mock seal failed")
                return {"power": "off", "lease": run.id}

            def snapshot(self, run, name):
                owner.events.append("snapshot")
                return {"image": "123456", "name": name}

        self.bake = types.SimpleNamespace(Bake=Bake)
        for key, value in {"owned": mock.Mock(return_value=self.run),
                           "modules": mock.Mock(return_value=(self.bake, None, None, types.SimpleNamespace(require_live=self.live))),
                           "probe": mock.Mock(side_effect=lambda _: dict(self.host)),
                           "ssh": mock.Mock(side_effect=self.ssh)}.items():
            patch = mock.patch.object(snapshot.legacy, key, value)
            patch.start()
            self.addCleanup(patch.stop)

    def make_copy(self):
        owned = {snapshot.BUILDER: snapshot.current_owned(self.run), "imgabfacbuild1": {"historical": True}}
        probes = {snapshot.BUILDER: self.host, "imgabfacbuild1": {"boot_id": "old-boot"}}
        fresh = self.copy_dir / "fresh.json"
        q.write_new(fresh, {**self.host, "lease": snapshot.BUILDER})
        files = [{"name": "kit.json", "bytes": (self.f.parent / "kit.json").stat().st_size,
                  "sha256": q.PARENT_DIGEST, "mode": 0o444}]
        for name, item in sorted(self.f.manifest["artifacts"].items()):
            files.append({"name": "artifacts/" + name, "bytes": item["bytes"], "sha256": item["sha256"],
                          "mode": 0o555 if item["executable"] else 0o444})
        verified = {"verified": True, "kit_digest": q.PARENT_DIGEST, "artifacts": 10}
        intent = {"operator": q.pin(__file__), "ops": q.pin(snapshot.legacy.__file__), "fresh_probe": q.pin(fresh),
                  "build": self.variants["parent_build_receipt"], "manifest": self.variants["parent_manifest"],
                  "source_native_verify": verified, "owned_inputs": owned, "files": files, "probes": probes}
        q.write_new(self.copy_dir / "intent.json", intent)
        q.write_new(self.copy_dir / "transport.json", {"source_exit": 0, "destination_exit": 0})
        q.write_new(self.copy_dir / "post-copy-probes.json", probes)
        value = {"ok": True, "source_lease": "imgabfacbuild1", "destination_lease": snapshot.BUILDER,
                 "source_boot": "old-boot", "destination_boot": "new-boot", "original_build": q.pin(self.f.build),
                 "intent": q.pin(self.copy_dir / "intent.json"), "transport": q.pin(self.copy_dir / "transport.json"),
                 "post_copy_probes": q.pin(self.copy_dir / "post-copy-probes.json"), "owned_inputs": owned,
                 "kit_on_host": q.PARENT_REMOTE, "kit_digest": q.PARENT_DIGEST, "source_commit": q.SOURCE,
                 "native_verify": verified, "files": files}
        path = self.copy_dir / "receipt.json"
        q.write_new(path, value)
        return path

    def ssh(self, run, command, *, script=None, timeout=60):
        if script == snapshot.BUILD_STATE:
            self.events.append("build-state")
            return json.dumps(self.state)
        if script is not None:
            self.events.append("legacy-secret-state")
            return json.dumps({"empty": self.secret_empty})
        self.events.append("native-verify")
        if self.verify_failure:
            raise snapshot.legacy.Refused("mock verify failed")
        return json.dumps({"verified": True})

    def test_legacy_snapshot_flow_preserved_and_raw_receipt_unchanged(self):
        original = snapshot.legacy.load_kits
        result = snapshot.cmd_snapshot(self.args)
        self.assertIs(snapshot.legacy.load_kits, original)
        self.assertEqual(self.events, ["build-state", "native-verify", "native-verify", "legacy-secret-state", "bake", "seal", "snapshot"])
        self.assertEqual(self.live.call_count, 2)
        self.assertEqual(result["kits"], snapshot.kits(self.variants))
        self.assertEqual(result["variants"], q.pin(self.variants_path))
        raw = q.read(self.args.output)
        self.assertNotIn("experiment", raw)
        self.assertEqual(result["binding"], q.pin(snapshot.snapshot_binding_path(self.args.output)))
        self.assertEqual(snapshot.check_snapshot(self.args.output), result)
        with self.assertRaisesRegex(q.Refused, "snapshot_output_exists"):
            snapshot.cmd_snapshot(self.args)

    def test_rejects_changed_copy_artifact_map_before_owned_access(self):
        data = q.read(self.copy_path)
        data["files"][1]["sha256"] = "f" * 64
        self.copy_path.write_text(json.dumps(data))
        with self.assertRaisesRegex(q.Refused, "copy_artifact_or_intent_binding"):
            snapshot.cmd_snapshot(self.args)
        snapshot.legacy.owned.assert_not_called()

    def test_copy_chain_rehashes_post_probe_and_transport(self):
        for name in ("post-copy-probes.json", "transport.json", "intent.json"):
            path = self.copy_dir / name
            original = path.read_bytes()
            path.write_bytes(original + b" ")
            with self.assertRaisesRegex(q.Refused, "pin_changed"):
                snapshot.copy_receipt(self.copy_path, self.variants)
            path.write_bytes(original)

    def test_rehashed_failed_transport_refuses(self):
        path = self.copy_dir / "transport.json"
        path.write_text(json.dumps({"source_exit": 0, "destination_exit": 255}))
        data = q.read(self.copy_path)
        data["transport"] = q.pin(path)
        self.copy_path.write_text(json.dumps(data))
        with self.assertRaisesRegex(q.Refused, "copy_transport_failed"):
            snapshot.copy_receipt(self.copy_path, self.variants)

    def test_same_ip_mutated_owned_resource_refuses(self):
        (self.run.root / "resources.json").write_text('{"ipv4":"same","tags":[]}')
        with self.assertRaisesRegex(q.Refused, "snapshot_copy_ownership_changed"):
            snapshot.cmd_snapshot(self.args)
        self.assertEqual(self.events, [])

    def test_new_boot_or_used_or_wrong_cpu_host_refuses(self):
        for key, value in (("boot_id", "other"), ("cpus", 8), ("processes", [{"name": "lifecycle"}]),
                           ("deployments", ["run"]), ("kvm", False)):
            previous = self.host[key]
            self.host[key] = value
            with self.assertRaisesRegex(q.Refused, "snapshot_host_not_pinned_and_unused"):
                snapshot.cmd_snapshot(self.args)
            self.host[key] = previous
        self.assertEqual(self.events, [])

    def test_active_build_or_secrets_refuse_before_bake(self):
        for state in ({"empty": False, "build_processes": []}, {"empty": True, "build_processes": [{"name": "cargo"}]}):
            self.state = state
            with self.assertRaisesRegex(q.Refused, "snapshot_build_or_runtime_active"):
                snapshot.cmd_snapshot(self.args)
        self.assertNotIn("bake", self.events)

    def test_original_native_verify_failure_and_no_retry(self):
        self.verify_failure = True
        original = snapshot.legacy.load_kits
        with self.assertRaisesRegex(snapshot.legacy.Refused, "mock verify failed"):
            snapshot.cmd_snapshot(self.args)
        self.assertIs(snapshot.legacy.load_kits, original)
        self.assertNotIn("bake", self.events)
        self.assertTrue(self.args.output.with_suffix(".preflight.json").is_file())
        self.assertFalse(snapshot.snapshot_binding_path(self.args.output).exists())
        with self.assertRaisesRegex(q.Refused, "snapshot_output_exists"):
            snapshot.cmd_snapshot(self.args)

    def test_original_secret_gate_still_refuses(self):
        self.secret_empty = False
        with self.assertRaisesRegex(snapshot.legacy.Refused, "model-key or runtime state"):
            snapshot.cmd_snapshot(self.args)
        self.assertNotIn("bake", self.events)

    def test_original_seal_failure_preserved_and_no_snapshot(self):
        self.seal_failure = True
        with self.assertRaisesRegex(snapshot.legacy.Refused, "mock seal failed"):
            snapshot.cmd_snapshot(self.args)
        self.assertNotIn("snapshot", self.events)
        self.assertTrue(self.args.output.with_suffix(".intent.json").exists())
        self.assertFalse(self.args.output.exists())

    def test_snapshot_binding_rehashes_every_retained_link(self):
        snapshot.cmd_snapshot(self.args)
        for path in (self.args.output, self.args.output.with_suffix(".sealed.json"),
                     self.args.output.with_suffix(".intent.json"), self.args.output.with_suffix(".preflight.json"),
                     self.copy_path, self.variants_path):
            original = path.read_bytes()
            path.write_bytes(original + b" ")
            with self.assertRaises(q.Refused):
                snapshot.check_snapshot(self.args.output)
            path.write_bytes(original)

    def test_invalid_snapshot_never_reaches_provision_or_delete(self):
        snapshot.cmd_snapshot(self.args)
        self.args.output.write_text("{}")
        args = argparse.Namespace(cloud_root=self.cloud, image="123456", snapshot_receipt=self.args.output)
        with mock.patch.object(snapshot.legacy, "cmd_provision") as provision, mock.patch.object(snapshot.legacy, "cmd_delete_image") as delete:
            for operation in (snapshot.cmd_provision, snapshot.cmd_delete_image):
                with self.assertRaises(q.Refused):
                    operation(args)
            provision.assert_not_called()
            delete.assert_not_called()


if __name__ == "__main__":
    unittest.main()
