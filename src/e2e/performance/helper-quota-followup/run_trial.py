#!/usr/bin/env python3
"""One fresh-host B/A helper quota diagnostic; no provisioning or replacements."""
from __future__ import annotations

import argparse
import importlib.util
import json
import os
from pathlib import Path
import time
from types import FunctionType

HERE = Path(__file__).resolve().parent


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    value = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(value)
    return value


BASE = HERE.parent / "helper-quota"
base = load("helper_quota_followup_original", BASE / "run_trial.py")
quota = load("helper_quota_followup_readback", HERE / "quota_readback.py")
pilot, shared, profile, old, ops = base.pilot, base.shared, base.profile, base.old, base.ops
SOURCE, ANALYZER = base.SOURCE, base.ANALYZER
CPU_SCRIPT, CPU_FIELDS = base.CPU_SCRIPT, base.CPU_FIELDS
ROOT = old.REPO / ".runs/helper-quota-followup"
TRIAL_ROOT = ROOT / "trials"
CLOUD_ROOT, PORT = base.CLOUD_ROOT, 8832
SCHEMA = "openswarm.helper-quota-followup.campaign.v1"
ORIGINAL = old.REPO / ".runs/helper-quota/campaign.json"
ORIGINAL_SHA = "49f68e0f16c5f16f86d160af8052a2e682ce7de5ca9a592644eaba8f2f3a4cb5"
DESIGN_SHA = "d5121e3a68cb0f858e4d18e84be0d06efce24faf04a043ca3369af81c0eec018"
STOPPED = ORIGINAL.parent / "trials/trial-1-A"
RETAINED = ORIGINAL.parent / "retention/trial-1-A-failed"
CLEANUP = ORIGINAL.parent / "cleanup/imgabfac2a.json"
ALLOCATION = [
    {"order": 1, "pair": 1, "arm": "B", "run_id": "imgab102113b"},
    {"order": 2, "pair": 1, "arm": "A", "run_id": "imgab102115a"},
]
LEASES = {1: "imgabfac3b", 2: "imgabfac5a"}
PREDICTION = {"factory_reduction_pair_min": 0.25, "verification_decreases": True,
              "original_two_pair_criterion": False, "publication_authorized": False}


def borrow(name):
    """Reuse frozen code with only this module's explicit dependencies and scope."""
    source = getattr(base, name)
    value = FunctionType(source.__code__, globals(), source.__name__, source.__defaults__, source.__closure__)
    value.__kwdefaults__ = source.__kwdefaults__
    return value


# These standard-library bindings are used by the borrowed code. The original
# module and files are never patched. Its privately imported lower-level driver
# retains the original dispatch's existing controller/input binding behavior.
globals().update({name: getattr(base, name) for name in ("PurePosixPath", "shlex", "socket", "SimpleNamespace", "sys")})
checked = borrow("checked")
verify_export = borrow("verify_export")
owned = borrow("owned")
prepare = borrow("prepare")
prepared_files = borrow("prepared_files")
validate_prepared = borrow("validate_prepared")
live_readback = borrow("live_readback")
execute = borrow("execute")
audit = borrow("audit")
quota_audit = borrow("quota_audit")
dispatch = borrow("dispatch")
_prior_gates = borrow("prior_gates")


def script_paths():
    return list(dict.fromkeys([Path(__file__), HERE / "quota_readback.py", HERE / "DESIGN.md", *base.script_paths()]))


def stopped_inputs():
    """Retain the failed campaign as failed; never synthesize its acceptance."""
    old.require(old.digest(ORIGINAL) == ORIGINAL_SHA, "original_campaign_changed")
    campaign = old.read(ORIGINAL)
    old.require(campaign["schema"] == base.SCHEMA and campaign["allocation"] == base.ALLOCATION,
                "original_allocation_changed")
    for item in campaign["scripts"]:
        old.require(old.pin(item["path"]) == item, "original_source_changed")
    direct = old.read(STOPPED / "direct-workflow.json")
    failure = old.read(STOPPED / "quota-readback-command.json")
    old.require(direct["run_id"] == "imgab102112a" and direct["ok"] is False
                and failure["phase"] == "quota-readback-command" and failure["returncode"] == 1
                and direct["first_failure"] == failure == direct["quota_readback"], "original_failure_changed")
    paths = [ORIGINAL, *[STOPPED / name for name in ("inputs.json", "direct-workflow.json",
        "quota-readback-command.json", "quota-readback-command.intent.json",
        "quota-readback-command.stdout", "quota-readback-command.stderr")],
        ORIGINAL.parent / "trials/preparation-1.json"]
    return [old.pin(path) for path in paths]


def common_inputs(parent, variants, snapshot, controller):
    old.require(old.digest(HERE / "DESIGN.md") == DESIGN_SHA, "prospective_design_changed")
    stopped_inputs()
    original = old.read(ORIGINAL)
    for name, path in (("parent", parent), ("variants", variants), ("snapshot", snapshot)):
        old.require(old.pin(path) == original[name], "original_native_inputs_changed")
    old.require(old.pin(controller) == original["controllers"]["A"] == original["controllers"]["B"],
                "original_controller_changed")
    data, snap, binding = base.common_inputs(parent, variants, snapshot, controller)
    old.require(str(old.read(snapshot)["image"]["image"]) == "250783726"
                and binding == original["snapshot_binding"] and data["arms"] == original["arms"],
                "original_snapshot_or_variants_changed")
    return data, snap, binding


def initialize(args):
    old.require(args.output.resolve() == ROOT / "campaign.json", "campaign_namespace")
    data, _, binding = common_inputs(args.parent, args.variants, args.snapshot, args.controller)
    old.require(old.pin(args.spec) == old.read(ORIGINAL)["spec"] and old.digest(args.spec) == pilot.WORKLOAD,
                "fixed_workload_changed")
    record = {"schema": SCHEMA, "kind": "diagnostic", "created_at": time.time(), "native_source": SOURCE,
        "allocation": ALLOCATION, "leases": LEASES, "nominal_calls": 600, "maximum_calls": 720,
        "cloud_root": str(CLOUD_ROOT), "profiling": pilot.PROFILING, "viewer_port": PORT,
        "spec": old.pin(args.spec), "parent": old.pin(args.parent), "variants": old.pin(args.variants),
        "snapshot": old.pin(args.snapshot), "snapshot_binding": binding, "original_campaign": old.pin(ORIGINAL),
        "original_failure": stopped_inputs(), "controllers": {"A": old.pin(args.controller), "B": old.pin(args.controller)},
        "arms": data["arms"], "resolver": {"path": "host"},
        "resolvers": {arm: pilot.resolver_binding("host", data["arms"][arm]) for arm in ("A", "B")},
        "scripts": [old.pin(p) for p in script_paths()], "viewer_files": shared.viewer_files(),
        "retention_files": shared.retention_files(), "prediction": PREDICTION}
    old.write(args.output, record)
    return {"campaign": old.pin(args.output), "allocation": ALLOCATION}


def inputs(args):
    old.require(args.campaign.resolve() == ROOT / "campaign.json" and args.root.resolve() == TRIAL_ROOT,
                "diagnostic_namespace")
    campaign = old.read(args.campaign)
    expected = {"schema": SCHEMA, "kind": "diagnostic", "native_source": SOURCE, "allocation": ALLOCATION,
        "leases": {str(k): v for k, v in LEASES.items()}, "nominal_calls": 600, "maximum_calls": 720,
        "cloud_root": str(CLOUD_ROOT), "profiling": pilot.PROFILING, "viewer_port": PORT,
        "resolver": {"path": "host"}, "prediction": PREDICTION}
    old.require(type(args.order) is int and 1 <= args.order <= 2
                and all(campaign[k] == v for k, v in expected.items()), "diagnostic_allocation_or_settings_changed")
    old.require(campaign["scripts"] == [old.pin(p) for p in script_paths()]
                and campaign["viewer_files"] == shared.viewer_files()
                and campaign["retention_files"] == shared.retention_files(), "runtime_changed")
    old.require(campaign["original_campaign"] == old.pin(ORIGINAL)
                and campaign["original_failure"] == stopped_inputs(), "original_evidence_changed")
    for key in ("parent", "variants", "snapshot", "snapshot_binding"):
        checked(campaign[key])
    old.require(campaign["spec"] == old.read(ORIGINAL)["spec"]
                and old.pin(campaign["spec"]["path"]) == campaign["spec"]
                and campaign["spec"]["sha256"] == pilot.WORKLOAD
                and campaign["controllers"]["A"] == campaign["controllers"]["B"], "common_inputs_changed")
    checked(campaign["controllers"]["A"])
    data, _, binding = common_inputs(campaign["parent"]["path"], campaign["variants"]["path"],
                                    campaign["snapshot"]["path"], campaign["controllers"]["A"]["path"])
    old.require(campaign["arms"] == data["arms"] and campaign["snapshot_binding"] == binding
                and campaign["resolvers"] == {arm: pilot.resolver_binding("host", data["arms"][arm])
                                              for arm in ("A", "B")}, "variants_changed")
    trial = ALLOCATION[args.order - 1]
    return campaign, trial, TRIAL_ROOT / f"trial-{args.order}-{trial['arm']}", TRIAL_ROOT / "host"


def original_cleanup():
    """A retained failed trial may be cleaned up, but cannot become a result."""
    result = old.read(RETAINED / "result.json")
    old.require(result["ok"] is True and result["secured"] is True and result["download_hash_verified"] is True
                and result["run_id"] == "imgab102112a" and result["lease"] == "imgabfac2a"
                and result["campaign_accepted"] is False and result["quota_accepted"] is False
                and result["original_workflow_ok"] is False, "original_failed_retention_missing")
    qualification = checked(result["qualification"])
    old.require(qualification["schema"] == "openswarm.helper-quota.failed-trial-retention.v1"
                and Path(result["qualification"]["path"]) == ORIGINAL.parent / "diagnostic-retention/trial-1-A/audits-1/qualification.json"
                and qualification["campaign_accepted"] is False and qualification["quota_accepted"] is False
                and qualification["original_workflow_ok"] is False
                and qualification["run_id"] == "imgab102112a" and qualification["lease"] == "imgabfac2a"
                and qualification["campaign"] == old.pin(ORIGINAL)
                and qualification["inputs"] == old.pin(STOPPED / "inputs.json")
                and qualification["workflow"] == old.pin(STOPPED / "direct-workflow.json")
                and qualification["failed_quota_receipt"] == old.pin(STOPPED / "quota-readback-command.json")
                and qualification["failed_quota_stderr"] == old.pin(STOPPED / "quota-readback-command.stderr"),
                "original_qualification_changed")
    pins = [qualification[key] for key in ("actor", "native_audit", "native_analysis", "startup_analysis", "factory_analysis")]
    pins += qualification["original_files"] + qualification["audit_phases"]
    for item in pins:
        old.require(old.pin(item["path"]) == item, "original_qualification_source_changed")
    native = checked(qualification["native_audit"])
    old.require(native["ok"] is True and native["campaign"] == old.pin(ORIGINAL)
                and native["analysis"] == qualification["native_analysis"]
                and native["export_pins"] == qualification["export_pins"], "original_native_audit_changed")
    # The same full archive/member rehash as successful prior trials, against
    # the original export root. This verifies retention eligibility, not quota.
    verify = FunctionType(base.verify_export.__code__, {**vars(base), "TRIAL_ROOT": ORIGINAL.parent / "trials"})
    verify("imgab102112a", native)
    intent, secured, stored, pushed = (old.read(RETAINED / (name + ".json")) for name in ("intent", "secured", "stored-hash", "push"))
    config = old.read(ORIGINAL.parent / "trials/host/imgab102112a/config.json")
    exported = old.read(ORIGINAL.parent / "trials/host/imgab102112a/receipts/10-export.json")
    old.require(result["rid"] == config["rid"] == intent["rid"] == secured["rid"] == pushed["push"]["rid"]
                and intent["lease"] == "imgabfac2a" and intent["sourceName"] == "imgab102112a"
                and intent["audit"] == qualification["native_audit"]
                and exported["ok"] is True and intent["export_pins"] == native["export_pins"] == exported["data"]
                and intent["qualification"] == result["qualification"]
                and intent["campaign_accepted"] is False and intent["quota_accepted"] is False
                and intent["original_workflow_ok"] is False
                and secured["gate"]["ok"] is True and result["rid"] in secured["gate"]["secured"]
                and pushed["exit"] == 0 and pushed["notice"] == 202
                and stored["digest"] == result["digest"] == pushed["bundle"]["digest"] == pushed["push"]["digest"]
                and stored["bytes"] == result["bytes"] == pushed["bundle"]["bytes"] == pushed["push"]["size"],
                "original_retention_binding_changed")
    down = old.read(CLEANUP)
    old.require(down["run_id"] == "imgabfac2a" and down["cleanup"]["run_id"] == "imgabfac2a"
                and down["cleanup"]["verified"] is True and down["ssh_port_absent"] is True
                and down["cleanup"]["remaining_by_tag_or_name"] == []
                and down["cleanup"]["local_worker_keys_absent"] is True
                and len(down["cleanup"]["provider_readbacks"]) >= 1
                and all(r["http_status"] == 404 for r in down["cleanup"]["provider_readbacks"])
                and down["archive_gate"]["ok"] is True and down["archive_gate"]["discard_unarchived"] is False
                and result["rid"] in down["archive_gate"]["secured"], "original_cleanup_missing")
    return pins + [old.pin(RETAINED / (name + ".json")) for name in ("result", "intent", "secured", "stored-hash", "push")] + [
        result["qualification"], old.pin(CLEANUP)]


def prior_gates(args, campaign):
    pins = original_cleanup()
    prior = old.read(ORIGINAL.parent / "trials/preparation-1.json")
    if hasattr(args, "boot_id"):
        old.require(args.boot_id != prior["boot_id"], "original_host_boot_reused")
    return pins + _prior_gates(args, campaign)


def validate_cpu(cpu, kernel, previous=None):
    original = old.read(ORIGINAL.parent / "trials/preparation-1.json")["cpu"]
    base.validate_cpu(cpu, kernel, original)
    if previous is not None:
        base.validate_cpu(cpu, kernel, previous)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    subs = parser.add_subparsers(dest="command", required=True)
    init = subs.add_parser("init")
    for name in ("parent", "variants", "snapshot", "controller", "output"):
        init.add_argument("--" + name, type=Path, required=True)
    init.add_argument("--spec", type=Path, default=profile.LEGACY / "openswarm.toml")
    for name in ("preflight", "prepare", "execute", "analyze", "stop-view"):
        command = subs.add_parser(name)
        for field in ("campaign", "root"):
            command.add_argument("--" + field, type=Path, required=True)
        command.add_argument("--order", type=int, choices=(1, 2), required=True)
        if name == "prepare":
            command.add_argument("--host", required=True)
            command.add_argument("--boot-id", required=True)
            for field in ("identity", "known-hosts", "provider-key-file"):
                command.add_argument("--" + field, type=Path, required=True)
            command.add_argument("--port", type=int, default=PORT)
        if name == "execute":
            command.add_argument("--view-confirmed", action="store_true")
    args = parser.parse_args()
    os.umask(0o077)
    try:
        print(json.dumps(dispatch(args), indent=2))
    except (old.Refused, quota.Refused, OSError, ValueError, KeyError, TypeError) as error:
        print(json.dumps({"ok": False, "error": str(error) if isinstance(error, (old.Refused, quota.Refused))
                          else type(error).__name__}))
        raise SystemExit(1) from None


if __name__ == "__main__":
    main()
