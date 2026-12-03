#!/usr/bin/env python3
"""Four fresh-host helper quota trials. No provisioning or replacement workloads."""
from __future__ import annotations

import argparse
import importlib.util
import json
import os
from pathlib import Path, PurePosixPath
import shlex
import socket
import sys
import time
from types import SimpleNamespace

HERE = Path(__file__).resolve().parent


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    value = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(value)
    return value


pilot = load("helper_quota_pilot_contracts", HERE.parent / "helper-factory/run_trial.py")
quota = load("helper_quota_readback", HERE / "quota_readback.py")
shared, profile, old = pilot.shared, pilot.profile, pilot.old
ops = load("helper_quota_owned_ops", profile.LEGACY / "ops.py")
SCHEMA = "openswarm.helper-quota.campaign.v1"
SOURCE = "dcda490699ee2bcbcd812744ecb0b38a952005da"
ROOT = old.REPO / ".runs/helper-quota"
TRIAL_ROOT = ROOT / "trials"
CLOUD_ROOT = old.REPO / ".runs/helper-factory-cloud"
PORT = 8832
DESIGN_SHA = "c2f983f7d3676911ba905e180887048ceeff1f880be4f8716b6f81fe8f959ced"
PILOT_CAMPAIGN = old.REPO / ".runs/helper-factory/campaign.json"
PILOT_SHA = "7131a0f1d459277f3cd27de53799b0d99ac2f6b0f2b74511652407fd1f608bb5"
ALLOCATION = [
    {"order": 1, "pair": 1, "arm": "A", "run_id": "imgab102112a"},
    {"order": 2, "pair": 1, "arm": "B", "run_id": "imgab102113b"},
    {"order": 3, "pair": 2, "arm": "B", "run_id": "imgab102114b"},
    {"order": 4, "pair": 2, "arm": "A", "run_id": "imgab102115a"},
]
LEASES = {1: "imgabfac2a", 2: "imgabfac3b", 3: "imgabfac4b", 4: "imgabfac5a"}
ANALYZER = pilot.ANALYZER


def adapters():
    return (load("helper_quota_repack", HERE / "quota_diagnostic.py"),
            load("helper_quota_snapshot", HERE / "snapshot_adapter.py"))


def script_paths():
    return list(dict.fromkeys([Path(__file__), HERE / "quota_readback.py", HERE / "quota_diagnostic.py",
        HERE / "snapshot_adapter.py", HERE / "DESIGN.md", *pilot.script_paths()]))


def checked(item):
    old.require(old.pin(item["path"]) == item, "frozen_input_changed")
    return old.read(item["path"])


def common_inputs(parent, variants, snapshot, controller):
    diagnostic, snapshots = adapters()
    frozen = old.read(PILOT_CAMPAIGN)
    old.require(old.digest(PILOT_CAMPAIGN) == PILOT_SHA and old.digest(HERE / "DESIGN.md") == DESIGN_SHA,
                "prospective_design_or_pilot_changed")
    old.require(old.pin(parent) == frozen["build_receipt"] and old.pin(controller) == frozen["controllers"]["A"],
                "pilot_binary_or_controller_changed")
    source = shared.controller(controller)
    old.require(source["source_commit"] == SOURCE, "controller_source_changed")
    data = diagnostic.validate_variants(variants)
    old.require(data["parent_build_receipt"] == old.pin(parent) and data["native_source"] == SOURCE,
                "variant_parent_changed")
    snap = snapshots.check_snapshot(snapshot)
    old.require(snap["variants"] == old.pin(variants) and snap["parent_build_receipt"] == old.pin(parent)
                and snap["native_source"] == SOURCE and snap["experiment"] == "helper-quota"
                and snap["kit_count"] == 2 and snap["cloud_root"] == str(CLOUD_ROOT), "snapshot_binding")
    for arm in ("A", "B"):
        item = data["arms"][arm]
        old.require(item["source_commit"] == SOURCE and item["artifacts"] == frozen["arms"]["A"]["artifacts"]
                    and item["quota_percent"] == quota.QUOTAS[arm], "native_artifact_or_quota_changed")
    return data, snap, old.pin(snapshots.snapshot_binding_path(snapshot))


def initialize(args):
    old.require(args.output.resolve() == ROOT / "campaign.json", "campaign_namespace")
    data, _, binding = common_inputs(args.parent, args.variants, args.snapshot, args.controller)
    old.require(old.digest(args.spec) == pilot.WORKLOAD, "fixed_workload_changed")
    record = {"schema": SCHEMA, "kind": "paired", "created_at": time.time(), "native_source": SOURCE,
        "allocation": ALLOCATION, "leases": LEASES, "nominal_calls": 1200, "maximum_calls": 1440,
        "cloud_root": str(CLOUD_ROOT), "profiling": pilot.PROFILING, "viewer_port": PORT,
        "spec": old.pin(args.spec), "parent": old.pin(args.parent), "variants": old.pin(args.variants),
        "snapshot": old.pin(args.snapshot), "snapshot_binding": binding,
        "pilot_campaign": old.pin(PILOT_CAMPAIGN), "controllers": {"A": old.pin(args.controller), "B": old.pin(args.controller)},
        "arms": data["arms"], "resolver": {"path": "host"},
        "resolvers": {arm: pilot.resolver_binding("host", data["arms"][arm]) for arm in ("A", "B")},
        "scripts": [old.pin(p) for p in script_paths()], "viewer_files": shared.viewer_files(),
        "retention_files": shared.retention_files(),
        "prediction": {"factory_reduction_each_pair_min": 0.25, "verification_decreases_each_pair": True}}
    old.write(args.output, record)
    return {"campaign": old.pin(args.output), "allocation": ALLOCATION}


def inputs(args):
    old.require(args.campaign.resolve() == ROOT / "campaign.json" and args.root.resolve() == TRIAL_ROOT,
                "comparison_namespace")
    campaign = old.read(args.campaign)
    old.require(campaign["schema"] == SCHEMA and campaign["kind"] == "paired"
                and campaign["allocation"] == ALLOCATION and campaign["leases"] == {str(k): v for k, v in LEASES.items()}
                and type(args.order) is int and 1 <= args.order <= 4
                and campaign["nominal_calls"] == 1200 and campaign["maximum_calls"] == 1440,
                "comparison_allocation_changed")
    old.require(campaign["native_source"] == SOURCE and campaign["cloud_root"] == str(CLOUD_ROOT)
                and campaign["profiling"] == pilot.PROFILING and campaign["viewer_port"] == PORT
                and campaign["resolver"] == {"path": "host"}
                and campaign["prediction"] == {"factory_reduction_each_pair_min": 0.25,
                                               "verification_decreases_each_pair": True}, "comparison_settings_changed")
    old.require(campaign["scripts"] == [old.pin(p) for p in script_paths()]
                and campaign["viewer_files"] == shared.viewer_files()
                and campaign["retention_files"] == shared.retention_files(), "runtime_changed")
    for key in ("parent", "variants", "snapshot", "snapshot_binding", "pilot_campaign", "spec"):
        checked(campaign[key]) if key != "spec" else old.require(old.pin(campaign[key]["path"]) == campaign[key], "spec_changed")
    old.require(campaign["spec"]["sha256"] == pilot.WORKLOAD
                and campaign["controllers"]["A"] == campaign["controllers"]["B"], "common_inputs_changed")
    checked(campaign["controllers"]["A"])
    data, _, binding = common_inputs(campaign["parent"]["path"], campaign["variants"]["path"],
                                    campaign["snapshot"]["path"], campaign["controllers"]["A"]["path"])
    old.require(campaign["arms"] == data["arms"] and campaign["snapshot_binding"] == binding
                and campaign["resolvers"] == {arm: pilot.resolver_binding("host", data["arms"][arm])
                                              for arm in ("A", "B")}, "variants_changed")
    trial = ALLOCATION[args.order - 1]
    return campaign, trial, TRIAL_ROOT / f"trial-{args.order}-{trial['arm']}", TRIAL_ROOT / "host"


def verify_export(run_id, audit):
    """Rehash the accepted export before advancing to the next paid allocation."""
    export = TRIAL_ROOT / "host" / run_id / "export"
    manifest_path = export / "manifest.json"
    old.require(old.digest(manifest_path) == audit["export_pins"]["manifest_sha256"], "prior_manifest_changed")
    manifest = old.read(manifest_path)
    old.require(manifest["run_id"] == run_id
                and manifest["archive_sha256"] == audit["export_pins"]["archive_sha256"]
                and old.digest(export / "evidence.tar.gz") == manifest["archive_sha256"], "prior_archive_changed")
    for name, expected in manifest["files"].items():
        relative = PurePosixPath(name)
        path = export / name
        old.require(not relative.is_absolute() and ".." not in relative.parts
                    and path.is_file() and not path.is_symlink()
                    and path.resolve().is_relative_to(export.resolve()) and old.digest(path) == expected,
                    "prior_export_member_changed")


def prior_gates(args, campaign):
    pins, boots = [], []
    for trial in ALLOCATION[:args.order - 1]:
        target = TRIAL_ROOT / f"trial-{trial['order']}-{trial['arm']}"
        rows = {name: old.read(target / (name + ".json")) for name in
                ("audit", "profile-audit", "factory-audit", "quota-audit")}
        for name, row in rows.items():
            old.require(row["ok"] is True and row["campaign"] == old.pin(args.campaign), "prior_audit_missing")
            pins.append(old.pin(target / (name + ".json")))
        original = old.read(target / "inputs.json")
        old.require(all(original[k] == trial[k] for k in trial) and original["campaign"] == old.pin(args.campaign)
                    and original["arm_pins"] == campaign["arms"][trial["arm"]], "prior_trial_changed")
        for name in ("profile-audit", "factory-audit", "quota-audit"):
            old.require(rows[name]["inputs"] == old.pin(target / "inputs.json"), "prior_input_changed")
        old.require(rows["profile-audit"]["legacy_audit"] == old.pin(target / "audit.json")
                    and rows["factory-audit"]["profile_audit"] == old.pin(target / "profile-audit.json")
                    and rows["quota-audit"]["factory_audit"] == old.pin(target / "factory-audit.json"), "prior_audit_chain")
        for name in rows:
            checked(rows[name]["analysis"])
        verify_export(trial["run_id"], rows["audit"])
        binding_pin = rows["profile-audit"]["prepared_binding"]
        old.require(binding_pin == rows["factory-audit"]["prepared_binding"], "prior_prepared_binding_changed")
        binding = checked(binding_pin)
        old.require(binding["inputs"] == old.pin(target / "inputs.json")
                    and binding["campaign"] == old.pin(args.campaign), "prior_prepared_binding_changed")
        preparation = checked(binding["preparation"])
        old.require(preparation["trial"] == trial and preparation["boot_id"] == original["boot_id"]
                    and preparation["campaign"] == old.pin(args.campaign), "prior_preparation_changed")
        for item in binding["files"]:
            old.require(old.pin(item["path"]) == item, "prior_prepared_file_changed")
        factory = checked(rows["factory-audit"]["analysis"])
        old.require(factory["process"]["boot_id"] == original["boot_id"], "prior_boot_changed")
        boots.append(original["boot_id"])
        lease = LEASES[trial["order"]]
        retained = ROOT / "retention" / target.name
        result, intent, secured, stored = (old.read(retained / (n + ".json")) for n in
                                            ("result", "intent", "secured", "stored-hash"))
        config = old.read(TRIAL_ROOT / "host" / trial["run_id"] / "config.json")
        old.require(result["ok"] is True and result["secured"] is True and result["download_hash_verified"] is True
                    and result["run_id"] == trial["run_id"] and result["lease"] == lease
                    and result["rid"] == config["rid"] == intent["rid"] == secured["rid"]
                    and intent["lease"] == lease and intent["sourceName"] == trial["run_id"]
                    and intent["audit"] == old.pin(target / "audit.json")
                    and intent["export_pins"] == rows["audit"]["export_pins"]
                    and secured["gate"]["ok"] is True and result["rid"] in secured["gate"]["secured"]
                    and stored["digest"] == result["digest"] and stored["bytes"] == result["bytes"],
                    "prior_retention_missing")
        cleanup_path = ROOT / "cleanup" / (lease + ".json")
        down = old.read(cleanup_path)
        old.require(down["run_id"] == lease and down["cleanup"]["run_id"] == lease
                    and down["cleanup"]["verified"] is True and down["ssh_port_absent"] is True
                    and down["cleanup"]["remaining_by_tag_or_name"] == []
                    and down["cleanup"]["local_worker_keys_absent"] is True
                    and len(down["cleanup"]["provider_readbacks"]) >= 1
                    and all(r["http_status"] == 404 for r in down["cleanup"]["provider_readbacks"])
                    and down["archive_gate"]["ok"] is True and down["archive_gate"]["discard_unarchived"] is False
                    and result["rid"] in down["archive_gate"]["secured"], "prior_cleanup_missing")
        pins += [old.pin(retained / (n + ".json")) for n in ("result", "intent", "secured", "stored-hash")]
        pins.append(old.pin(cleanup_path))
    old.require(len(boots) == len(set(boots)), "prior_boot_reused")
    if hasattr(args, "boot_id"):
        old.require(args.boot_id not in boots, "host_boot_reused")
    return pins


CPU_SCRIPT = """import json,platform
from pathlib import Path, PurePosixPath
wanted={'vendor_id','cpu family','model','model name','stepping','microcode','flags'}
cpus=[]
for block in Path('/proc/cpuinfo').read_text().split('\\n\\n'):
 d={k.strip():v.strip() for line in block.splitlines() if ':' in line for k,v in [line.split(':',1)]}
 if d: cpus.append({k:d[k] for k in sorted(wanted) if k in d})
print(json.dumps({'kernel':platform.release(),'logical_cpus':cpus}))
"""


CPU_FIELDS = {"vendor_id", "cpu family", "model", "model name", "stepping", "microcode", "flags"}


def validate_cpu(cpu, kernel, previous=None):
    old.require(cpu["kernel"] == kernel == "6.8.0-142-generic"
                and len(cpu["logical_cpus"]) == 16
                and all(set(row) == CPU_FIELDS and all(isinstance(v, str) and v for v in row.values())
                        for row in cpu["logical_cpus"]), "cpu_probe_mismatch")
    if previous is not None:
        old.require(cpu == previous, "cpu_identity_changed")


def owned(trial, initial=None):
    options = SimpleNamespace(lease=LEASES[trial["order"]], cloud_root=CLOUD_ROOT, devops=ops.DEVOPS)
    run = ops.owned(options)
    _, _, _, lease = ops.modules(options)
    lease.require_live(run, 1800, "helper quota trial")
    if initial is not None:
        old.require("root@" + ops.read(run.root / "resources.json")["ipv4"] == initial["host"]
                    and str(run.keys / "bootstrap_ed25519") == initial["identity_path"], "owned_host_changed")
    return run


def prepare(args):
    campaign, trial, target, host_root = inputs(args)
    old.require(args.port == PORT, "viewer_port_changed")
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", PORT))
    previous = prior_gates(args, campaign)
    run = owned(trial)
    snap = checked(campaign["snapshot"])
    resources = ops.read(run.root / "resources.json")
    old.require(args.host == "root@" + resources["ipv4"]
                and args.identity.resolve() == (run.keys / "bootstrap_ed25519").resolve()
                and args.known_hosts.resolve() == (run.keys / "known_hosts").resolve()
                and str(run.config["image"]) == str(snap["image"]["image"])
                and run.config["size"] == "g-16vcpu-64gb" and run.config["region"] == "sfo2", "fresh_host_binding")
    probe = ops.probe(run)
    pilot.fresh(probe, args.boot_id)
    cpu = json.loads(ops.ssh(run, "python3 -", script=CPU_SCRIPT))
    TRIAL_ROOT.mkdir(parents=True, exist_ok=True)
    cpu_path = TRIAL_ROOT / f"cpu-{args.order}.json"
    old.write(cpu_path, {"trial": trial, "boot_id": args.boot_id, "cpu": cpu, "observed_at": time.time()})
    prior_cpu = old.read(TRIAL_ROOT / "preparation-1.json")["cpu"] if args.order > 1 else None
    validate_cpu(cpu, probe["kernel"], prior_cpu)
    pins = [old.pin(run.root / n) for n in ("config.json", "resources.json", "lease.json", "keys/known_hosts")]
    manifests = {arm: {"path": data["kit_on_host"] + "/kit.json", "sha256": data["kit_digest"]}
                 for arm, data in campaign["arms"].items()}
    read_script = """import hashlib,json,os,stat,sys
v=json.loads(sys.argv[1]);out={}
for arm,p in v.items():
 fd=os.open(p['path'],os.O_RDONLY|os.O_NOFOLLOW)
 with os.fdopen(fd,'rb') as stream:
  assert stat.S_ISREG(os.fstat(stream.fileno()).st_mode)
  raw=stream.read(1048577)
 assert len(raw)<=1048576
 out[arm]=hashlib.sha256(raw).hexdigest()
print(json.dumps(out))
"""
    metadata = json.loads(ops.ssh(run, shlex.join(["python3", "-", json.dumps(manifests)]), script=read_script))
    old.require(metadata == {arm: item["sha256"] for arm, item in manifests.items()}, "snapshot_variant_changed")
    TRIAL_ROOT.mkdir(parents=True, exist_ok=True)
    prep = {"ok": True, "campaign": old.pin(args.campaign), "trial": trial, "host": args.host,
            "boot_id": args.boot_id, "probe": probe, "cpu": cpu, "cpu_readback": old.pin(cpu_path), "ownership": pins,
            "variant_metadata": metadata, "prior_gates": previous, "observed_at": time.time()}
    old.write(TRIAL_ROOT / f"preparation-{args.order}.json", prep)
    # Add the reviewed policy to the existing setup argv without changing the
    # frozen controller. All other setup/viewer behavior stays in its owner.
    original = old.host_command
    def command(root, verb, run_id):
        argv = original(root, verb, run_id)
        return argv + ["--policy", campaign["arms"][trial["arm"]]["policy"]["path"]] if verb == "setup" else argv
    old.host_command = command
    try:
        result = old.cmd_prepare(args)
    finally:
        old.host_command = original
    profile.enable_profiles(args)
    binding = prepared_files(campaign, trial, host_root)
    old.write(target / "prepared-binding.json", {"campaign": old.pin(args.campaign),
        "inputs": old.pin(target / "inputs.json"), "preparation": old.pin(TRIAL_ROOT / f"preparation-{args.order}.json"),
        "files": binding})
    return result


def prepared_files(campaign, trial, host_root):
    directory = host_root / trial["run_id"]
    arm = campaign["arms"][trial["arm"]]
    config = old.read(directory / "config.json")
    old.require(config["simulated"] is False
                and config["kit"] == {"path": arm["kit"], "digest": arm["kit_digest"], "on_host": arm["kit_on_host"]}
                and config["policy"] == arm["policy"] and config["spec"]["sha256"] == campaign["spec"]["sha256"]
                and config["spec"]["resolver"] == {"host": True,
                    "path": campaign["resolvers"][trial["arm"]]["binary_path"],
                    "sha256": arm["artifacts"]["openswarm"]["sha256"]}, "prepared_configuration_changed")
    return [old.pin(directory / name) for name in ("config.json", "admission/policy.json", "admission/plans.json",
        "admission/admission.json", "admission/host-probe.json", "receipts/04-admit.json")]


def validate_prepared(args, campaign, trial, target, host_root):
    initial = old.validate_prepared(args, campaign, trial, target, host_root)
    binding = old.read(target / "prepared-binding.json")
    old.require(binding["campaign"] == old.pin(args.campaign) and binding["inputs"] == old.pin(target / "inputs.json")
                and binding["files"] == prepared_files(campaign, trial, host_root), "prepared_binding_changed")
    preparation = checked(binding["preparation"])
    old.require(preparation["trial"] == trial and preparation["campaign"] == old.pin(args.campaign)
                and preparation["host"] == initial["host"] and preparation["boot_id"] == initial["boot_id"],
                "prepared_host_changed")
    for item in [preparation["cpu_readback"], *preparation["ownership"], *preparation["prior_gates"]]:
        old.require(old.pin(item["path"]) == item, "prepared_source_changed")
    return initial


def live_readback(target, host_root, trial):
    argv = ["ssh", "-F", str(host_root / trial["run_id"] / "ssh_config"), "-o", "BatchMode=yes",
            "osw-" + trial["run_id"], shlex.join(["python3", "-I", "-c", quota.SCRIPT, trial["run_id"]])]
    result = old.phase(target, "quota-readback-command", argv, timeout=60)
    if result["returncode"] == 0:
        with (target / "quota-readback-command.stdout").open("rb") as stream:
            raw = stream.read(64 * 1024 + 1)
        # The phase log retains all bytes, including oversized invalid output.
        # This bounded diagnostic copy has a distinct basename from its receipt.
        with (target / "quota-live.json").open("xb") as stream:
            stream.write(raw)
        try:
            quota.decode(raw)
        except (quota.Refused, ValueError, TypeError):
            failure = {**result, "returncode": 1, "outcome": "diagnostic_invalid"}
            old.write(target / "quota-decode-failure.json", failure)
            return failure
    return result


def execute(args):
    campaign, trial, target, host_root = inputs(args)
    initial = validate_prepared(args, campaign, trial, target, host_root)
    owned(trial, initial)
    profile.validate_activation(target, trial)
    old.require(args.view_confirmed, "open_viewer_before_execute")
    view = old.read(target / "viewer-ready.json")
    where = old.viewer_where(view["port"])
    old.require(where.get("kind") == "ssh" and where.get("name") == trial["run_id"]
                and where.get("ip") == initial["host"].removeprefix("root@"), "viewer_wrong_host")
    old.write(target / "execution.intent.json", {"started_at": time.time(), "viewer_confirmed": True,
                                                "viewer_where": where, "campaign": old.pin(args.campaign)})
    results, diagnostic = [], None
    for verb in ("run", "export", "close"):
        result = old.phase(target, verb, old.host_command(host_root, verb, trial["run_id"]))
        results.append(result)
        if result["outcome"] == "unknown_after_local_timeout":
            break
        if verb == "run" and result["returncode"] == 0:
            diagnostic = live_readback(target, host_root, trial)
    first = next((r for r in results if r["returncode"] != 0), None)
    if first is None and (diagnostic is None or diagnostic["returncode"] != 0):
        first = diagnostic or {"reason": "quota_readback_missing"}
    timing = {"schema": "openswarm.image-verification-ab.direct-workflow.v1", "run_id": trial["run_id"],
        "ok": first is None and len(results) == 3, "first_failure": first, "phases": results,
        "quota_readback": diagnostic, "setup": old.read(target / "setup.json"),
        "meaning": "Setup/run/export/close command spans; excludes viewer pause, quota readback, audits and cloud operations"}
    timing["sum_command_monotonic_ms"] = timing["setup"]["elapsed_monotonic_ms"] + sum(r["elapsed_monotonic_ms"] for r in results)
    old.write(target / "direct-workflow.json", timing)
    old.require(timing["ok"], "workflow_failed_first_failure_retained")
    return audit(args)


def audit(args):
    campaign, trial, target, host_root = inputs(args)
    initial = validate_prepared(args, campaign, trial, target, host_root)
    old.require(old.read(target / "direct-workflow.json")["ok"] is True, "workflow_incomplete")
    result = old.audit(args, campaign, trial, target, host_root)
    native = old.read(target / "audit.json")
    common = ["--export", str(host_root / trial["run_id"] / "export"), "--analysis", str(target / "analysis.json"),
        "--host-receipts", str(host_root / trial["run_id"] / "receipts"), "--manifest-sha256", native["export_pins"]["manifest_sha256"],
        "--run-id", trial["run_id"], "--boot-id", initial["boot_id"], "--controller", campaign["controllers"]["A"]["path"]]
    for mode, label, output in (("startup", "profile-analysis-command", "startup-analysis.json"),
                                ("factory", "factory-analysis-command", "factory-analysis.json")):
        argv = [sys.executable, "-I", "-B", str(ANALYZER), mode, *common, "--output", str(target / output)]
        if mode == "factory":
            argv += ["--startup-analysis", str(target / "startup-analysis.json"),
                     "--startup-sha256", old.digest(target / "startup-analysis.json")]
        phase = old.phase(target, label, argv)
        old.require(phase["returncode"] == 0, mode + "_profile_analysis_failed")
        name = "profile-audit" if mode == "startup" else "factory-audit"
        row = {"ok": True, "run_id": trial["run_id"], "campaign": old.pin(args.campaign),
               "inputs": old.pin(target / "inputs.json"), "analysis": old.pin(target / output),
               "prepared_binding": old.pin(target / "prepared-binding.json")}
        if mode == "startup":
            row.update(legacy_audit=old.pin(target / "audit.json"), activation=old.pin(target / "enable-profiles.json"),
                sum_command_monotonic_ms=old.read(target / "direct-workflow.json")["sum_command_monotonic_ms"]
                    + old.read(target / "enable-profiles.json")["elapsed_monotonic_ms"])
        else:
            row.update(native_audit=old.pin(target / "audit.json"), profile_audit=old.pin(target / "profile-audit.json"))
        old.write(target / (name + ".json"), row)
    result["quota"] = quota_audit(args, campaign, trial, target, host_root)
    return result


def quota_audit(args, campaign, trial, target, host_root):
    native = old.read(target / "audit.json")
    analyzer = load("helper_quota_export_reader", old.ANALYZER)
    directory = host_root / trial["run_id"]
    reader = analyzer.Reader(directory / "export", native["export_pins"]["manifest_sha256"])
    prefix = f"tree/etc/openswarm/deployments/{trial['run_id']}/"
    deployment, helper = reader.read(prefix + "deployment.json"), reader.read(prefix + "helper.json")
    expected = {name: old.digest(directory / "export" / (prefix + name + ".json")) for name in ("deployment", "helper")}
    arm = campaign["arms"][trial["arm"]]
    manifest = old.read(Path(arm["kit"]) / "kit.json")
    old.require(deployment["caps"] == manifest["registration_template"]["caps"], "registered_caps_changed")
    plans, admission, policy = (old.read(directory / "admission" / name) for name in
                                ("plans.json", "admission.json", "policy.json"))
    source_policy = checked(arm["policy"])
    rendered = json.loads(json.dumps(source_policy).replace("native3", trial["run_id"]))
    old.require(policy["services"] == rendered["services"], "admission_service_policy_changed")
    admit = old.read(directory / "receipts/04-admit.json")
    old.require(admit["ok"] is True and admit["run_id"] == trial["run_id"]
                and admit["data"]["admission_sha256"] == old.digest(directory / "admission/admission.json")
                and plans["observed_utc"] == admit["data"]["bound_to_probe"], "admission_receipt_changed")
    value = quota.validate(quota.decode((target / "quota-live.json").read_bytes()), old.read(target / "factory-analysis.json"),
        deployment, helper, plans, admission, policy, trial["run_id"], trial["arm"], expected)
    reader.finish()
    value.update(sources=reader.sources, live=old.pin(target / "quota-live.json"), policy=arm["policy"],
                 prepared_binding=old.pin(target / "prepared-binding.json"))
    old.write(target / "quota-analysis.json", value)
    final = {"ok": True, "run_id": trial["run_id"], "campaign": old.pin(args.campaign),
        "inputs": old.pin(target / "inputs.json"), "analysis": old.pin(target / "quota-analysis.json"),
        "factory_audit": old.pin(target / "factory-audit.json"), "live": old.pin(target / "quota-live.json")}
    old.write(target / "quota-audit.json", final)
    return final


def dispatch(args):
    if args.command == "init":
        return initialize(args)
    campaign, trial, target, _ = inputs(args)
    if args.command == "preflight":
        return {"campaign": old.pin(args.campaign), "trial": trial, "target": str(target), "workload_started": False}
    source = shared.controller(campaign["controllers"]["A"]["path"])
    old.HOST = Path(source["root"]) / source["entry"]
    old.inputs, profile.inputs = inputs, inputs
    os.environ["OPENSWARM_SETUP_PROFILE"] = "1"
    return {"prepare": prepare, "execute": execute, "analyze": audit, "stop-view": old.cmd_stop_view}[args.command](args)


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
        command.add_argument("--order", type=int, choices=(1, 2, 3, 4), required=True)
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
