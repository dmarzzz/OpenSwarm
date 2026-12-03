"""Offline comparison orchestration; all host, viewer and cloud calls are mocked."""
import argparse
import contextlib
import copy
import importlib.util
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("helper_quota_driver_tests", HERE / "run_trial.py")
d = importlib.util.module_from_spec(spec)
spec.loader.exec_module(d)


def save(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value))
    return d.old.pin(path)


class DriverTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.campaign_root = self.root / "campaign"
        self.trials = self.campaign_root / "trials"
        self.cloud = self.root / "cloud"
        self.campaign_root.mkdir()
        self.script = self.root / "script.py"
        self.script.write_text("# frozen fixture\n")
        self.parent = self.root / "parent.json"
        self.controller = self.root / "controller.json"
        self.variants = self.root / "collected.json"
        self.snapshot = self.root / "snapshot.json"
        self.binding = self.root / "snapshot.binding.json"
        self.pilot = self.root / "pilot.json"
        for path in (self.parent, self.controller, self.variants, self.snapshot, self.binding, self.pilot):
            save(path, {"fixture": path.name})
        self.arms = {}
        for arm in ("A", "B"):
            kit = self.root / arm / "kit"
            manifest = save(kit / "kit.json", {"arm": arm})
            policy = save(self.root / arm / "policy.json", {"services": {"helper": {"cpu": {"quota_us": d.quota.QUOTAS[arm] * 1000, "period_us": 100000}}}})
            self.arms[arm] = {"source_commit": d.SOURCE, "kit_digest": manifest["sha256"], "kit": str(kit),
                "kit_on_host": f"/opt/openswarm-build/{d.SOURCE}/helper-quota/{arm}/kit",
                "artifacts": {"openswarm": {"sha256": "a" * 64, "bytes": 10, "executable": True}},
                "policy": policy, "quota_percent": d.quota.QUOTAS[arm]}
        self.stack = contextlib.ExitStack()
        self.addCleanup(self.stack.close)
        for key, value in {"ROOT": self.campaign_root, "TRIAL_ROOT": self.trials,
                           "CLOUD_ROOT": self.cloud, "PILOT_CAMPAIGN": self.pilot}.items():
            self.stack.enter_context(patch.object(d, key, value))
        self.stack.enter_context(patch.object(d, "script_paths", return_value=[self.script]))
        self.stack.enter_context(patch.object(d.shared, "viewer_files", return_value=[]))
        self.stack.enter_context(patch.object(d.shared, "retention_files", return_value=[]))
        self.stack.enter_context(patch.object(d, "common_inputs", return_value=(
            {"arms": self.arms}, {}, d.old.pin(self.binding))))
        self.args = argparse.Namespace(command="init", parent=self.parent, variants=self.variants,
            snapshot=self.snapshot, controller=self.controller, spec=d.profile.LEGACY / "openswarm.toml",
            output=self.campaign_root / "campaign.json", campaign=self.campaign_root / "campaign.json",
            root=self.trials, order=1, port=8832, host="root@192.0.2.1", boot_id="boot-1",
            identity=self.cloud / "imgabfac2a/keys/bootstrap_ed25519",
            known_hosts=self.cloud / "imgabfac2a/keys/known_hosts", provider_key_file=self.root / "never-read.key",
            view_confirmed=True)
        d.initialize(self.args)
        self.campaign = d.old.read(self.args.campaign)
        self.trial = d.ALLOCATION[0]
        self.target = self.trials / "trial-1-A"
        self.host_root = self.trials / "host"

    def test_exact_allocation_and_host_resolver(self):
        self.assertEqual([x["arm"] for x in d.inputs(self.args)[0]["allocation"]], ["A", "B", "B", "A"])
        self.assertEqual(self.campaign["resolver"], {"path": "host"})
        self.assertEqual(self.campaign["resolvers"]["A"]["artifact"], self.campaign["resolvers"]["B"]["artifact"])
        self.assertNotEqual(self.campaign["resolvers"]["A"]["binary_path"], self.campaign["resolvers"]["B"]["binary_path"])
        self.assertFalse(self.trials.exists())

    def test_changed_allocation_budget_or_viewer_refuses(self):
        for changes in ({"allocation": list(reversed(d.ALLOCATION))}, {"maximum_calls": 1441},
                        {"nominal_calls": 1500}, {"viewer_port": 8833}, {"resolver": {"path": "/old/mac-resolver"}}):
            save(self.args.campaign, {**self.campaign, **changes})
            with self.assertRaises(d.old.Refused):
                d.inputs(self.args)

    def test_wrong_namespace_or_extra_order_refuses(self):
        self.args.order = 5
        with self.assertRaises(d.old.Refused):
            d.inputs(self.args)
        self.args.order = 1
        self.args.root = self.root / "other"
        with self.assertRaises(d.old.Refused):
            d.inputs(self.args)

    def test_changed_script_or_arm_metadata_refuses(self):
        campaign = copy.deepcopy(self.campaign)
        campaign["arms"]["B"]["quota_percent"] = 200
        save(self.args.campaign, campaign)
        with self.assertRaises(d.old.Refused):
            d.inputs(self.args)
        save(self.args.campaign, self.campaign)
        self.script.write_text("changed")
        with self.assertRaises(d.old.Refused):
            d.inputs(self.args)

    def test_new_viewer_import_refuses(self):
        with patch.object(d.shared, "viewer_files", return_value=[d.old.pin(self.script)]):
            with self.assertRaises(d.old.Refused):
                d.inputs(self.args)

    def test_preflight_does_not_contact_host(self):
        self.args.command = "preflight"
        with patch.object(d.ops, "owned") as owner:
            result = d.dispatch(self.args)
            self.assertFalse(result["workload_started"])
            owner.assert_not_called()

    def test_prepare_forwards_exact_policy_and_retains_cpu(self):
        lease = self.cloud / d.LEASES[1]
        resources = {"ipv4": "192.0.2.1"}
        for name, value in (("resources.json", resources), ("config.json", {}), ("lease.json", {})):
            save(lease / name, value)
        save(self.args.known_hosts, {})
        save(self.snapshot, {"image": {"image": "snapshot-1"}})
        campaign = {**self.campaign, "snapshot": d.old.pin(self.snapshot)}
        save(self.args.campaign, campaign)
        run = SimpleNamespace(root=lease, keys=lease / "keys", config={"image": "snapshot-1", "size": "g-16vcpu-64gb", "region": "sfo2"})
        cpu = {"kernel": "6.8.0-142-generic", "logical_cpus": [{k: "fixture" for k in d.CPU_FIELDS}] * 16}
        probe = {"boot_id": "boot-1", "kernel": cpu["kernel"], "cpus": 16, "kvm": True,
                 "machine": "x86_64", "deployments": [], "processes": []}
        seen = []
        def prepare(args):
            self.target.mkdir()
            save(self.target / "inputs.json", {})
            seen.extend(d.old.host_command(self.host_root, "setup", self.trial["run_id"]))
            return {"prepared": True}
        expected = {arm: value["kit_digest"] for arm, value in self.arms.items()}
        with patch.object(d, "owned", return_value=run), patch.object(d.socket, "socket"), \
             patch.object(d.ops, "probe", return_value=probe), patch.object(d.ops, "ssh", side_effect=[json.dumps(cpu), json.dumps(expected)]), \
             patch.object(d.old, "cmd_prepare", side_effect=prepare), patch.object(d.profile, "enable_profiles"), \
             patch.object(d, "prepared_files", return_value=[]):
            self.assertTrue(d.prepare(self.args)["prepared"])
        index = seen.index("--policy")
        self.assertEqual(seen[index + 1], self.arms["A"]["policy"]["path"])
        self.assertEqual(d.old.read(self.trials / "preparation-1.json")["cpu"], cpu)

    def prepare_execution(self):
        self.target.mkdir(parents=True)
        save(self.target / "viewer-ready.json", {"port": 8832})
        save(self.target / "setup.json", {"elapsed_monotonic_ms": 10})
        self.stack.enter_context(patch.object(d, "validate_prepared", return_value={"host": self.args.host, "boot_id": self.args.boot_id}))
        self.stack.enter_context(patch.object(d, "owned"))
        self.stack.enter_context(patch.object(d.profile, "validate_activation"))
        self.stack.enter_context(patch.object(d.old, "viewer_where", return_value={"kind": "ssh", "name": self.trial["run_id"], "ip": "192.0.2.1"}))

    def execute_with(self, failure=None):
        self.prepare_execution()
        order = []
        def phase(target, label, argv, **kwargs):
            order.append(label)
            return {"phase": label, "outcome": "completed", "returncode": int(label == failure), "elapsed_monotonic_ms": 1}
        def diagnostic(*args):
            order.append("readback")
            return {"phase": "readback", "outcome": "completed", "returncode": int(failure == "readback"), "elapsed_monotonic_ms": 5}
        with patch.object(d.old, "phase", side_effect=phase), patch.object(d, "live_readback", side_effect=diagnostic), \
             patch.object(d, "audit", return_value={"ok": True}) as audit:
            if failure:
                with self.assertRaises(d.old.Refused):
                    d.execute(self.args)
                audit.assert_not_called()
            else:
                self.assertTrue(d.execute(self.args)["ok"])
        return order

    def test_quota_readback_precedes_export_and_is_separate_timing(self):
        self.assertEqual(self.execute_with(), ["run", "readback", "export", "close"])
        direct = d.old.read(self.target / "direct-workflow.json")
        self.assertEqual(direct["sum_command_monotonic_ms"], 13)
        self.assertEqual(direct["quota_readback"]["elapsed_monotonic_ms"], 5)

    def test_failed_readback_still_exports_and_closes(self):
        self.assertEqual(self.execute_with("readback"), ["run", "readback", "export", "close"])
        self.assertFalse(d.old.read(self.target / "direct-workflow.json")["ok"])

    def test_failed_run_retains_failure_and_does_not_read_quota(self):
        self.assertEqual(self.execute_with("run"), ["run", "export", "close"])
        self.assertEqual(d.old.read(self.target / "direct-workflow.json")["first_failure"]["phase"], "run")

    def test_unknown_run_state_does_not_start_export(self):
        self.prepare_execution()
        with patch.object(d.old, "phase", return_value={"phase": "run", "outcome": "unknown_after_local_timeout",
             "returncode": None, "elapsed_monotonic_ms": 1}) as phase, patch.object(d, "live_readback") as readback:
            with self.assertRaises(d.old.Refused):
                d.execute(self.args)
            self.assertEqual(phase.call_count, 1)
            readback.assert_not_called()

    def test_malformed_live_json_retains_bytes_and_returns_failure(self):
        self.target.mkdir(parents=True)
        (self.target / "quota-readback-command.stdout").write_bytes(b"malformed")
        with patch.object(d.old, "phase", return_value={"returncode": 0, "outcome": "completed"}):
            result = d.live_readback(self.target, self.host_root, self.trial)
        self.assertEqual(result["returncode"], 1)
        self.assertEqual((self.target / "quota-live.json").read_bytes(), b"malformed")
        self.assertTrue((self.target / "quota-decode-failure.json").exists())

    def test_cpu_complete_identity_and_cross_host_match(self):
        cpu = {"kernel": "6.8.0-142-generic", "logical_cpus": [{k: "fixture" for k in d.CPU_FIELDS} for _ in range(16)]}
        d.validate_cpu(cpu, cpu["kernel"], copy.deepcopy(cpu))
        for change in ("flags", "microcode", "model name"):
            other = copy.deepcopy(cpu)
            other["logical_cpus"][7][change] = "different"
            with self.assertRaisesRegex(d.old.Refused, "cpu_identity_changed"):
                d.validate_cpu(other, cpu["kernel"], cpu)
        del cpu["logical_cpus"][3]["flags"]
        with self.assertRaisesRegex(d.old.Refused, "cpu_probe_mismatch"):
            d.validate_cpu(cpu, cpu["kernel"])

    def prior_fixture(self):
        self.args.order = 2
        self.args.boot_id = "boot-2"
        initial = {**self.trial, "campaign": d.old.pin(self.args.campaign),
                   "arm_pins": self.arms["A"], "boot_id": "boot-1"}
        initial_pin = save(self.target / "inputs.json", initial)
        prep = save(self.trials / "preparation-1.json", {"trial": self.trial, "boot_id": "boot-1",
                                                       "campaign": d.old.pin(self.args.campaign)})
        binding = save(self.target / "prepared-binding.json", {"campaign": d.old.pin(self.args.campaign),
                        "inputs": initial_pin, "preparation": prep, "files": []})
        export = self.host_root / self.trial["run_id"] / "export"
        member = save(export / "tree/evidence.json", {"native": "fixture"})
        archive = save(export / "evidence.tar.gz", {"archive": "fixture"})
        manifest = save(export / "manifest.json", {"run_id": self.trial["run_id"],
            "archive_sha256": archive["sha256"], "files": {"tree/evidence.json": member["sha256"]}})
        export_pins = {"manifest_sha256": manifest["sha256"], "archive_sha256": archive["sha256"]}
        last = {}
        for name, output in (("audit", "analysis"), ("profile-audit", "startup-analysis"),
                             ("factory-audit", "factory-analysis"), ("quota-audit", "quota-analysis")):
            analysis = save(self.target / (output + ".json"), {"process": {"boot_id": "boot-1"}})
            row = {"ok": True, "campaign": d.old.pin(self.args.campaign), "inputs": initial_pin,
                   "prepared_binding": binding, "analysis": analysis}
            if name == "audit":
                row["export_pins"] = export_pins
            elif name == "profile-audit":
                row["legacy_audit"] = last
            elif name == "factory-audit":
                row["profile_audit"] = last
            else:
                row["factory_audit"] = last
            last = save(self.target / (name + ".json"), row)
        retained = self.campaign_root / "retention" / self.target.name
        rid, lease = "rid-fixture", d.LEASES[1]
        save(self.host_root / self.trial["run_id"] / "config.json", {"rid": rid})
        save(retained / "result.json", {"ok": True, "secured": True, "download_hash_verified": True,
             "run_id": self.trial["run_id"], "lease": lease, "rid": rid, "digest": "d" * 64, "bytes": 99})
        save(retained / "intent.json", {"rid": rid, "audit": d.old.pin(self.target / "audit.json"),
             "export_pins": export_pins, "lease": lease, "sourceName": self.trial["run_id"]})
        save(retained / "secured.json", {"rid": rid, "gate": {"ok": True, "secured": [rid]}})
        save(retained / "stored-hash.json", {"digest": "d" * 64, "bytes": 99})
        cleanup = self.campaign_root / "cleanup" / (lease + ".json")
        save(cleanup, {"run_id": lease, "cleanup": {"run_id": lease, "verified": True,
              "remaining_by_tag_or_name": [], "local_worker_keys_absent": True,
              "provider_readbacks": [{"resource": "droplet/1", "http_status": 404}]},
            "ssh_port_absent": True, "archive_gate": {"ok": True, "discard_unarchived": False, "secured": [rid]}})
        return retained, cleanup, export

    def test_prior_audits_full_export_retention_and_cleanup_gate(self):
        self.prior_fixture()
        pins = d.prior_gates(self.args, self.campaign)
        self.assertEqual(len(pins), 9)
        self.assertTrue(all(d.old.pin(p["path"]) == p for p in pins))

    def test_changed_prior_export_member_refuses(self):
        _, _, export = self.prior_fixture()
        (export / "tree/evidence.json").write_text("changed")
        with self.assertRaisesRegex(d.old.Refused, "prior_export_member_changed"):
            d.prior_gates(self.args, self.campaign)

    def test_prior_retention_and_cleanup_cannot_be_skipped(self):
        retained, cleanup, _ = self.prior_fixture()
        for path, key in ((retained / "result.json", "download_hash_verified"), (cleanup, "ssh_port_absent")):
            original = d.old.read(path)
            save(path, {**original, key: False})
            with self.assertRaises(d.old.Refused):
                d.prior_gates(self.args, self.campaign)
            save(path, original)
        down = d.old.read(cleanup)
        down["cleanup"]["provider_readbacks"][0]["http_status"] = 200
        save(cleanup, down)
        with self.assertRaisesRegex(d.old.Refused, "prior_cleanup_missing"):
            d.prior_gates(self.args, self.campaign)

    def test_prior_audit_input_binding_and_fresh_boot(self):
        self.prior_fixture()
        self.args.boot_id = "boot-1"
        with self.assertRaisesRegex(d.old.Refused, "host_boot_reused"):
            d.prior_gates(self.args, self.campaign)
        self.args.boot_id = "boot-2"
        initial = d.old.read(self.target / "inputs.json")
        initial["boot_id"] = "invented"
        save(self.target / "inputs.json", initial)
        with self.assertRaisesRegex(d.old.Refused, "prior_input_changed"):
            d.prior_gates(self.args, self.campaign)

    def test_actual_phase_receipts_coexist_with_factory_analysis(self):
        self.target.mkdir(parents=True)
        for name, value in (("inputs.json", {}), ("prepared-binding.json", {}),
                            ("enable-profiles.json", {"elapsed_monotonic_ms": 1}),
                            ("direct-workflow.json", {"ok": True, "sum_command_monotonic_ms": 2})):
            save(self.target / name, value)
        analyzer = self.root / "fake_analyzer.py"
        analyzer.write_text("import json,sys\nfrom pathlib import Path\np=Path(sys.argv[sys.argv.index('--output')+1]);p.open('x').write(json.dumps({'mode':sys.argv[1]}))\n")
        def native(*args):
            save(self.target / "audit.json", {"ok": True, "export_pins": {"manifest_sha256": "a" * 64}})
            return {"audited": True}
        with patch.object(d, "validate_prepared", return_value={"boot_id": "boot-1"}), \
             patch.object(d.old, "audit", side_effect=native), patch.object(d, "ANALYZER", analyzer), \
             patch.object(d, "quota_audit", return_value={"ok": True}):
            self.assertTrue(d.audit(self.args)["audited"])
        self.assertEqual(d.old.read(self.target / "factory-analysis.json"), {"mode": "factory"})
        self.assertEqual(d.old.read(self.target / "factory-analysis-command.json")["returncode"], 0)
        self.assertTrue((self.target / "factory-audit.json").exists())


if __name__ == "__main__":
    unittest.main()
