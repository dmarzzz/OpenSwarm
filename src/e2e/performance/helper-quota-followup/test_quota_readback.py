"""Offline quota evidence contracts; no host, service, or network is accessed."""
import contextlib
import copy
import importlib.util
import io
import os
from pathlib import Path
import subprocess
import shutil
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("helper_quota_test", HERE / "quota_readback.py")
q = importlib.util.module_from_spec(spec)
spec.loader.exec_module(q)


def fixture(arm="A", leaf_enabled=True):
    run = q.RUNS[arm]
    percent = q.QUOTAS[arm]
    service, slice_unit = f"openswarm-{run}-helper.service", f"openswarm-{run}-helper.slice"
    parent = f"/openswarm.slice/openswarm-{run}.slice"
    slice_path = parent + "/" + slice_unit
    leaf = slice_path + "/" + service
    process = {"pid": 123, "start_ticks": 456, "boot_id": "fixture-boot"}
    identity = {"Id": service, "LoadState": "loaded", "ActiveState": "active", "SubState": "running",
        "MainPID": "123", "ControlGroup": leaf, "Slice": slice_unit, "InvocationID": "a" * 32,
        "FragmentPath": "/etc/systemd/system/" + service,
        "DropInPaths": "/etc/systemd/system/" + service + ".d/startup-profile.conf"}
    scope = {"Id": slice_unit, "LoadState": "loaded", "ActiveState": "active", "ControlGroup": slice_path,
             "FragmentPath": "/etc/systemd/system/" + slice_unit, "DropInPaths": ""}
    live = {"schema": q.SCHEMA, "run_id": run, "process": process, "service": identity, "slice": scope,
        "limits": [{"path": p, "cgroup_identity": {"device": 1, "inode": i + 1}, "cgroup_type": "domain",
                    "controllers": ["cpu", "memory", "pids"] if i or leaf_enabled else ["memory", "pids"],
                    "subtree_control": ["cpu", "memory", "pids"] if i > 1 or (i == 1 and leaf_enabled) else [],
                    "cpu_max": {"state": "present", "value": f"{percent * 1000} 100000" if p == slice_path else "max 100000"}
                      if i or leaf_enabled else {"state": "absent", "errno": "ENOENT"}}
                   for i, p in enumerate((leaf, slice_path, parent, "/openswarm.slice"))],
        "stable_cgroup_readbacks": 2, "stable_process_readbacks": 2,
        "file_sha256": {name: "b" * 64 for name in ("deployment", "helper", "service_unit", "slice_unit", "profile_dropin")},
        "read_elapsed_ns": 1000, "observed_at": 100.0}
    cpu = {"quota_us": percent * 1000, "period_us": 100000}
    policy = {"services": {"helper": {"cpu": cpu, "cgroup": slice_path}}}
    admission = {"counts": {"agents": 10, "live_world_guests": 1, "replay_world_guests": 1}}
    return {"live": live, "factory": {"run_id": run, "process": process.copy()},
        "deployment": {"run_id": run, "caps": {"helper": {"cpu_quota_percent": percent}}},
        "helper": {"run": run, "admission": copy.deepcopy(admission)},
        "plans": {"service_policy": copy.deepcopy(policy["services"]),
                  "plans": [{"services": copy.deepcopy(policy["services"]), "admission": admission}]},
        "admission": admission, "policy": policy, "run_id": run, "arm": arm,
        "expected_hashes": {"helper": "b" * 64, "deployment": "b" * 64}}


class AuditTests(unittest.TestCase):
    def test_both_actual_quotas_accept(self):
        for arm in ("A", "B"):
            result = q.validate(**fixture(arm))
            self.assertTrue(result["ok"])
            self.assertEqual(result["quota_percent"], q.QUOTAS[arm])

    def test_disabled_leaf_cpu_inherits_verified_slice_quota(self):
        for arm in ("A", "B"):
            result = q.validate(**fixture(arm, leaf_enabled=False))
            self.assertTrue(result["ok"])
            self.assertFalse(result["leaf_cpu_controller_enabled"])
            self.assertEqual(result["limits"][0]["cpu_max"], {"state": "absent", "errno": "ENOENT"})

    def test_missing_enabled_cpu_file_is_not_unlimited(self):
        data = fixture()
        data["live"]["limits"][0]["cpu_max"] = {"state": "absent", "errno": "ENOENT"}
        with self.assertRaisesRegex(q.Refused, "quota_missing_enabled_limit"):
            q.validate(**data)
        for index in (1, 2, 3):
            data = fixture(leaf_enabled=False)
            data["live"]["limits"][index]["cpu_max"] = {"state": "absent", "errno": "ENOENT"}
            with self.assertRaises(q.Refused):
                q.validate(**data)

    def test_absent_leaf_requires_matching_parent_controller_evidence(self):
        for key, index in (("controllers", 0), ("subtree_control", 1)):
            data = fixture(leaf_enabled=False)
            data["live"]["limits"][index][key] = ["cpu", "memory", "pids"]
            with self.assertRaisesRegex(q.Refused, "quota_controller_hierarchy|quota_missing_enabled_limit"):
                q.validate(**data)

    def test_threaded_or_ambiguous_hierarchy_and_wrong_errno_refuse(self):
        for kind in ("threaded", "domain threaded", "domain invalid"):
            data = fixture(leaf_enabled=False)
            data["live"]["limits"][0]["cgroup_type"] = kind
            with self.assertRaisesRegex(q.Refused, "quota_cgroup_type"):
                q.validate(**data)
        data = fixture(leaf_enabled=False)
        data["live"]["limits"][0]["cpu_max"] = {"state": "absent", "errno": "EACCES"}
        with self.assertRaisesRegex(q.Refused, "quota_limit_state"):
            q.validate(**data)

    def test_stability_and_directory_identity_are_required(self):
        for key in ("stable_cgroup_readbacks", "stable_process_readbacks"):
            data = fixture()
            data["live"][key] = 1
            with self.assertRaisesRegex(q.Refused, "quota_stability_missing"):
                q.validate(**data)
        data = fixture()
        data["live"]["limits"][1]["cgroup_identity"] = data["live"]["limits"][0]["cgroup_identity"]
        with self.assertRaisesRegex(q.Refused, "quota_cgroup_identity"):
            q.validate(**data)

    def test_wrong_followup_run_refuses(self):
        data = fixture()
        data["run_id"] = "imgab102112a"
        with self.assertRaisesRegex(q.Refused, "unknown_quota_arm_or_run"):
            q.validate(**data)

    def test_old_or_wrong_helper_incarnation_rejected(self):
        for key, value in (("pid", 124), ("start_ticks", 457), ("boot_id", "foreign")):
            with self.subTest(key=key):
                data = fixture()
                data["factory"]["process"][key] = value
                with self.assertRaisesRegex(q.Refused, "live_factory_identity_mismatch"):
                    q.validate(**data)

    def test_masking_ancestor_or_leaf_rejected(self):
        for index in (0, 2, 3):
            data = fixture("B")
            data["live"]["limits"][index]["cpu_max"]["value"] = "50000 100000"
            with self.assertRaisesRegex(q.Refused, "tighter_cpu_ancestor"):
                q.validate(**data)

    def test_missing_duplicate_or_reordered_ancestor_rejected(self):
        for change in (lambda rows: rows.pop(), lambda rows: rows.append(rows[-1]), lambda rows: rows.reverse()):
            data = fixture()
            change(data["live"]["limits"])
            with self.assertRaisesRegex(q.Refused, "quota_ancestor_coverage"):
                q.validate(**data)

    def test_forged_registered_or_actual_quota_rejected(self):
        data = fixture("B")
        data["live"]["limits"][1]["cpu_max"]["value"] = "50000 100000"
        with self.assertRaisesRegex(q.Refused, "tighter_cpu_ancestor|effective_helper_quota_mismatch"):
            q.validate(**data)
        data = fixture("B")
        data["deployment"]["caps"]["helper"]["cpu_quota_percent"] = 50
        with self.assertRaisesRegex(q.Refused, "registered_helper_quota_mismatch"):
            q.validate(**data)

    def test_mismatched_admission_or_policy_rejected(self):
        data = fixture("B")
        data["plans"]["plans"][0]["services"]["helper"]["cpu"]["quota_us"] = 50000
        with self.assertRaisesRegex(q.Refused, "helper_reservation_mismatch"):
            q.validate(**data)
        data = fixture()
        data["helper"]["admission"]["counts"]["agents"] = 11
        with self.assertRaisesRegex(q.Refused, "helper_admission_mismatch"):
            q.validate(**data)

    def test_live_bytes_must_match_export(self):
        data = fixture()
        data["expected_hashes"]["helper"] = "c" * 64
        with self.assertRaisesRegex(q.Refused, "live_export_bytes_changed"):
            q.validate(**data)

    def test_other_unit_or_dropin_rejected(self):
        for key, value in (("Id", "foreign.service"), ("Slice", "foreign.slice"),
                           ("DropInPaths", "/tmp/override.conf"), ("MainPID", "999"),
                           ("ActiveState", "inactive")):
            data = fixture()
            data["live"]["service"][key] = value
            with self.assertRaisesRegex(q.Refused, "helper_service_mismatch"):
                q.validate(**data)

    def test_duplicate_json_and_oversized_readback_rejected(self):
        with self.assertRaisesRegex(q.Refused, "duplicate_quota_key"):
            q.decode(b'{"x":1,"x":2}')
        with self.assertRaisesRegex(q.Refused, "quota_readback_size_bound"):
            q.decode(b" " * 65537)

    def test_cpu_fraction_requires_valid_period(self):
        for value in ("0 100000", "max 0", "50000", "-1 100000", "100000 100000 extra"):
            with self.assertRaisesRegex(q.Refused, "invalid_cpu_max"):
                q.cpu_rate(value)


class RemoteScriptTests(unittest.TestCase):
    def run_script(self, data, mutation=None, denied=False):
        live = data["live"]
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve()
            contents = {
                "/proc/123/stat": "123 (helper) " + " ".join(["S"] + ["0"] * 18 + ["456"]),
                "/proc/123/cgroup": "0::" + live["service"]["ControlGroup"] + "\n",
                "/proc/sys/kernel/random/boot_id": "fixture-boot\n",
                live["service"]["FragmentPath"]: "unit fixture",
                live["slice"]["FragmentPath"]: "slice fixture",
                live["service"]["DropInPaths"]: "profile fixture",
            }
            for name in ("deployment", "helper"):
                contents[f"/etc/openswarm/deployments/{data['run_id']}/{name}.json"] = name + " fixture"
            for row in live["limits"]:
                prefix = "/sys/fs/cgroup" + row["path"]
                contents[prefix + "/cgroup.type"] = row["cgroup_type"]
                contents[prefix + "/cgroup.controllers"] = " ".join(row["controllers"])
                contents[prefix + "/cgroup.subtree_control"] = " ".join(row["subtree_control"])
                if row["cpu_max"]["state"] == "present":
                    contents[prefix + "/cpu.max"] = row["cpu_max"]["value"]
            for name, value in contents.items():
                path = root / name.lstrip("/")
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(value.rstrip("\n") + "\n")
            real_open, real_stat = os.open, os.stat
            leaf = "/sys/fs/cgroup" + live["limits"][0]["path"]
            opens = 0
            def opened(path, flags, *, dir_fd=None):
                nonlocal opens
                if dir_fd is not None:
                    if denied and path == "cpu.max":
                        raise PermissionError("synthetic denied controller")
                    return real_open(path, flags, dir_fd=dir_fd)
                if str(path) == leaf:
                    opens += 1
                    if opens == 2 and mutation is not None:
                        mutation(root, live)
                return real_open(root / str(path).lstrip("/"), flags)
            def stated(path, *args, **kwargs):
                mapped = root / str(path).lstrip("/") if str(path).startswith("/sys/fs/cgroup") else path
                return real_stat(mapped, *args, **kwargs)
            def systemctl(argv, **kwargs):
                self.assertEqual(argv[:2], ["systemctl", "show"])
                value = live["service"] if argv[2].endswith(".service") else live["slice"]
                requested = {arg.removeprefix("--property=") for arg in argv if arg.startswith("--property=")}
                self.assertEqual(requested, set(value))
                return SimpleNamespace(stdout="\n".join(f"{k}={v}" for k, v in value.items()).encode())
            output = io.StringIO()
            with patch.object(os, "open", side_effect=opened), patch.object(os, "stat", side_effect=stated), \
                 patch.object(subprocess, "run", side_effect=systemctl), \
                 patch("sys.argv", ["reader", data["run_id"]]), contextlib.redirect_stdout(output):
                exec(compile(q.SCRIPT, "quota-readback-script", "exec"), {"__name__": "__main__"})
            return q.decode(output.getvalue().encode())

    def test_exact_script_with_enabled_and_disabled_leaf_controllers(self):
        for enabled in (True, False):
            for arm in ("A", "B"):
                data = fixture(arm, enabled)
                actual = self.run_script(data)
                self.assertEqual(actual["process"], data["live"]["process"])
                self.assertEqual(actual["limits"][0]["cpu_max"], data["live"]["limits"][0]["cpu_max"])
                data["live"] = actual
                data["expected_hashes"] = {name: actual["file_sha256"][name] for name in ("helper", "deployment")}
                self.assertTrue(q.validate(**data)["ok"])

    def test_process_restart_or_membership_change_during_read_refuses(self):
        for name, body in (("stat", "123 (helper) " + " ".join(["S"] + ["0"] * 18 + ["999"])),
                           ("cgroup", "0::/different")):
            def mutate(root, _):
                (root / "proc/123" / name).write_text(body + "\n")
            with self.assertRaises(AssertionError):
                self.run_script(fixture(leaf_enabled=False), mutate)

    def test_changed_quota_or_controller_state_refuses(self):
        for name, body in (("cpu.max", "100000 100000"), ("cgroup.subtree_control", "cpu")):
            def mutate(root, live):
                (root / ("sys/fs/cgroup" + live["limits"][1]["path"]) / name).write_text(body + "\n")
            with self.assertRaises(AssertionError):
                self.run_script(fixture(leaf_enabled=False), mutate)

    def test_disappeared_or_replaced_directory_is_not_missing_controller(self):
        for replace in (False, True):
            def mutate(root, live):
                leaf = root / ("sys/fs/cgroup" + live["limits"][0]["path"])
                saved = leaf.with_name("old-leaf")
                leaf.rename(saved)
                if replace:
                    shutil.copytree(saved, leaf)
            with self.assertRaises((AssertionError, FileNotFoundError)):
                self.run_script(fixture(leaf_enabled=False), mutate)

    def test_permission_denied_is_not_recorded_as_disabled(self):
        with self.assertRaises(PermissionError):
            self.run_script(fixture(leaf_enabled=False), denied=True)


if __name__ == "__main__":
    unittest.main()
