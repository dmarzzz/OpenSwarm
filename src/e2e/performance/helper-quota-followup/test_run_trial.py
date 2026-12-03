"""Synthetic follow-up contract checks; no SSH, provider or model calls."""
import argparse
import contextlib
import copy
import importlib.util
import json
from pathlib import Path
import shlex
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("helper_quota_followup_tested", HERE / "run_trial.py")
d = importlib.util.module_from_spec(spec)
spec.loader.exec_module(d)


def save(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value))
    return d.old.pin(path)


class FollowupTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.stack = contextlib.ExitStack()
        self.addCleanup(self.stack.close)
        self.campaign_root = self.root / "followup"
        self.campaign_root.mkdir()
        self.trials = self.campaign_root / "trials"
        self.original = self.root / "original/campaign.json"
        self.stopped = self.original.parent / "trials/trial-1-A"
        self.retained = self.original.parent / "retention/trial-1-A-failed"
        self.cleanup = self.original.parent / "cleanup/imgabfac2a.json"
        self.cpu = {"kernel": "6.8.0-142-generic", "logical_cpus": [
            {k: "fixture" for k in d.CPU_FIELDS} for _ in range(16)]}
        self.source = self.root / "source.py"
        self.source.write_text("# frozen fixture\n")
        self.controller, self.parent, self.variants, self.snapshot, self.binding = [
            self.root / (n + ".json") for n in ("controller", "parent", "variants", "snapshot", "binding")]
        for path in (self.controller, self.parent, self.variants, self.snapshot, self.binding):
            save(path, {"fixture": path.name})
        self.arms = {}
        for arm in ("A", "B"):
            kit = self.root / arm / "kit"
            manifest = save(kit / "kit.json", {"arm": arm})
            policy = save(self.root / arm / "policy.json", {"services": {}})
            self.arms[arm] = {"source_commit": d.SOURCE, "kit_digest": manifest["sha256"], "kit": str(kit),
                "kit_on_host": f"/opt/openswarm-build/{d.SOURCE}/helper-quota/{arm}/kit",
                "artifacts": {"openswarm": {"sha256": "a" * 64, "bytes": 10, "executable": True}},
                "policy": policy, "quota_percent": d.quota.QUOTAS[arm]}
        self.spec = d.profile.LEGACY / "openswarm.toml"
        save(self.original, {"schema": d.base.SCHEMA, "allocation": d.base.ALLOCATION,
            "scripts": [d.old.pin(self.source)], "spec": d.old.pin(self.spec),
            "parent": d.old.pin(self.parent), "variants": d.old.pin(self.variants),
            "snapshot": d.old.pin(self.snapshot), "snapshot_binding": d.old.pin(self.binding),
            "controllers": {"A": d.old.pin(self.controller), "B": d.old.pin(self.controller)}, "arms": self.arms})
        failure = {"phase": "quota-readback-command", "returncode": 1}
        save(self.stopped / "direct-workflow.json", {"ok": False, "run_id": "imgab102112a",
            "first_failure": failure, "quota_readback": failure})
        save(self.stopped / "quota-readback-command.json", failure)
        for name in ("inputs.json", "quota-readback-command.intent.json",
                     "quota-readback-command.stdout", "quota-readback-command.stderr"):
            save(self.stopped / name, {"preserved": name})
        save(self.original.parent / "trials/preparation-1.json", {"boot_id": "original-boot", "cpu": self.cpu})
        for name, value in {"ROOT": self.campaign_root, "TRIAL_ROOT": self.trials, "ORIGINAL": self.original,
                            "ORIGINAL_SHA": d.old.digest(self.original), "STOPPED": self.stopped,
                            "RETAINED": self.retained, "CLEANUP": self.cleanup}.items():
            self.stack.enter_context(patch.object(d, name, value))
        self.stack.enter_context(patch.object(d, "script_paths", return_value=[self.source]))
        self.stack.enter_context(patch.object(d.shared, "viewer_files", return_value=[]))
        self.stack.enter_context(patch.object(d.shared, "retention_files", return_value=[]))
        self.common = self.stack.enter_context(patch.object(d, "common_inputs", return_value=(
            {"arms": self.arms}, {}, d.old.pin(self.binding))))
        self.args = argparse.Namespace(command="init", parent=self.parent, variants=self.variants,
            snapshot=self.snapshot, controller=self.controller, spec=self.spec,
            output=self.campaign_root / "campaign.json", campaign=self.campaign_root / "campaign.json",
            root=self.trials, order=1, port=8832, host="root@192.0.2.1", boot_id="followup-boot-1",
            view_confirmed=True)
        d.initialize(self.args)
        self.campaign, self.trial, self.target, self.host_root = d.inputs(self.args)

    def test_exact_remaining_ba_pair_and_narrow_prediction(self):
        self.assertEqual(self.campaign["allocation"], [
            {"order": 1, "pair": 1, "arm": "B", "run_id": "imgab102113b"},
            {"order": 2, "pair": 1, "arm": "A", "run_id": "imgab102115a"}])
        self.assertEqual(self.campaign["leases"], {"1": "imgabfac3b", "2": "imgabfac5a"})
        self.assertEqual((self.campaign["nominal_calls"], self.campaign["maximum_calls"]), (600, 720))
        self.assertFalse(self.campaign["prediction"]["publication_authorized"])
        self.assertFalse(self.campaign["prediction"]["original_two_pair_criterion"])
        self.assertEqual(self.target.name, "trial-1-B")

    def test_extra_order_or_original_namespace_refuses(self):
        for order in (0, 3, True):
            self.args.order = order
            with self.assertRaises(d.old.Refused):
                d.inputs(self.args)
        self.args.order = 1
        self.args.root = self.original.parent / "trials"
        with self.assertRaisesRegex(d.old.Refused, "diagnostic_namespace"):
            d.inputs(self.args)

    def test_original_prediction_or_extra_budget_refuses(self):
        for change in ({"prediction": {"factory_reduction_each_pair_min": 0.25}},
                       {"maximum_calls": 721}, {"allocation": d.base.ALLOCATION},
                       {"kind": "paired"}, {"viewer_port": 8833}):
            save(self.args.campaign, {**self.campaign, **change})
            with self.assertRaises(d.old.Refused):
                d.inputs(self.args)

    def test_original_failure_cannot_be_reclassified_or_omitted(self):
        path = self.stopped / "direct-workflow.json"
        value = d.old.read(path)
        save(path, {**value, "ok": True})
        with self.assertRaisesRegex(d.old.Refused, "original_failure_changed"):
            d.inputs(self.args)
        save(path, value)
        (self.stopped / "quota-readback-command.stderr").unlink()
        with self.assertRaises(OSError):
            d.inputs(self.args)

    def test_changed_original_failure_bytes_or_runtime_refuses(self):
        (self.stopped / "quota-readback-command.stderr").write_text("changed")
        with self.assertRaisesRegex(d.old.Refused, "original_evidence_changed"):
            d.inputs(self.args)
        self.source.write_text("changed")
        with self.assertRaisesRegex(d.old.Refused, "runtime_changed"):
            d.inputs(self.args)

    def test_borrowed_calls_are_scoped_without_original_mutation(self):
        self.assertEqual(d.base.ROOT.name, "helper-quota")
        self.assertEqual(len(d.base.ALLOCATION), 4)
        self.assertEqual(d.base.quota.SCHEMA, "openswarm.helper-quota.live.v1")
        self.assertEqual(d.quota.SCHEMA, "openswarm.helper-quota.live.v2")
        self.args.command = "prepare"
        with patch.object(d.shared, "controller", return_value={"root": "/fixture", "entry": "host.py"}), \
             patch.object(d, "prepare", return_value={"scoped": True}) as prepare, \
             patch.dict(d.os.environ, {}, clear=False):
            self.assertEqual(d.dispatch(self.args), {"scoped": True})
            prepare.assert_called_once_with(self.args)
            self.assertIs(d.old.inputs, d.inputs)

    def test_preflight_contacts_no_host(self):
        self.args.command = "preflight"
        with patch.object(d.ops, "owned") as owner:
            self.assertFalse(d.dispatch(self.args)["workload_started"])
            owner.assert_not_called()

    def test_borrowed_prepare_uses_new_b_policy_root_and_original_cpu_gate(self):
        lease = self.root / "cloud/imgabfac3b"
        for name, value in (("resources.json", {"ipv4": "192.0.2.1"}), ("config.json", {}), ("lease.json", {})):
            save(lease / name, value)
        self.args.identity = lease / "keys/bootstrap_ed25519"
        self.args.known_hosts = lease / "keys/known_hosts"
        self.args.provider_key_file = self.root / "never-read.key"
        save(self.args.known_hosts, {})
        save(self.snapshot, {"image": {"image": "250783726"}})
        save(self.args.campaign, {**self.campaign, "snapshot": d.old.pin(self.snapshot)})
        run = SimpleNamespace(root=lease, keys=lease / "keys",
            config={"image": "250783726", "size": "g-16vcpu-64gb", "region": "sfo2"})
        probe = {"boot_id": self.args.boot_id, "kernel": self.cpu["kernel"], "cpus": 16, "kvm": True,
                 "machine": "x86_64", "deployments": [], "processes": []}
        seen = []
        def prepare(args):
            save(self.target / "inputs.json", {})
            seen.extend(d.old.host_command(self.host_root, "setup", self.trial["run_id"]))
            return {"prepared": True}
        expected = {arm: value["kit_digest"] for arm, value in self.arms.items()}
        with patch.object(d, "owned", return_value=run), patch.object(d.socket, "socket"), \
             patch.object(d, "original_cleanup", return_value=[]), patch.object(d.ops, "probe", return_value=probe), \
             patch.object(d.ops, "ssh", side_effect=[json.dumps(self.cpu), json.dumps(expected)]), \
             patch.object(d.old, "cmd_prepare", side_effect=prepare), patch.object(d.profile, "enable_profiles"), \
             patch.object(d, "prepared_files", return_value=[]):
            self.assertTrue(d.prepare(self.args)["prepared"])
        self.assertEqual(seen[seen.index("--policy") + 1], self.arms["B"]["policy"]["path"])
        self.assertEqual(d.old.read(self.trials / "preparation-1.json")["trial"], self.trial)
        self.assertTrue((self.target / "prepared-binding.json").is_file())

    def test_cpu_matches_original_and_pair(self):
        d.validate_cpu(self.cpu, self.cpu["kernel"])
        other = copy.deepcopy(self.cpu)
        other["logical_cpus"][2]["microcode"] = "changed"
        with self.assertRaisesRegex(d.old.Refused, "cpu_identity_changed"):
            d.validate_cpu(other, self.cpu["kernel"])
        with self.assertRaisesRegex(d.old.Refused, "cpu_identity_changed"):
            d.validate_cpu(self.cpu, self.cpu["kernel"], other)

    def test_first_prepare_requires_failed_host_cleanup_and_distinct_boot(self):
        with patch.object(d, "original_cleanup", side_effect=d.old.Refused("original_cleanup_missing")):
            with self.assertRaisesRegex(d.old.Refused, "original_cleanup_missing"):
                d.prior_gates(self.args, self.campaign)
        with patch.object(d, "original_cleanup", return_value=[]):
            self.assertEqual(d.prior_gates(self.args, self.campaign), [])
            self.args.boot_id = "original-boot"
            with self.assertRaisesRegex(d.old.Refused, "original_host_boot_reused"):
                d.prior_gates(self.args, self.campaign)

    def test_second_prepare_requires_all_prior_audits(self):
        self.args.order = 2
        with patch.object(d, "original_cleanup", return_value=[]):
            with self.assertRaises(FileNotFoundError):
                d.prior_gates(self.args, self.campaign)

    def cleanup_fixture(self):
        run, lease, rid = "imgab102112a", "imgabfac2a", "original-rid"
        host = self.original.parent / "trials/host" / run
        export = host / "export"
        member = save(export / "tree/item.json", {"evidence": True})
        archive = save(export / "evidence.tar.gz", {"fixture": True})
        manifest = save(export / "manifest.json", {"run_id": run, "archive_sha256": archive["sha256"],
            "files": {"tree/item.json": member["sha256"]}})
        export_pins = {"manifest_sha256": manifest["sha256"], "archive_sha256": archive["sha256"]}
        save(host / "config.json", {"rid": rid})
        save(host / "receipts/10-export.json", {"ok": True, "data": export_pins})
        audits = self.original.parent / "diagnostic-retention/trial-1-A/audits-1"
        analysis = save(audits / "analysis.json", {"native": True})
        native = save(audits / "audit.json", {"ok": True, "campaign": d.old.pin(self.original),
            "analysis": analysis, "export_pins": export_pins})
        q = {"schema": "openswarm.helper-quota.failed-trial-retention.v1", "run_id": run, "lease": lease,
            "campaign_accepted": False, "quota_accepted": False, "original_workflow_ok": False,
            "campaign": d.old.pin(self.original), "inputs": d.old.pin(self.stopped / "inputs.json"),
            "workflow": d.old.pin(self.stopped / "direct-workflow.json"),
            "failed_quota_receipt": d.old.pin(self.stopped / "quota-readback-command.json"),
            "failed_quota_stderr": d.old.pin(self.stopped / "quota-readback-command.stderr"),
            "actor": d.old.pin(self.source), "native_audit": native, "native_analysis": analysis,
            "startup_analysis": analysis, "factory_analysis": analysis, "original_files": [d.old.pin(self.stopped / "inputs.json")],
            "audit_phases": [], "export_pins": export_pins}
        qualification = save(audits / "qualification.json", q)
        result = {"ok": True, "secured": True, "download_hash_verified": True, "run_id": run, "lease": lease,
            "rid": rid, "digest": "sha256:" + "d" * 64, "bytes": 99, "qualification": qualification,
            "campaign_accepted": False, "quota_accepted": False, "original_workflow_ok": False}
        save(self.retained / "result.json", result)
        save(self.retained / "intent.json", {"rid": rid, "lease": lease, "sourceName": run,
            "audit": native, "export_pins": export_pins, "qualification": qualification,
            "campaign_accepted": False, "quota_accepted": False, "original_workflow_ok": False})
        save(self.retained / "secured.json", {"rid": rid, "gate": {"ok": True, "secured": [rid]}})
        save(self.retained / "stored-hash.json", {"digest": result["digest"], "bytes": 99})
        save(self.retained / "push.json", {"exit": 0, "notice": 202,
            "bundle": {"digest": result["digest"], "bytes": 99},
            "push": {"rid": rid, "digest": result["digest"], "size": 99}})
        save(self.cleanup, {"run_id": lease, "cleanup": {"run_id": lease, "verified": True,
            "remaining_by_tag_or_name": [], "local_worker_keys_absent": True,
            "provider_readbacks": [{"http_status": 404}]}, "ssh_port_absent": True,
            "archive_gate": {"ok": True, "discard_unarchived": False, "secured": [rid]}})
        return host, q

    def test_failed_original_retention_is_complete_without_campaign_acceptance(self):
        self.cleanup_fixture()
        pins = d.original_cleanup()
        self.assertTrue(all(d.old.pin(p["path"]) == p for p in pins))
        self.assertFalse(d.old.read(self.stopped / "direct-workflow.json")["ok"])

    def test_failed_retention_cannot_substitute_rid_or_download(self):
        host, _ = self.cleanup_fixture()
        for path, replacement in ((host / "config.json", {"rid": "foreign"}),
                                   (self.retained / "stored-hash.json", {"digest": "foreign", "bytes": 99})):
            original = d.old.read(path)
            save(path, replacement)
            with self.assertRaisesRegex(d.old.Refused, "original_retention_binding_changed"):
                d.original_cleanup()
            save(path, original)

    def test_failed_retention_still_requires_export_and_teardown_readbacks(self):
        host, _ = self.cleanup_fixture()
        path = self.cleanup
        down = d.old.read(path)
        save(path, {**down, "ssh_port_absent": False})
        with self.assertRaisesRegex(d.old.Refused, "original_cleanup_missing"):
            d.original_cleanup()
        save(path, down)
        (host / "export/tree/item.json").write_text("changed")
        with self.assertRaisesRegex(d.old.Refused, "prior_export_member_changed"):
            d.original_cleanup()

    def test_qualification_constituents_cannot_change(self):
        _, qualification = self.cleanup_fixture()
        Path(qualification["native_analysis"]["path"]).write_text("changed")
        with self.assertRaisesRegex(d.old.Refused, "original_qualification_source_changed"):
            d.original_cleanup()

    def execute_fixture(self):
        save(self.target / "viewer-ready.json", {"port": 8832})
        save(self.target / "setup.json", {"elapsed_monotonic_ms": 10})
        self.stack.enter_context(patch.object(d, "validate_prepared", return_value={"host": self.args.host}))
        self.stack.enter_context(patch.object(d, "owned"))
        self.stack.enter_context(patch.object(d.profile, "validate_activation"))
        self.stack.enter_context(patch.object(d.old, "viewer_where", return_value={"kind": "ssh",
            "name": self.trial["run_id"], "ip": "192.0.2.1"}))

    def test_failed_v2_readback_still_exports_closes_and_stays_failed(self):
        self.execute_fixture()
        seen = []
        def phase(target, label, argv, **kwargs):
            seen.append(label)
            if label == "quota-readback-command":
                self.assertEqual(shlex.split(argv[-1])[3], d.quota.SCRIPT)
            return {"phase": label, "outcome": "completed", "returncode": int(label == "quota-readback-command"),
                    "elapsed_monotonic_ms": 1}
        with patch.object(d.old, "phase", side_effect=phase), patch.object(d, "audit") as audit:
            with self.assertRaisesRegex(d.old.Refused, "workflow_failed_first_failure_retained"):
                d.execute(self.args)
            audit.assert_not_called()
        self.assertEqual(seen, ["run", "quota-readback-command", "export", "close"])
        self.assertFalse(d.old.read(self.target / "direct-workflow.json")["ok"])
        self.assertEqual(d.old.read(self.target / "direct-workflow.json")["sum_command_monotonic_ms"], 13)

    def test_unknown_workload_never_retries_or_exports(self):
        self.execute_fixture()
        with patch.object(d.old, "phase", return_value={"phase": "run", "returncode": None,
             "outcome": "unknown_after_local_timeout", "elapsed_monotonic_ms": 1}) as phase:
            with self.assertRaises(d.old.Refused):
                d.execute(self.args)
            self.assertEqual(phase.call_count, 1)

    def test_successful_commands_still_require_audits(self):
        self.execute_fixture()
        with patch.object(d.old, "phase", return_value={"returncode": 0, "outcome": "completed", "elapsed_monotonic_ms": 1}), \
             patch.object(d, "live_readback", return_value={"returncode": 0}), \
             patch.object(d, "audit", side_effect=d.old.Refused("factory_missing")) as audit:
            with self.assertRaisesRegex(d.old.Refused, "factory_missing"):
                d.execute(self.args)
            audit.assert_called_once_with(self.args)


if __name__ == "__main__":
    unittest.main()
