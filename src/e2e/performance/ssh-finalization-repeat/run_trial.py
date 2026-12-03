#!/usr/bin/env python3
"""One fresh B-then-A repeat of the fixed SSH-finalization comparison.

freeze-controller checks a git-archive runtime tree against its named commit.
init freezes the two receipts and every shared input. prepare starts the live
viewer without starting the workload; execute requires visual confirmation.
No command provisions a host or replaces a failed trial.
"""
from __future__ import annotations

import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import time

HERE = Path(__file__).resolve().parent


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


profile = load("ssh_finalization_profile_driver", HERE.parent / "startup-profile/run_trial.py")
ops = load("ssh_finalization_ops", HERE / "ops.py")
old = profile.old
SCHEMA = "openswarm.ssh-finalization-repeat.campaign.v1"
CONTROLLER_SCHEMA = "openswarm.ssh-finalization.controller.v1"
ALLOCATION = [{"order": 1, "pair": 1, "arm": "B", "run_id": "imgab101951b"},
              {"order": 2, "pair": 1, "arm": "A", "run_id": "imgab101952a"}]
CONTROLLERS = {"A": "88fb83eeb676b8bf340dec1879ff6e3f589b0b36",
               "B": "4c5c5984a3f1a9f5d372858f7c137a061dd5e018"}
TRIAL_ROOT = old.REPO / ".runs/ssh-finalization-repeat/trials"
CLOUD_ROOT = old.REPO / ".runs/ssh-finalization-repeat-cloud"
RUNTIME_ROOTS = ("src/host", "src/native",
                 "src/native-fixture", "src/native-lifecycle-diagnostics", "src/worlds")
WORKFLOW = "src/host/oswhost/workflow.py"
SHARED = HERE.parent / "ssh-finalization"
ANALYZER = SHARED / "analyze.py"


def runtime_files(root):
    root = Path(root)
    old.require(not root.is_symlink() and root.is_dir(), "controller_root_invalid")
    result = {}
    for prefix in RUNTIME_ROOTS:
        directory = root / prefix
        old.require(directory.exists() and all(not p.is_symlink() for p in
                    [directory, *directory.parents] if p != root and root in p.parents), "runtime_directory_missing")
        for path in sorted(directory.rglob("*")) if directory.is_dir() else [directory]:
            relative = path.relative_to(root)
            if relative.is_relative_to("src/host/tests"):
                continue
            old.require(not path.is_symlink(), "runtime_symlink")
            if path.is_dir():
                continue
            info = path.stat()
            old.require(stat.S_ISREG(info.st_mode) and info.st_size <= 8 << 20, "runtime_file_invalid")
            result[str(relative)] = {"sha256": old.digest(path),
                "mode": "100755" if info.st_mode & 0o111 else "100644"}
    return result


def committed_files(commit):
    old.require(type(commit) is str and re.fullmatch(r"[a-f0-9]{40}", commit), "controller_commit_invalid")
    result = subprocess.run(["git", "-C", str(old.REPO), "ls-tree", "-r", "-z", "--full-tree", commit,
                             "--", *RUNTIME_ROOTS], capture_output=True, check=False)
    old.require(result.returncode == 0 and len(result.stdout) <= 4 << 20, "controller_commit_unavailable")
    files = {}
    for row in result.stdout.split(b"\0"):
        if not row:
            continue
        header, path = row.split(b"\t", 1)
        if Path(path.decode()).is_relative_to("src/host/tests"):
            continue
        mode, kind, blob = header.decode().split()
        old.require(kind == "blob" and mode in ("100644", "100755"), "committed_runtime_not_regular")
        files[path.decode()] = {"mode": mode, "blob": blob}
    old.require(files and WORKFLOW in files, "committed_runtime_missing")
    return files


def verify_controller_source(root, actual, commit):
    import hashlib
    root = Path(root)
    committed = committed_files(commit)
    old.require(set(actual) == set(committed), "controller_file_set_differs_from_commit")
    for name, source in committed.items():
        data = (root / name).read_bytes()
        # Git object identity proves this copied tree is the selected committed
        # source; SHA-256 pins below bind all later local executions to those bytes.
        blob = hashlib.sha1(b"blob " + str(len(data)).encode() + b"\0" + data).hexdigest()
        old.require(blob == source["blob"] and actual[name]["mode"] == source["mode"],
                    "controller_bytes_differ_from_commit")
    return committed


def freeze_controller(args):
    root = args.source_root.resolve()
    old.require(root != old.REPO.resolve(), "controller_requires_separate_snapshot")
    actual = runtime_files(root)
    committed = verify_controller_source(root, actual, args.source_commit)
    record = {"schema": CONTROLLER_SCHEMA, "source_commit": args.source_commit,
              "root": str(root), "files": actual, "git_objects": committed,
              "entry": "src/host/openswarm-host"}
    old.write(args.output, record)
    return {"controller": old.pin(args.output), "source_commit": args.source_commit, "files": len(actual)}


def controller(path):
    value = old.read(path)
    old.require(value.get("schema") == CONTROLLER_SCHEMA
                and value.get("entry") == "src/host/openswarm-host", "controller_schema")
    old.require(type(value.get("source_commit")) is str
                and re.fullmatch(r"[a-f0-9]{40}", value["source_commit"]), "controller_commit_invalid")
    old.require(runtime_files(value["root"]) == value["files"], "controller_snapshot_changed")
    old.require(verify_controller_source(value["root"], value["files"], value["source_commit"]) == value["git_objects"],
                "controller_source_binding_changed")
    return value


def controller_pair(paths):
    pair = {arm: controller(path) for arm, path in paths.items()}
    old.require({arm: row["source_commit"] for arm, row in pair.items()} == CONTROLLERS,
                "repeat_controller_sources_changed")
    old.require(pair["A"]["source_commit"] != pair["B"]["source_commit"], "controller_commits_identical")
    a, b = (pair[arm]["files"] for arm in ("A", "B"))
    old.require(set(a) == set(b), "controller_runtime_sets_differ")
    old.require({name for name in a if a[name] != b[name]} == {WORKFLOW}, "controller_difference_not_workflow_only")
    return pair


def import_inventory(root, *, exclude=()):
    """Include new modules, packages and native extensions, not just *.py files.

    Ordinary __pycache__ is not an import root. Test code is excluded only where
    explicitly named by the caller; links and oversized inventories refuse.
    """
    root = Path(root)
    old.require(root.is_dir() and not root.is_symlink(), "import_root_missing")
    paths, total, entries = [], 0, 0
    for directory, dirs, files in os.walk(root):
        parent = Path(directory)
        entries += len(dirs) + len(files)
        old.require(entries <= 8192, "import_inventory_bound")
        for name in list(dirs):
            path = parent / name
            old.require(not path.is_symlink(), "import_inventory_symlink")
            if name == "__pycache__" or str(path.relative_to(root)) in exclude:
                dirs.remove(name)
        for name in files:
            path = parent / name
            old.require(not path.is_symlink(), "import_inventory_symlink")
            info = path.stat()
            total += info.st_size
            old.require(stat.S_ISREG(info.st_mode) and info.st_size <= 8 << 20
                        and total <= 64 << 20 and len(paths) < 4096, "import_inventory_bound")
            paths.append(path)
    return [old.pin(p) for p in sorted(paths)]


def viewer_files():
    return import_inventory(old.VIEWER.parent) + import_inventory(old.VIEWER.parent.parent / "web")


def retention_files():
    # archive_trial imports the current checkout's oswhost archive client. Its
    # import root needs the same complete inventory as the frozen controllers.
    return import_inventory(old.REPO / "src/host", exclude=("tests",))


def script_paths():
    # The unchanged analyzer imports its original driver and operations adapter.
    # Pin those function dependencies as well as this repeat's own entry points.
    return [Path(__file__), HERE / "ops.py", HERE / "DESIGN.md", ANALYZER,
            SHARED / "run_trial.py", SHARED / "ops.py",
            profile.HERE / "run_trial.py", profile.ANALYZER,
            profile.LEGACY / "ops.py", profile.LEGACY / "run_trial.py", old.ANALYZER,
            profile.LEGACY / "archive_trial.py", old.VERIFIER, old.VERIFIER.with_name("verify.py"), old.VIEWER,
            old.REPO / "src/host/oswhost/setup_profile.py",
            old.REPO / "src/native-lifecycle-diagnostics/verify_native.py"]


def repeat_snapshot(path):
    snapshot = ops.check_snapshot(path)
    old.require(snapshot["cloud_root"] == str(CLOUD_ROOT.resolve())
                and snapshot["lease"] == "imgabsshrbuild", "repeat_snapshot_ownership_changed")
    return snapshot


def initialize(args):
    kit = ops.load_kit(args.kit_receipt)
    snapshot = repeat_snapshot(args.snapshot)
    old.require(snapshot["build_receipt"] == old.pin(args.kit_receipt)
                and snapshot["kits"] == [kit], "snapshot_kit_changed")
    controllers = {"A": args.controller_a, "B": args.controller_b}
    controller_pair(controllers)
    old.require(old.digest(args.spec) == "29834c9367898663e22962c441a513546239a75535bfb972167c6e3a3817c8f0",
                "fixed_workload_changed")
    native = {"source_commit": kit["commit"], "kit_digest": kit["digest"],
              "kit": str(Path(kit["manifest"]).parent), "kit_on_host": kit["path"], "artifacts": kit["artifacts"]}
    record = {"schema": SCHEMA, "created_at": time.time(), "kind": "followup",
              "hypothesis": "Batch controller-key installation, controller identity and descriptor hash into one SSH request",
              "number_prefix": "10195", "allocation": ALLOCATION,
              "profiling": {"setup": True, "helper": True, "world": True},
              "spec": old.pin(args.spec), "resolver": old.pin(args.resolver),
              "snapshot": old.pin(args.snapshot),
              "build_receipt": old.pin(args.kit_receipt), "scripts": [old.pin(p) for p in script_paths()],
              "controllers": {arm: old.pin(path) for arm, path in controllers.items()},
              "arms": {"A": native, "B": native}, "viewer_port": 8831, "viewer_files": viewer_files(),
              "retention_files": retention_files()}
    old.write(args.output, record)
    return {"campaign": old.pin(args.output), "allocation": ALLOCATION}


def inputs(args):
    campaign = old.read(args.campaign)
    old.require(campaign.get("schema") == SCHEMA and campaign.get("allocation") == ALLOCATION
                and campaign.get("number_prefix") == "10195" and campaign.get("kind") == "followup",
                "campaign_allocation_changed")
    old.require(campaign.get("profiling") == {"setup": True, "helper": True, "world": True}
                and campaign.get("viewer_port") == 8831, "campaign_settings_changed")
    old.require(type(args.order) is int and 1 <= args.order <= 2, "trial_order")
    old.require(args.root.resolve() == TRIAL_ROOT.resolve(), "repeat_trial_root_changed")
    old.require(campaign["scripts"] == [old.pin(path) for path in script_paths()], "campaign_script_set_changed")
    for item in [campaign["spec"], campaign["resolver"], campaign["build_receipt"], campaign["snapshot"],
                 *campaign["scripts"], *campaign["controllers"].values()]:
        old.require(old.pin(item["path"]) == item, "campaign_input_changed")
    old.require(viewer_files() == campaign["viewer_files"], "viewer_files_changed")
    old.require(retention_files() == campaign["retention_files"], "retention_files_changed")
    old.require(campaign["arms"]["A"] == campaign["arms"]["B"], "native_arms_differ")
    native = ops.load_kit(campaign["build_receipt"]["path"])
    snapshot = repeat_snapshot(campaign["snapshot"]["path"])
    old.require(snapshot["build_receipt"] == campaign["build_receipt"]
                and snapshot["kits"] == [native], "snapshot_kit_changed")
    old.require(campaign["arms"]["A"] == {"source_commit": native["commit"], "kit_digest": native["digest"],
        "kit": str(Path(native["manifest"]).parent), "kit_on_host": native["path"],
        "artifacts": native["artifacts"]}, "native_kit_changed")
    controller_pair({arm: value["path"] for arm, value in campaign["controllers"].items()})
    trial = campaign["allocation"][args.order - 1]
    root = args.root.resolve()
    return campaign, trial, root / f"trial-{args.order}-{trial['arm']}", root / "host"


def fresh(probe, boot_id):
    old.require(probe["boot_id"] == boot_id and not probe["deployments"] and not probe["processes"]
                and probe["kernel"] == "6.8.0-142-generic" and probe["machine"] == "x86_64"
                and probe["cpus"] == 16 and probe["kvm"] is True, "host_not_fresh")


def prior_gates(args, campaign):
    for prior in campaign["allocation"][:args.order - 1]:
        earlier = args.root.resolve() / f"trial-{prior['order']}-{prior['arm']}"
        native, profiled = (old.read(earlier / name) for name in ("audit.json", "profile-audit.json"))
        for result in (native, profiled):
            old.require(result["ok"] is True and result["campaign"] == old.pin(args.campaign), "prior_audit_missing")
        old.require(profiled["run_id"] == prior["run_id"]
                    and profiled["controller"] == campaign["controllers"][prior["arm"]]
                    and profiled["legacy_audit"] == old.pin(earlier / "audit.json")
                    and profiled["inputs"] == old.pin(earlier / "inputs.json"), "prior_controller_binding")
        for value, key, name in ((native, "analysis", "analysis.json"),
                                 (profiled, "analysis", "startup-analysis.json"),
                                 (profiled, "activation", "enable-profiles.json")):
            old.require(value[key] == old.pin(earlier / name), "prior_evidence_changed")
        initial = old.validate_prepared(args, campaign, prior, earlier, args.root.resolve() / "host")
        old.require(all(initial[key] == prior[key] for key in ("run_id", "arm", "pair", "order"))
                    and initial["spec"] == campaign["spec"] and initial["resolver"] == campaign["resolver"],
                    "prior_input_binding")
        old.require(initial["boot_id"] != args.boot_id, "host_boot_reused")


def profile_audit(args):
    campaign, trial, target, host_root = inputs(args)
    initial = old.validate_prepared(args, campaign, trial, target, host_root)
    audit = old.read(target / "audit.json")
    old.require(audit["ok"] is True and audit["campaign"] == old.pin(args.campaign), "legacy_audit_missing")
    result = old.phase(target, "profile-analysis", [sys.executable, "-I", "-B", str(ANALYZER),
        "--export", str(host_root / trial["run_id"] / "export"), "--analysis", str(target / "analysis.json"),
        "--host-receipts", str(host_root / trial["run_id"] / "receipts"),
        "--manifest-sha256", audit["export_pins"]["manifest_sha256"], "--run-id", trial["run_id"],
        "--boot-id", initial["boot_id"], "--controller", campaign["controllers"][trial["arm"]]["path"],
        "--arm", trial["arm"], "--output", str(target / "startup-analysis.json")])
    old.require(result["returncode"] == 0, "startup_profile_analysis_failed")
    direct = old.read(target / "direct-workflow.json")
    activation = old.read(target / "enable-profiles.json")
    old.write(target / "profile-audit.json", {"ok": True, "run_id": trial["run_id"],
        "campaign": old.pin(args.campaign), "legacy_audit": old.pin(target / "audit.json"),
        "inputs": old.pin(target / "inputs.json"),
        "controller": campaign["controllers"][trial["arm"]], "analysis": old.pin(target / "startup-analysis.json"),
        "activation": old.pin(target / "enable-profiles.json"),
        "sum_command_monotonic_ms": direct["sum_command_monotonic_ms"] + activation["elapsed_monotonic_ms"],
        "meaning": "Setup, profile activation, run, export and close spans; excludes browser pause, audits and provisioning"})
    return {"profile_audited": True, "analysis": str(target / "startup-analysis.json")}


def dispatch(args):
    if args.command == "freeze-controller":
        return freeze_controller(args)
    if args.command == "init":
        return initialize(args)
    campaign, trial, target, host_root = inputs(args)
    if args.command == "preflight":
        return {"ok": True, "campaign": old.pin(args.campaign), "trial": trial,
                "target": str(target), "host_root": str(host_root), "workload_started": False}
    source = controller(campaign["controllers"][trial["arm"]]["path"])
    old.HOST = Path(source["root"]) / source["entry"]
    # These module dependencies exist only in this one command process. All
    # historical drivers and frozen evidence retain their original semantics.
    profile.inputs = inputs
    old.inputs = inputs
    profile.profile_audit = profile_audit
    if args.command == "prepare":
        old.require(args.port == campaign["viewer_port"], "viewer_port_changed")
        prior_gates(args, campaign)
    return profile.dispatch(args)


def main():
    old.require(sys.version_info >= (3, 11), "python_3_11_required")
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    freeze = sub.add_parser("freeze-controller")
    freeze.add_argument("--source-root", type=Path, required=True)
    freeze.add_argument("--source-commit", required=True)
    freeze.add_argument("--output", type=Path, required=True)
    init = sub.add_parser("init")
    for name in ("kit-receipt", "snapshot", "controller-a", "controller-b", "resolver", "output"):
        init.add_argument("--" + name, type=Path, required=True)
    init.add_argument("--spec", type=Path, default=profile.LEGACY / "openswarm.toml")
    for name in ("preflight", "prepare", "execute", "analyze", "stop-view"):
        command = sub.add_parser(name)
        for field in ("campaign", "root"):
            command.add_argument("--" + field, type=Path, required=True)
        command.add_argument("--order", type=int, choices=(1, 2), required=True)
        if name == "prepare":
            command.add_argument("--host", required=True)
            command.add_argument("--boot-id", required=True)
            for field in ("identity", "known-hosts", "provider-key-file"):
                command.add_argument("--" + field, type=Path, required=True)
            command.add_argument("--port", type=int, default=8831)
        if name == "execute":
            command.add_argument("--view-confirmed", action="store_true")
    args = parser.parse_args()
    os.umask(0o077)
    try:
        print(json.dumps(dispatch(args), indent=2))
    except (old.Refused, ops.legacy.Refused, OSError, ValueError, KeyError) as error:
        print(json.dumps({"ok": False, "error": str(error) if isinstance(error, (old.Refused, ops.legacy.Refused))
                          else type(error).__name__}))
        raise SystemExit(1) from None


if __name__ == "__main__":
    main()
