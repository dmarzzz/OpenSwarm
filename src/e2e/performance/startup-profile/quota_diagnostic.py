#!/usr/bin/env python3
"""Draft quota-only follow-up tools. No SSH, provisioning, workload or image build.

`repack` is local to an explicitly selected build host and invokes the parent's
pinned native packer. It is not run by tests or by importing this module.
"""
from __future__ import annotations

import argparse
import copy
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import time
import tomllib

SCHEMA = "openswarm.world-quota-repack.v1"
QUOTAS = {"A": "50000 100000", "B": "100000 100000"}
MAX_JSON = 1 << 20


class Refused(Exception):
    """A stable, non-secret diagnostic refusal."""


def require(value, reason):
    if not value:
        raise Refused(reason)


def sha(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def pin(path):
    path = Path(path).resolve()
    return {"path": str(path), "sha256": sha(path)}


def read(path, expected=None):
    path = Path(path)
    require(path.is_file() and not path.is_symlink(), "metadata_not_regular")
    with path.open("rb") as stream:
        raw = stream.read(MAX_JSON + 1)
    require(len(raw) <= MAX_JSON, "metadata_bound")
    if expected is not None:
        require(re.fullmatch(r"[a-f0-9]{64}", expected) is not None, "invalid_digest")
        require(hashlib.sha256(raw).hexdigest() == expected, "metadata_digest_mismatch")

    def unique(pairs):
        value = {}
        for key, item in pairs:
            require(key not in value, "duplicate_key")
            value[key] = item
        return value

    return json.loads(raw, object_pairs_hook=unique)


def write_new(path, value):
    data = value if isinstance(value, bytes) else (json.dumps(value, indent=2, sort_keys=True) + "\n").encode()
    fd = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "wb") as stream:
        stream.write(data)
        stream.flush()
        os.fsync(stream.fileno())


def manifest(path, expected):
    value = read(path, expected)
    require(value.get("schema") == "openswarm.native-kit.v1", "kit_schema")
    require(re.fullmatch(r"[a-f0-9]{40}", value.get("declared_source_revision", "")) is not None,
            "source_revision")
    require(value.get("world_manifest") is None, "world_bound_kit")
    artifacts = value["artifacts"]
    require(set(artifacts) == set(value["registration_template"]["artifacts"]), "artifact_set")
    require({"openswarm", "lifecycle-helper", "witness", "kernel", "guest-image", "world-image"} <= set(artifacts),
            "artifact_missing")
    for name, item in artifacts.items():
        require(re.fullmatch(r"[a-z][a-z0-9-]{0,63}", name) is not None, "artifact_name")
        require(re.fullmatch(r"[a-f0-9]{64}", item["sha256"]) is not None
                and type(item["bytes"]) is int and item["bytes"] > 0
                and type(item["executable"]) is bool, "artifact_pin")
    return value


def pair(a, b):
    """All manifest fields, including binary-source declaration, differ in exactly one leaf."""
    require(a["registration_template"]["world_limits"]["cpu_quota"] == QUOTAS["A"], "baseline_quota")
    require(b["registration_template"]["world_limits"]["cpu_quota"] == QUOTAS["B"], "treatment_quota")
    normalized = copy.deepcopy(b)
    normalized["registration_template"]["world_limits"]["cpu_quota"] = QUOTAS["A"]
    require(a == normalized, "more_than_world_quota_changed")
    return {"allowed_difference": "registration_template.world_limits.cpu_quota",
            "A": QUOTAS["A"], "B": QUOTAS["B"], "all_artifacts_identical": True,
            "binary_source_revision": a["declared_source_revision"]}


def toml(value):
    """Emit only the current registration template's bounded JSON-like TOML subset."""
    def scalar(item):
        if type(item) is str:
            return json.dumps(item, ensure_ascii=True)
        if type(item) is bool:
            return "true" if item else "false"
        if type(item) is int:
            return str(item)
        if type(item) is list:
            return "[" + ", ".join(scalar(x) for x in item) + "]"
        raise Refused("unsupported_template_value")

    lines = []

    def table(document, path):
        require(type(document) is dict, "template_not_table")
        if path:
            lines.append("[" + ".".join(json.dumps(k) for k in path) + "]")
        for key, item in document.items():
            if type(item) is not dict:
                lines.append(json.dumps(key) + " = " + scalar(item))
        lines.append("")
        for key, item in document.items():
            if type(item) is dict:
                table(item, (*path, key))
    table(value, ())
    text = "\n".join(lines)
    require(tomllib.loads(text) == value, "template_roundtrip")
    return text.encode()


def input_bytes(parent, directory, arm="B"):
    require(parent["registration_template"]["world_limits"]["cpu_quota"] == QUOTAS["A"], "baseline_quota")
    value = copy.deepcopy(parent["registration_template"])
    value["world_limits"]["cpu_quota"] = QUOTAS[arm]
    for name in value["artifacts"]:
        value["artifacts"][name] = str(directory / "artifacts" / name)
    return toml(value)


def repack(args):
    parent_dir, output, records = args.parent.resolve(), args.out.resolve(), args.records.resolve()
    require(not output.exists() and not records.exists(), "output_already_exists")
    require(output != records and not output.is_relative_to(parent_dir) and not records.is_relative_to(parent_dir),
            "output_overlaps_parent")
    parent = manifest(parent_dir / "kit.json", args.parent_digest)
    tool = parent_dir / "artifacts/openswarm"
    require(tool.is_file() and not tool.is_symlink() and sha(tool) == parent["artifacts"]["openswarm"]["sha256"],
            "packer_digest_mismatch")
    records.mkdir(mode=0o700)
    template = records / "registration.toml"
    write_new(template, input_bytes(parent, parent_dir, args.arm))
    provenance = {"schema": SCHEMA, "status": "started", "parent_manifest": pin(parent_dir / "kit.json"),
                  "template": pin(template), "tool": pin(tool), "script": pin(__file__),
                  "binary_source_revision": parent["declared_source_revision"], "output": str(output), "arm": args.arm,
                  "meaning": "Same parent binaries and images, repacked with the world quota only; no rebuild"}
    write_new(records / "intent.json", provenance)
    commands = [
        ("parent-verify", [str(tool), "native", "kit", "verify", str(parent_dir), "--digest", args.parent_digest]),
        ("pack", [str(tool), "native", "kit", "pack", "--input", str(template), "--source-revision",
                  parent["declared_source_revision"], "--out", str(output)]),
    ]
    for name, command in commands:
        execute(records, name, command)
    output_digest = sha(output / "kit.json")
    treatment = manifest(output / "kit.json", output_digest)
    if args.arm == "A":
        require(parent == treatment, "baseline_repack_changed")
        proof = {"allowed_difference": None, "all_artifacts_identical": True}
    else:
        proof = pair(parent, treatment)
    execute(records, "output-verify", [str(tool), "native", "kit", "verify", str(output), "--digest", output_digest])
    require(pin(parent_dir / "kit.json") == provenance["parent_manifest"]
            and pin(template) == provenance["template"] and pin(tool) == provenance["tool"], "input_changed")
    receipt = {**provenance, "status": "verified", "output_manifest": pin(output / "kit.json"),
               "pair": proof, "native_verification": ["parent-verify", "output-verify"]}
    write_new(records / "receipt.json", receipt)
    return receipt


def execute(records, name, command):
    write_new(records / f"{name}.intent.json", {"argv": command})
    started = time.monotonic_ns()
    with (records / f"{name}.stdout").open("xb") as stdout, (records / f"{name}.stderr").open("xb") as stderr:
        result = subprocess.run(command, stdout=stdout, stderr=stderr, timeout=600, check=False)
    write_new(records / f"{name}.json", {"exit": result.returncode, "elapsed_ns": time.monotonic_ns() - started})
    require(result.returncode == 0, f"{name}_failed")


def validate_readbacks(helper, receipts, quota, run_id):
    """Supplement native acceptance; never substitute for replay, STOP or full-chain verification."""
    require(quota in QUOTAS.values(), "unsupported_quota")
    require(helper["run"] == run_id, "helper_run")
    limits = helper["admission"]["world_limits"]
    require(limits["cpu_max"] == {"quota_us": int(quota.split()[0]), "period_us": 100000}
            and limits["expected_readback"]["cpu_max"] == quota, "admitted_quota")
    expected = {"live_world": "world", "replay_world": "world-replay"}
    worlds = [row for row in helper["recipes"] if row["role"] in expected]
    require(len(worlds) == 2 and {r["role"]: r["participant"] for r in worlds} == expected, "world_roles")
    require(all(r["settings"]["cpu_quota"] == quota for r in worlds), "guest_process_quota")
    seen = {}
    for receipt in receipts:
        require(receipt["run"] == run_id, "receipt_run")
        status = receipt["status"]
        startup = receipt.get("startup")
        if status["role"] not in expected or startup is None:
            continue
        require(status["role"] not in seen, "duplicate_world_startup")
        require(status["failure"] is None and startup["admitted"]["cgroup"]["cpu_max"] == quota,
                "world_vm_readback")
        seen[status["role"]] = {"handle": status["handle"], "cpu_max": quota}
    require(set(seen) == set(expected), "world_startup_missing")
    require(seen["live_world"]["handle"] != seen["replay_world"]["handle"], "world_handle_reused")
    return {"run_id": run_id, "quota": quota, "registered_guest_process_quota": quota,
            "admitted_world_vm_quota": quota, "root_vm_readbacks": seen,
            "limitation": "Guest inner cgroup is registered configuration, not a new independent guest readback"}


def audit_export(args):
    require(re.fullmatch(r"imgab[0-9]+[ab]", args.run_id) is not None, "run_id")
    source = args.repo.resolve() / "src/e2e/performance/image-verification-ab/analyze.py"
    spec = importlib.util.spec_from_file_location("quota_export_reader", source)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    reader = module.Reader(args.export, args.manifest_sha256)
    require(reader.manifest["run_id"] == args.run_id and reader.manifest["execution"]["ok"] is True
            and reader.manifest["verify_native"]["ran"] is True and reader.manifest["verify_native"]["exit"] == 0
            and reader.manifest["host_cleanup_ok"] is True and reader.manifest["missing_paths"] == []
            and reader.manifest["service_stop_exit"] == reader.manifest["host_cleanup_exit"] == 0,
            "unaccepted_export")
    prefix = f"tree/var/lib/openswarm/{args.run_id}/evidence/receipts/event-"
    names = sorted(n for n in reader.manifest["files"] if n.startswith(prefix) and n.endswith(".json"))
    result = validate_readbacks(reader.read(f"tree/etc/openswarm/deployments/{args.run_id}/helper.json"),
                                [reader.read(n) for n in names], QUOTAS[args.arm], args.run_id)
    reader.finish()
    result.update(schema="openswarm.world-quota-readback.v1", status="checked", sources=reader.sources,
                  reader=pin(source), manifest_sha256=args.manifest_sha256, performance_acceptance=False)
    write_new(args.out, result)
    return result


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    subs = parser.add_subparsers(dest="command", required=True)
    command = subs.add_parser("repack")
    for name in ("parent", "out", "records"):
        command.add_argument("--" + name, type=Path, required=True)
    command.add_argument("--parent-digest", required=True)
    command.add_argument("--arm", choices=QUOTAS, required=True)
    command = subs.add_parser("validate-pair")
    for arm in ("a", "b"):
        command.add_argument("--" + arm, type=Path, required=True)
        command.add_argument("--" + arm + "-digest", required=True)
    command = subs.add_parser("audit-export")
    for name in ("repo", "export", "out"):
        command.add_argument("--" + name, type=Path, required=True)
    command.add_argument("--manifest-sha256", required=True)
    command.add_argument("--run-id", required=True)
    command.add_argument("--arm", choices=QUOTAS, required=True)
    args = parser.parse_args()
    if args.command == "repack":
        value = repack(args)
    elif args.command == "audit-export":
        value = audit_export(args)
    else:
        value = pair(manifest(args.a, args.a_digest), manifest(args.b, args.b_digest))
    print(json.dumps(value))


if __name__ == "__main__":
    main()
