"""Frozen-input and paired-artifact guardrails for the diagnostic driver."""
import argparse
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("profile_driver", HERE / "run_trial.py")
driver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(driver)


class FrozenCampaign(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.resolver = self.root / "resolver"
        self.resolver.write_bytes(b"pinned resolver")

    def receipt(self, arm, *, changed_image=False):
        commit = ("a" if arm == "A" else "b") * 40
        directory = self.root / arm
        directory.mkdir()
        names = ("kernel", "guest-image", "world-image", "firecracker", "jailer", "ip", "nanocodex", "witness")
        artifacts = {n: {"sha256": "0" * 64, "bytes": 10} for n in names}
        if changed_image:
            artifacts["guest-image"]["sha256"] = "1" * 64
        (directory / "kit.json").write_text(json.dumps({"declared_source_revision": commit, "artifacts": artifacts}))
        receipt = self.root / f"{arm}.json"
        receipt.write_text(json.dumps({"commit": commit, "kit": str(directory),
            "kit_digest": driver.old.digest(directory / "kit.json"),
            "kit_on_host": f"/opt/openswarm-build/{commit}/kit"}))
        return receipt

    def args(self, kind="pilot", changed_image=False):
        return argparse.Namespace(kind=kind, arm_a=self.receipt("A"),
            arm_b=self.receipt("B", changed_image=changed_image) if kind != "pilot" else None,
            resolver=self.resolver, output=self.root / "campaign.json", number_prefix="101",
            hypothesis="diagnostic only", spec=driver.LEGACY / "openswarm.toml")

    def test_pilot_has_one_trial_and_refuses_out_of_allocation(self):
        args = self.args()
        result = driver.initialize(args)
        self.assertEqual(result["allocation"], [{"order": 1, "pair": 1, "arm": "A", "run_id": "imgab1011a"}])
        trial = argparse.Namespace(campaign=args.output, order=2, root=self.root)
        with self.assertRaisesRegex(driver.old.Refused, "trial_order"):
            driver.inputs(trial)
        campaign = driver.old.read(args.output)
        paths = {pin["path"] for pin in campaign["scripts"]}
        self.assertIn(str(driver.ANALYZER.resolve()), paths)
        self.assertIn(str(driver.old.REPO / "src/native/bootstrap.sh"), paths)

    def test_pair_refuses_changed_guest_image(self):
        with self.assertRaisesRegex(driver.old.Refused, "shared_artifact_changed"):
            driver.initialize(self.args("paired", changed_image=True))

    def test_changed_resolver_is_refused_before_run(self):
        args = self.args("paired")
        driver.initialize(args)
        self.resolver.write_bytes(b"replaced")
        trial = argparse.Namespace(campaign=args.output, order=1, root=self.root)
        with self.assertRaisesRegex(driver.old.Refused, "campaign_input_changed"):
            driver.inputs(trial)

    def test_reordered_allocation_is_refused(self):
        args = self.args("paired")
        driver.initialize(args)
        value = json.loads(args.output.read_text())
        value["allocation"][0], value["allocation"][1] = value["allocation"][1], value["allocation"][0]
        args.output.write_text(json.dumps(value))
        trial = argparse.Namespace(campaign=args.output, order=1, root=self.root)
        with self.assertRaisesRegex(driver.old.Refused, "allocation_changed"):
            driver.inputs(trial)

    def test_changed_run_id_is_refused_before_remote_access(self):
        args = self.args()
        driver.initialize(args)
        value = driver.old.read(args.output)
        value["allocation"][0]["run_id"] = "imgab9991a"
        args.output.write_text(json.dumps(value))
        with self.assertRaisesRegex(driver.old.Refused, "allocation_changed"):
            driver.inputs(argparse.Namespace(campaign=args.output, order=1, root=self.root))

    def trial_args(self, command):
        args = self.args()
        driver.initialize(args)
        return argparse.Namespace(command=command, campaign=args.output, order=1, root=self.root)

    def activation(self, target, *, run_id="imgab1011a"):
        target.mkdir()
        driver.old.write(target / "enable-profiles.json", {"returncode": 0, "elapsed_monotonic_ms": 5})
        driver.old.write(target / "enable-profiles.stdout", {
            "run_id": run_id, "environment": driver.PROFILE_ENVIRONMENT, "registration_exists": False})

    def test_prepare_enables_controller_diagnostics_before_setup_then_dropins(self):
        args = self.trial_args("prepare")
        calls = []
        def prepared(_):
            calls.append(("setup", os.environ.get("OPENSWARM_SETUP_PROFILE")))
            return {"prepared": True}
        def enabled(_):
            calls.append(("dropins", os.environ.get("OPENSWARM_SETUP_PROFILE")))
        with mock.patch.dict(os.environ, {"OPENSWARM_SETUP_PROFILE": "0"}), \
                mock.patch.object(driver.old, "cmd_prepare", side_effect=prepared), \
                mock.patch.object(driver, "enable_profiles", side_effect=enabled), \
                mock.patch.object(driver.old, "cmd_execute") as execute:
            self.assertEqual(driver.dispatch(args), {"prepared": True})
            execute.assert_not_called()
        self.assertEqual(calls, [("setup", "1"), ("dropins", "1")])

    def test_execute_requires_activation_bound_to_this_run(self):
        args = self.trial_args("execute")
        target = self.root / "trial-1-A"
        self.activation(target, run_id="imgab9991a")
        with mock.patch.dict(os.environ), mock.patch.object(driver.old, "cmd_execute") as execute:
            with self.assertRaisesRegex(driver.old.Refused, "profile_activation_readback_mismatch"):
                driver.dispatch(args)
            execute.assert_not_called()

    def test_execute_enables_controller_and_finishes_both_audits(self):
        args = self.trial_args("execute")
        self.activation(self.root / "trial-1-A")
        calls = []
        def execute(_):
            calls.append(("legacy", os.environ.get("OPENSWARM_SETUP_PROFILE")))
            return {"audited": True}
        def audited(_):
            calls.append(("profile", os.environ.get("OPENSWARM_SETUP_PROFILE")))
            return {"profile_audited": True}
        with mock.patch.dict(os.environ, {"OPENSWARM_SETUP_PROFILE": "0"}), \
                mock.patch.object(driver.old, "cmd_execute", side_effect=execute), \
                mock.patch.object(driver, "profile_audit", side_effect=audited):
            self.assertEqual(driver.dispatch(args), {"audited": True, "profiling": {"profile_audited": True}})
        self.assertEqual(calls, [("legacy", "1"), ("profile", "1")])

    def test_next_trial_refuses_incomplete_profile_audit(self):
        init = self.args("paired")
        driver.initialize(init)
        earlier = self.root / "trial-1-A"
        earlier.mkdir()
        driver.old.write(earlier / "profile-audit.json", {"ok": False})
        args = argparse.Namespace(command="prepare", campaign=init.output, order=2, root=self.root)
        with mock.patch.dict(os.environ), mock.patch.object(driver.old, "cmd_prepare") as prepare:
            with self.assertRaisesRegex(driver.old.Refused, "prior_profile_not_audited"):
                driver.dispatch(args)
            prepare.assert_not_called()

    def test_activation_checks_prepared_pins_before_ssh(self):
        args = self.trial_args("prepare")
        with mock.patch.object(driver.old, "validate_prepared", side_effect=driver.old.Refused("prepared_inputs_changed")), \
                mock.patch.object(driver.old, "phase") as phase:
            with self.assertRaisesRegex(driver.old.Refused, "prepared_inputs_changed"):
                driver.enable_profiles(args)
            phase.assert_not_called()

    def test_profile_audit_uses_retained_boot_and_export_pins(self):
        args = self.trial_args("execute")
        target = self.root / "trial-1-A"
        self.activation(target)
        driver.old.write(target / "audit.json", {"ok": True, "campaign": driver.old.pin(args.campaign),
                         "export_pins": {"manifest_sha256": "f" * 64}})
        driver.old.write(target / "direct-workflow.json", {"sum_command_monotonic_ms": 10})
        def phase(directory, name, argv):
            self.assertEqual(name, "profile-analysis")
            self.assertEqual(argv[argv.index("--boot-id") + 1], "retained-boot")
            self.assertEqual(argv[argv.index("--manifest-sha256") + 1], "f" * 64)
            self.assertEqual(argv[argv.index("--run-id") + 1], "imgab1011a")
            self.assertEqual(argv[argv.index("--host-receipts") + 1], str(self.root.resolve() / "host/imgab1011a/receipts"))
            driver.old.write(directory / "startup-analysis.json", {"fixture": True})
            return {"returncode": 0}
        with mock.patch.object(driver.old, "validate_prepared", return_value={"boot_id": "retained-boot"}), \
                mock.patch.object(driver.old, "phase", side_effect=phase):
            self.assertTrue(driver.profile_audit(args)["profile_audited"])
        receipt = driver.old.read(target / "profile-audit.json")
        self.assertEqual(receipt["sum_command_monotonic_ms"], 15)
        self.assertEqual(receipt["campaign"], driver.old.pin(args.campaign))
        self.assertEqual(receipt["analysis"], driver.old.pin(target / "startup-analysis.json"))


class Dropins(unittest.TestCase):
    def test_exact_remote_script_writes_real_newlines_and_refuses_replacement(self):
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            real_path = type(root)
            deployments, units = root / "deployments", root / "units"
            deployments.mkdir()
            units.mkdir()
            def path(*parts):
                mapped = {"/etc/openswarm/deployments": deployments, "/etc/systemd/system": units}
                return mapped[parts[0]].joinpath(*parts[1:]) if parts[0] in mapped else real_path(*parts)
            def run(run_id):
                out = io.StringIO()
                with mock.patch("pathlib.Path", side_effect=path), mock.patch.object(sys, "argv", ["profile", run_id]), \
                        contextlib.redirect_stdout(out):
                    exec(driver.PROFILE_SCRIPT, {})
                return json.loads(out.getvalue())
            result = run("imgab1011a")
            self.assertEqual(result["environment"], driver.PROFILE_ENVIRONMENT)
            for role, value in driver.PROFILE_ENVIRONMENT.items():
                file = units / f"openswarm-imgab1011a-{role}.service.d/startup-profile.conf"
                self.assertEqual(file.read_text(), f"[Service]\nEnvironment={value}\n")
                self.assertEqual(file.stat().st_mode & 0o777, 0o600)
            with self.assertRaises(FileExistsError):
                run("imgab1011a")
            (deployments / "imgab1012a").mkdir()
            with self.assertRaises(AssertionError):
                run("imgab1012a")
            self.assertFalse((units / "openswarm-imgab1012a-helper.service.d").exists())


if __name__ == "__main__":
    unittest.main()
