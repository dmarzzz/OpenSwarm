"""Offline quota contracts; no executable kit, network or cloud operation is invoked."""
import argparse
import copy
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import tomllib
import types
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parent
REPO = next(p for p in HERE.parents if (p / "src/host/oswhost/workflow.py").is_file())
sys.path.insert(0, str(REPO / "src/host"))
spec = importlib.util.spec_from_file_location("quota_draft", HERE / "quota_diagnostic.py")
quota = importlib.util.module_from_spec(spec)
spec.loader.exec_module(quota)
from oswhost import workflow  # noqa: E402


def manifest():
    names = ("openswarm", "lifecycle-helper", "witness", "kernel", "guest-image", "world-image")
    return {"schema": "openswarm.native-kit.v1", "declared_source_revision": "a" * 40,
            "artifacts": {name: {"sha256": "1" * 64, "bytes": 10, "executable": name == "openswarm"}
                          for name in names},
            "registration_template": {"run_id": "kit", "artifacts": {n: "/kit/artifacts/" + n for n in names},
                "world_limits": {"cpu_quota": "50000 100000", "mem_mib": "256"},
                "agent_limits": {"cpu_quota": "50000 100000"}, "world": {"memory_mib": 512},
                "caps": {"world": {"cpu_quota_percent": 100}}, "gateway": {"mode": "mock", "models": []}}}


def readbacks(value="50000 100000"):
    helper = {"run": "imgab1231a", "admission": {"world_limits": {
        "cpu_max": {"quota_us": int(value.split()[0]), "period_us": 100000},
        "expected_readback": {"cpu_max": value}}}, "recipes": [
        {"role": role, "participant": who, "settings": {"cpu_quota": value}}
        for role, who in (("live_world", "world"), ("replay_world", "world-replay"))]}
    receipts = [{"run": "imgab1231a", "status": {"role": role, "handle": str(index), "failure": None},
                 "startup": {"admitted": {"cgroup": {"cpu_max": value}}}}
                for index, role in enumerate(("live_world", "replay_world"))]
    return helper, receipts


class QuotaPair(unittest.TestCase):
    def pair(self):
        a = manifest()
        b = copy.deepcopy(a)
        b["registration_template"]["world_limits"]["cpu_quota"] = quota.QUOTAS["B"]
        return a, b

    def test_only_quota_is_allowed(self):
        self.assertTrue(quota.pair(*self.pair())["all_artifacts_identical"])
        mutations = [lambda b: b["artifacts"]["world-image"].update(sha256="f" * 64),
                     lambda b: b.update(declared_source_revision="b" * 40),
                     lambda b: b["registration_template"]["caps"]["world"].update(cpu_quota_percent=200),
                     lambda b: b["registration_template"]["world_limits"].update(mem_mib="512")]
        for mutation in mutations:
            a, b = self.pair()
            mutation(b)
            with self.assertRaisesRegex(quota.Refused, "more_than_world_quota_changed"):
                quota.pair(a, b)

    def test_wrong_or_same_quota_refuses(self):
        a, b = self.pair()
        for value in ("50000 100000", "max 100000", "200000 100000"):
            b["registration_template"]["world_limits"]["cpu_quota"] = value
            with self.assertRaisesRegex(quota.Refused, "treatment_quota"):
                quota.pair(a, b)

    def test_rendering_preserves_template_and_points_only_at_parent_artifacts(self):
        original = manifest()
        value = tomllib.loads(quota.input_bytes(original, Path("/owned/parent")).decode())
        self.assertEqual(value["world_limits"]["cpu_quota"], quota.QUOTAS["B"])
        value["world_limits"]["cpu_quota"] = quota.QUOTAS["A"]
        for name in value["artifacts"]:
            self.assertEqual(value["artifacts"][name], f"/owned/parent/artifacts/{name}")
            value["artifacts"][name] = f"/kit/artifacts/{name}"
        self.assertEqual(value, original["registration_template"])

    def test_unknown_template_shape_refuses(self):
        for value in (None, 1.5, [{"nested": True}]):
            with self.assertRaisesRegex(quota.Refused, "unsupported_template_value"):
                quota.toml({"field": value})

    def test_digest_and_duplicate_keys_refuse(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "kit.json"
            path.write_text(json.dumps(manifest()))
            self.assertEqual(quota.manifest(path, quota.sha(path)), manifest())
            with self.assertRaisesRegex(quota.Refused, "metadata_digest_mismatch"):
                quota.manifest(path, "0" * 64)
            path.write_text('{"a":1,"a":2}')
            with self.assertRaisesRegex(quota.Refused, "duplicate_key"):
                quota.read(path)

    def test_existing_repack_output_refuses_before_execution(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            args = argparse.Namespace(parent=root, parent_digest="0" * 64, out=root, records=root / "records")
            with mock.patch.object(quota, "execute") as execute:
                with self.assertRaisesRegex(quota.Refused, "output_already_exists"):
                    quota.repack(args)
                execute.assert_not_called()

    def test_repack_both_arms_preserves_binary_source_and_records_exact_inputs(self):
        for arm in quota.QUOTAS:
            with self.subTest(arm=arm), tempfile.TemporaryDirectory() as temp:
                root = Path(temp).resolve()
                parent = root / "parent"
                (parent / "artifacts").mkdir(parents=True)
                tool = parent / "artifacts/openswarm"
                tool.write_bytes(b"fixture: never executed")
                value = manifest()
                value["artifacts"]["openswarm"].update(sha256=quota.sha(tool), bytes=tool.stat().st_size)
                (parent / "kit.json").write_text(json.dumps(value))
                args = argparse.Namespace(parent=parent, parent_digest=quota.sha(parent / "kit.json"),
                                          out=root / "output", records=root / "records", arm=arm)
                calls = []
                def native(records, name, command):
                    calls.append(name)
                    self.assertEqual(command[0], str(tool))
                    if name == "pack":
                        encoded = tomllib.loads((records / "registration.toml").read_text())
                        self.assertEqual(encoded["world_limits"]["cpu_quota"], quota.QUOTAS[arm])
                        self.assertEqual(encoded["artifacts"]["openswarm"], str(tool))
                        output = copy.deepcopy(value)
                        output["registration_template"]["world_limits"]["cpu_quota"] = quota.QUOTAS[arm]
                        args.out.mkdir()
                        (args.out / "kit.json").write_text(json.dumps(output))
                with mock.patch.object(quota, "execute", side_effect=native):
                    receipt = quota.repack(args)
                self.assertEqual(calls, ["parent-verify", "pack", "output-verify"])
                self.assertEqual(receipt["binary_source_revision"], value["declared_source_revision"])
                self.assertEqual(receipt["output_manifest"], quota.pin(args.out / "kit.json"))
                self.assertEqual(receipt["parent_manifest"], quota.pin(parent / "kit.json"))
                self.assertEqual(receipt["arm"], arm)


class ReadbackProof(unittest.TestCase):
    def test_registered_admitted_and_observed_quota_agree(self):
        for value in quota.QUOTAS.values():
            result = quota.validate_readbacks(*readbacks(value), value, "imgab1231a")
            self.assertEqual(set(result["root_vm_readbacks"]), {"live_world", "replay_world"})

    def test_each_missing_or_changed_boundary_refuses(self):
        mutations = [
            ("guest_process_quota", lambda h, r: h["recipes"][0]["settings"].update(cpu_quota=quota.QUOTAS["B"])),
            ("admitted_quota", lambda h, r: h["admission"]["world_limits"]["cpu_max"].update(quota_us=100000)),
            ("world_vm_readback", lambda h, r: r[1]["startup"]["admitted"]["cgroup"].update(cpu_max=quota.QUOTAS["B"])),
            ("world_startup_missing", lambda h, r: r.pop()),
            ("duplicate_world_startup", lambda h, r: r.append(copy.deepcopy(r[0]))),
            ("receipt_run", lambda h, r: r[0].update(run="another-run")),
            ("world_handle_reused", lambda h, r: r[1]["status"].update(handle="0")),
        ]
        for refusal, mutate in mutations:
            with self.subTest(refusal=refusal):
                helper, receipts = readbacks()
                mutate(helper, receipts)
                with self.assertRaisesRegex(quota.Refused, refusal):
                    quota.validate_readbacks(helper, receipts, quota.QUOTAS["A"], "imgab1231a")


class AdmissionKitProfile(unittest.TestCase):
    def test_admission_uses_verified_kit_profile_not_checkout_or_policy_override(self):
        for amount in (50000, 100000):
            with self.subTest(quota=amount), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                directory, kit_dir = root / "admission", root / "kit"
                directory.mkdir()
                kit_dir.mkdir()
                kit = manifest()
                for name in workflow.REQUIRED_ARTIFACTS:
                    kit["artifacts"].setdefault(name, {"sha256": "f" * 64, "bytes": 10, "executable": False})
                kit["registration_template"]["world_limits"]["cpu_quota"] = f"{amount} 100000"
                (kit_dir / "kit.json").write_text(json.dumps(kit))
                (directory / "host-probe.json").write_text('{"observed_utc":"now"}')
                policy = root / "policy.json"
                policy.write_text('{"guest_recipes":{"world":{"cpu_quota_us":99999}}}')
                run = types.SimpleNamespace(root=root, id="imgab1231a", config={
                    "kit": {"path": str(kit_dir), "digest": quota.sha(kit_dir / "kit.json")},
                    "policy": {"path": str(policy)}})
                def planner(run, kit, where):
                    observed = json.loads((where / "policy.json").read_text())
                    self.assertEqual(observed["guest_recipes"]["world"]["cpu_quota_us"], amount)
                    return json.dumps({"observed_utc": "now", "plans": [{"name": "fixture", "manifest": {
                        "agents": 10, "live_world_guests": 1, "replay_world_guests": 1}, "admission": {
                            "world_cpu_us": amount}}]}).encode()
                with mock.patch.object(workflow, "summary", return_value={"agents": 10, "memory_mib": 576}), \
                        mock.patch.object(workflow, "read_profile", side_effect=AssertionError("checkout profile read")), \
                        mock.patch.object(workflow, "plan_on_host", side_effect=planner), \
                        mock.patch.dict("os.environ", {"OPENSWARM_AGENT_CPU_US": "", "OPENSWARM_CPU_OVERCOMMIT": ""}):
                    workflow.admit(run)
                self.assertEqual(json.loads((directory / "admission.json").read_text()), {"world_cpu_us": amount})
                (kit_dir / "kit.json").write_text(json.dumps(manifest()))
                if amount == 100000:
                    with mock.patch.object(workflow, "plan_on_host") as planner:
                        with self.assertRaisesRegex(workflow.Refusal, "kit-mismatch"):
                            workflow.admit(run)
                        planner.assert_not_called()


if __name__ == "__main__":
    unittest.main()
