#!/usr/bin/env python3
"""One instrumented helper-factory pilot; no provisioning or replacement run.

The historical native/startup workflow is composed in this command process only.
Preparation starts the viewer and returns before execution. Every output remains
exclusive, including failed attempts. The factory profile is an additional gate.
"""
from __future__ import annotations

import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

HERE = Path(__file__).resolve().parent


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    value = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(value)
    return value


shared = load("factory_shared_controller", HERE.parent / "ssh-finalization/run_trial.py")
profile, old = shared.profile, shared.old
SCHEMA = "openswarm.helper-factory.campaign.v1"
BASE_SOURCE = "805f6cf4be0393f1000440eaacd3929052585d2c"
ALLOCATION = [{"order": 1, "pair": 1, "arm": "A", "run_id": "imgab102111a"}]
ROOT = old.REPO / ".runs/helper-factory"
TRIAL_ROOT = ROOT / "trials"
CLOUD_ROOT = old.REPO / ".runs/helper-factory-cloud"
LEASE = "imgabfacbuild1"
PORT = 8832
ANALYZER = HERE / "analyze.py"
WORKLOAD = "29834c9367898663e22962c441a513546239a75535bfb972167c6e3a3817c8f0"
ARTIFACTS = set(shared.ops.ARTIFACTS)
PROFILING = {"setup": True, "helper": True, "world": True, "factory": True}


def source_revision(commit):
    old.require(type(commit) is str and re.fullmatch(r"[a-f0-9]{40}", commit), "source_commit_invalid")
    result = subprocess.run(["git", "-C", str(old.REPO), "merge-base", "--is-ancestor", BASE_SOURCE, commit],
                            capture_output=True, check=False, timeout=30)
    old.require(result.returncode == 0, "source_not_current_main_descendant")


def native_kit(path):
    native = profile.kit(path)
    source_revision(native["source_commit"])
    old.require(set(native["artifacts"]) == ARTIFACTS, "native_artifact_set_changed")
    for artifact in native["artifacts"].values():
        old.require(type(artifact["sha256"]) is str and re.fullmatch(r"[a-f0-9]{64}", artifact["sha256"])
                    and type(artifact["bytes"]) is int and artifact["bytes"] > 0
                    and type(artifact["executable"]) is bool, "native_artifact_pin_invalid")
    return native


def resolver_binding(selected, native):
    if str(selected) != "host":
        return old.pin(selected)
    artifact = native["artifacts"]["openswarm"]
    old.require(artifact["executable"] is True, "host_resolver_not_executable")
    # path is the literal existing CLI selector. The remote path and binary
    # identity remain separate, bound to the fully verified current-source kit.
    return {"mode": "host", "path": "host", "source_commit": native["source_commit"],
            "kit_digest": native["kit_digest"], "binary_path": native["kit_on_host"] + "/artifacts/openswarm",
            "artifact": artifact}


def resolver_config(campaign, host_root):
    if campaign["resolver"].get("mode") != "host":
        return None
    native, resolver = campaign["arms"]["A"], campaign["resolver"]
    path = host_root / ALLOCATION[0]["run_id"] / "config.json"
    config = old.read(path)
    old.require(config["simulated"] is False
                and config["kit"] == {"path": native["kit"], "digest": native["kit_digest"],
                                      "on_host": native["kit_on_host"]}
                and config["spec"]["sha256"] == campaign["spec"]["sha256"]
                and config["spec"]["resolver"] == {"host": True, "path": resolver["binary_path"],
                                                   "sha256": resolver["artifact"]["sha256"]},
                "prepared_host_resolver_mismatch")
    return old.pin(path)


def script_paths():
    # Include actual transitive imports, not just entry points. Whole import-root
    # inventories below also refuse newly added shadow modules and packages.
    return [Path(__file__), ANALYZER, HERE / "DESIGN.md",
            Path(shared.__file__), shared.HERE / "ops.py", shared.ANALYZER,
            profile.HERE / "run_trial.py", profile.ANALYZER,
            profile.LEGACY / "ops.py", profile.LEGACY / "run_trial.py", old.ANALYZER,
            profile.LEGACY / "archive_trial.py", old.VERIFIER, old.VERIFIER.with_name("verify.py"), old.VIEWER,
            old.REPO / "src/host/oswhost/setup_profile.py",
            old.REPO / "src/native-lifecycle-diagnostics/verify_native.py"]


def initialize(args):
    old.require(args.output.resolve() == ROOT / "campaign.json", "campaign_output_namespace")
    native = native_kit(args.kit_receipt)
    controller = shared.controller(args.controller)
    old.require(controller["source_commit"] == native["source_commit"], "controller_native_source_mismatch")
    old.require(old.digest(args.spec) == WORKLOAD, "fixed_workload_changed")
    record = {"schema": SCHEMA, "kind": "pilot", "created_at": time.time(), "base_source": BASE_SOURCE,
              "question": "Attribute helper factory load before choosing an optimization",
              "allocation": ALLOCATION, "nominal_calls": 300, "maximum_calls": 360,
              "number_prefix": "10211", "lease": LEASE, "cloud_root": str(CLOUD_ROOT),
              "profiling": PROFILING, "viewer_port": PORT, "spec": old.pin(args.spec),
              "resolver": resolver_binding(args.resolver, native), "build_receipt": old.pin(args.kit_receipt),
              "controllers": {"A": old.pin(args.controller)}, "arms": {"A": native},
              "scripts": [old.pin(path) for path in script_paths()],
              "viewer_files": shared.viewer_files(), "retention_files": shared.retention_files()}
    old.write(args.output, record)
    return {"campaign": old.pin(args.output), "allocation": ALLOCATION}


def inputs(args):
    old.require(args.campaign.resolve() == ROOT / "campaign.json"
                and args.root.resolve() == TRIAL_ROOT, "pilot_namespace_changed")
    campaign = old.read(args.campaign)
    old.require(campaign.get("schema") == SCHEMA and campaign.get("kind") == "pilot"
                and campaign.get("allocation") == ALLOCATION and campaign.get("number_prefix") == "10211"
                and campaign.get("nominal_calls") == 300 and campaign.get("maximum_calls") == 360
                and type(args.order) is int and args.order == 1, "pilot_allocation_changed")
    old.require(campaign.get("base_source") == BASE_SOURCE and campaign.get("lease") == LEASE
                and campaign.get("cloud_root") == str(CLOUD_ROOT) and campaign.get("profiling") == PROFILING
                and campaign.get("viewer_port") == PORT, "pilot_settings_changed")
    old.require(set(campaign["controllers"]) == set(campaign["arms"]) == {"A"}, "pilot_arm_set_changed")
    old.require(campaign["scripts"] == [old.pin(path) for path in script_paths()], "campaign_script_set_changed")
    for item in (campaign["spec"], campaign["build_receipt"], campaign["controllers"]["A"]):
        old.require(old.pin(item["path"]) == item, "campaign_input_changed")
    old.require(campaign["spec"]["sha256"] == WORKLOAD, "fixed_workload_changed")
    old.require(shared.viewer_files() == campaign["viewer_files"], "viewer_files_changed")
    old.require(shared.retention_files() == campaign["retention_files"], "retention_files_changed")
    native = native_kit(campaign["build_receipt"]["path"])
    old.require(native == campaign["arms"]["A"], "native_kit_changed")
    old.require(campaign["resolver"] == resolver_binding(campaign["resolver"]["path"], native),
                "resolver_binding_changed")
    controller = shared.controller(campaign["controllers"]["A"]["path"])
    old.require(controller["source_commit"] == native["source_commit"], "controller_native_source_mismatch")
    return campaign, ALLOCATION[0], args.root.resolve() / "trial-1-A", args.root.resolve() / "host"


def fresh(probe, boot_id):
    old.require(probe["boot_id"] == boot_id and not probe["deployments"] and not probe["processes"]
                and probe["kernel"] == "6.8.0-142-generic" and probe["machine"] == "x86_64"
                and type(probe["cpus"]) is int and probe["cpus"] == 16 and probe["kvm"] is True,
                "host_not_fresh")


def build_ready(path, campaign, host, boot_id):
    old.require(path.resolve() == ROOT / "ops/build-ready.json", "build_ready_namespace")
    ready = old.read(path)
    old.require(ready["schema"] == "openswarm.helper-factory.build-ready.v1"
                and ready["lease"] == LEASE and ready["cloud_root"] == str(CLOUD_ROOT)
                and ready["host"] == host and ready["boot_id"] == boot_id
                and ready["build_receipt"] == campaign["build_receipt"], "build_ready_binding")
    old.require(ready["build_state"] == {"empty": True, "build_processes": []}
                and ready["kit_verified"] == {"verified": True,
                    "kit_digest": campaign["arms"]["A"]["kit_digest"], "artifacts": len(ARTIFACTS)},
                "build_or_runtime_not_idle")
    old.require(old.pin(ready["probe"]["path"]) == ready["probe"], "build_probe_changed")
    probe = old.read(ready["probe"]["path"])
    old.require(probe["lease"] == LEASE, "build_probe_lease_changed")
    fresh(probe, boot_id)
    old.require(type(ready["observed_at"]) in (int, float) and type(probe["observed_at"]) in (int, float)
                and 0 < probe["observed_at"] <= ready["observed_at"] <= time.time(), "build_probe_time")
    return ready


def validate_builder(args, campaign, target, initial):
    receipt = old.read(target / "builder-ready.json")
    old.require(receipt["campaign"] == old.pin(args.campaign) and receipt["inputs"] == old.pin(target / "inputs.json")
                and old.pin(receipt["build_ready"]["path"]) == receipt["build_ready"], "prepared_builder_changed")
    ready = build_ready(Path(receipt["build_ready"]["path"]), campaign, initial["host"], initial["boot_id"])
    old.require(ready["observed_at"] <= initial["started_at"], "build_probe_after_prepare")
    if campaign["resolver"].get("mode") == "host":
        old.require(receipt["resolver_config"] == resolver_config(campaign, args.root.resolve() / "host"),
                    "prepared_resolver_config_changed")


def profile_audit(args):
    campaign, trial, target, host_root = inputs(args)
    initial = old.validate_prepared(args, campaign, trial, target, host_root)
    validate_builder(args, campaign, target, initial)
    native = old.read(target / "audit.json")
    old.require(native["ok"] is True and native["campaign"] == old.pin(args.campaign), "native_audit_missing")
    common = ["--export", str(host_root / trial["run_id"] / "export"),
              "--analysis", str(target / "analysis.json"), "--host-receipts", str(host_root / trial["run_id"] / "receipts"),
              "--manifest-sha256", native["export_pins"]["manifest_sha256"], "--run-id", trial["run_id"],
              "--boot-id", initial["boot_id"], "--controller", campaign["controllers"]["A"]["path"]]
    result = old.phase(target, "profile-analysis", [sys.executable, "-I", "-B", str(ANALYZER), "startup", *common,
                                                "--output", str(target / "startup-analysis.json")])
    old.require(result["returncode"] == 0, "startup_profile_analysis_failed")
    direct, activation = old.read(target / "direct-workflow.json"), old.read(target / "enable-profiles.json")
    old.write(target / "profile-audit.json", {"ok": True, "run_id": trial["run_id"],
        "campaign": old.pin(args.campaign), "legacy_audit": old.pin(target / "audit.json"),
        "inputs": old.pin(target / "inputs.json"), "controller": campaign["controllers"]["A"],
        "analysis": old.pin(target / "startup-analysis.json"), "activation": old.pin(target / "enable-profiles.json"),
        "sum_command_monotonic_ms": direct["sum_command_monotonic_ms"] + activation["elapsed_monotonic_ms"],
        "meaning": "Setup, profile activation, run, export and close command spans; excludes browser pause, audits and cloud provisioning"})
    result = old.phase(target, "factory-analysis", [sys.executable, "-I", "-B", str(ANALYZER), "factory", *common,
        "--startup-analysis", str(target / "startup-analysis.json"),
        "--startup-sha256", old.digest(target / "startup-analysis.json"),
        "--output", str(target / "factory-analysis.json")])
    old.require(result["returncode"] == 0, "factory_profile_analysis_failed")
    old.write(target / "factory-audit.json", {"ok": True, "run_id": trial["run_id"],
        "campaign": old.pin(args.campaign), "native_audit": old.pin(target / "audit.json"),
        "profile_audit": old.pin(target / "profile-audit.json"), "analysis": old.pin(target / "factory-analysis.json"),
        "inputs": old.pin(target / "inputs.json"), "build_ready": old.pin(target / "builder-ready.json")})
    return {"profile_audited": True, "factory_audited": True, "analysis": str(target / "factory-analysis.json")}


def dispatch(args):
    if args.command == "freeze-controller":
        source_revision(args.source_commit)
        return shared.freeze_controller(args)
    if args.command == "init":
        return initialize(args)
    campaign, trial, target, host_root = inputs(args)
    if args.command == "preflight":
        return {"campaign": old.pin(args.campaign), "trial": trial, "target": str(target),
                "host_root": str(host_root), "workload_started": False}
    source = shared.controller(campaign["controllers"]["A"]["path"])
    old.HOST = Path(source["root"]) / source["entry"]
    profile.inputs, old.inputs, profile.profile_audit = inputs, inputs, profile_audit
    if args.command == "prepare":
        old.require(args.port == PORT, "viewer_port_changed")
        build_ready(args.build_ready, campaign, args.host, args.boot_id)
        result = profile.dispatch(args)
        resolved = resolver_config(campaign, host_root)
        old.write(target / "builder-ready.json", {"campaign": old.pin(args.campaign),
            "build_ready": old.pin(args.build_ready), "inputs": old.pin(target / "inputs.json"),
            **({"resolver_config": resolved} if resolved is not None else {})})
        return result
    initial = old.validate_prepared(args, campaign, trial, target, host_root)
    validate_builder(args, campaign, target, initial)
    return profile.dispatch(args)


def main():
    old.require(sys.version_info >= (3, 11), "python_3_11_required")
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    freeze = sub.add_parser("freeze-controller")
    for name in ("source-root", "output"):
        freeze.add_argument("--" + name, type=Path, required=True)
    freeze.add_argument("--source-commit", required=True)
    init = sub.add_parser("init")
    for name in ("kit-receipt", "controller", "output"):
        init.add_argument("--" + name, type=Path, required=True)
    init.add_argument("--resolver", required=True, help="host for the pinned kit binary, or a pinned local binary path")
    init.add_argument("--spec", type=Path, default=profile.LEGACY / "openswarm.toml")
    for name in ("preflight", "prepare", "execute", "analyze", "stop-view"):
        command = sub.add_parser(name)
        for field in ("campaign", "root"):
            command.add_argument("--" + field, type=Path, required=True)
        command.add_argument("--order", type=int, choices=(1,), required=True)
        if name == "prepare":
            command.add_argument("--host", required=True)
            command.add_argument("--boot-id", required=True)
            for field in ("identity", "known-hosts", "provider-key-file", "build-ready"):
                command.add_argument("--" + field, type=Path, required=True)
            command.add_argument("--port", type=int, default=PORT)
        if name == "execute":
            command.add_argument("--view-confirmed", action="store_true")
    args = parser.parse_args()
    os.umask(0o077)
    try:
        print(json.dumps(dispatch(args), indent=2))
    except (old.Refused, OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        print(json.dumps({"ok": False, "error": str(error) if isinstance(error, old.Refused) else type(error).__name__}))
        raise SystemExit(1) from None


if __name__ == "__main__":
    main()
