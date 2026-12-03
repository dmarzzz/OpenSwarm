"""Offline wrapper gates; SSH/native workloads are never contacted."""

import argparse
import base64
import copy
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import types
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("quota_trial_tested", HERE / "quota_trial.py")
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)
fixture = m.module("quota_fixture", HERE / "test_quota_diagnostic.py")


def put(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data if isinstance(data, bytes) else json.dumps(data).encode())


class Wrapper(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        value = fixture.manifest()
        for name in ("firecracker", "jailer", "ip", "nanocodex"):
            value["artifacts"][name] = {"sha256": "2" * 64, "bytes": 10, "executable": True}
            value["registration_template"]["artifacts"][name] = "/kit/artifacts/" + name
        self.parent_manifest = value
        parent_dir = self.root / "parent"
        put(parent_dir / "kit.json", value)
        self.parent_receipt = self.root / "build.json"
        put(
            self.parent_receipt,
            {
                "commit": "a" * 40,
                "kit_digest": m.old.digest(parent_dir / "kit.json"),
                "kit": str(parent_dir),
                "kit_on_host": "/opt/openswarm-build/" + "a" * 40 + "/kit",
            },
        )
        self.campaign = m.parent_inputs(self.parent_receipt)
        self.variants = self.root / "variants"
        for arm in ("A", "B"):
            self.variant(arm)
        self.raw = {
            name: base64.b64encode((self.variants / name).read_bytes()).decode()
            for name in m.evidence_names()
        }
        put(self.variants / "intent.json", {})
        put(self.variants / "download.json", self.raw)
        put(
            self.variants / "collected.json",
            {
                "schema": "openswarm.world-quota.collection.v1",
                "ok": True,
                "parent": self.campaign["parent"],
                "intent": m.old.pin(self.variants / "intent.json"),
                "download": m.old.pin(self.variants / "download.json"),
                "downloads": [m.old.pin(self.variants / n) for n in sorted(m.evidence_names())],
            },
        )
        self.cloud = self.root / "cloud"
        keys = self.cloud / "imgab123/keys"
        put(keys / "known_hosts", b"fixture host key")
        put(keys / "bootstrap_ed25519", b"fixture identity: never used")
        put(keys.parent / "resources.json", {"ipv4": "192.0.2.1", "tags": ["osw-run-imgab123"]})
        self.run = types.SimpleNamespace(
            root=keys.parent,
            keys=keys,
            config={"image": 42, "size": "g-16vcpu-64gb", "region": "sfo2"},
        )
        self.snapshot = self.root / "snapshot.json"
        put(
            self.snapshot,
            {
                "schema": "openswarm.image-ab.snapshot/1",
                "cloud_root": str(self.cloud),
                "image": {"image": 42},
            },
        )
        self.resolver = self.root / "resolver.json"
        put(self.resolver, {})
        self.args = argparse.Namespace(
            command="prepare",
            campaign=self.root / "campaign.json",
            root=self.root / "trials",
            order=1,
            cloud_root=self.cloud,
            lease="imgab123",
            host="root@192.0.2.1",
            identity=keys / "bootstrap_ed25519",
            known_hosts=keys / "known_hosts",
            boot_id="fresh",
            parent=self.parent_receipt,
            variants=self.variants,
            output=self.root / "campaign.json",
            snapshot=self.snapshot,
            resolver=self.resolver,
            spec=m.profile.LEGACY / "openswarm.toml",
            hypothesis="quota diagnostic",
            number_prefix="123",
        )
        self.probe = {
            "boot_id": "fresh",
            "deployments": [],
            "processes": [],
            "kernel": "6.8.0-142-generic",
            "machine": "x86_64",
            "cpus": 16,
            "kvm": True,
        }
        self.lease = types.SimpleNamespace(require_live=mock.Mock())

    def variant(self, arm):
        parent = self.campaign["parent"]
        base = m.paths(self.campaign)
        records = self.variants / arm / "records"
        remote_records, remote_kit = base + "/" + arm + "/records", base + "/" + arm + "/kit"
        value = copy.deepcopy(self.parent_manifest)
        value["registration_template"]["world_limits"]["cpu_quota"] = m.quota.QUOTAS[arm]
        put(self.variants / arm / "kit/kit.json", value)
        put(
            records / "registration.toml",
            m.quota.input_bytes(self.parent_manifest, Path(parent["kit_on_host"]), arm),
        )
        digest = m.quota.sha(self.variants / arm / "kit/kit.json")
        receipt = {
            "schema": m.quota.SCHEMA,
            "status": "verified",
            "arm": arm,
            "binary_source_revision": parent["source_commit"],
            "output": remote_kit,
            "parent_manifest": {
                "path": parent["kit_on_host"] + "/kit.json",
                "sha256": parent["kit_digest"],
            },
            "output_manifest": {"path": remote_kit + "/kit.json", "sha256": digest},
            "template": {
                "path": remote_records + "/registration.toml",
                "sha256": m.quota.sha(records / "registration.toml"),
            },
            "tool": {
                "path": parent["kit_on_host"] + "/artifacts/openswarm",
                "sha256": parent["artifacts"]["openswarm"]["sha256"],
            },
            "script": {
                "path": base + "/quota_diagnostic.py",
                "sha256": m.quota.sha(m.quota.__file__),
            },
            "native_verification": ["parent-verify", "output-verify"],
            "pair": {"allowed_difference": None, "all_artifacts_identical": True}
            if arm == "A"
            else m.quota.pair(self.parent_manifest, value),
        }
        put(records / "receipt.json", receipt)
        intent = {
            k: v
            for k, v in receipt.items()
            if k not in ("output_manifest", "pair", "native_verification")
        }
        intent["status"] = "started"
        put(records / "intent.json", intent)
        commands = [
            [
                receipt["tool"]["path"],
                "native",
                "kit",
                "verify",
                parent["kit_on_host"],
                "--digest",
                parent["kit_digest"],
            ],
            [
                receipt["tool"]["path"],
                "native",
                "kit",
                "pack",
                "--input",
                receipt["template"]["path"],
                "--source-revision",
                parent["source_commit"],
                "--out",
                remote_kit,
            ],
            [receipt["tool"]["path"], "native", "kit", "verify", remote_kit, "--digest", digest],
        ]
        for name, command in zip(m.STEPS, commands):
            put(records / (name + ".intent.json"), {"argv": command})
            put(records / (name + ".json"), {"exit": 0, "elapsed_ns": 1})
            put(records / (name + ".stdout"), b"")
            put(records / (name + ".stderr"), b"")

    def freeze(self):
        with mock.patch.object(
            fixture.workflow, "guest_recipes", wraps=fixture.workflow.guest_recipes
        ):
            from oswhost import workflow

            with mock.patch.object(workflow, "guest_recipes", fixture.workflow.guest_recipes):
                m.initialize(self.args)
        return m.inputs(self.args)[0]

    def host(self):
        stack = __import__("contextlib").ExitStack()
        stack.enter_context(mock.patch.object(m.ops, "owned", return_value=self.run))
        stack.enter_context(
            mock.patch.object(m.ops, "modules", return_value=(None, None, None, self.lease))
        )
        stack.enter_context(mock.patch.object(m.ops, "probe", return_value=self.probe))
        self.ssh = stack.enter_context(
            mock.patch.object(m.ops, "ssh", return_value=json.dumps(self.raw))
        )
        return stack

    def test_freeze_reuses_ordinary_pins_and_arms_and_refuses_change(self):
        campaign = self.freeze()
        self.assertEqual(campaign["schema"], m.SCHEMA)
        self.assertEqual(campaign["allocation"], m.profile.allocation("followup", "123"))
        self.assertEqual(campaign["arms"]["A"]["artifacts"], campaign["arms"]["B"]["artifacts"])
        self.assertEqual(
            campaign["arms"]["A"]["source_commit"], campaign["arms"]["B"]["source_commit"]
        )
        for path in (m.profile.__file__, m.old.HOST, m.quota.__file__, m.__file__, m.ops.__file__):
            self.assertIn(m.old.pin(path), campaign["scripts"])
        (self.variants / "B/records/pack.stderr").write_bytes(b"changed")
        with self.assertRaisesRegex(m.old.Refused, "frozen_input_changed"):
            m.inputs(self.args)

    def test_unpatched_controller_refuses_freeze(self):
        from oswhost import workflow

        with mock.patch.object(workflow, "guest_recipes", side_effect=TypeError("old signature")):
            with self.assertRaises(TypeError):
                m.initialize(self.args)
        self.assertFalse(self.args.output.exists())

    def test_repack_chain_refuses_tampered_source_tool_path_and_command(self):
        path = self.variants / "B/records/receipt.json"
        original = m.quota.read(path)
        for key, value in [
            ("binary_source_revision", "b" * 40),
            ("output", "/tmp/kit"),
            ("script", {"path": original["script"]["path"], "sha256": "0" * 64}),
        ]:
            changed = copy.deepcopy(original)
            changed[key] = value
            put(path, changed)
            with self.assertRaisesRegex(m.old.Refused, "repack_receipt_mismatch"):
                m.validate_variant(self.campaign, self.variants, "B")
        put(path, original)
        put(path.parent / "pack.intent.json", {"argv": ["wrong"]})
        with self.assertRaisesRegex(m.old.Refused, "native_command_changed"):
            m.validate_variant(self.campaign, self.variants, "B")

    def test_collect_owned_downloads_exact_set_and_preserves_original(self):
        self.args.output = self.root / "collected"
        with self.host():
            result = m.collect(self.args)
            self.assertTrue(result["ok"])
            self.assertEqual(len(result["downloads"]), len(m.evidence_names()))
            self.assertEqual(
                m.validated_variants(self.campaign, self.args.output)["B"]["source_commit"],
                "a" * 40,
            )
            with self.assertRaises(FileExistsError):
                m.collect(self.args)
        self.ssh.assert_called_once()

    def test_collect_rejects_missing_unexpected_and_malformed_base64(self):
        for mutation in (
            lambda d: d.pop("A/kit/kit.json"),
            lambda d: d.update({"../../escape": "eA=="}),
            lambda d: d.update({"A/kit/kit.json": "!"}),
        ):
            data = copy.deepcopy(self.raw)
            mutation(data)
            self.args.output = self.root / ("bad-" + str(len(list(self.root.glob("bad-*")))))
            with self.host(), mock.patch.object(m.ops, "ssh", return_value=json.dumps(data)):
                with self.assertRaises((m.old.Refused, ValueError)):
                    m.collect(self.args)
            self.assertTrue((self.args.output / "download.json").exists())

    def test_remote_downloader_refuses_symlink_and_bound(self):
        # Execute only the read-only embedded script against local synthetic files.
        command = [
            sys.executable,
            "-I",
            "-c",
            m.DOWNLOAD,
            str(self.variants),
            str(self.variants),
            json.dumps(m.DOWNLOADS),
        ]
        result = subprocess.run(command, capture_output=True)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(json.loads(result.stdout), self.raw)
        path = self.variants / "A/records/pack.stderr"
        path.unlink()
        path.symlink_to(self.variants / "B/records/pack.stderr")
        self.assertNotEqual(subprocess.run(command, capture_output=True).returncode, 0)
        path.unlink()
        path.write_bytes(b"x" * ((1 << 20) + 1))
        self.assertNotEqual(subprocess.run(command, capture_output=True).returncode, 0)

    def test_prepare_reads_metadata_then_binds_host_before_setup(self):
        self.freeze()
        with self.host():
            receipt = m.prepare_variants(self.args)
        self.assertTrue(receipt["ok"])
        self.assertEqual(receipt["boot_id"], "fresh")
        m.checked(receipt["verification"])
        target = m.inputs(self.args)[2]
        put(
            target / "inputs.json",
            {k: receipt[k] for k in ("host", "boot_id", "identity_path", "known_hosts")},
        )
        m.bind_prepared(self.args)
        initial = m.old.read(target / "inputs.json")
        initial["boot_id"] = "other"
        put(target / "inputs.json", initial)
        with self.assertRaisesRegex(m.old.Refused, "repack_host_binding_changed"):
            m.bind_prepared(self.args)
        with self.host(), self.assertRaisesRegex(m.old.Refused, "preparation_already_attempted"):
            m.prepare_variants(self.args)

    def test_prepare_rejects_wrong_snapshot_ssh_dirty_host_and_remote_metadata(self):
        self.freeze()
        with self.host():
            self.run.config["image"] = 43
            with self.assertRaisesRegex(m.old.Refused, "wrong_host_profile"):
                m.prepare_variants(self.args)
            self.run.config["image"] = 42
            self.args.host = "root@192.0.2.2"
            with self.assertRaisesRegex(m.old.Refused, "owned_ssh_binding"):
                m.prepare_variants(self.args)
            self.args.host = "root@192.0.2.1"
            self.probe["deployments"] = ["existing"]
            with self.assertRaisesRegex(m.old.Refused, "host_not_fresh"):
                m.prepare_variants(self.args)
            self.probe["deployments"] = []
            changed = copy.deepcopy(self.raw)
            changed["A/kit/kit.json"] = base64.b64encode(b"{}").decode()
            self.ssh.return_value = json.dumps(changed)
            with self.assertRaisesRegex(m.old.Refused, "preloaded_metadata_changed"):
                m.prepare_variants(self.args)
        self.assertFalse((m.preparation_root(self.args) / "prepared.json").exists())

    def prior_fixture(self):
        campaign = self.freeze()
        self.args.order = 2
        earlier = self.args.root / "trial-1-A"
        for name in (
            "analysis.json",
            "startup-analysis.json",
            "enable-profiles.json",
            "quota-readback.json",
        ):
            put(earlier / name, {})
        common = {"ok": True, "campaign": m.old.pin(self.args.campaign)}
        native = {
            **common,
            "analysis": m.old.pin(earlier / "analysis.json"),
            "export_pins": {"manifest_sha256": "e" * 64},
        }
        put(earlier / "audit.json", native)
        profile = {
            **common,
            "run_id": campaign["allocation"][0]["run_id"],
            "legacy_audit": m.old.pin(earlier / "audit.json"),
            "analysis": m.old.pin(earlier / "startup-analysis.json"),
            "activation": m.old.pin(earlier / "enable-profiles.json"),
        }
        put(earlier / "profile-audit.json", profile)
        preparation = self.args.root / "quota-prepare-1/prepared.json"
        put(preparation.parent / "metadata-readback.json", {})
        prepared = {
            **common,
            "schema": m.REPACK_SCHEMA,
            "trial": campaign["allocation"][0],
            "verification": m.old.pin(preparation.parent / "metadata-readback.json"),
            "host": self.args.host,
            "boot_id": "previous",
            "identity_path": str(self.args.identity),
            "known_hosts": m.old.pin(self.args.known_hosts),
        }
        put(preparation, prepared)
        gate = {
            **common,
            "run_id": campaign["allocation"][0]["run_id"],
            "quota": m.quota.QUOTAS["A"],
            "profile_audit": m.old.pin(earlier / "profile-audit.json"),
            "readback": m.old.pin(earlier / "quota-readback.json"),
            "repack": m.old.pin(preparation),
        }
        put(earlier / "quota-audit.json", gate)
        put(
            earlier / "inputs.json",
            {
                **{k: prepared[k] for k in ("host", "boot_id", "identity_path", "known_hosts")},
                **campaign["allocation"][0],
                "campaign": common["campaign"],
                "arm_pins": campaign["arms"]["A"],
            },
        )
        return campaign, earlier, gate

    def test_prior_quota_audit_and_new_boot_are_required(self):
        campaign, earlier, gate = self.prior_fixture()
        m.prior_gates(self.args, campaign)
        (earlier / "quota-audit.json").unlink()
        with self.assertRaises(m.quota.Refused):
            m.prior_gates(self.args, campaign)
        put(earlier / "quota-audit.json", {**gate, "ok": False})
        with self.assertRaisesRegex(m.old.Refused, "prior_audit_missing"):
            m.prior_gates(self.args, campaign)
        put(earlier / "quota-audit.json", gate)
        self.args.boot_id = "previous"
        with self.assertRaisesRegex(m.old.Refused, "host_boot_reused"):
            m.prior_gates(self.args, campaign)

    def test_prior_chain_detects_changed_audit_analyses_activation_and_input_boot(self):
        campaign, earlier, _ = self.prior_fixture()
        for name in (
            "audit.json",
            "analysis.json",
            "startup-analysis.json",
            "enable-profiles.json",
            "inputs.json",
        ):
            path = earlier / name
            original = path.read_bytes()
            value = json.loads(original)
            if name == "audit.json":
                value["export_pins"]["manifest_sha256"] = "f" * 64
            elif name == "inputs.json":
                value["boot_id"] = "edited-to-look-fresh"
            else:
                value["changed"] = True
            put(path, value)
            with self.assertRaisesRegex(
                m.old.Refused, "prior_quota_binding|prior_evidence_changed|prior_input_binding"
            ):
                m.prior_gates(self.args, campaign)
            path.write_bytes(original)
        m.prior_gates(self.args, campaign)

    def test_quota_audit_uses_original_export_pin_and_preserves_failures(self):
        self.freeze()
        with self.host():
            prepared = m.prepare_variants(self.args)
        _, trial, target, _ = m.inputs(self.args)
        put(
            target / "inputs.json",
            {k: prepared[k] for k in ("host", "boot_id", "identity_path", "known_hosts")},
        )
        native = {
            "ok": True,
            "campaign": m.old.pin(self.args.campaign),
            "export_pins": {"manifest_sha256": "e" * 64},
        }
        put(target / "audit.json", native)
        put(target / "startup-analysis.json", {"status": "extracted"})
        profile = {
            "ok": True,
            "campaign": m.old.pin(self.args.campaign),
            "legacy_audit": m.old.pin(target / "audit.json"),
            "analysis": m.old.pin(target / "startup-analysis.json"),
        }
        put(target / "profile-audit.json", profile)
        with mock.patch.object(
            m.quota, "audit_export", side_effect=m.quota.Refused("world_vm_readback")
        ):
            with self.assertRaisesRegex(m.quota.Refused, "world_vm_readback"):
                m.quota_audit(self.args)
        self.assertFalse((target / "quota-audit.json").exists())

        def accepted(args):
            self.assertEqual(args.manifest_sha256, "e" * 64)
            self.assertEqual(args.run_id, trial["run_id"])
            result = {"quota": m.quota.QUOTAS["A"]}
            m.quota.write_new(args.out, result)
            return result

        with mock.patch.object(m.quota, "audit_export", side_effect=accepted):
            self.assertTrue(m.quota_audit(self.args)["quota_audited"])
        receipt = m.old.read(target / "quota-audit.json")
        self.assertEqual(receipt["profile_audit"], m.old.pin(target / "profile-audit.json"))
        m.checked(receipt["readback"])
        native["export_pins"]["manifest_sha256"] = "f" * 64
        put(target / "audit.json", native)
        with mock.patch.object(m.quota, "audit_export") as audit:
            with self.assertRaisesRegex(m.old.Refused, "native_audit_changed"):
                m.quota_audit(self.args)
            audit.assert_not_called()

    def test_dispatch_preserves_profile_activation_and_audit_order(self):
        self.freeze()
        calls = []
        with (
            mock.patch.object(
                m, "prepare_variants", side_effect=lambda a: calls.append("metadata")
            ),
            mock.patch.object(
                m.old, "cmd_prepare", side_effect=lambda a: calls.append("setup") or {}
            ),
            mock.patch.object(m, "bind_prepared", side_effect=lambda a: calls.append("bind")),
            mock.patch.object(
                m.profile, "enable_profiles", side_effect=lambda a: calls.append("dropins")
            ),
            mock.patch.dict(os.environ, {}, clear=False),
        ):
            m.dispatch(self.args)
            self.assertEqual(os.environ["OPENSWARM_SETUP_PROFILE"], "1")
        self.assertEqual(calls, ["metadata", "setup", "bind", "dropins"])
        calls = []
        self.args.command = "execute"
        with (
            mock.patch.object(m, "bind_prepared"),
            mock.patch.object(
                m.profile, "validate_activation", side_effect=lambda *a: calls.append("activation")
            ),
            mock.patch.object(
                m.old, "cmd_execute", side_effect=lambda a: calls.append("ordinary") or {}
            ),
            mock.patch.object(
                m.profile, "profile_audit", side_effect=lambda a: calls.append("profile") or {}
            ),
            mock.patch.object(m, "quota_audit", side_effect=lambda a: calls.append("quota") or {}),
        ):
            m.dispatch(self.args)
        self.assertEqual(calls, ["activation", "ordinary", "profile", "quota"])


if __name__ == "__main__":
    unittest.main()
