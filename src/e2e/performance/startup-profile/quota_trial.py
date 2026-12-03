#!/usr/bin/env python3
"""Two-run quota diagnostic using unchanged native workload/profile helpers.

No provision, snapshot or delete command exists here. `collect` reads prepacked A/B evidence from an owned builder; `prepare`
reads back both preloaded variant metadata sets before measured setup. Inputs and failures remain
exclusive. This draft requires the common admission patch before campaign init.
"""
from __future__ import annotations

import argparse
import base64
import importlib.util
import json
import os
from pathlib import Path
import shlex
import sys
import time
import tempfile

HERE = Path(__file__).resolve().parent
REPO = next(p for p in HERE.parents if (p / "src/e2e/performance/startup-profile/run_trial.py").is_file())


def module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    value = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(value)
    return value


profile = module("quota_startup_driver", REPO / "src/e2e/performance/startup-profile/run_trial.py")
old = profile.old
ops = module("quota_owned_ops", profile.LEGACY / "ops.py")
quota = module("quota_diagnostic", HERE / "quota_diagnostic.py")
SCHEMA = "openswarm.world-quota.campaign.v1"
BASE_INPUTS = profile.inputs
REPACK_SCHEMA = "openswarm.world-quota.host-preparation.v1"
STEPS = ("parent-verify", "pack", "output-verify")
DOWNLOADS = ("registration.toml", "intent.json", "receipt.json") + tuple(
    f"{step}.{suffix}" for step in STEPS for suffix in ("intent.json", "json", "stdout", "stderr"))


def checked(pin):
    old.require(old.digest(pin["path"]) == pin["sha256"], "frozen_input_changed")


def parent_inputs(path):
    parent = profile.kit(path)
    manifest_pin = old.pin(Path(parent["kit"]) / "kit.json")
    value = quota.manifest(manifest_pin["path"], manifest_pin["sha256"])
    old.require(value["registration_template"]["world_limits"]["cpu_quota"] == quota.QUOTAS["A"],
                "parent_quota_not_baseline")
    return {"parent": parent, "parent_receipt": old.pin(path), "parent_manifest": manifest_pin}


def paths(campaign):
    return f"/opt/openswarm-build/{campaign['parent']['source_commit']}/quota-followup"


def evidence_names():
    return {f"{arm}/records/{name}" for arm in ("A", "B") for name in DOWNLOADS} | {
        "A/kit/kit.json", "B/kit/kit.json"}


def validated_variants(campaign, directory):
    arms = {arm: validate_variant(campaign, directory, arm) for arm in ("A", "B")}
    quota.pair(quota.read(directory / "A/kit/kit.json"), quota.read(directory / "B/kit/kit.json"))
    return arms


def initialize(args):
    common = parent_inputs(args.parent)
    directory = args.variants.resolve()
    collected = quota.read(directory / "collected.json")
    old.require(collected["schema"] == "openswarm.world-quota.collection.v1"
                and collected["ok"] is True and collected["parent"] == common["parent"], "collection_mismatch")
    for name in ("intent", "download"):
        old.require(collected[name] == old.pin(directory / (name + ".json")), "collection_provenance_changed")
    pins = [old.pin(directory / name) for name in sorted(evidence_names())]
    old.require(collected["downloads"] == pins, "collection_changed")
    arms = validated_variants(common, directory)
    # Refuse freezing against the old controller. The behavioral admission tests
    # additionally prove the verified manifest is the profile source.
    sys.path.insert(0, str(REPO / "src/host"))
    from oswhost import workflow
    for arm, expected in (("A", 50000), ("B", 100000)):
        template = quota.read(directory / arm / "kit/kit.json")["registration_template"]
        recipes = workflow.guest_recipes({"memory_mib": 576}, template)
        old.require(recipes["world"]["cpu_quota_us"] == expected, "common_admission_patch_missing")
    snapshot = quota.read(args.snapshot)
    old.require(snapshot["schema"] == "openswarm.image-ab.snapshot/1", "snapshot_schema")
    # Reuse the ordinary initializer's complete script list and all common checks.
    # Its temporary campaign is never used to launch a run.
    with tempfile.TemporaryDirectory(prefix="quota-freeze-") as temp:
        normal = argparse.Namespace(kind="followup", arm_a="A", arm_b="B", spec=args.spec,
            resolver=args.resolver, output=Path(temp) / "common.json", hypothesis=args.hypothesis,
            number_prefix=args.number_prefix)
        ordinary_kit = profile.kit
        try:
            profile.kit = lambda arm: arms[arm]
            profile.initialize(normal)
        finally:
            profile.kit = ordinary_kit
        data = quota.read(normal.output)
    data.update(common)
    data.update(schema=SCHEMA, variants=str(directory), snapshot=old.pin(args.snapshot),
                preparation_order=["A", "B"], quota=quota.QUOTAS,
                repack_evidence=[old.pin(directory / "collected.json"), collected["intent"], collected["download"], *pins],
                meaning="Same binary source and artifacts; only world CPU quota differs")
    data["scripts"].extend(old.pin(path) for path in (Path(__file__), Path(quota.__file__), Path(ops.__file__)))
    old.write(args.output, data)
    return {"campaign": old.pin(args.output), "allocation": data["allocation"]}


def inputs(args):
    # Preserve ordinary allocation, script/spec/resolver and kit-manifest checks.
    ordinary_schema = profile.SCHEMA
    try:
        profile.SCHEMA = SCHEMA
        value, trial, target, host_root = BASE_INPUTS(args)
    finally:
        profile.SCHEMA = ordinary_schema
    old.require(value["kind"] == "followup" and type(args.order) is int, "quota_campaign_schema")
    old.require(value["preparation_order"] == ["A", "B"] and value["quota"] == quota.QUOTAS, "quota_changed")
    for pin in [value["parent_receipt"], value["parent_manifest"], value["snapshot"], *value["repack_evidence"]]:
        checked(pin)
    old.require(parent_inputs(value["parent_receipt"]["path"])["parent"] == value["parent"], "parent_changed")
    old.require(validated_variants(value, Path(value["variants"])) == value["arms"], "variant_changed")
    return value, trial, target, host_root


def preparation_root(args):
    return args.root.resolve() / f"quota-prepare-{args.order}"


def validate_variant(campaign, directory, arm):
    parent = quota.manifest(campaign["parent_manifest"]["path"], campaign["parent_manifest"]["sha256"])
    records = outputs = paths(campaign)
    remote_records, remote_kit = f"{records}/{arm}/records", f"{outputs}/{arm}/kit"
    local = directory / arm / "records"
    receipt = quota.read(local / "receipt.json")
    manifest_path = directory / arm / "kit/kit.json"
    digest = quota.sha(manifest_path)
    result = quota.manifest(manifest_path, digest)
    expected_pair = ({"allowed_difference": None, "all_artifacts_identical": True} if arm == "A"
                     else quota.pair(parent, result))
    if arm == "A":
        old.require(result == parent, "baseline_repack_changed")
    expected = {"schema": quota.SCHEMA, "status": "verified", "arm": arm,
                "binary_source_revision": campaign["parent"]["source_commit"], "output": remote_kit,
                "parent_manifest": {"path": campaign["parent"]["kit_on_host"] + "/kit.json",
                                    "sha256": campaign["parent"]["kit_digest"]},
                "output_manifest": {"path": remote_kit + "/kit.json", "sha256": digest},
                "template": {"path": remote_records + "/registration.toml",
                             "sha256": quota.sha(local / "registration.toml")},
                "tool": {"path": campaign["parent"]["kit_on_host"] + "/artifacts/openswarm",
                         "sha256": parent["artifacts"]["openswarm"]["sha256"]},
                "script": {"path": records + "/quota_diagnostic.py", "sha256": quota.sha(quota.__file__)},
                "native_verification": ["parent-verify", "output-verify"], "pair": expected_pair}
    old.require(all(receipt.get(k) == v for k, v in expected.items()), "repack_receipt_mismatch")
    started = quota.read(local / "intent.json")
    provenance = {k: v for k, v in receipt.items() if k not in ("output_manifest", "pair", "native_verification")}
    provenance["status"] = "started"
    old.require(started == provenance, "repack_intent_mismatch")
    commands = [
        [expected["tool"]["path"], "native", "kit", "verify", campaign["parent"]["kit_on_host"],
         "--digest", campaign["parent"]["kit_digest"]],
        [expected["tool"]["path"], "native", "kit", "pack", "--input", expected["template"]["path"],
         "--source-revision", expected["binary_source_revision"], "--out", remote_kit],
        [expected["tool"]["path"], "native", "kit", "verify", remote_kit, "--digest", digest],
    ]
    for name, command in zip(STEPS, commands):
        outcome = quota.read(local / f"{name}.json")
        old.require(type(outcome["exit"]) is int and outcome["exit"] == 0
                    and type(outcome["elapsed_ns"]) is int and outcome["elapsed_ns"] >= 0, "native_repack_failed")
        old.require(quota.read(local / f"{name}.intent.json")["argv"] == command, "native_command_changed")
    expected_input = quota.input_bytes(parent, Path(campaign["parent"]["kit_on_host"]), arm)
    old.require((local / "registration.toml").read_bytes() == expected_input, "template_changed")
    return {"source_commit": expected["binary_source_revision"], "kit_digest": digest,
            "kit": str(directory / arm / "kit"), "kit_on_host": remote_kit, "artifacts": result["artifacts"],
            "quota": quota.QUOTAS[arm], "repack_receipt": old.pin(local / "receipt.json")}



DOWNLOAD = '''import base64, json, os, pathlib, stat, sys
base, outputs, names = sys.argv[1:]
files = {}
for arm in ("A", "B"):
    paths = [(arm + "/records/" + n, pathlib.Path(base, arm, "records", n)) for n in json.loads(names)]
    paths.append((arm + "/kit/kit.json", pathlib.Path(outputs, arm, "kit/kit.json")))
    for name, path in paths:
        try: fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
        except FileNotFoundError: continue
        with os.fdopen(fd, "rb") as stream:
            assert stat.S_ISREG(os.fstat(stream.fileno()).st_mode)
            data = stream.read(1048577)
        assert len(data) <= 1048576
        files[name] = base64.b64encode(data).decode("ascii")
encoded = json.dumps(files)
assert len(encoded) <= 4000000
print(encoded)
'''


def prior_gates(args, campaign):
    for prior in campaign["allocation"][:args.order - 1]:
        earlier = args.root.resolve() / f"trial-{prior['order']}-{prior['arm']}"
        audits = {name: quota.read(earlier / (name + ".json"))
                  for name in ("audit", "profile-audit", "quota-audit")}
        for result in audits.values():
            old.require(result["ok"] is True and result["campaign"] == old.pin(args.campaign), "prior_audit_missing")
        native, profile_audit, quota_audit = (audits[n] for n in ("audit", "profile-audit", "quota-audit"))
        old.require(quota_audit["run_id"] == profile_audit["run_id"] == prior["run_id"]
                    and quota_audit["quota"] == quota.QUOTAS[prior["arm"]]
                    and quota_audit["profile_audit"] == old.pin(earlier / "profile-audit.json")
                    and profile_audit["legacy_audit"] == old.pin(earlier / "audit.json"), "prior_quota_binding")
        for row, key, name in ((native, "analysis", "analysis.json"),
                               (profile_audit, "analysis", "startup-analysis.json"),
                               (profile_audit, "activation", "enable-profiles.json"),
                               (quota_audit, "readback", "quota-readback.json")):
            old.require(row[key] == old.pin(earlier / name), "prior_evidence_changed")
        expected_preparation = args.root.resolve() / f"quota-prepare-{prior['order']}" / "prepared.json"
        old.require(quota_audit["repack"] == old.pin(expected_preparation), "prior_preparation_changed")
        prepared = quota.read(expected_preparation, quota_audit["repack"]["sha256"])
        old.require(prepared["schema"] == REPACK_SCHEMA and prepared["ok"] is True
                    and prepared["campaign"] == old.pin(args.campaign) and prepared["trial"] == prior,
                    "prior_preparation_changed")
        checked(prepared["verification"])
        initial = quota.read(earlier / "inputs.json")
        old.require(all(initial[key] == prior[key] for key in ("run_id", "arm", "pair", "order"))
                    and initial["campaign"] == prepared["campaign"]
                    and initial["arm_pins"] == campaign["arms"][prior["arm"]]
                    and all(initial[key] == prepared[key] for key in ("host", "boot_id", "identity_path", "known_hosts")),
                    "prior_input_binding")
        old.require(prepared["boot_id"] != args.boot_id, "host_boot_reused")


def collect(args):
    campaign = parent_inputs(args.parent)
    run = ops.owned(args)
    _, _, _, lease = ops.modules(args)
    lease.require_live(run, 120, "quota evidence collection")
    directory = args.output.resolve()
    directory.mkdir(parents=True, mode=0o700, exist_ok=False)
    old.write(directory / "intent.json", {**campaign, "lease": args.lease,
        "resources": old.pin(run.root / "resources.json"), "known_hosts": old.pin(run.keys / "known_hosts")})
    base = paths(campaign)
    raw = ops.ssh(run, shlex.join(["python3", "-I", "-c", DOWNLOAD, base, base, json.dumps(DOWNLOADS)]), timeout=120)
    quota.write_new(directory / "download.json", raw.encode())
    downloaded = quota.read(directory / "download.json")
    old.require(set(downloaded) == evidence_names(), "repack_evidence_missing_or_unexpected")
    for name, encoded in downloaded.items():
        data = base64.b64decode(encoded, validate=True)
        old.require(len(data) <= 1 << 20, "download_bound")
        path = directory / name
        path.parent.mkdir(parents=True, mode=0o700, exist_ok=True)
        quota.write_new(path, data)
    validated_variants(campaign, directory)
    result = {"schema": "openswarm.world-quota.collection.v1", "ok": True,
        "parent": campaign["parent"], "lease": args.lease,
        "intent": old.pin(directory / "intent.json"), "download": old.pin(directory / "download.json"),
        "downloads": [old.pin(directory / n) for n in sorted(downloaded)]}
    old.write(directory / "collected.json", result)
    return result


def prepare_variants(args):
    campaign, trial, _, _ = inputs(args)
    prior_gates(args, campaign)
    old.require(not preparation_root(args).exists(), "preparation_already_attempted")
    run = ops.owned(args)
    _, _, _, lease = ops.modules(args)
    lease.require_live(run, 1800, "quota diagnostic preparation")
    snapshot = quota.read(campaign["snapshot"]["path"])
    old.require(snapshot["cloud_root"] == str(args.cloud_root.resolve())
                and str(run.config["image"]) == str(snapshot["image"]["image"])
                and run.config["size"] == "g-16vcpu-64gb" and run.config["region"] == "sfo2", "wrong_host_profile")
    resources = ops.read(run.root / "resources.json")
    old.require(args.host == "root@" + resources["ipv4"]
                and args.identity.resolve() == (run.keys / "bootstrap_ed25519").resolve()
                and args.known_hosts.resolve() == (run.keys / "known_hosts").resolve(), "owned_ssh_binding")
    before = ops.probe(run)
    fresh(before, args.boot_id)
    directory = preparation_root(args)
    directory.mkdir(parents=True, mode=0o700)
    intent = {"campaign": old.pin(args.campaign), "trial": trial, "host": args.host,
        "boot_id": args.boot_id, "lease": args.lease, "known_hosts": old.pin(args.known_hosts),
        "identity_path": str(args.identity.resolve()), "resources": old.pin(run.root / "resources.json"), "probe": before}
    old.write(directory / "intent.json", intent)
    base = paths(campaign)
    raw = ops.ssh(run, shlex.join(["python3", "-I", "-c", DOWNLOAD, base, base, json.dumps(DOWNLOADS)]), timeout=120)
    quota.write_new(directory / "metadata-readback.json", raw.encode())
    result = quota.read(directory / "metadata-readback.json")
    old.require(set(result) == evidence_names(), "preloaded_metadata_missing_or_unexpected")
    for name, encoded in result.items():
        data = base64.b64decode(encoded, validate=True)
        expected = Path(campaign["variants"]) / name
        old.require(len(data) <= 1 << 20 and data == expected.read_bytes(), "preloaded_metadata_changed")
    after = ops.probe(run)
    fresh(after, args.boot_id)
    prepared = {**intent, "schema": REPACK_SCHEMA, "ok": True, "after": after, "finished_at": time.time(),
        "verification": old.pin(directory / "metadata-readback.json"),
        "measurement": "Both variant metadata sets read back before setup; normal controller verifies selected artifact bytes"}
    old.write(directory / "prepared.json", prepared)
    return prepared


def fresh(probe, boot_id):
    old.require(probe["boot_id"] == boot_id and not probe["deployments"] and not probe["processes"]
                and probe["kernel"] == "6.8.0-142-generic" and probe["machine"] == "x86_64"
                and probe["cpus"] == 16 and probe["kvm"] is True, "host_not_fresh")


def bind_prepared(args):
    _, trial, target, _ = inputs(args)
    initial = old.read(target / "inputs.json")
    prepared = old.read(preparation_root(args) / "prepared.json")
    old.require(prepared["schema"] == REPACK_SCHEMA and prepared["ok"] is True
                and prepared["campaign"] == old.pin(args.campaign) and prepared["trial"] == trial, "preparation_changed")
    checked(prepared["verification"])
    for key in ("host", "boot_id", "identity_path", "known_hosts"):
        old.require(initial[key] == prepared[key], "repack_host_binding_changed")


def quota_audit(args):
    campaign, trial, target, host_root = inputs(args)
    bind_prepared(args)
    previous = old.read(target / "profile-audit.json")
    old.require(previous["ok"] is True and previous["campaign"] == old.pin(args.campaign), "profile_audit_missing")
    native = old.read(target / "audit.json")
    old.require(native["ok"] is True and native["campaign"] == old.pin(args.campaign)
                and previous["legacy_audit"] == old.pin(target / "audit.json"), "native_audit_changed")
    checked(previous["analysis"])
    output = target / "quota-readback.json"
    result = quota.audit_export(argparse.Namespace(repo=REPO, export=host_root / trial["run_id"] / "export",
                                manifest_sha256=native["export_pins"]["manifest_sha256"],
                                run_id=trial["run_id"], arm=trial["arm"], out=output))
    old.write(target / "quota-audit.json", {"ok": True, "campaign": old.pin(args.campaign),
              "run_id": trial["run_id"], "quota": result["quota"], "readback": old.pin(output),
              "profile_audit": old.pin(target / "profile-audit.json"),
              "repack": old.pin(preparation_root(args) / "prepared.json")})
    return {"quota_audited": True, "readback": str(output)}


def dispatch(args):
    if args.command == "init":
        return initialize(args)
    if args.command == "collect":
        return collect(args)
    profile.inputs = inputs
    old.inputs = inputs
    os.environ["OPENSWARM_SETUP_PROFILE"] = "1"
    if args.command == "prepare":
        prepare_variants(args)
        result = old.cmd_prepare(args)
        bind_prepared(args)
        profile.enable_profiles(args)
        return result
    inputs(args)
    bind_prepared(args)
    if args.command == "execute":
        profile.validate_activation(inputs(args)[2], inputs(args)[1])
    result = {"execute": old.cmd_execute, "analyze": old.cmd_analyze, "stop-view": old.cmd_stop_view}[args.command](args)
    if args.command in ("execute", "analyze"):
        result["profiling"] = profile.profile_audit(args)
        result["quota"] = quota_audit(args)
    return result


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    init = sub.add_parser("init")
    collect_parser = sub.add_parser("collect")
    for name in ("parent", "cloud-root", "output"):
        collect_parser.add_argument("--" + name, type=Path, required=True)
    collect_parser.add_argument("--lease", required=True)
    collect_parser.add_argument("--devops", type=Path, default=ops.DEVOPS)
    for name in ("parent", "variants", "resolver", "snapshot", "output"):
        init.add_argument("--" + name, type=Path, required=True)
    init.add_argument("--hypothesis", required=True)
    init.add_argument("--number-prefix", required=True)
    init.add_argument("--spec", type=Path, default=profile.LEGACY / "openswarm.toml")
    for name in ("prepare", "execute", "analyze", "stop-view"):
        command = sub.add_parser(name)
        for field in ("campaign", "root"):
            command.add_argument("--" + field, type=Path, required=True)
        command.add_argument("--order", type=int, required=True)
        if name == "prepare":
            for field in ("cloud-root", "identity", "known-hosts", "provider-key-file"):
                command.add_argument("--" + field, type=Path, required=True)
            for field in ("lease", "host", "boot-id"):
                command.add_argument("--" + field, required=True)
            command.add_argument("--devops", type=Path, default=ops.DEVOPS)
            command.add_argument("--port", type=int, default=8819)
        if name == "execute":
            command.add_argument("--view-confirmed", action="store_true")
    args = parser.parse_args()
    try:
        print(json.dumps(dispatch(args), indent=2))
    except (old.Refused, quota.Refused, ops.Refused, OSError, ValueError, KeyError, TypeError) as error:
        print(json.dumps({"ok": False, "error": str(error) if isinstance(error, (old.Refused, quota.Refused, ops.Refused))
                          else type(error).__name__}))
        raise SystemExit(1) from None


if __name__ == "__main__":
    main()
