#!/usr/bin/env python3
"""Frozen pilot/paired native diagnostics using the existing audited trial workflow.

This command never provisions hosts. Preparation opens the live viewer before
execution; the operator checks it and supplies --view-confirmed. Failed attempts
are retained exclusively and never silently replaced.
"""
from __future__ import annotations

import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import shlex
import sys
import time

HERE = Path(__file__).resolve().parent
LEGACY = HERE.parent / "image-verification-ab"
spec = importlib.util.spec_from_file_location("native_trial_helpers", LEGACY / "run_trial.py")
old = importlib.util.module_from_spec(spec)
spec.loader.exec_module(old)

SCHEMA = "openswarm.startup-profile.campaign.v1"
ALLOCATIONS = {"pilot": [(1, "A")], "paired": old.ALLOCATION, "followup": [(1, "A"), (1, "B")]}
ANALYZER = HERE / "analyze.py"
PROFILE_ENVIRONMENT = {"helper": "OPENSWARM_LIFECYCLE_STARTUP_PROFILE=1",
                       "world": "OPENSWARM_WORLD_STARTUP_PROFILE=1"}


def allocation(kind, prefix):
    old.require(type(prefix) is str and re.fullmatch(r"[0-9]{2,5}", prefix), "invalid_number_prefix")
    return [{"order": i, "pair": pair, "arm": arm, "run_id": f"imgab{prefix}{i}{arm.lower()}"}
            for i, (pair, arm) in enumerate(ALLOCATIONS[kind], 1)]


def kit(path):
    receipt = old.read(path)
    commit, digest = receipt.get("commit"), receipt.get("kit_digest")
    old.require(type(commit) is str and re.fullmatch(r"[0-9a-f]{40}", commit), "invalid_kit_commit")
    old.require(type(digest) is str and re.fullmatch(r"[0-9a-f]{64}", digest), "invalid_kit_digest")
    directory = Path(receipt["kit"]).resolve()
    old.require(old.digest(directory / "kit.json") == digest, "kit_manifest_mismatch")
    manifest = old.read(directory / "kit.json")
    old.require(manifest.get("declared_source_revision") == commit, "kit_source_mismatch")
    old.require(receipt.get("kit_on_host") == f"/opt/openswarm-build/{commit}/kit", "kit_location_mismatch")
    return {"source_commit": commit, "kit_digest": digest, "kit": str(directory),
            "kit_on_host": receipt["kit_on_host"], "artifacts": manifest["artifacts"]}


def initialize(args):
    arms = {"A": kit(args.arm_a)}
    if args.kind != "pilot":
        old.require(args.arm_b is not None, "second_arm_required")
        arms["B"] = kit(args.arm_b)
        for name in ("kernel", "guest-image", "world-image", "firecracker", "jailer", "ip", "nanocodex", "witness"):
            old.require(arms["A"]["artifacts"][name] == arms["B"]["artifacts"][name], "shared_artifact_changed")
    old.require(old.digest(args.spec) == "29834c9367898663e22962c441a513546239a75535bfb972167c6e3a3817c8f0",
                "fixed_workload_changed")
    scripts = [Path(__file__), ANALYZER, LEGACY / "run_trial.py", LEGACY / "analyze.py",
               old.HOST, old.VERIFIER, old.VERIFIER.with_name("verify.py"), old.VIEWER]
    scripts.extend(sorted((old.REPO / "src/host/oswhost").glob("*.py")))
    scripts.extend(old.REPO / path for path in (
        "src/native/bootstrap.sh", "src/native/test_nonroot_ssh.sh", "src/native/ssh/sshd-openswarm-controller.conf",
        "src/native/registration.example.toml", "src/native-fixture/policy.example.json", "src/native-fixture/probe.py",
        "src/host/worker/host_check.py", "src/host/worker/cleanup_check.py", "src/native-lifecycle-diagnostics/verify_native.py"))
    data = {"schema": SCHEMA, "created_at": time.time(), "kind": args.kind,
            "hypothesis": args.hypothesis, "number_prefix": args.number_prefix,
            "spec": old.pin(args.spec), "resolver": old.pin(args.resolver),
            "profiling": {"setup": True, "helper": True, "world": True},
            "scripts": [old.pin(p) for p in scripts], "arms": arms,
            "allocation": allocation(args.kind, args.number_prefix)}
    old.write(args.output, data)
    return {"campaign": old.pin(args.output), "allocation": data["allocation"]}


def inputs(args):
    campaign = old.read(args.campaign)
    old.require(campaign.get("schema") == SCHEMA, "campaign_schema")
    old.require(campaign.get("kind") in ALLOCATIONS, "campaign_kind")
    old.require(campaign.get("profiling") == {"setup": True, "helper": True, "world": True}, "profiling_changed")
    trials = campaign["allocation"]
    old.require(trials == allocation(campaign["kind"], campaign["number_prefix"]), "allocation_changed")
    old.require(1 <= args.order <= len(trials), "trial_order")
    for pin in [campaign["spec"], campaign["resolver"], *campaign["scripts"]]:
        old.require(old.digest(pin["path"]) == pin["sha256"], "campaign_input_changed")
    for arm in campaign["arms"].values():
        old.require(old.digest(Path(arm["kit"]) / "kit.json") == arm["kit_digest"], "kit_changed")
    trial = trials[args.order - 1]
    old.require(trial["order"] == args.order, "trial_order_changed")
    root = args.root.resolve()
    return campaign, trial, root / f"trial-{args.order}-{trial['arm']}", root / "host"


PROFILE_SCRIPT = '''import json, os, pathlib, re, sys
run = sys.argv[1]
assert re.fullmatch(r"imgab[0-9]+[ab]", run)
assert not pathlib.Path("/etc/openswarm/deployments", run).exists()
values = {"helper": "OPENSWARM_LIFECYCLE_STARTUP_PROFILE=1", "world": "OPENSWARM_WORLD_STARTUP_PROFILE=1"}
for role, value in values.items():
    directory = pathlib.Path("/etc/systemd/system", "openswarm-" + run + "-" + role + ".service.d")
    directory.mkdir(mode=0o755, exist_ok=False)
    fd = os.open(directory / "startup-profile.conf", os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "w") as stream:
        stream.write("[Service]\\nEnvironment=" + value + "\\n")
        stream.flush()
        os.fsync(stream.fileno())
print(json.dumps({"run_id": run, "environment": values, "registration_exists": False}))
'''


def enable_profiles(args):
    """Create only Environment drop-ins for this fresh, not-yet-registered run."""
    campaign, trial, target, host_root = inputs(args)
    old.validate_prepared(args, campaign, trial, target, host_root)
    argv = ["ssh", "-F", str(host_root / trial["run_id"] / "ssh_config"), "-o", "BatchMode=yes",
            "osw-" + trial["run_id"], shlex.join(["python3", "-I", "-c", PROFILE_SCRIPT, trial["run_id"]])]
    result = old.phase(target, "enable-profiles", argv, timeout=60)
    old.require(result["returncode"] == 0, "profile_activation_failed")
    validate_activation(target, trial)


def validate_activation(target, trial):
    old.require(old.read(target / "enable-profiles.json")["returncode"] == 0, "profiles_not_enabled")
    old.require(old.read(target / "enable-profiles.stdout") == {
        "run_id": trial["run_id"], "environment": PROFILE_ENVIRONMENT, "registration_exists": False},
        "profile_activation_readback_mismatch")


def profile_audit(args):
    campaign, trial, target, host_root = inputs(args)
    initial = old.validate_prepared(args, campaign, trial, target, host_root)
    audit = old.read(target / "audit.json")
    old.require(audit["ok"] is True and audit["campaign"] == old.pin(args.campaign), "legacy_audit_missing")
    manifest = audit["export_pins"]["manifest_sha256"]
    result = old.phase(target, "profile-analysis", [sys.executable, "-I", "-B", str(ANALYZER),
        "--export", str(host_root / trial["run_id"] / "export"), "--analysis", str(target / "analysis.json"),
        "--host-receipts", str(host_root / trial["run_id"] / "receipts"),
        "--manifest-sha256", manifest, "--run-id", trial["run_id"], "--boot-id", initial["boot_id"],
        "--output", str(target / "startup-analysis.json")])
    old.require(result["returncode"] == 0, "startup_profile_analysis_failed")
    activation = old.read(target / "enable-profiles.json")
    direct = old.read(target / "direct-workflow.json")
    old.write(target / "profile-audit.json", {"ok": True, "run_id": trial["run_id"],
        "campaign": old.pin(args.campaign), "legacy_audit": old.pin(target / "audit.json"),
        "analysis": old.pin(target / "startup-analysis.json"), "activation": old.pin(target / "enable-profiles.json"),
        "sum_command_monotonic_ms": direct["sum_command_monotonic_ms"] + activation["elapsed_monotonic_ms"],
        "meaning": "Setup, profile activation, run, export and close command spans; excludes browser pause, audits and cloud provisioning"})
    return {"profile_audited": True, "analysis": str(target / "startup-analysis.json")}


def dispatch(args):
    # Existing helpers take their trial-input reader as a module dependency. Replace
    # that dependency only in this separate process; the original six-run command
    # and its historical input/schema checks remain unchanged.
    old.inputs = inputs
    if args.command == "init":
        return initialize(args)
    campaign, trial, target, _ = inputs(args)
    os.environ["OPENSWARM_SETUP_PROFILE"] = "1"
    if args.command == "prepare":
        for prior in campaign["allocation"][:args.order - 1]:
            earlier = args.root.resolve() / f"trial-{prior['order']}-{prior['arm']}"
            old.require(old.read(earlier / "profile-audit.json")["ok"] is True, "prior_profile_not_audited")
        result = old.cmd_prepare(args)
        enable_profiles(args)
        return result
    if args.command == "execute":
        validate_activation(target, trial)
    result = {"execute": old.cmd_execute,
              "analyze": old.cmd_analyze, "stop-view": old.cmd_stop_view}[args.command](args)
    if args.command in ("execute", "analyze"):
        result["profiling"] = profile_audit(args)
    return result


def main():
    old.require(sys.version_info >= (3, 11), "python_3_11_required")
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    init = sub.add_parser("init")
    init.add_argument("--kind", choices=ALLOCATIONS, required=True)
    init.add_argument("--hypothesis", required=True)
    init.add_argument("--number-prefix", required=True)
    for name in ("arm-a", "resolver", "output"):
        init.add_argument("--" + name, type=Path, required=True)
    init.add_argument("--arm-b", type=Path)
    init.add_argument("--spec", type=Path, default=LEGACY / "openswarm.toml")
    for name in ("prepare", "execute", "analyze", "stop-view"):
        command = sub.add_parser(name)
        command.add_argument("--campaign", type=Path, required=True)
        command.add_argument("--root", type=Path, required=True)
        command.add_argument("--order", type=int, required=True)
        if name == "prepare":
            command.add_argument("--host", required=True)
            command.add_argument("--boot-id", required=True)
            for option in ("identity", "known-hosts", "provider-key-file"):
                command.add_argument("--" + option, type=Path, required=True)
            command.add_argument("--port", type=int, default=8819)
        if name == "execute":
            command.add_argument("--view-confirmed", action="store_true")
    args = parser.parse_args()
    os.umask(0o077)
    try:
        print(json.dumps(dispatch(args), indent=2))
    except (old.Refused, OSError, ValueError, KeyError) as error:
        print(json.dumps({"ok": False, "error": str(error) if isinstance(error, old.Refused) else type(error).__name__}))
        raise SystemExit(1) from None


if __name__ == "__main__":
    main()
