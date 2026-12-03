"""Synthetic pilot contracts; no SSH, cloud, model or viewer process starts."""
import argparse
import copy
import importlib.util
import json
from pathlib import Path
import tempfile
import time
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("factory_driver_tests", HERE / "run_trial.py")
driver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(driver)


def save(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value))


class PilotTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.campaign_root = self.root / "campaign"
        self.trials = self.campaign_root / "trials"
        self.cloud = self.root / "cloud"
        self.campaign_root.mkdir()
        self.commit = "a" * 40
        self.controller = self.root / "controller.json"
        save(self.controller, {"source_commit": self.commit, "root": str(self.root / "controller"),
                               "entry": "src/host/openswarm-host"})
        self.kit = self.root / "kit"
        save(self.kit / "kit.json", {"schema": "openswarm.native-kit.v1", "declared_source_revision": self.commit,
             "artifacts": {name: {"sha256": "a" * 64, "bytes": 1, "executable": name == "openswarm"}
                           for name in driver.ARTIFACTS}})
        self.build = self.root / "build.json"
        save(self.build, {"commit": self.commit, "kit": str(self.kit),
             "kit_digest": driver.old.digest(self.kit / "kit.json"),
             "kit_on_host": f"/opt/openswarm-build/{self.commit}/kit"})
        self.resolver = self.root / "resolver"
        self.resolver.write_text("synthetic resolver never executed")
        self.script = self.root / "script.py"
        self.script.write_text("# synthetic dependency, never executed\n")
        self.viewer = self.root / "viewer.py"
        self.viewer.write_text("# synthetic viewer, never executed\n")
        self.retention = self.root / "retention.py"
        self.retention.write_text("# synthetic retention, never executed\n")
        for name, value in (("ROOT", self.campaign_root), ("TRIAL_ROOT", self.trials), ("CLOUD_ROOT", self.cloud)):
            patch = mock.patch.object(driver, name, value)
            patch.start()
            self.addCleanup(patch.stop)
        patches = [mock.patch.object(driver, "source_revision"),
                   mock.patch.object(driver, "script_paths", return_value=[self.script]),
                   mock.patch.object(driver.shared, "controller", side_effect=lambda p: driver.old.read(p)),
                   mock.patch.object(driver.shared, "viewer_files", side_effect=lambda: [driver.old.pin(self.viewer)]),
                   mock.patch.object(driver.shared, "retention_files", side_effect=lambda: [driver.old.pin(self.retention)])]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)
        self.campaign_path = self.campaign_root / "campaign.json"
        self.args = argparse.Namespace(command="init", kit_receipt=self.build, controller=self.controller,
            resolver=self.resolver, spec=driver.profile.LEGACY / "openswarm.toml", output=self.campaign_path,
            campaign=self.campaign_path, root=self.trials, order=1, port=8832,
            host="root@192.0.2.4", boot_id="synthetic-boot", build_ready=self.campaign_root / "ops/build-ready.json")
        driver.initialize(self.args)
        self.campaign = driver.old.read(self.campaign_path)
        self.probe = self.campaign_root / "ops/host-probe.json"
        save(self.probe, {"lease": driver.LEASE, "boot_id": self.args.boot_id, "kernel": "6.8.0-142-generic",
             "machine": "x86_64", "cpus": 16, "kvm": True, "deployments": [], "processes": [],
             "observed_at": time.time() - 2})
        self.ready = {"schema": "openswarm.helper-factory.build-ready.v1", "lease": driver.LEASE,
            "cloud_root": str(self.cloud), "host": self.args.host, "boot_id": self.args.boot_id,
            "build_receipt": driver.old.pin(self.build), "probe": driver.old.pin(self.probe),
            "build_state": {"empty": True, "build_processes": []},
            "kit_verified": {"verified": True, "kit_digest": self.campaign["arms"]["A"]["kit_digest"], "artifacts": 10},
            "observed_at": time.time() - 1}
        save(self.args.build_ready, self.ready)

    def test_exact_one_pilot_preflight_is_read_only(self):
        self.args.command = "preflight"
        with mock.patch.object(driver.profile, "dispatch") as execute:
            result = driver.dispatch(self.args)
        self.assertEqual(result["trial"], driver.ALLOCATION[0])
        self.assertFalse(result["workload_started"])
        execute.assert_not_called()
        self.assertFalse(self.trials.exists())

    def test_changed_allocation_budget_port_or_root_refuses(self):
        for change in ({"allocation": driver.ALLOCATION * 2}, {"nominal_calls": 600}, {"maximum_calls": 361},
                       {"kind": "paired"}, {"viewer_port": 8831}, {"lease": "imgabsshr1"}):
            with self.subTest(change=change):
                save(self.campaign_path, dict(self.campaign, **change))
                with self.assertRaises(driver.old.Refused):
                    driver.inputs(self.args)
        save(self.campaign_path, self.campaign)
        self.args.root = self.root / "prior"
        with self.assertRaisesRegex(driver.old.Refused, "namespace"):
            driver.inputs(self.args)

    def test_extra_arm_or_wrong_order_refuses(self):
        changed = copy.deepcopy(self.campaign)
        changed["arms"]["B"] = changed["arms"]["A"]
        save(self.campaign_path, changed)
        with self.assertRaisesRegex(driver.old.Refused, "arm_set"):
            driver.inputs(self.args)
        save(self.campaign_path, self.campaign)
        self.args.order = 2
        with self.assertRaisesRegex(driver.old.Refused, "allocation"):
            driver.inputs(self.args)

    def test_changed_or_omitted_dependency_refuses(self):
        changed = copy.deepcopy(self.campaign)
        changed["scripts"] = []
        save(self.campaign_path, changed)
        with self.assertRaisesRegex(driver.old.Refused, "script_set"):
            driver.inputs(self.args)
        save(self.campaign_path, self.campaign)
        self.script.write_text("changed")
        with self.assertRaisesRegex(driver.old.Refused, "script_set"):
            driver.inputs(self.args)

    def test_viewer_and_retention_import_inventory_changes_refuse(self):
        for path in (self.viewer, self.retention):
            original = path.read_bytes()
            with self.subTest(path=path):
                path.write_bytes(original + b"changed")
                with self.assertRaisesRegex(driver.old.Refused, "files_changed"):
                    driver.inputs(self.args)
                path.write_bytes(original)

    def test_controller_and_native_sources_must_match(self):
        record = driver.old.read(self.controller)
        record["source_commit"] = "b" * 40
        save(self.controller, record)
        self.campaign_path.unlink()
        with self.assertRaisesRegex(driver.old.Refused, "source_mismatch"):
            driver.initialize(self.args)

    def test_kit_manifest_and_all_artifact_types_stay_pinned(self):
        manifest = driver.old.read(self.kit / "kit.json")
        for edit in (lambda x: x["artifacts"].pop("world-image"),
                     lambda x: x["artifacts"]["kernel"].update(bytes=True),
                     lambda x: x["artifacts"]["kernel"].update(sha256="invalid")):
            changed = copy.deepcopy(manifest)
            edit(changed)
            save(self.kit / "kit.json", changed)
            build = driver.old.read(self.build)
            build["kit_digest"] = driver.old.digest(self.kit / "kit.json")
            save(self.build, build)
            with self.assertRaises(driver.old.Refused):
                driver.native_kit(self.build)

    def test_idle_verified_builder_accepts(self):
        self.assertEqual(driver.build_ready(self.args.build_ready, self.campaign, self.args.host,
                                           self.args.boot_id), self.ready)

    def test_active_build_or_runtime_refuses_before_prepare(self):
        for state in ({"empty": False, "build_processes": []},
                      {"empty": True, "build_processes": [{"pid": 123, "name": "cargo"}]}):
            save(self.args.build_ready, dict(self.ready, build_state=state))
            self.args.command = "prepare"
            with mock.patch.object(driver.profile, "dispatch") as execute:
                with self.assertRaisesRegex(driver.old.Refused, "not_idle"):
                    driver.dispatch(self.args)
                execute.assert_not_called()

    def test_foreign_builder_host_boot_kit_or_lease_refuses(self):
        for change in ({"host": "root@192.0.2.5"}, {"boot_id": "foreign"}, {"lease": "imgabsshr1"},
                       {"cloud_root": str(self.root / "old-cloud")}, {"build_receipt": {"changed": True}},
                       {"kit_verified": {"verified": False}}):
            with self.subTest(change=change):
                save(self.args.build_ready, dict(self.ready, **change))
                with self.assertRaises(driver.old.Refused):
                    driver.build_ready(self.args.build_ready, self.campaign, self.args.host, self.args.boot_id)

    def test_host_probe_mutation_and_unfresh_host_refuse(self):
        original = driver.old.read(self.probe)
        save(self.probe, dict(original, cpus=8))
        with self.assertRaisesRegex(driver.old.Refused, "probe_changed"):
            driver.build_ready(self.args.build_ready, self.campaign, self.args.host, self.args.boot_id)
        for change in ({"cpus": 8}, {"deployments": ["foreign"]}, {"processes": [{"pid": 123}]},
                       {"kernel": "new-kernel"}, {"kvm": False}):
            save(self.probe, dict(original, **change))
            save(self.args.build_ready, dict(self.ready, probe=driver.old.pin(self.probe)))
            with self.assertRaisesRegex(driver.old.Refused, "not_fresh"):
                driver.build_ready(self.args.build_ready, self.campaign, self.args.host, self.args.boot_id)

    def test_future_or_reversed_probe_time_refuses(self):
        for timestamp in (float("nan"), time.time() + 60, 1):
            save(self.args.build_ready, dict(self.ready, observed_at=timestamp))
            with self.assertRaisesRegex(driver.old.Refused, "probe_time"):
                driver.build_ready(self.args.build_ready, self.campaign, self.args.host, self.args.boot_id)

    def test_prepare_records_exact_builder_and_pauses_before_workload(self):
        self.args.command = "prepare"
        target = self.trials / "trial-1-A"
        def prepare(_):
            save(target / "inputs.json", {"host": self.args.host, "boot_id": self.args.boot_id,
                                           "started_at": time.time()})
            return {"prepared": True, "workload_started": False}
        with mock.patch.object(driver.profile, "dispatch", side_effect=prepare) as operation:
            result = driver.dispatch(self.args)
        self.assertFalse(result["workload_started"])
        operation.assert_called_once_with(self.args)
        initial = driver.old.read(target / "inputs.json")
        driver.validate_builder(self.args, self.campaign, target, initial)
        self.args.build_ready.write_text(self.args.build_ready.read_text() + " ")
        with self.assertRaisesRegex(driver.old.Refused, "builder_changed"):
            driver.validate_builder(self.args, self.campaign, target, initial)

    def test_wrong_viewer_port_refuses_before_setup(self):
        self.args.command, self.args.port = "prepare", 8819
        with mock.patch.object(driver.profile, "dispatch") as operation:
            with self.assertRaisesRegex(driver.old.Refused, "viewer_port"):
                driver.dispatch(self.args)
            operation.assert_not_called()

    def test_campaign_creation_never_overwrites_original(self):
        before = self.campaign_path.read_bytes()
        with self.assertRaises(FileExistsError):
            driver.initialize(self.args)
        self.assertEqual(self.campaign_path.read_bytes(), before)

    def host_campaign(self):
        self.campaign_path.unlink()  # Only this test's temporary initial fixture.
        self.args.resolver = "host"
        driver.initialize(self.args)
        self.campaign = driver.old.read(self.campaign_path)
        return self.campaign

    def host_config(self):
        native, resolver = self.campaign["arms"]["A"], self.campaign["resolver"]
        return {"simulated": False, "host": self.args.host,
            "kit": {"path": native["kit"], "digest": native["kit_digest"], "on_host": native["kit_on_host"]},
            "spec": {"sha256": self.campaign["spec"]["sha256"], "resolver":
                {"host": True, "path": resolver["binary_path"], "sha256": resolver["artifact"]["sha256"]}}}

    def test_host_resolver_is_literal_selector_bound_to_native_kit(self):
        self.host_campaign()
        resolver = driver.inputs(self.args)[0]["resolver"]
        self.assertEqual(resolver["path"], "host")
        self.assertEqual(resolver["source_commit"], self.commit)
        self.assertEqual(resolver["kit_digest"], self.campaign["arms"]["A"]["kit_digest"])
        self.assertEqual(resolver["artifact"], self.campaign["arms"]["A"]["artifacts"]["openswarm"])
        self.assertEqual(resolver["binary_path"], f"/opt/openswarm-build/{self.commit}/kit/artifacts/openswarm")

    def test_host_resolver_binding_tamper_refuses(self):
        self.host_campaign()
        for change in ({"source_commit": "b" * 40}, {"kit_digest": "b" * 64}, {"mode": "local"},
                       {"binary_path": "/old/openswarm"}, {"artifact": {"sha256": "b" * 64}}):
            changed = copy.deepcopy(self.campaign)
            changed["resolver"].update(change)
            save(self.campaign_path, changed)
            with self.subTest(change=change), self.assertRaisesRegex(driver.old.Refused, "resolver_binding_changed"):
                driver.inputs(self.args)

    def test_local_resolver_still_requires_exact_file_pin(self):
        self.resolver.write_text("changed local binary")
        with self.assertRaisesRegex(driver.old.Refused, "resolver_binding_changed"):
            driver.inputs(self.args)

    def test_host_resolver_requires_executable_artifact(self):
        native = copy.deepcopy(self.campaign["arms"]["A"])
        native["artifacts"]["openswarm"]["executable"] = False
        with self.assertRaisesRegex(driver.old.Refused, "host_resolver_not_executable"):
            driver.resolver_binding("host", native)

    def test_prepared_resolver_must_match_exact_current_native_binary(self):
        self.host_campaign()
        host_root = self.trials / "host"
        path = host_root / driver.ALLOCATION[0]["run_id"] / "config.json"
        config = self.host_config()
        save(path, config)
        self.assertEqual(driver.resolver_config(self.campaign, host_root), driver.old.pin(path))
        cases = [lambda c: c.update(simulated=True), lambda c: c["kit"].update(on_host="/foreign/kit"),
                 lambda c: c["kit"].update(digest="f" * 64), lambda c: c["spec"].update(sha256="f" * 64),
                 lambda c: c["spec"]["resolver"].update(host=False),
                 lambda c: c["spec"]["resolver"].update(path=str(self.resolver)),
                 lambda c: c["spec"]["resolver"].update(sha256="f" * 64)]
        for change in cases:
            value = copy.deepcopy(config)
            change(value)
            save(path, value)
            with self.assertRaisesRegex(driver.old.Refused, "prepared_host_resolver_mismatch"):
                driver.resolver_config(self.campaign, host_root)

    def test_prepare_passes_host_selector_and_pins_derived_config_before_workload(self):
        self.host_campaign()
        self.args.command = "prepare"
        for name in ("identity", "known_hosts", "provider_key_file"):
            path = self.root / name
            path.write_text("synthetic fixture only")
            setattr(self.args, name, path)
        target = self.trials / "trial-1-A"
        config_path = self.trials / "host" / driver.ALLOCATION[0]["run_id"] / "config.json"
        def setup(_, name, argv):
            self.assertEqual(name, "setup")
            self.assertEqual(argv[argv.index("--resolver") + 1], "host")
            self.assertEqual(argv[argv.index("--kit-on-host") + 1], self.campaign["arms"]["A"]["kit_on_host"])
            save(config_path, self.host_config())
            return {"returncode": 0}
        with mock.patch.object(driver.old, "phase", side_effect=setup), \
             mock.patch.object(driver.old, "start_viewer", return_value={"url": "synthetic"}), \
             mock.patch.object(driver.profile, "enable_profiles"), \
             mock.patch.object(driver.old, "cmd_execute") as execute:
            result = driver.dispatch(self.args)
            execute.assert_not_called()
        self.assertFalse(result["workload_started"])
        receipt = driver.old.read(target / "builder-ready.json")
        self.assertEqual(receipt["resolver_config"], driver.old.pin(config_path))
        initial = driver.old.read(target / "inputs.json")
        driver.validate_builder(self.args, self.campaign, target, initial)
        config_path.write_text(config_path.read_text() + " ")
        with self.assertRaisesRegex(driver.old.Refused, "prepared_resolver_config_changed"):
            driver.validate_builder(self.args, self.campaign, target, initial)

    def audit_fixture(self, native_ok=True):
        target = self.trials / "trial-1-A"
        initial = {"host": self.args.host, "boot_id": self.args.boot_id, "started_at": time.time()}
        save(target / "inputs.json", initial)
        save(target / "builder-ready.json", {"campaign": driver.old.pin(self.campaign_path),
             "build_ready": driver.old.pin(self.args.build_ready), "inputs": driver.old.pin(target / "inputs.json")})
        save(target / "audit.json", {"ok": native_ok, "campaign": driver.old.pin(self.campaign_path),
             "export_pins": {"manifest_sha256": "d" * 64}})
        save(target / "direct-workflow.json", {"sum_command_monotonic_ms": 100})
        save(target / "enable-profiles.json", {"elapsed_monotonic_ms": 20})
        patch = mock.patch.object(driver.old, "validate_prepared", return_value=initial)
        patch.start()
        self.addCleanup(patch.stop)
        return target

    def test_native_audit_failure_never_runs_new_profile_checks(self):
        target = self.audit_fixture(False)
        with mock.patch.object(driver.old, "phase") as phase:
            with self.assertRaisesRegex(driver.old.Refused, "native_audit_missing"):
                driver.profile_audit(self.args)
            phase.assert_not_called()
        self.assertFalse((target / "profile-audit.json").exists())

    def test_startup_failure_retains_native_audit_without_factory_success(self):
        target = self.audit_fixture()
        before = (target / "audit.json").read_bytes()
        with mock.patch.object(driver.old, "phase", return_value={"returncode": 1}) as phase:
            with self.assertRaisesRegex(driver.old.Refused, "startup_profile_analysis_failed"):
                driver.profile_audit(self.args)
            self.assertEqual(phase.call_count, 1)
        self.assertFalse((target / "factory-audit.json").exists())
        self.assertEqual((target / "audit.json").read_bytes(), before)

    def test_factory_failure_retains_earlier_success_but_never_writes_factory_audit(self):
        target = self.audit_fixture()
        def phase(_, name, argv):
            if name == "profile-analysis":
                save(target / "startup-analysis.json", {"fixture": True})
                return {"returncode": 0}
            self.assertEqual(name, "factory-analysis")
            self.assertIn("--startup-sha256", argv)
            self.assertEqual(argv[argv.index("--startup-sha256") + 1], driver.old.digest(target / "startup-analysis.json"))
            return {"returncode": 1}
        with mock.patch.object(driver.old, "phase", side_effect=phase):
            with self.assertRaisesRegex(driver.old.Refused, "factory_profile_analysis_failed"):
                driver.profile_audit(self.args)
        self.assertTrue(driver.old.read(target / "profile-audit.json")["ok"])
        self.assertFalse((target / "factory-audit.json").exists())

    def test_complete_audits_pin_the_entire_chain(self):
        target = self.audit_fixture()
        def phase(_, name, argv):
            save(Path(argv[argv.index("--output") + 1]), {"fixture": name})
            return {"returncode": 0}
        with mock.patch.object(driver.old, "phase", side_effect=phase):
            self.assertTrue(driver.profile_audit(self.args)["factory_audited"])
        audit = driver.old.read(target / "factory-audit.json")
        for key, name in (("native_audit", "audit.json"), ("profile_audit", "profile-audit.json"),
                          ("analysis", "factory-analysis.json"), ("inputs", "inputs.json"),
                          ("build_ready", "builder-ready.json")):
            self.assertEqual(audit[key], driver.old.pin(target / name))
        self.assertEqual(driver.old.read(target / "profile-audit.json")["sum_command_monotonic_ms"], 120)


if __name__ == "__main__":
    unittest.main()
