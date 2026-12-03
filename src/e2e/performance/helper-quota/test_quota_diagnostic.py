"""Offline native-pack and retained-evidence contracts; no actual native command."""
import argparse
import copy
import hashlib
import importlib.util
import json
from pathlib import Path
import tempfile
import tomllib
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("helper_quota_tested", HERE / "quota_diagnostic.py")
quota = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(quota)


def fixture_manifest():
    return {"schema": "openswarm.native-kit.v1", "declared_source_revision": quota.SOURCE,
            "artifacts": {name: {"sha256": hashlib.sha256(b"tool").hexdigest(), "bytes": 4,
                                  "executable": name == "openswarm"} for name in quota.ARTIFACTS},
            "registration_template": {"artifacts": {name: "/kit/artifacts/" + name for name in quota.ARTIFACTS},
                                      "caps": {"helper": {"cpu_quota_percent": 50, "memory_max_mib": 512},
                                               "world": {"cpu_quota_percent": 100}},
                                      "world_limits": {"cpu_quota": "50000 100000"}}}


def fixture_policy():
    return {"services": {"helper": {"cpu": {"quota_us": 50000, "period_us": 100000}, "memory": 512},
                         "world": {"cpu": {"quota_us": 100000, "period_us": 100000}}}}


class Fixture:
    """Mock only the native executable, retaining the actual repack/collect path."""
    def __init__(self, root, module=quota):
        self.q = module
        self.root = root.resolve()
        self.parent = self.root / "parent"
        self.remote = self.root / "remote"
        (self.parent / "artifacts").mkdir(parents=True)
        (self.parent / "artifacts/openswarm").write_bytes(b"tool")
        self.manifest = fixture_manifest()
        self.q.write_new(self.parent / "kit.json", self.manifest)
        self.policy = self.root / "policy.json"
        self.q.write_new(self.policy, fixture_policy())
        self.patch = mock.patch.multiple(self.q, PARENT_REMOTE=str(self.parent), REMOTE=str(self.remote),
                                         PARENT_DIGEST=self.q.sha(self.parent / "kit.json"),
                                         POLICY_DIGEST=self.q.sha(self.policy))
        self.patch.start()
        self.build = self.root / "build.json"
        self.q.write_new(self.build, {"commit": self.q.SOURCE, "kit_digest": self.q.PARENT_DIGEST,
                                     "kit": str(self.parent), "kit_on_host": str(self.parent)})
        self.calls = []

    def close(self):
        self.patch.stop()

    def native(self, argv, stdout, stderr, **kwargs):
        self.calls.append(argv)
        if argv[3] == "pack":
            output = Path(argv[argv.index("--out") + 1])
            source = Path(argv[argv.index("--input") + 1])
            template = tomllib.loads(source.read_text())
            value = copy.deepcopy(self.manifest)
            value["registration_template"]["caps"]["helper"]["cpu_quota_percent"] = template["caps"]["helper"]["cpu_quota_percent"]
            output.mkdir()
            self.q.write_new(output / "kit.json", value)
            stdout.write(b'{"packed":true}\n')
        else:
            stdout.write(json.dumps({"verified": True, "kit_digest": argv[-1], "artifacts": 10}).encode())
        return argparse.Namespace(returncode=0)

    def pack(self, arm):
        directory = self.remote / arm
        directory.mkdir(parents=True)
        with mock.patch.object(self.q.subprocess, "run", side_effect=self.native):
            return self.q.repack(argparse.Namespace(arm=arm, parent=self.parent, out=directory / "kit",
                                                    records=directory / "records", policy=self.policy,
                                                    parent_digest=self.q.PARENT_DIGEST))

    def collection(self):
        self.pack("A")
        self.pack("B")
        out = self.root / "collected.json"
        value = self.q.collect(argparse.Namespace(parent_receipt=self.build, a=self.remote / "A",
                                                  b=self.remote / "B", out=out))
        return out, value


class QuotaDiagnostic(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.f = Fixture(Path(self.temp.name))
        self.addCleanup(self.f.close)

    def test_actual_repack_collect_chain_and_same_artifacts(self):
        path, value = self.f.collection()
        self.assertEqual(quota.validate_variants(path, quota.sha(path)), value)
        self.assertEqual(value["arms"]["A"]["artifacts"], value["arms"]["B"]["artifacts"])
        self.assertEqual([c[3] for c in self.f.calls], ["verify", "pack", "verify"] * 2)
        for arm, amount in quota.QUOTAS.items():
            variant = value["arms"][arm]
            self.assertEqual(variant["quota_percent"], amount)
            self.assertEqual(quota.read(variant["policy"]["path"])["services"]["helper"]["cpu"]["quota_us"], amount * 1000)
        with self.assertRaises(FileExistsError):
            quota.collect(argparse.Namespace(parent_receipt=self.f.build, a=self.f.remote / "A",
                                             b=self.f.remote / "B", out=path))

    def test_pair_rejects_any_other_manifest_change(self):
        mutations = [lambda b: b["artifacts"]["world-image"].update(bytes=5),
                     lambda b: b.update(declared_source_revision="f" * 40),
                     lambda b: b["registration_template"]["caps"]["helper"].update(memory_max_mib=1024),
                     lambda b: b["registration_template"]["caps"]["helper"].update(memory_max_mib=512.0),
                     lambda b: b["registration_template"]["caps"]["world"].update(cpu_quota_percent=200),
                     lambda b: b["registration_template"].update(world_limits={"cpu_quota": "100000 100000"})]
        for mutate in mutations:
            a = fixture_manifest()
            b = copy.deepcopy(a)
            b["registration_template"]["caps"]["helper"]["cpu_quota_percent"] = 100
            mutate(b)
            with self.assertRaisesRegex(quota.Refused, "more_than_helper_quota_changed"):
                quota.pair(a, b)
        for bad in (True, 100.0, 50, 200):
            a = fixture_manifest()
            b = copy.deepcopy(a)
            b["registration_template"]["caps"]["helper"]["cpu_quota_percent"] = bad
            with self.assertRaisesRegex(quota.Refused, "treatment_quota"):
                quota.pair(a, b)

    def test_policy_only_changes_integer_helper_quota(self):
        a = fixture_policy()
        b = quota.policy_for(a, "B")
        self.assertEqual(quota.policy_pair(a, b)["period_us"], 100000)
        for field, value in (("period_us", 200000), ("quota_us", 100000.0)):
            altered = copy.deepcopy(b)
            altered["services"]["helper"]["cpu"][field] = value
            with self.assertRaises(quota.Refused):
                quota.policy_pair(a, altered)
        same_number = copy.deepcopy(b)
        same_number["services"]["helper"]["memory"] = 512.0
        with self.assertRaisesRegex(quota.Refused, "more_than_helper_policy_changed"):
            quota.policy_pair(a, same_number)
        b["services"]["world"]["cpu"]["quota_us"] = 200000
        with self.assertRaisesRegex(quota.Refused, "more_than_helper_policy_changed"):
            quota.policy_pair(a, b)

    def test_rendering_preserves_all_other_template_values(self):
        original = fixture_manifest()
        value = tomllib.loads(quota.input_bytes(original, self.f.parent, "B").decode())
        value["caps"]["helper"]["cpu_quota_percent"] = 50
        for name in value["artifacts"]:
            self.assertEqual(value["artifacts"][name], str(self.f.parent / "artifacts" / name))
            value["artifacts"][name] = "/kit/artifacts/" + name
        self.assertEqual(value, original["registration_template"])

    def test_native_failure_retained_without_verified_receipt(self):
        directory = self.f.remote / "A"
        directory.mkdir(parents=True)
        args = argparse.Namespace(arm="A", parent=self.f.parent, out=directory / "kit", records=directory / "records",
                                  policy=self.f.policy, parent_digest=quota.PARENT_DIGEST)
        with mock.patch.object(quota.subprocess, "run", return_value=argparse.Namespace(returncode=17)):
            with self.assertRaisesRegex(quota.Refused, "parent-verify_failed"):
                quota.repack(args)
        self.assertEqual(quota.read(directory / "records/parent-verify.json")["exit"], 17)
        self.assertTrue((directory / "records/intent.json").is_file())
        self.assertFalse((directory / "records/receipt.json").exists())
        with mock.patch.object(quota.subprocess, "run") as run:
            with self.assertRaisesRegex(quota.Refused, "output_already_exists"):
                quota.repack(args)
            run.assert_not_called()

    def test_rehashed_wrong_native_command_is_still_refused(self):
        self.f.pack("A")
        records = self.f.remote / "A/records"
        path = records / "output-verify.intent.json"
        path.write_text(json.dumps({"argv": ["arbitrary"]}))
        receipt = quota.read(records / "receipt.json")
        receipt["steps"]["output-verify"][".intent.json"] = quota.pin(path)
        (records / "receipt.json").write_text(json.dumps(receipt))
        with self.assertRaisesRegex(quota.Refused, "native_command_changed"):
            quota.variant(self.f.remote / "A", "A", self.f.manifest)

    def test_rehashed_false_verification_is_still_refused(self):
        self.f.pack("B")
        records = self.f.remote / "B/records"
        path = records / "output-verify.stdout"
        path.write_text(json.dumps({"verified": False, "kit_digest": "0" * 64, "artifacts": 10}))
        receipt = quota.read(records / "receipt.json")
        receipt["steps"]["output-verify"][".stdout"] = quota.pin(path)
        (records / "receipt.json").write_text(json.dumps(receipt))
        with self.assertRaisesRegex(quota.Refused, "native_verification_readback"):
            quota.variant(self.f.remote / "B", "B", self.f.manifest)

    def test_collection_rehashes_policy_and_all_step_files(self):
        path, value = self.f.collection()
        for relative in ("records/policy.json", "records/pack.stderr", "records/registration.toml"):
            target = self.f.remote / "B" / relative
            before = target.read_bytes()
            target.write_bytes(before + b" ")
            with self.assertRaises(quota.Refused):
                quota.validate_variants(path)
            target.write_bytes(before)
        value["arms"]["B"]["quota_percent"] = 50
        path.write_text(json.dumps(value))
        with self.assertRaisesRegex(quota.Refused, "variant_changed"):
            quota.validate_variants(path)

    def test_bounded_unique_finite_regular_metadata(self):
        path = self.f.root / "bad.json"
        for raw, reason in ((b'{"a":1,"a":2}', "duplicate_key"),
                            (b'{"a":NaN}', "nonfinite_json"), (b"x" * (quota.MAX_JSON + 1), "metadata_bound")):
            path.write_bytes(raw)
            with self.assertRaisesRegex(quota.Refused, reason):
                quota.read(path)
        path.unlink()
        path.symlink_to(self.f.policy)
        with self.assertRaisesRegex(quota.Refused, "metadata_not_regular"):
            quota.read(path)
        with self.assertRaisesRegex(quota.Refused, "metadata_not_regular"):
            quota.pin(path)

    def test_manifest_requires_exact_ten_artifacts_and_types(self):
        value = fixture_manifest()
        value["artifacts"]["openswarm"]["bytes"] = True
        path = self.f.root / "invalid.json"
        path.write_text(json.dumps(value))
        with self.assertRaisesRegex(quota.Refused, "artifact_pin"):
            quota.manifest(path, quota.sha(path))
        value = fixture_manifest()
        del value["artifacts"]["witness"]
        path.write_text(json.dumps(value))
        with self.assertRaisesRegex(quota.Refused, "artifact_set"):
            quota.manifest(path, quota.sha(path))


if __name__ == "__main__":
    unittest.main()
