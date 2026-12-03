#!/usr/bin/env python3
"""Same-source helper quota snapshot adapter over the existing owned operations.

The original snapshot is retained unchanged. An exclusive sidecar binds both
metadata variants, the verified parent-kit copy and pre-snapshot unused-host
checks. No command handles model keys or starts a workload.
"""
from __future__ import annotations

import argparse
import importlib.util
import json
import os
from pathlib import Path
import types

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[3]


def module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    value = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(value)
    return value


quota = module("helper_quota_snapshot_metadata", HERE / "quota_diagnostic.py")
legacy = module("helper_quota_snapshot_legacy", HERE.parent / "image-verification-ab/ops.py")
BUILD_STATE = r'''import json
from pathlib import Path
active = []
for p in Path('/proc').iterdir():
    if not p.name.isdecimal():
        continue
    try:
        name = (p / 'comm').read_text().strip()
        if name in {'cargo', 'rustc', 'nix', 'nix-daemon', 'gcc', 'cc1', 'cc1plus', 'ld', 'ld.lld', 'make', 'cmake', 'pytest', 'cargo-nextest'}:
            active.append({'pid': int(p.name), 'name': name})
    except (FileNotFoundError, ProcessLookupError):
        pass
paths = ['/root/.config/openswarm/keys', '/etc/openswarm/secrets', '/var/lib/openswarm']
print(json.dumps({'build_processes': active, 'empty': all(not p.exists() or
    (p.is_dir() and not any(p.iterdir())) for p in map(Path, paths))}))
'''
BUILDER = "imgabfacbuild2"
CLOUD_ROOT = REPO / ".runs/helper-factory-cloud"
BINDING_SCHEMA = "openswarm.helper-quota.snapshot-binding.v1"


def snapshot_binding_path(path):
    return Path(path).with_suffix(".binding.json")


def kits(variants):
    return [{"commit": quota.SOURCE, "digest": variants["arms"][arm]["kit_digest"],
             "path": variants["arms"][arm]["kit_on_host"],
             "manifest": str(Path(variants["arms"][arm]["kit"]) / "kit.json"),
             "artifacts": variants["arms"][arm]["artifacts"]} for arm in ("A", "B")]


def fresh(host, boot):
    quota.require(host["kernel"] == "6.8.0-142-generic" and host["boot_id"] == boot
                  and host["machine"] == "x86_64" and type(host["cpus"]) is int and host["cpus"] == 16
                  and host["kvm"] is True and host["deployments"] == [] and host["processes"] == [],
                  "snapshot_host_not_pinned_and_unused")


def copy_receipt(path, variants):
    """Validate retained copy evidence; live ownership is checked only before bake."""
    value = quota.read(path)
    quota.require(value["ok"] is True and value["source_lease"] == "imgabfacbuild1"
                  and value["destination_lease"] == BUILDER and value["source_boot"] != value["destination_boot"]
                  and value["original_build"] == variants["parent_build_receipt"]
                  and value["kit_on_host"] == quota.PARENT_REMOTE and value["kit_digest"] == quota.PARENT_DIGEST
                  and value["source_commit"] == quota.SOURCE, "copy_identity")
    verified = {"verified": True, "kit_digest": quota.PARENT_DIGEST, "artifacts": 10}
    quota.require(value["native_verify"] == verified, "copy_native_verification")
    intent_path = quota.checked_pin(value["intent"])
    transport_path = quota.checked_pin(value["transport"])
    post_path = quota.checked_pin(value["post_copy_probes"])
    quota.require(intent_path == Path(path).absolute().parent / "intent.json"
                  and transport_path == intent_path.parent / "transport.json"
                  and post_path == intent_path.parent / "post-copy-probes.json", "copy_evidence_path")
    intent, transport, post = quota.read(intent_path), quota.read(transport_path), quota.read(post_path)
    quota.checked_pin(intent["operator"])
    quota.require(intent["ops"] == quota.pin(legacy.__file__), "copy_ops_changed")
    quota.checked_pin(intent["fresh_probe"])
    fresh_probe = quota.read(intent["fresh_probe"]["path"])
    quota.require(fresh_probe["lease"] == BUILDER, "copy_fresh_probe_lease")
    fresh(fresh_probe, value["destination_boot"])
    quota.require(transport["source_exit"] == transport["destination_exit"] == 0
                  and type(transport["source_exit"]) is int and type(transport["destination_exit"]) is int,
                  "copy_transport_failed")
    manifest_path = quota.checked_pin(variants["parent_manifest"])
    expected_files = [{"name": "kit.json", "bytes": manifest_path.stat().st_size,
                       "sha256": quota.PARENT_DIGEST, "mode": 0o444}]
    for name, item in sorted(variants["arms"]["A"]["artifacts"].items()):
        expected_files.append({"name": "artifacts/" + name, "bytes": item["bytes"], "sha256": item["sha256"],
                               "mode": 0o555 if item["executable"] else 0o444})
    quota.require(value["files"] == intent["files"] == expected_files
                  and intent["build"] == variants["parent_build_receipt"]
                  and intent["manifest"] == variants["parent_manifest"]
                  and intent["source_native_verify"] == verified
                  and intent["owned_inputs"] == value["owned_inputs"], "copy_artifact_or_intent_binding")
    for lease, boot in (("imgabfacbuild1", value["source_boot"]), (BUILDER, value["destination_boot"])):
        quota.require(intent["probes"][lease]["boot_id"] == post[lease]["boot_id"] == boot, "copy_boot_binding")
    fresh(intent["probes"][BUILDER], value["destination_boot"])
    fresh(post[BUILDER], value["destination_boot"])
    return value


def current_owned(run):
    return {"config": quota.pin(run.root / "config.json"), "resources": quota.pin(run.root / "resources.json"),
            "lease": quota.pin(run.root / "lease.json"), "known_hosts": quota.pin(run.keys / "known_hosts"),
            "identity_path": str(run.keys / "bootstrap_ed25519")}


def cmd_snapshot(args):
    quota.require(args.lease == BUILDER and args.cloud_root.absolute() == CLOUD_ROOT,
                  "snapshot_builder_namespace")
    paths = [args.output, snapshot_binding_path(args.output), args.output.with_suffix(".preflight.json"),
             args.output.with_suffix(".intent.json"), args.output.with_suffix(".sealed.json")]
    quota.require(not any(path.exists() or path.is_symlink() for path in paths), "snapshot_output_exists")
    variants = quota.validate_variants(args.variants)
    copied = copy_receipt(args.copy_receipt, variants)
    quota.require(args.boot_id == copied["destination_boot"], "snapshot_copy_boot")
    run = legacy.owned(args)
    _, _, _, lease = legacy.modules(args)
    lease.require_live(run, 3600, "helper quota shared snapshot")
    quota.require(run.id == BUILDER and current_owned(run) == copied["owned_inputs"][BUILDER],
                  "snapshot_copy_ownership_changed")
    host = legacy.probe(run)
    fresh(host, args.boot_id)
    state = json.loads(legacy.ssh(run, "python3 -", script=BUILD_STATE))
    quota.require(state == {"build_processes": [], "empty": True}, "snapshot_build_or_runtime_active")
    preflight = {"variants": quota.pin(args.variants), "copy_receipt": quota.pin(args.copy_receipt),
                 "host": host, "build_state": state, "owned_inputs": current_owned(run),
                 "adapter": quota.pin(__file__), "legacy_ops": quota.pin(legacy.__file__)}
    quota.write_new(args.output.with_suffix(".preflight.json"), preflight)
    frozen_kits = kits(variants)

    def same_source_kits(paths):
        # This is the only substituted legacy operation. Every original cloud,
        # SSH, lease, native verify, secret-state, seal and snapshot gate remains.
        quota.require(paths == [args.variants, args.variants], "snapshot_variant_dispatch")
        quota.require(quota.pin(args.variants) == preflight["variants"], "snapshot_variants_changed")
        quota.require(kits(quota.validate_variants(args.variants)) == frozen_kits, "snapshot_kits_changed")
        return frozen_kits

    scoped = types.FunctionType(legacy.cmd_snapshot.__code__,
                                {**legacy.cmd_snapshot.__globals__, "load_kits": same_source_kits},
                                legacy.cmd_snapshot.__name__)
    call_args = argparse.Namespace(**vars(args), arm_a=args.variants, arm_b=args.variants)
    record = scoped(call_args)
    quota.require(record["kits"] == frozen_kits and record["host"] == host, "snapshot_readback_changed")
    binding = {"schema": BINDING_SCHEMA, "experiment": "helper-quota", "kit_count": 2,
               "native_source": quota.SOURCE, "snapshot": quota.pin(args.output),
               "intent": quota.pin(args.output.with_suffix(".intent.json")),
               "seal": quota.pin(args.output.with_suffix(".sealed.json")),
               "preflight": quota.pin(args.output.with_suffix(".preflight.json")),
               "variants": preflight["variants"], "parent_build_receipt": variants["parent_build_receipt"],
               "copy_receipt": preflight["copy_receipt"]}
    quota.write_new(snapshot_binding_path(args.output), binding)
    return check_snapshot(args.output)


def check_snapshot(path):
    path = Path(path).absolute()
    binding_path = snapshot_binding_path(path)
    binding = quota.read(binding_path)
    quota.require(binding["schema"] == BINDING_SCHEMA and binding["experiment"] == "helper-quota"
                  and binding["kit_count"] == 2 and binding["native_source"] == quota.SOURCE,
                  "snapshot_binding_schema")
    for key, expected in (("snapshot", path), ("intent", path.with_suffix(".intent.json")),
                          ("seal", path.with_suffix(".sealed.json")), ("preflight", path.with_suffix(".preflight.json"))):
        quota.require(quota.checked_pin(binding[key]) == expected, "snapshot_record_binding")
    variants = quota.validate_variants(quota.checked_pin(binding["variants"]))
    quota.require(binding["parent_build_receipt"] == variants["parent_build_receipt"], "snapshot_parent_binding")
    copied = copy_receipt(quota.checked_pin(binding["copy_receipt"]), variants)
    raw = quota.read(path)
    preflight = quota.read(binding["preflight"]["path"])
    quota.require(preflight["variants"] == binding["variants"] and preflight["copy_receipt"] == binding["copy_receipt"]
                  and preflight["adapter"] == quota.pin(__file__) and preflight["legacy_ops"] == quota.pin(legacy.__file__)
                  and preflight["build_state"] == {"build_processes": [], "empty": True}
                  and preflight["owned_inputs"] == copied["owned_inputs"][BUILDER], "snapshot_preflight_binding")
    quota.require(raw["schema"] == "openswarm.image-ab.snapshot/1" and raw["lease"] == BUILDER
                  and raw["cloud_root"] == str(CLOUD_ROOT) and raw["name"] == "osw-imageab-" + BUILDER
                  and raw["kits"] == kits(variants) and raw["seal"]["power"] == "off"
                  and raw["seal"] == quota.read(binding["seal"]["path"])
                  and raw["host"] == preflight["host"] and raw["image"]["image"], "snapshot_record_identity")
    fresh(raw["host"], copied["destination_boot"])
    intent = quota.read(binding["intent"]["path"])
    quota.require(intent == {k: raw[k] for k in raw if k not in {"seal", "image", "finished_at"}}, "snapshot_intent_changed")
    return {**raw, "experiment": "helper-quota", "kit_count": 2, "native_source": quota.SOURCE,
            "variants": binding["variants"], "parent_build_receipt": binding["parent_build_receipt"],
            "copy_receipt": binding["copy_receipt"], "binding": quota.pin(binding_path)}


def cmd_provision(args):
    quota.require(args.cloud_root.absolute() == CLOUD_ROOT, "trial_cloud_namespace")
    if args.image != "ubuntu-24-04-x64":
        quota.require(args.snapshot_receipt is not None, "snapshot_receipt_required")
        check_snapshot(args.snapshot_receipt)
    return legacy.cmd_provision(args)


def cmd_delete_image(args):
    check_snapshot(args.snapshot_receipt)
    return legacy.cmd_delete_image(args)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--devops", type=Path, default=legacy.DEVOPS)
    parser.add_argument("--cloud-root", type=Path, default=CLOUD_ROOT)
    commands = parser.add_subparsers(dest="command", required=True)
    command = commands.add_parser("snapshot")
    command.add_argument("lease", choices=[BUILDER])
    for name in ("variants", "copy-receipt", "output"):
        command.add_argument("--" + name, type=Path, required=True)
    command.add_argument("--boot-id", required=True)
    command.set_defaults(handler=cmd_snapshot)
    command = commands.add_parser("validate")
    command.add_argument("--snapshot", type=Path, required=True)
    command.set_defaults(handler=lambda args: check_snapshot(args.snapshot))
    args = parser.parse_args()
    os.umask(0o077)
    try:
        print(json.dumps({"ok": True, "result": args.handler(args)}))
    except (quota.Refused, legacy.Refused, OSError, ValueError, KeyError, TypeError) as error:
        print(json.dumps({"ok": False, "error": str(error) if isinstance(error, (quota.Refused, legacy.Refused)) else type(error).__name__}))
        raise SystemExit(1) from None


if __name__ == "__main__":
    main()
