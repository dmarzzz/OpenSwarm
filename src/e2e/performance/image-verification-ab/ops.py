#!/usr/bin/env python3
"""Owned cloud operations for the image-verification A/B diagnostic.

No command starts a workload or handles a model key. Provisioning uses the
existing the deployment tooling lease, firewall, watcher and teardown implementation.
Snapshotting requires two verified, matching-image kits on an unused build host.
All cloud ids are scoped to the explicitly selected campaign directory.
"""

from __future__ import annotations

import argparse
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import shlex
import socket
import subprocess
import sys
import time


REPO = Path(__file__).resolve().parents[4]
DEVOPS = Path.home() / "openswarm-cloud"
VIEWER = Path.home() / "openswarm-viewer/src/viewer/tap/osviz.py"
COMMON = ("kernel", "guest-image", "world-image", "firecracker", "jailer", "ip", "nanocodex", "witness")
LEASE_ID = re.compile(r"imgab[0-9a-z-]{1,19}\Z")
DIGEST = re.compile(r"[0-9a-f]{64}\Z")
COMMIT = re.compile(r"[0-9a-f]{40}\Z")


class Refused(Exception):
    """A public refusal without arbitrary subprocess output."""


def read(path):
    path = Path(path)
    if path.stat().st_size > 4 * 1024 * 1024:
        raise Refused("oversized metadata")
    return json.loads(path.read_bytes())


def retain(path, value):
    """Exclusive receipts preserve every failed operation and prior attempt."""
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w") as stream:
        json.dump(value, stream, indent=2, sort_keys=True)
        stream.write("\n")
        stream.flush()
        os.fsync(stream.fileno())


def modules(args):
    scripts = args.devops.resolve() / "scripts"
    if not (scripts / "openswarm_cloud/bake.py").is_file():
        raise Refused("the deployment tooling cloud implementation missing")
    sys.path.insert(0, str(scripts))
    from openswarm_cloud import bake, cli, cloud, lease
    return bake, cli, cloud, lease


def owned(args):
    if not LEASE_ID.fullmatch(args.lease):
        raise Refused("lease id must start imgab and be at most 24 safe characters")
    root = args.cloud_root.resolve()
    path = root / args.lease
    if path.is_symlink() or path.resolve().parent != root:
        raise Refused("lease directory escapes selected campaign")
    _, cli, _, _ = modules(args)
    run = cli.open_run(root, args.lease)
    if run.config.get("provider") != "digitalocean":
        raise Refused("unexpected cloud provider")
    resources_path = path / "resources.json"
    if resources_path.exists():
        resources = read(resources_path)
        if "osw-run-" + args.lease not in resources.get("tags", []):
            raise Refused("resource ownership tag mismatch")
    return run


def ssh(run, command, *, script=None, timeout=60):
    resources = read(run.root / "resources.json")
    address = str(ipaddress.IPv4Address(resources["ipv4"]))
    argv = ["ssh", "-i", str(run.keys / "bootstrap_ed25519"),
            "-o", f"UserKnownHostsFile={run.keys / 'known_hosts'}",
            "-o", "GlobalKnownHostsFile=/dev/null", "-o", "StrictHostKeyChecking=yes",
            "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10",
            "root@" + address, command]
    result = subprocess.run(argv, input=script, capture_output=True, text=True, timeout=timeout)
    if result.returncode:
        raise Refused(f"owned-host SSH operation failed (exit {result.returncode})")
    if len(result.stdout) > 4 * 1024 * 1024:
        raise Refused("oversized owned-host response")
    return result.stdout


PROBE = r'''
import json, os, platform
from pathlib import Path
processes = []
for p in Path('/proc').iterdir():
    if not p.name.isdecimal():
        continue
    try:
        name = (p / 'comm').read_text().strip()
        if any(token in name for token in ('lifecycle', 'firecracker', 'witness', 'openswarm')):
            stat = (p / 'stat').read_text()
            tail = stat[stat.rfind(')') + 2:].split()
            processes.append(dict(pid=int(p.name), name=name, start_ticks=int(tail[19])))
    except (FileNotFoundError, ProcessLookupError):
        pass
print(json.dumps(dict(kernel=platform.release(), machine=platform.machine(), cpus=os.cpu_count(),
    kvm=Path('/dev/kvm').exists(), boot_id=Path('/proc/sys/kernel/random/boot_id').read_text().strip(),
    memory=Path('/proc/meminfo').read_text().splitlines()[0], processes=processes,
    deployments=sorted(p.name for p in Path('/etc/openswarm/deployments').glob('*')))))
'''


def probe(run):
    return json.loads(ssh(run, "python3 -", script=PROBE))


def cmd_probe(args):
    run = owned(args)
    result = {"schema": "openswarm.image-ab.host-probe/1", "lease": run.id,
              "observed_at": time.time(), **probe(run)}
    if args.output:
        retain(args.output, result)
    return result


def cmd_status(args):
    run = owned(args)
    _, _, cloud, _ = modules(args)
    return cloud.status(run)


def cmd_provision(args):
    if not LEASE_ID.fullmatch(args.lease):
        raise Refused("invalid campaign lease id")
    region = getattr(args, "region", "sfo2")
    if not re.fullmatch(r"[a-z]{3}[1-9][0-9]?", region):
        raise Refused("invalid region identifier")
    if (args.cloud_root / args.lease).exists():
        raise Refused("lease already exists; inspect status instead of reprovisioning")
    _, cli, cloud, _ = modules(args)
    if args.image != "ubuntu-24-04-x64":
        if not args.snapshot_receipt:
            raise Refused("trial image requires this campaign's snapshot receipt")
        snap = read(args.snapshot_receipt)
        if (snap.get("schema") != "openswarm.image-ab.snapshot/1"
                or str(snap.get("image", {}).get("image")) != args.image
                or snap.get("cloud_root") != str(args.cloud_root.resolve())):
            raise Refused("snapshot receipt does not bind this image and campaign")
    cfg = argparse.Namespace(
        ssh_cidr=cloud.public_cidr(), provider="digitalocean", region=region,
        size="g-16vcpu-64gb", image=args.image, ttl=args.ttl, openswarm=str(args.openswarm.resolve()),
        fake_faults=None,
    )
    run = cli.lease_and_provision(args.cloud_root.resolve(), args.lease, cfg)
    return {"lease": run.id, "host_args": cloud.host_args(run), "status": cloud.status(run)}


def load_kits(paths):
    kits = []
    for path in paths:
        receipt = read(path)
        commit, digest = receipt.get("commit", ""), receipt.get("kit_digest", "")
        if not COMMIT.fullmatch(commit) or not DIGEST.fullmatch(digest):
            raise Refused("invalid kit identity")
        if receipt.get("kit_on_host") != f"/opt/openswarm-build/{commit}/kit":
            raise Refused("kit is not at the standard committed build path")
        manifest = Path(receipt["kit"]) / "kit.json"
        if hashlib.sha256(manifest.read_bytes()).hexdigest() != digest:
            raise Refused("local kit manifest does not match build receipt")
        data = read(manifest)
        if data.get("declared_source_revision") != commit:
            raise Refused("manifest source differs from build receipt")
        kits.append({"commit": commit, "digest": digest, "path": receipt["kit_on_host"],
                     "manifest": str(manifest.resolve()), "artifacts": data["artifacts"]})
    if len({item["commit"] for item in kits}) != 2:
        raise Refused("two distinct arm commits required")
    for name in COMMON:
        if name not in kits[0]["artifacts"] or kits[0]["artifacts"][name] != kits[1]["artifacts"].get(name):
            raise Refused(f"arms have different or missing fixed artifact: {name}")
    return kits


def cmd_snapshot(args):
    run = owned(args)
    bake, _, _, lease = modules(args)
    lease.require_live(run, 3600, "shared snapshot")
    kits = load_kits([args.arm_a, args.arm_b])
    name = "osw-imageab-" + run.id
    existing = [item for item in run.provider.snapshots() if item.get("name") == name]
    if existing:
        raise Refused("snapshot name already exists; recover the recorded image instead of duplicating it")
    if args.output.exists() or args.output.with_suffix(".intent.json").exists():
        raise Refused("snapshot operation already has a receipt or intent; inspect before retrying")
    host = probe(run)
    if (host["kernel"] != "6.8.0-142-generic" or host["boot_id"] != args.boot_id
            or host["deployments"] or host["processes"]):
        raise Refused("snapshot needs the pinned, unused build host without runtime processes")
    for kit in kits:
        command = shlex.join([kit["path"] + "/artifacts/openswarm", "native", "kit", "verify",
                              kit["path"], "--digest", kit["digest"]])
        ssh(run, command, timeout=300)
    # Refuse common model-key and run locations before the existing bake cleanup.
    check = """from pathlib import Path
import json
paths = ['/root/.config/openswarm/keys', '/etc/openswarm/secrets', '/var/lib/openswarm']
print(json.dumps({'empty': all(not p.exists() or (p.is_dir() and not any(p.iterdir()))
    for p in map(Path, paths))}))
"""
    if not json.loads(ssh(run, "python3 -", script=check))["empty"]:
        raise Refused("build host contains model-key or runtime state")
    record = {"schema": "openswarm.image-ab.snapshot/1", "cloud_root": str(args.cloud_root.resolve()),
              "lease": run.id, "name": name, "host": host, "kits": kits, "started_at": time.time()}
    retain(args.output.with_suffix(".intent.json"), record)
    worker = bake.Bake(args.output.parent / (run.id + "-bake"), None, None, None)
    # These are the existing bake implementation, not ad hoc shutdown/key removal.
    sealed = worker.seal_and_power_off(run)
    retain(args.output.with_suffix(".sealed.json"), sealed)
    made = worker.snapshot(run, name)
    record.update(seal=sealed, image=made, finished_at=time.time())
    retain(args.output, record)
    return record


def cmd_view(args):
    run = owned(args)
    config = read(args.host_runs / args.run_id / "config.json")
    resources = read(run.root / "resources.json")
    if config.get("host") != "root@" + resources["ipv4"]:
        raise Refused("viewer host-run does not belong to selected lease")
    if Path(config.get("identity", "")).resolve() != (run.keys / "bootstrap_ed25519").resolve():
        raise Refused("viewer identity does not belong to selected lease")
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", args.port))
    entry = args.openswarm.resolve() / "src/host/openswarm-host"
    argv = [sys.executable, "-I", str(entry), "--runs-root", str(args.host_runs.resolve()),
            "view", args.run_id, "--viz", str(VIEWER), "--port", str(args.port)]
    if args.print_only:
        return {"argv": argv, "url": f"http://127.0.0.1:{args.port}/", "lease": run.id}
    os.execv(sys.executable, argv)


def cmd_down(args):
    if args.output.exists():
        raise Refused("teardown output already exists; inspect the prior receipt")
    run = owned(args)
    _, cli, _, _ = modules(args)
    resources = read(run.root / "resources.json")
    outcome = cli.down(run)
    # Preserve independent TCP absence separately from provider 404 claims.
    observations = []
    for attempt in range(3):
        if attempt:
            time.sleep(2)
        with socket.socket() as sock:
            sock.settimeout(5)
            observations.append(sock.connect_ex((resources["ipv4"], 22)))
    outcome["ssh_port_observations"] = observations
    outcome["ssh_port_absent"] = all(code != 0 for code in observations)
    retain(args.output, outcome)
    if not outcome["cleanup"].get("verified") or not outcome["ssh_port_absent"]:
        raise Refused("teardown requires provider deletion and independent SSH absence")
    return outcome


def cmd_delete_image(args):
    if args.output.exists():
        raise Refused("image deletion output already exists; inspect the prior receipt")
    run = owned(args)
    record = read(args.snapshot_receipt)
    if (record.get("schema") != "openswarm.image-ab.snapshot/1" or record.get("lease") != run.id
            or record.get("cloud_root") != str(args.cloud_root.resolve())):
        raise Refused("snapshot ownership receipt mismatch")
    # Every lease in this campaign must have its verified local teardown receipt.
    for config in args.cloud_root.glob("*/config.json"):
        if LEASE_ID.fullmatch(config.parent.name):
            cleanup = config.parent / "cloud-cleanup.json"
            if not cleanup.exists() or not read(cleanup).get("verified"):
                raise Refused("finish and verify all campaign host teardowns before deleting the image")
    image_id = str(record["image"]["image"])
    matching = [item for item in run.provider.snapshots() if str(item["id"]) == image_id]
    if matching and matching[0].get("name") != record["name"]:
        raise Refused("snapshot id now has a different name")
    status = run.provider.delete_snapshot(image_id)
    gone = all(str(item["id"]) != image_id for item in run.provider.snapshots())
    result = {"image": image_id, "http_status": status, "gone": gone}
    retain(args.output, result)
    if status not in (204, 404) or not gone:
        raise Refused("snapshot deletion not verified")
    return result


def parser():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--devops", type=Path, default=DEVOPS)
    p.add_argument("--cloud-root", type=Path, default=REPO / ".runs/image-ab-cloud")
    sub = p.add_subparsers(dest="verb", required=True)
    for name, handler in (("status", cmd_status), ("probe", cmd_probe), ("provision", cmd_provision),
                          ("snapshot", cmd_snapshot), ("view", cmd_view), ("down", cmd_down),
                          ("delete-image", cmd_delete_image)):
        command = sub.add_parser(name)
        command.add_argument("lease")
        command.set_defaults(handler=handler)
        if name in ("probe", "down", "delete-image", "snapshot"):
            command.add_argument("--output", type=Path, required=name != "probe")
        if name in ("provision", "view"):
            command.add_argument("--openswarm", type=Path, default=REPO)
        if name == "provision":
            command.add_argument("--region", default="sfo2", help="region frozen in the experiment intent")
            command.add_argument("--ttl", type=int, default=5400, help="seconds; immutable lease")
            command.add_argument("--image", default="ubuntu-24-04-x64")
            command.add_argument("--snapshot-receipt", type=Path)
        if name == "snapshot":
            command.add_argument("--arm-a", type=Path, required=True)
            command.add_argument("--arm-b", type=Path, required=True)
            command.add_argument("--boot-id", required=True)
        if name == "view":
            command.add_argument("--host-runs", type=Path, required=True)
            command.add_argument("--run-id", required=True)
            command.add_argument("--port", type=int, default=8818)
            command.add_argument("--print", dest="print_only", action="store_true")
        if name == "delete-image":
            command.add_argument("--snapshot-receipt", type=Path, required=True)
    return p


def main():
    args = parser().parse_args()
    try:
        result = args.handler(args)
    except Exception as error:
        # External diagnostics can contain credentials. Emit only our fixed refusals
        # or the external typed code; full provider replies never reach stdout.
        message = str(error) if isinstance(error, Refused) else getattr(error, "code", type(error).__name__)
        print(json.dumps({"ok": False, "operation": args.verb, "failure": message}))
        return 2
    print(json.dumps({"ok": True, "operation": args.verb, "result": result}, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
