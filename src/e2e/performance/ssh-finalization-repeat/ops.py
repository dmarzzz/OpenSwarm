#!/usr/bin/env python3
"""One-kit snapshot adapter for the two-run SSH-finalization experiment.

Provisioning, lease ownership, SSH pins, sealing and deletion use the existing
operations implementation. No command runs a workload or handles a model key.
The snapshot schema stays compatible, with explicit one-kit campaign binding.
"""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shlex
import time

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("ssh_finalization_legacy_ops", HERE.parent / "image-verification-ab/ops.py")
legacy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(legacy)
NATIVE_SOURCE = "939bd511d2c5c8fa584561af10fa6d76b0e28fa3"
EXPERIMENT = "ssh-finalization-repeat"
ARTIFACTS = set(legacy.COMMON) | {"openswarm", "lifecycle-helper"}
BUILD_STATE = r'''import json
from pathlib import Path
active = []
for p in Path('/proc').iterdir():
    if not p.name.isdecimal():
        continue
    try:
        name = (p / 'comm').read_text().strip()
        if name in {'cargo', 'rustc', 'nix', 'gcc', 'cc1', 'cc1plus', 'ld', 'ld.lld', 'make', 'cmake'}:
            active.append({'pid': int(p.name), 'name': name})
    except (FileNotFoundError, ProcessLookupError):
        pass
paths = ['/root/.config/openswarm/keys', '/etc/openswarm/secrets', '/var/lib/openswarm']
print(json.dumps({'build_processes': active, 'empty': all(not p.exists() or
    (p.is_dir() and not any(p.iterdir())) for p in map(Path, paths))}))
'''


def require(value, message):
    if not value:
        raise legacy.Refused(message)


def pin(path):
    path = Path(path).resolve()
    return {"path": str(path), "sha256": hashlib.sha256(path.read_bytes()).hexdigest()}


def load_kit(path):
    receipt = legacy.read(path)
    commit, digest = receipt.get("commit"), receipt.get("kit_digest")
    require(commit == NATIVE_SOURCE and isinstance(digest, str) and legacy.DIGEST.fullmatch(digest),
            "one-kit native source or digest differs")
    require(receipt.get("kit_on_host") == f"/opt/openswarm-build/{commit}/kit", "kit path differs")
    manifest = Path(receipt["kit"]) / "kit.json"
    require(pin(manifest)["sha256"] == digest, "kit manifest differs")
    data = legacy.read(manifest)
    require(data.get("declared_source_revision") == commit, "kit source differs")
    require(set(data["artifacts"]) == ARTIFACTS, "kit artifact set differs")
    for value in data["artifacts"].values():
        require(isinstance(value.get("sha256"), str) and legacy.DIGEST.fullmatch(value["sha256"])
                and type(value.get("bytes")) is int and value["bytes"] > 0
                and type(value.get("executable")) is bool, "invalid artifact pin")
    return {"commit": commit, "digest": digest, "path": receipt["kit_on_host"],
            "manifest": str(manifest.resolve()), "artifacts": data["artifacts"]}


def check_snapshot(path):
    value = legacy.read(path)
    require(value.get("schema") == "openswarm.image-ab.snapshot/1"
            and value.get("experiment") == EXPERIMENT and value.get("kit_count") == 1
            and value.get("native_source") == NATIVE_SOURCE and len(value.get("kits", [])) == 1,
            "snapshot is not this one-kit experiment")
    require(pin(value["build_receipt"]["path"]) == value["build_receipt"]
            and value["kits"] == [load_kit(value["build_receipt"]["path"])], "snapshot kit binding changed")
    require(value["seal"]["power"] == "off" and value["kit_verified"] == {
        "verified": True, "kit_digest": value["kits"][0]["digest"], "artifacts": len(ARTIFACTS)},
        "snapshot verification incomplete")
    return value


def cmd_provision(args):
    if args.image != "ubuntu-24-04-x64":
        require(args.snapshot_receipt is not None, "snapshot receipt required")
        check_snapshot(args.snapshot_receipt)
    return legacy.cmd_provision(args)


def cmd_snapshot(args):
    run = legacy.owned(args)
    bake, _, _, lease = legacy.modules(args)
    lease.require_live(run, 3600, "one-kit snapshot")
    kit = load_kit(args.kit_receipt)
    name = "osw-imageab-" + run.id
    require(not any(item.get("name") == name for item in run.provider.snapshots()),
            "snapshot name already exists; inspect the recorded operation")
    require(not args.output.exists() and not args.output.with_suffix(".intent.json").exists(),
            "snapshot operation already retained; inspect before retrying")
    host = legacy.probe(run)
    require(host["kernel"] == "6.8.0-142-generic" and host["boot_id"] == args.boot_id
            and host["machine"] == "x86_64" and host["cpus"] == 16 and host["kvm"] is True
            and not host["deployments"] and not host["processes"], "snapshot host is not pinned and unused")
    state = json.loads(legacy.ssh(run, "python3 -", script=BUILD_STATE))
    require(state["empty"] is True and state["build_processes"] == [], "build or runtime state is still active")
    argv = [kit["path"] + "/artifacts/openswarm", "native", "kit", "verify", kit["path"], "--digest", kit["digest"]]
    verified = json.loads(legacy.ssh(run, shlex.join(argv), timeout=300))
    require(verified == {"verified": True, "kit_digest": kit["digest"], "artifacts": len(ARTIFACTS)},
            "native kit verification readback differs")
    record = {"schema": "openswarm.image-ab.snapshot/1", "experiment": EXPERIMENT,
              "kit_count": 1, "native_source": NATIVE_SOURCE, "build_receipt": pin(args.kit_receipt),
              "cloud_root": str(args.cloud_root.resolve()), "lease": run.id, "name": name,
              "host": host, "kits": [kit], "kit_verified": verified, "build_state": state,
              "started_at": time.time()}
    legacy.retain(args.output.with_suffix(".intent.json"), record)
    worker = bake.Bake(args.output.parent / (run.id + "-bake"), None, None, None)
    sealed = worker.seal_and_power_off(run)
    legacy.retain(args.output.with_suffix(".sealed.json"), sealed)
    made = worker.snapshot(run, name)
    record.update(seal=sealed, image=made, finished_at=time.time())
    legacy.retain(args.output, record)
    return record


def cmd_delete_image(args):
    check_snapshot(args.snapshot_receipt)
    return legacy.cmd_delete_image(args)


def parser():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--devops", type=Path, default=legacy.DEVOPS)
    p.add_argument("--cloud-root", type=Path, default=legacy.REPO / ".runs/ssh-finalization-repeat-cloud")
    sub = p.add_subparsers(dest="verb", required=True)
    handlers = {"status": legacy.cmd_status, "probe": legacy.cmd_probe, "provision": cmd_provision,
                "snapshot": cmd_snapshot, "down": legacy.cmd_down, "delete-image": cmd_delete_image}
    for name, handler in handlers.items():
        command = sub.add_parser(name)
        command.add_argument("lease")
        command.set_defaults(handler=handler)
        if name in ("probe", "snapshot", "down", "delete-image"):
            command.add_argument("--output", type=Path, required=name != "probe")
        if name == "provision":
            command.add_argument("--openswarm", type=Path, default=legacy.REPO)
            command.add_argument("--ttl", type=int, default=5400)
            command.add_argument("--image", default="ubuntu-24-04-x64")
            command.add_argument("--snapshot-receipt", type=Path)
        if name == "snapshot":
            command.add_argument("--kit-receipt", type=Path, required=True)
            command.add_argument("--boot-id", required=True)
        if name == "delete-image":
            command.add_argument("--snapshot-receipt", type=Path, required=True)
    return p


def main():
    args = parser().parse_args()
    os.umask(0o077)
    try:
        print(json.dumps({"ok": True, "operation": args.verb, "result": args.handler(args)}, indent=2))
    except (legacy.Refused, OSError, ValueError, KeyError) as error:
        print(json.dumps({"ok": False, "error": str(error) if isinstance(error, legacy.Refused) else type(error).__name__}))
        raise SystemExit(1) from None


if __name__ == "__main__":
    main()
