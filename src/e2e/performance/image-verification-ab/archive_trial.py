#!/usr/bin/env python3
"""Retain an audited trial after every measured phase, without changing its export.

Uses the collector's explicit --archive override on a separate copy, then the
normal upload grant and sealed notice. No planned notice or past event is invented.
The ordinary cloud archive gate learns the existing RID before any upload starts.
Each invocation needs a fresh --output directory; failures and grants are never
printed. This command neither provisions nor deletes infrastructure.
"""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path, PurePosixPath
import re
import shlex
import sys
import time
import urllib.error
import urllib.request
import uuid


HERE = Path(__file__).resolve().parent
REPO = HERE.parents[3]


class Refused(Exception):
    """Only fixed, credential-free failure codes reach receipts and stdout."""


def require(ok, code):
    if not ok:
        raise Refused(code)


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def digest(path):
    value = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            value.update(chunk)
    return value.hexdigest()


def checked_pin(pin):
    require(digest(pin["path"]) == pin["sha256"], "input_pin_changed")


def checked_inputs(args, ops):
    trial = args.trial.resolve()
    initial = ops.read(trial / "inputs.json")
    audit = ops.read(trial / "audit.json")
    require(audit.get("ok") is True, "trial_not_audited")
    require(audit["campaign"] == initial["campaign"], "campaign_pin_mismatch")
    for pin in (audit["campaign"], audit["analysis"], initial["known_hosts"]):
        checked_pin(pin)
    campaign = ops.read(initial["campaign"]["path"])
    allocation = campaign["allocation"][initial["order"] - 1]
    require(all(initial[key] == allocation[key] for key in ("run_id", "pair", "arm", "order")),
            "trial_allocation_mismatch")
    require(initial["arm_pins"] == campaign["arms"][initial["arm"]], "arm_pins_changed")
    run_id = initial["run_id"]
    require(re.fullmatch(r"imgab[0-9]+[ab]", run_id), "unexpected_run_id")
    host_root = Path(initial["host_run"]).resolve()
    require(host_root.name == run_id and host_root == trial.parent / "host" / run_id,
            "unexpected_host_run_path")
    config = ops.read(host_root / "config.json")
    cloud = ops.owned(args)
    resources = ops.read(cloud.root / "resources.json")
    require(config["host"] == initial["host"] == "root@" + resources["ipv4"], "host_lease_mismatch")
    require(Path(config["identity"]).resolve() == Path(initial["identity_path"]).resolve()
            == (cloud.keys / "bootstrap_ed25519").resolve(), "identity_lease_mismatch")
    require(Path(config["known_hosts"]).resolve() == Path(initial["known_hosts"]["path"]).resolve()
            == (cloud.keys / "known_hosts").resolve(), "host_key_lease_mismatch")
    require(config["kit"]["digest"] == initial["arm_pins"]["kit_digest"]
            and config["spec"]["sha256"] == initial["spec"]["sha256"], "host_input_mismatch")
    rid = config["rid"]
    require(re.fullmatch(r"[0-7][0-9A-HJKMNP-TV-Z]{25}", rid), "invalid_existing_rid")
    workflow = ops.read(trial / "direct-workflow.json")
    require(workflow.get("ok") is True and workflow["run_id"] == run_id
            and [p["phase"] for p in workflow["phases"]] == ["run", "export", "close"]
            and all(p["returncode"] == 0 for p in workflow["phases"]), "measured_workflow_incomplete")
    for phase, index in (("export", 10), ("close", 11)):
        receipt = ops.read(host_root / "receipts" / f"{index:02}-{phase}.json")
        require(receipt.get("ok") is True and receipt["run_id"] == run_id, "host_phase_not_verified")
        if phase == "export":
            require(receipt["data"] == audit["export_pins"], "export_receipt_changed")
    export = host_root / "export"
    require(digest(export / "manifest.json") == audit["export_pins"]["manifest_sha256"],
            "export_manifest_changed")
    manifest = ops.read(export / "manifest.json")
    require(manifest["run_id"] == run_id
            and manifest["archive_sha256"] == audit["export_pins"]["archive_sha256"], "export_identity_changed")
    require(digest(export / "evidence.tar.gz") == manifest["archive_sha256"], "export_archive_changed")
    projections = {}
    prefix = f"tree/var/lib/openswarm/{run_id}/"
    for name, expected in manifest["files"].items():
        rel = PurePosixPath(name)
        require(not rel.is_absolute() and ".." not in rel.parts, "unsafe_export_member")
        path = export / name
        require(path.is_file() and not path.is_symlink() and path.resolve().is_relative_to(export.resolve())
                and digest(path) == expected, "export_member_changed")
        if name.startswith(prefix) and name[len(prefix):].split("/", 1)[0] in ("public", "live"):
            projections[name[len(prefix):]] = expected
    require("public/plan.json" in projections and "public/seal.json" in projections,
            "native_projections_missing")
    plan = ops.read(export / prefix / "public/plan.json")
    require(plan.get("rid") == rid, "export_rid_changed")
    return cloud, initial, audit, config, projections


COPY = r'''
import hashlib, json, os, shutil, stat, sys
from pathlib import Path
p = json.load(sys.stdin)
def sha(path):
    h = hashlib.sha256()
    with path.open('rb') as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b''): h.update(chunk)
    return h.hexdigest()
assert Path('/proc/sys/kernel/random/boot_id').read_text().strip() == p['boot_id']
source, dest, binary = Path(p['source']), Path(p['destination']), Path(p['binary'])
assert sha(binary) == p['binary_sha256']
files = {}
for folder in ('public', 'live'):
    base = source / folder
    assert base.is_dir() and not base.is_symlink()
    for item in base.rglob('*'):
        mode = item.lstat().st_mode
        assert stat.S_ISDIR(mode) or stat.S_ISREG(mode)
        if stat.S_ISREG(mode): files[str(item.relative_to(source))] = sha(item)
assert files == p['projections']
dest.parent.mkdir(parents=True, mode=0o700, exist_ok=False)
dest.mkdir(mode=0o700)
for folder in ('public', 'live'): shutil.copytree(source / folder, dest / folder)
for name, expected in files.items(): assert sha(dest / name) == expected
print(json.dumps({'copied_files': len(files), 'boot_id': p['boot_id']}))
'''


def remote_python(ops, cloud, source, payload, timeout=300):
    command = shlex.join(["python3", "-I", "-c", source])
    return json.loads(ops.ssh(cloud, command, script=json.dumps(payload), timeout=timeout))


class NoRedirect(urllib.request.HTTPRedirectHandler):
    """Keep controller authorization away from the signed store download."""
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def archived_download(client, rid, expected_digest, expected_size):
    request = urllib.request.Request(client.url + f"/archive/runs/{rid}/download",
                                     headers={"Authorization": "Bearer " + client._token})
    try:
        urllib.request.build_opener(NoRedirect).open(request, timeout=30)
    except urllib.error.HTTPError as response:
        require(response.code == 302, "archive_download_unavailable")
        raw = response.read((1 << 20) + 1)
    else:
        raise Refused("archive_download_not_redirect")
    require(len(raw) <= 1 << 20, "archive_download_metadata_bound")
    download = json.loads(raw)
    require(download.get("method") == "GET" and download.get("digest") == expected_digest
            and download.get("bytes") == expected_size, "archive_download_identity_mismatch")
    # A separate request with only the signed URL; the controller token stays local.
    got = client.get_object_sha256({"url": download["url"], "headers": {}}, expected_size)
    require(got == expected_digest, "archived_bytes_hash_mismatch")
    return {"digest": got, "bytes": expected_size, "source": "archiver raw download", "at": time.time()}


def execute(args, ops):
    cloud, initial, audit, config, projections = checked_inputs(args, ops)
    run_id, rid = initial["run_id"], config["rid"]
    attempt = uuid.uuid4().hex
    destination = f"/opt/openswarm-archive-retention/{attempt}/{run_id}"
    binary = f"/opt/openswarm-kits/{config['kit']['digest'][:16]}/artifacts/openswarm"
    meta = cloud.root / "openswarm" / (run_id + "-retention")
    marker = {"schema": "openswarm.image-ab.retention-expectation/1", "rid": rid,
              "sourceName": run_id, "target": "do", "lease": cloud.id,
              "audit": {"path": str(args.trial.resolve() / "audit.json"),
                        "sha256": digest(args.trial / "audit.json")}}
    ops.retain(args.output / "intent.json", {"schema": "openswarm.image-ab.retention/1", **marker,
               "attempt": attempt, "started_at": time.time(), "remote_copy": destination,
               "export_pins": audit["export_pins"], "phase": "after measured workflow and audit"})
    # The gate must know the RID even if a later archive operation fails.
    if (meta / "plan.json").exists():
        require(ops.read(meta / "plan.json") == marker, "retention_marker_conflict")
    else:
        ops.retain(meta / "plan.json", marker)
    sys.path.insert(0, str(REPO / "src/host"))
    from oswhost import archive
    from openswarm_cloud.archive import archive_settings
    settings = archive_settings()
    require(settings.get("OPENSWARM_ARCHIVE_URL") and settings.get("OPENSWARM_ARCHIVE_TOKEN"),
            "archive_credentials_unavailable")
    client = archive.Archive(settings["OPENSWARM_ARCHIVE_URL"], settings["OPENSWARM_ARCHIVE_TOKEN"])
    copied = remote_python(ops, cloud, COPY, {
        "boot_id": initial["boot_id"], "source": f"/var/lib/openswarm/{run_id}",
        "destination": destination, "projections": projections, "binary": binary,
        "binary_sha256": initial["arm_pins"]["artifacts"]["openswarm"]["sha256"]})
    ops.retain(args.output / "copied.json", copied)
    ops.ssh(cloud, shlex.join([binary, "collector", destination, "--once", "--archive"]), timeout=600)
    # Sealed notice alone creates the run. A retrospective planned notice would
    # misstate lifecycle timing and unnecessarily start fallback pull work.
    grant = client.grant("do", cloud.id, rid, archive.utc(time.time() + 3600))
    expected_key = f"inbox/do/{cloud.id}/{rid}.tar.zst"
    require(grant["store"]["key"] == expected_key, "grant_object_mismatch")
    push_code = r'''
import hashlib, json, os, subprocess, sys
from pathlib import Path
p = json.load(sys.stdin)
root = Path(p['destination'])
grant = root.parent / 'grant.json'
fd = os.open(grant, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
with os.fdopen(fd, 'w') as f: json.dump(p['grant'], f)
try:
    result = subprocess.run([p['binary'], 'archive', 'push', str(root), '--grant', str(grant)],
                            capture_output=True, timeout=1800)
    receipt = json.loads((root / 'archive/push.json').read_bytes())
    h = hashlib.sha256()
    bundle = root / 'archive/bundle.tar.zst'
    with bundle.open('rb') as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b''): h.update(chunk)
    print(json.dumps({'exit': result.returncode,
        'bundle': {'digest': 'sha256:' + h.hexdigest(), 'bytes': bundle.stat().st_size},
        'push': {k: receipt.get(k) for k in ('schema', 'rid', 'object_key', 'size', 'digest', 'etag', 'pushed_at')},
        'notice': receipt.get('notice') if type(receipt.get('notice')) is int else 'failed'}))
finally:
    grant.unlink()
'''
    pushed = remote_python(ops, cloud, push_code, {"destination": destination, "binary": binary,
        "grant": archive.grant_file(grant, rid, run_id, "do", cloud.id)}, timeout=1860)
    ops.retain(args.output / "push.json", pushed)
    receipt, bundle = pushed["push"], pushed["bundle"]
    require(pushed["exit"] == 0 and pushed["notice"] in (202, 409), "archive_push_failed")
    require(receipt["rid"] == rid and receipt["object_key"] == expected_key
            and receipt["digest"] == bundle["digest"] and receipt["size"] == bundle["bytes"],
            "archive_push_identity_mismatch")
    deadline = time.monotonic() + args.wait
    while True:
        gate = client.has("do", cloud.id)
        if gate.get("ok") is True and rid in gate.get("secured", []):
            break
        require(time.monotonic() < deadline, "archive_not_secured_before_deadline")
        time.sleep(5)
    ops.retain(args.output / "secured.json", {"rid": rid, "at": time.time(), "gate": gate})
    downloaded = archived_download(client, rid, bundle["digest"], bundle["bytes"])
    ops.retain(args.output / "stored-hash.json", downloaded)
    # Only a verified push enters the cloud gate's fallback record. Failed
    # attempts retain their original evidence under their own output directory.
    gate_receipt = dict(receipt, notice=pushed["notice"])
    gate_path = meta / "archive/push.json"
    if gate_path.exists():
        old = ops.read(gate_path)
        require(all(old.get(k) == gate_receipt[k] for k in ("rid", "object_key", "size", "digest")),
                "retained_push_conflict")
    else:
        ops.retain(gate_path, gate_receipt)
    # Verify the original local exported evidence again after remote retention.
    checked_inputs(args, ops)
    result = {"ok": True, "rid": rid, "run_id": run_id, "lease": cloud.id,
              "digest": bundle["digest"], "bytes": bundle["bytes"], "secured": True,
              "download_hash_verified": True, "gate_metadata": str(meta), "finished_at": time.time()}
    ops.retain(args.output / "result.json", result)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--trial", type=Path, required=True)
    parser.add_argument("--cloud-root", type=Path, default=REPO / ".runs/image-ab-cloud")
    parser.add_argument("--lease", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--devops", type=Path, default=Path.home() / "openswarm-cloud")
    parser.add_argument("--wait", type=int, default=600, choices=range(1, 1801), metavar="SECONDS")
    args = parser.parse_args()
    os.umask(0o077)
    ops = load_module("image_ab_ops", HERE / "ops.py")
    existed = args.output.exists()
    try:
        require(not existed, "output_already_exists_use_new_attempt")
        args.output.mkdir(parents=True, mode=0o700, exist_ok=False)
        result = execute(args, ops)
    except Exception as error:
        result = {"ok": False, "code": str(error) if isinstance(error, (Refused, ops.Refused))
                  else type(error).__name__,
                  "failed_at": time.time()}
        if not existed and args.output.is_dir() and not (args.output / "failure.json").exists():
            ops.retain(args.output / "failure.json", result)
        print(json.dumps(result))
        return 1
    print(json.dumps(result, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
