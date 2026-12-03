"""Local contract tests; no provider, SSH, workload or viewer process is started."""
from __future__ import annotations

import argparse
import copy
import hashlib
import importlib.util
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import types
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parent


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


driver = load("ssh_test_driver", HERE / "run_trial.py")
analysis = load("ssh_test_analysis", driver.ANALYZER)
ops = driver.ops


def save(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value))


def kit_receipt(root):
    directory = root / "kit"
    manifest = {"declared_source_revision": ops.NATIVE_SOURCE, "artifacts": {
        name: {"sha256": "a" * 64, "bytes": 1, "executable": False} for name in ops.ARTIFACTS}}
    save(directory / "kit.json", manifest)
    receipt = root / "build.json"
    save(receipt, {"commit": ops.NATIVE_SOURCE, "kit_digest": driver.old.digest(directory / "kit.json"),
                  "kit": str(directory), "kit_on_host": f"/opt/openswarm-build/{ops.NATIVE_SOURCE}/kit"})
    return receipt


def snapshot(root, receipt):
    kit = ops.load_kit(receipt)
    path = root / "snapshot.json"
    save(path, {"schema": "openswarm.image-ab.snapshot/1", "experiment": ops.EXPERIMENT,
        "kit_count": 1, "native_source": ops.NATIVE_SOURCE, "build_receipt": ops.pin(receipt),
        "kits": [kit], "seal": {"power": "off"}, "kit_verified": {
            "verified": True, "kit_digest": kit["digest"], "artifacts": 10},
        "image": {"image": "123"}, "cloud_root": str((root / "cloud").resolve()), "lease": "imgabsshrbuild"})
    return path


class SnapshotTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.receipt = kit_receipt(self.root)

    def test_one_kit_keeps_every_native_artifact_pin(self):
        record = ops.check_snapshot(snapshot(self.root, self.receipt))
        self.assertEqual(record["kit_count"], 1)
        self.assertEqual(set(record["kits"][0]["artifacts"]), ops.ARTIFACTS)

    def test_wrong_native_source_and_missing_artifact_refuse(self):
        manifest = self.root / "kit/kit.json"
        for change in (lambda x: x.update(declared_source_revision="f" * 40),
                       lambda x: x["artifacts"].pop("world-image")):
            with self.subTest(change=change):
                kit_receipt(self.root)
                value = json.loads(manifest.read_text())
                change(value)
                save(manifest, value)
                receipt = json.loads(self.receipt.read_text())
                receipt["kit_digest"] = driver.old.digest(manifest)
                save(self.receipt, receipt)
                with self.assertRaises(ops.legacy.Refused):
                    ops.load_kit(self.receipt)

    def test_foreign_snapshot_refuses_before_provision(self):
        path = snapshot(self.root, self.receipt)
        value = json.loads(path.read_text())
        value["experiment"] = "old-campaign"
        save(path, value)
        with mock.patch.object(ops.legacy, "cmd_provision") as provision:
            with self.assertRaisesRegex(ops.legacy.Refused, "one-kit"):
                ops.cmd_provision(argparse.Namespace(image="123", snapshot_receipt=path))
            provision.assert_not_called()

    def test_changed_build_receipt_refuses_snapshot_adoption(self):
        path = snapshot(self.root, self.receipt)
        self.receipt.write_text(self.receipt.read_text() + " ")
        with self.assertRaisesRegex(ops.legacy.Refused, "binding changed"):
            ops.check_snapshot(path)

    def run_snapshot(self, *, active=False, verify=True, stale=False, seal_failure=False):
        args = argparse.Namespace(kit_receipt=self.receipt, boot_id="boot", cloud_root=self.root / "cloud",
                                  output=self.root / "new-snapshot.json")
        run = types.SimpleNamespace(id="imgabsshbuild", provider=mock.Mock())
        run.provider.snapshots.return_value = []
        worker = mock.Mock()
        worker.seal_and_power_off.return_value = {"power": "off"}
        worker.snapshot.return_value = {"image": "123"}
        if seal_failure:
            worker.seal_and_power_off.side_effect = ops.legacy.Refused("failed seal")
        bake, lease = mock.Mock(), mock.Mock()
        bake.Bake.return_value = worker
        host = {"kernel": "6.8.0-142-generic", "boot_id": "other" if stale else "boot", "machine": "x86_64",
                "cpus": 16, "kvm": True, "deployments": [], "processes": []}
        kit = ops.load_kit(self.receipt)
        replies = [json.dumps({"empty": True, "build_processes": [{"pid": 1, "name": "cargo"}] if active else []}),
                   json.dumps({"verified": verify, "kit_digest": kit["digest"], "artifacts": 10})]
        with mock.patch.object(ops.legacy, "owned", return_value=run), \
                mock.patch.object(ops.legacy, "modules", return_value=(bake, None, None, lease)), \
                mock.patch.object(ops.legacy, "probe", return_value=host), \
                mock.patch.object(ops.legacy, "ssh", side_effect=replies) as ssh:
            if active or not verify or stale or seal_failure:
                with self.assertRaises(ops.legacy.Refused):
                    ops.cmd_snapshot(args)
                worker.snapshot.assert_not_called()
                if not seal_failure:
                    worker.seal_and_power_off.assert_not_called()
                else:
                    self.assertTrue(args.output.with_suffix(".intent.json").is_file())
                    self.assertFalse(args.output.exists())
            else:
                value = ops.cmd_snapshot(args)
                self.assertEqual(value["kit_count"], 1)
                self.assertEqual(sum("native kit verify" in call.args[1] for call in ssh.call_args_list), 1)
                self.assertEqual(ops.check_snapshot(args.output), value)
                worker.seal_and_power_off.assert_called_once_with(run)
                worker.snapshot.assert_called_once()

    def test_snapshot_verifies_once_then_uses_existing_seal(self):
        self.run_snapshot()

    def test_active_build_blocks_snapshot(self):
        self.run_snapshot(active=True)

    def test_failed_native_verification_blocks_snapshot(self):
        self.run_snapshot(verify=False)

    def test_stale_boot_blocks_snapshot(self):
        self.run_snapshot(stale=True)

    def test_seal_failure_keeps_intent_without_success(self):
        self.run_snapshot(seal_failure=True)


class ControllerFreezeTests(unittest.TestCase):
    def test_real_git_source_proof_excludes_tests_and_rejects_tampered_snapshot(self):
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            repo, copied = root / "source", root / "copied"
            repo.mkdir()
            for prefix in driver.RUNTIME_ROOTS:
                path = repo / prefix
                path = path if prefix.endswith("openswarm-host") else path / "fixture.txt"
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("committed runtime\n")
            (repo / driver.WORKFLOW).parent.mkdir(parents=True, exist_ok=True)
            (repo / driver.WORKFLOW).write_text("committed workflow\n")
            (repo / "src/host/openswarm-host").write_text("committed entry\n")
            tests = repo / "src/host/tests/test_fixture.py"
            tests.parent.mkdir(parents=True)
            tests.write_text("test source\n")
            def git(*argv):
                return subprocess.run(["git", "-C", str(repo), *argv], check=True, capture_output=True).stdout.decode().strip()
            git("init", "-q")
            git("add", ".")
            git("-c", "user.name=Local Test", "-c", "user.email=local@example.invalid", "commit", "-qm", "fixture")
            commit = git("rev-parse", "HEAD")
            shutil.copytree(repo / "src", copied / "src")
            (copied / "src/host/tests/test_fixture.py").write_text("unrelated tests differ\n")
            args = argparse.Namespace(source_root=copied, source_commit=commit, output=root / "controller.json")
            with mock.patch.object(driver.old, "REPO", repo):
                driver.freeze_controller(args)
                self.assertEqual(driver.controller(args.output)["source_commit"], commit)
                (copied / driver.WORKFLOW).write_text("tampered runtime\n")
                with self.assertRaisesRegex(driver.old.Refused, "snapshot_changed"):
                    driver.controller(args.output)
                forged = driver.old.read(args.output)
                forged["files"] = driver.runtime_files(copied)
                save(args.output, forged)
                with self.assertRaisesRegex(driver.old.Refused, "differ_from_commit"):
                    driver.controller(args.output)

    def test_runtime_symlink_rejected(self):
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            (root / "src").symlink_to(HERE.parents[2], target_is_directory=True)
            with self.assertRaises(driver.old.Refused):
                driver.runtime_files(root)


class CampaignTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        receipt = kit_receipt(self.root)
        self.controllers = {}
        self.source_records = {}
        for arm, commit in driver.CONTROLLERS.items():
            directory = self.root / arm
            for prefix in driver.RUNTIME_ROOTS:
                path = directory / prefix
                path = path if prefix.endswith("openswarm-host") else path / "fixture.txt"
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("shared runtime\n")
            (directory / driver.WORKFLOW).parent.mkdir(parents=True, exist_ok=True)
            (directory / driver.WORKFLOW).write_text(arm + " workflow\n")
            (directory / "src/host/openswarm-host").write_text("shared entry\n")
            files = driver.runtime_files(directory)
            objects = {}
            for path, value in files.items():
                data = (directory / path).read_bytes()
                objects[path] = {"mode": value["mode"], "blob": hashlib.sha1(
                    b"blob " + str(len(data)).encode() + b"\0" + data).hexdigest()}
            self.source_records[commit] = objects
            record = self.root / (arm + ".json")
            save(record, {"schema": driver.CONTROLLER_SCHEMA, "source_commit": commit, "root": str(directory),
                          "files": files, "git_objects": objects, "entry": "src/host/openswarm-host"})
            self.controllers[arm] = record
        patch = mock.patch.object(driver, "committed_files", side_effect=lambda c: self.source_records[c])
        patch.start()
        self.addCleanup(patch.stop)
        self.viewer = self.root / "viewer/tap/osviz.py"
        self.viewer.parent.mkdir(parents=True)
        self.viewer.write_text("frozen viewer\n")
        (self.viewer.parent.parent / "web").mkdir()
        (self.viewer.parent.parent / "web/index.html").write_text("frozen page\n")
        viewer_patch = mock.patch.object(driver.old, "VIEWER", self.viewer)
        viewer_patch.start()
        self.addCleanup(viewer_patch.stop)
        resolver = self.root / "resolver"
        resolver.write_bytes(b"resolver")
        for name, value in (("TRIAL_ROOT", self.root / "trials"), ("CLOUD_ROOT", self.root / "cloud")):
            patch = mock.patch.object(driver, name, value)
            patch.start()
            self.addCleanup(patch.stop)
        self.args = argparse.Namespace(kit_receipt=receipt, snapshot=snapshot(self.root, receipt),
            controller_a=self.controllers["A"], controller_b=self.controllers["B"], resolver=resolver,
            output=self.root / "campaign.json", spec=driver.profile.LEGACY / "openswarm.toml")
        driver.initialize(self.args)

    def trial(self, order=1):
        return argparse.Namespace(campaign=self.args.output, order=order, root=self.root / "trials")

    def test_exact_two_allocations_identical_native_arms(self):
        campaign, trial, _, _ = driver.inputs(self.trial())
        self.assertEqual(campaign["arms"]["A"], campaign["arms"]["B"])
        self.assertEqual((trial["arm"], trial["run_id"]), ("B", "imgab101951b"))
        second = driver.inputs(self.trial(2))[1]
        self.assertEqual((second["arm"], second["run_id"]), ("A", "imgab101952a"))
        with self.assertRaisesRegex(driver.old.Refused, "trial_order"):
            driver.inputs(self.trial(3))

    def test_snapshot_change_refuses_before_dispatch(self):
        self.args.snapshot.write_text(self.args.snapshot.read_text() + " ")
        with self.assertRaisesRegex(driver.old.Refused, "campaign_input_changed"):
            driver.inputs(self.trial())

    def test_runtime_change_refuses_before_dispatch(self):
        (self.root / "B" / driver.WORKFLOW).write_text("changed")
        with self.assertRaisesRegex(driver.old.Refused, "snapshot_changed"):
            driver.inputs(self.trial())

    def test_post_freeze_sibling_module_package_and_extension_are_rejected(self):
        for name in ("json.py", "json/__init__.py", "json.so"):
            with self.subTest(name=name):
                path = self.root / "B/src/host" / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("injected importable code\n")
                with self.assertRaisesRegex(driver.old.Refused, "snapshot_changed"):
                    driver.inputs(self.trial())
                path.unlink()
                if path.parent.name == "json":
                    path.parent.rmdir()

    def test_viewer_import_root_changes_refuse_campaign(self):
        for name in ("json.py", "json/__init__.py", "json.so"):
            with self.subTest(name=name):
                path = self.viewer.parent / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("injected importable code\n")
                with self.assertRaisesRegex(driver.old.Refused, "viewer_files_changed"):
                    driver.inputs(self.trial())
                path.unlink()
                if path.parent.name == "json":
                    path.parent.rmdir()

    def test_current_retention_modules_are_pinned_and_bytecode_is_excluded(self):
        campaign = driver.old.read(self.args.output)
        paths = {p["path"] for p in campaign["retention_files"]}
        for name in ("archive.py", "core.py", "setup_profile.py", "__init__.py"):
            self.assertIn(str(driver.old.REPO / "src/host/oswhost" / name), paths)
        before = driver.viewer_files()
        cache = self.viewer.parent / "__pycache__"
        cache.mkdir()
        (cache / "osviz.cpython-312.pyc").write_bytes(b"ordinary generated bytecode")
        self.assertEqual(driver.viewer_files(), before)
        driver.inputs(self.trial())

    def test_additional_runtime_difference_refuses_pair(self):
        a = driver.controller(self.controllers["A"])
        b = driver.controller(self.controllers["B"])
        b["files"]["src/host/openswarm-host"]["sha256"] = "f" * 64
        with mock.patch.object(driver, "controller", side_effect=[a, b]):
            with self.assertRaisesRegex(driver.old.Refused, "workflow_only"):
                driver.controller_pair(self.controllers)

    def test_arm_entrypoint_selected_before_old_dispatch(self):
        args = self.trial(2)
        args.command = "stop-view"
        with mock.patch.object(driver.profile, "dispatch", return_value={"fixture": True}) as dispatch, \
                mock.patch.object(driver.old, "HOST"), mock.patch.object(driver.profile, "inputs"), \
                mock.patch.object(driver.old, "inputs"), mock.patch.object(driver.profile, "profile_audit"):
            def checked(value):
                self.assertEqual(driver.old.HOST, self.root / "A/src/host/openswarm-host")
                return {"fixture": True}
            dispatch.side_effect = checked
            self.assertEqual(driver.dispatch(args), {"fixture": True})

    def test_second_prepare_requires_prior_audits(self):
        args = self.trial(2)
        args.boot_id = "new"
        with self.assertRaises(FileNotFoundError):
            driver.prior_gates(args, driver.old.read(self.args.output))

    def test_prior_input_boot_change_cannot_bypass_freshness(self):
        args = self.trial(2)
        args.boot_id = "new-boot"
        campaign = driver.old.read(self.args.output)
        prior = campaign["allocation"][0]
        target = args.root / "trial-1-B"
        target.mkdir(parents=True)
        known = self.root / "known_hosts"
        known.write_text("pinned host key")
        initial = {**prior, "campaign": driver.old.pin(args.campaign), "host": "root@192.0.2.1",
            "boot_id": "old-boot", "arm_pins": campaign["arms"]["B"], "known_hosts": driver.old.pin(known),
            "spec": campaign["spec"], "resolver": campaign["resolver"]}
        save(target / "inputs.json", initial)
        save(target / "prepared.json", {"ok": True})
        save(args.root / "host" / prior["run_id"] / "config.json", {
            "host": initial["host"], "kit": {"digest": initial["arm_pins"]["kit_digest"]},
            "spec": {"sha256": campaign["spec"]["sha256"]}})
        for name in ("analysis.json", "startup-analysis.json", "enable-profiles.json"):
            save(target / name, {"fixture": True})
        save(target / "audit.json", {"ok": True, "campaign": initial["campaign"],
                                     "analysis": driver.old.pin(target / "analysis.json")})
        save(target / "profile-audit.json", {"ok": True, "campaign": initial["campaign"],
            "run_id": prior["run_id"], "controller": campaign["controllers"]["B"],
            "legacy_audit": driver.old.pin(target / "audit.json"), "inputs": driver.old.pin(target / "inputs.json"),
            "analysis": driver.old.pin(target / "startup-analysis.json"),
            "activation": driver.old.pin(target / "enable-profiles.json")})
        driver.prior_gates(args, campaign)
        initial["boot_id"] = "forged-boot"
        save(target / "inputs.json", initial)
        with self.assertRaisesRegex(driver.old.Refused, "prior_controller_binding"):
            driver.prior_gates(args, campaign)

    def test_preflight_is_read_only_and_does_not_dispatch_workload(self):
        args = self.trial(1)
        args.command = "preflight"
        with mock.patch.object(driver.profile, "dispatch") as dispatch:
            result = driver.dispatch(args)
        dispatch.assert_not_called()
        self.assertTrue(result["ok"])
        self.assertFalse(result["workload_started"])
        self.assertEqual(result["trial"]["arm"], "B")
        self.assertFalse(args.root.exists())

    def test_old_allocation_prefix_schema_or_port_cannot_be_reused(self):
        original = driver.old.read(self.args.output)
        changes = ({"number_prefix": "10194"}, {"schema": "openswarm.ssh-finalization.campaign.v1"},
                   {"viewer_port": 8830}, {"allocation": list(reversed(original["allocation"]))})
        for change in changes:
            with self.subTest(change=change):
                save(self.args.output, dict(original, **change))
                with self.assertRaises(driver.old.Refused):
                    driver.inputs(self.trial())
        save(self.args.output, original)

    def test_old_trial_root_refuses_before_prepare_dispatch(self):
        args = self.trial()
        args.root = self.root / "old-campaign/trials"
        args.command = "prepare"
        with mock.patch.object(driver.profile, "dispatch") as dispatch:
            with self.assertRaisesRegex(driver.old.Refused, "repeat_trial_root_changed"):
                driver.dispatch(args)
        dispatch.assert_not_called()
        self.assertFalse(args.root.exists())

    def test_old_snapshot_builder_or_cloud_root_refuse(self):
        original = driver.old.read(self.args.snapshot)
        for change in ({"lease": "imgabsshbuild"}, {"cloud_root": str(self.root / "old-cloud")}):
            with self.subTest(change=change):
                save(self.args.snapshot, dict(original, **change))
                with self.assertRaisesRegex(driver.old.Refused, "repeat_snapshot_ownership_changed"):
                    driver.repeat_snapshot(self.args.snapshot)
        save(self.args.snapshot, original)

    def test_same_runtime_different_source_commit_refuses_repeat(self):
        records = {arm: driver.controller(path) for arm, path in self.controllers.items()}
        records["A"]["source_commit"] = "a" * 40
        with mock.patch.object(driver, "controller", side_effect=records.values()):
            with self.assertRaisesRegex(driver.old.Refused, "repeat_controller_sources_changed"):
                driver.controller_pair(self.controllers)

    def test_analyzer_function_dependencies_cannot_be_removed_from_freeze(self):
        record = driver.old.read(self.args.output)
        for path in (driver.SHARED / "run_trial.py", driver.SHARED / "ops.py", driver.ANALYZER):
            self.assertIn(driver.old.pin(path), record["scripts"])
        record["scripts"] = [row for row in record["scripts"] if row["path"] != str(driver.SHARED / "ops.py")]
        save(self.args.output, record)
        with self.assertRaisesRegex(driver.old.Refused, "campaign_script_set_changed"):
            driver.inputs(self.trial())


class AnalysisTests(unittest.TestCase):
    def profile(self, names):
        return {"schema": analysis.startup.setup_schema.SCHEMA, "source": "controller-diagnostics",
            "sealed": False, "clock": "monotonic", "elapsed_ns": 1000,
            "diagnostic_errors": 0, "dropped_records": 0, "stderr_at_limit": 0,
            "remote_coverage": "absent", "remote_operations": [], "client_actions": [
                {"sequence": i, "operation": n, "transport": "ssh", "outcome": "ok",
                 "start_offset_ns": 100 * i, "elapsed_ns": 50} for i, n in enumerate(names)]}

    def test_finalization_primary_excludes_between_request_gaps(self):
        a = analysis.finalization(self.profile(analysis.OPERATIONS["A"]), "A")
        b = analysis.finalization(self.profile(analysis.OPERATIONS["B"]), "B")
        self.assertEqual((a["client_request_sum_ns"], a["first_start_to_last_end_ns"]), (150, 250))
        self.assertEqual((b["request_count"], b["client_request_sum_ns"]), (1, 50))

    def test_finalization_rejects_wrong_arm_duplicate_and_failure(self):
        for names in (analysis.OPERATIONS["B"], analysis.OPERATIONS["A"] * 2, analysis.OPERATIONS["A"][:-1]):
            with self.assertRaises(analysis.startup.base.EvidenceError):
                analysis.finalization(self.profile(names), "A")
        value = self.profile(analysis.OPERATIONS["A"])
        value["client_actions"][1]["outcome"] = "failed"
        with self.assertRaisesRegex(analysis.startup.base.EvidenceError, "request_failed"):
            analysis.finalization(value, "A")

    def records(self):
        values = {}
        aggregate = {"schema": analysis.startup.setup_schema.SCHEMA,
                     "source": "controller-receipts", "sealed": False, "phases": {}}
        for name, index in (("egress", 8), ("execute", 9)):
            profile = self.profile(analysis.START_OPERATIONS[name])
            values[Path("receipts") / f"{index:02}-{name}.json"] = {
                "ok": True, "run_id": "run", "step": name, "setup_profile": profile}
            aggregate["phases"][name] = {"coverage": "observed", "ok": True, "profile": copy.deepcopy(profile)}
        values["setup-profile.json"] = aggregate
        return values

    def validate(self, values):
        reader = types.SimpleNamespace(read=lambda path, **_: values[path])
        return analysis.controller_start_profiles(reader, Path("receipts"), "run")

    def test_complete_client_only_profiles_are_accepted(self):
        self.assertEqual(set(self.validate(self.records())), {"egress", "execute"})

    def test_loss_missing_label_export_mismatch_and_out_of_bound_refuse(self):
        for key, value in (("dropped_records", 1), ("stderr_at_limit", 1), ("diagnostic_errors", 1),
                           ("remote_coverage", "incomplete"), ("elapsed_ns", 1)):
            with self.subTest(key=key):
                records = self.records()
                profile = records[Path("receipts/09-execute.json")]["setup_profile"]
                profile[key] = value
                records["setup-profile.json"]["phases"]["execute"]["profile"] = copy.deepcopy(profile)
                with self.assertRaises(analysis.startup.base.EvidenceError):
                    self.validate(records)
        for mutation in (lambda r: r[Path("receipts/09-execute.json")]["setup_profile"]["client_actions"].pop(),
                         lambda r: r["setup-profile.json"]["phases"].pop("execute"),
                         lambda r: r.pop(Path("receipts/08-egress.json"))):
            records = self.records()
            mutation(records)
            with self.assertRaises((analysis.startup.base.EvidenceError, KeyError)):
                self.validate(records)


if __name__ == "__main__":
    unittest.main()
