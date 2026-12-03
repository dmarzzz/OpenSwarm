#!/usr/bin/env python3
"""Metadata-only helper quota repacking and local evidence validation.

Repack invokes only the frozen parent's native pack/verify commands. Collection
and validation read metadata; they never provision, connect, build or run guests.
"""
from __future__ import annotations

import argparse
import copy
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import time
import tomllib

SOURCE = "dcda490699ee2bcbcd812744ecb0b38a952005da"
PARENT_DIGEST = "7b39802d3f6d6d545672d804926ea27435ddb06b01973d70eff4e410ff205ea3"
POLICY_DIGEST = "a76d268106155aaab85f99f24459190d1a6ec6677807bd51e42002c1e240480d"
SCHEMA = "openswarm.helper-quota-repack.v1"
VARIANTS_SCHEMA = "openswarm.helper-quota.variants.v1"
QUOTAS = {"A": 50, "B": 100}
ARTIFACTS = {"openswarm", "lifecycle-helper", "witness", "kernel", "guest-image", "world-image",
             "firecracker", "jailer", "ip", "nanocodex"}
PARENT_REMOTE = f"/opt/openswarm-build/{SOURCE}/kit"
REMOTE = f"/opt/openswarm-build/{SOURCE}/helper-quota"
MAX_JSON = 1 << 20
STEPS = ("parent-verify", "pack", "output-verify")


class Refused(Exception):
    """A stable, non-secret diagnostic refusal."""


def require(value, reason):
    if not value:
        raise Refused(reason)


def regular(path, limit=None):
    path = Path(path).absolute()
    require(path.resolve() == path and stat.S_ISREG(path.lstat().st_mode), "metadata_not_regular")
    if limit is not None:
        require(path.stat().st_size <= limit, "metadata_bound")
    return path


def sha(path):
    path = regular(path)
    digest = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def pin(path):
    path = regular(path)
    return {"path": str(path), "sha256": sha(path)}


def read(path, expected=None):
    path = regular(path, MAX_JSON)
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

    return json.loads(raw, object_pairs_hook=unique, parse_constant=lambda _: require(False, "nonfinite_json"))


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
    require(value.get("declared_source_revision") == SOURCE, "source_revision")
    require(value.get("world_manifest") is None, "world_bound_kit")
    artifacts = value["artifacts"]
    require(set(artifacts) == set(value["registration_template"]["artifacts"]) == ARTIFACTS,
            "artifact_set")
    for name, item in artifacts.items():
        require(set(item) == {"sha256", "bytes", "executable"}
                and type(item["sha256"]) is str and re.fullmatch(r"[a-f0-9]{64}", item["sha256"])
                and type(item["bytes"]) is int and item["bytes"] > 0
                and type(item["executable"]) is bool, "artifact_pin")
        require(value["registration_template"]["artifacts"][name] == "/kit/artifacts/" + name,
                "template_artifact_path")
    return value


def identical(a, b):
    """JSON equality preserves scalar types; Python equates 1, True and 1.0."""
    return json.dumps(a, sort_keys=True, allow_nan=False) == json.dumps(b, sort_keys=True, allow_nan=False)


def pair(a, b):
    require(type(a["registration_template"]["caps"]["helper"]["cpu_quota_percent"]) is int
            and a["registration_template"]["caps"]["helper"]["cpu_quota_percent"] == QUOTAS["A"],
            "baseline_quota")
    require(type(b["registration_template"]["caps"]["helper"]["cpu_quota_percent"]) is int
            and b["registration_template"]["caps"]["helper"]["cpu_quota_percent"] == QUOTAS["B"],
            "treatment_quota")
    normalized = copy.deepcopy(b)
    normalized["registration_template"]["caps"]["helper"]["cpu_quota_percent"] = QUOTAS["A"]
    require(identical(a, normalized), "more_than_helper_quota_changed")
    require(set(a["artifacts"]) == ARTIFACTS, "artifact_set")
    return {"allowed_difference": "registration_template.caps.helper.cpu_quota_percent",
            "A": 50, "B": 100, "all_artifacts_identical": True, "binary_source_revision": SOURCE}


def policy_for(base, arm):
    require(arm in QUOTAS, "arm")
    cpu = base["services"]["helper"]["cpu"]
    require(cpu == {"quota_us": 50000, "period_us": 100000} and all(type(v) is int for v in cpu.values()),
            "baseline_policy_quota")
    value = copy.deepcopy(base)
    value["services"]["helper"]["cpu"]["quota_us"] = QUOTAS[arm] * 1000
    return value


def policy_pair(a, b):
    require(a["services"]["helper"]["cpu"] == {"quota_us": 50000, "period_us": 100000}, "baseline_policy_quota")
    cpu = b["services"]["helper"]["cpu"]
    require(cpu == {"quota_us": 100000, "period_us": 100000} and all(type(v) is int for v in cpu.values()), "treatment_policy_quota")
    require(identical(b, policy_for(a, "B")), "more_than_helper_policy_changed")
    return {"allowed_difference": "services.helper.cpu.quota_us", "A": 50000, "B": 100000, "period_us": 100000}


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
        for key, item in sorted(document.items()):
            if type(item) is not dict:
                lines.append(json.dumps(key) + " = " + scalar(item))
        lines.append("")
        for key, item in sorted(document.items()):
            if type(item) is dict:
                table(item, (*path, key))
    table(value, ())
    text = "\n".join(lines)
    require(tomllib.loads(text) == value, "template_roundtrip")
    return text.encode()


def input_bytes(parent, directory, arm):
    require(type(parent["registration_template"]["caps"]["helper"]["cpu_quota_percent"]) is int
            and parent["registration_template"]["caps"]["helper"]["cpu_quota_percent"] == 50, "baseline_quota")
    value = copy.deepcopy(parent["registration_template"])
    value["caps"]["helper"]["cpu_quota_percent"] = QUOTAS[arm]
    for name in value["artifacts"]:
        value["artifacts"][name] = str(directory / "artifacts" / name)
    return toml(value)


def commands(arm, digest):
    tool = PARENT_REMOTE + "/artifacts/openswarm"
    root = REMOTE + "/" + arm
    return {
        "parent-verify": [tool, "native", "kit", "verify", PARENT_REMOTE, "--digest", PARENT_DIGEST],
        "pack": [tool, "native", "kit", "pack", "--input", root + "/records/registration.toml",
                 "--source-revision", SOURCE, "--out", root + "/kit"],
        "output-verify": [tool, "native", "kit", "verify", root + "/kit", "--digest", digest],
    }


def execute(records, name, command):
    write_new(records / f"{name}.intent.json", {"argv": command})
    started = time.monotonic_ns()
    with (records / f"{name}.stdout").open("xb") as stdout, (records / f"{name}.stderr").open("xb") as stderr:
        result = subprocess.run(command, stdout=stdout, stderr=stderr, timeout=600, check=False)
    write_new(records / f"{name}.json", {"exit": result.returncode, "elapsed_ns": time.monotonic_ns() - started})
    require(result.returncode == 0, f"{name}_failed")
    require(all((records / (name + suffix)).stat().st_size <= MAX_JSON for suffix in (".stdout", ".stderr")),
            "command_output_bound")


def repack(args):
    require(args.arm in QUOTAS, "arm")
    parent_dir, output, records = args.parent.absolute(), args.out.absolute(), args.records.absolute()
    require(all(p.resolve() == p for p in (parent_dir, output, records)), "symlink_path")
    require(str(parent_dir) == PARENT_REMOTE and str(output) == REMOTE + "/" + args.arm + "/kit"
            and str(records) == REMOTE + "/" + args.arm + "/records", "repack_namespace")
    require(not output.exists() and not records.exists(), "output_already_exists")
    require(args.parent_digest == PARENT_DIGEST, "parent_digest")
    parent = manifest(parent_dir / "kit.json", PARENT_DIGEST)
    base_policy = read(args.policy, POLICY_DIGEST)
    tool = parent_dir / "artifacts/openswarm"
    require(tool.is_file() and not tool.is_symlink() and sha(tool) == parent["artifacts"]["openswarm"]["sha256"],
            "packer_digest_mismatch")
    records.mkdir(mode=0o700)
    template = records / "registration.toml"
    write_new(template, input_bytes(parent, parent_dir, args.arm))
    write_new(records / "baseline-policy.json", Path(args.policy).read_bytes())
    write_new(records / "policy.json", policy_for(base_policy, args.arm))
    provenance = {"schema": SCHEMA, "status": "started", "arm": args.arm,
                  "parent_manifest": pin(parent_dir / "kit.json"), "template": pin(template), "tool": pin(tool),
                  "baseline_policy": pin(records / "baseline-policy.json"), "policy": pin(records / "policy.json"),
                  "script": pin(__file__), "binary_source_revision": SOURCE, "output": str(output)}
    write_new(records / "intent.json", provenance)
    for name in STEPS[:2]:
        execute(records, name, commands(args.arm, "unused")[name])
    digest = sha(regular(output / "kit.json", MAX_JSON))
    variant = manifest(output / "kit.json", digest)
    if args.arm == "A":
        require(identical(parent, variant), "baseline_repack_changed")
    else:
        pair(parent, variant)
    execute(records, "output-verify", commands(args.arm, digest)["output-verify"])
    for key, path in [("parent_manifest", parent_dir / "kit.json"), ("template", template), ("tool", tool),
                      ("baseline_policy", records / "baseline-policy.json"), ("policy", records / "policy.json"),
                      ("script", Path(__file__))]:
        require(pin(path) == provenance[key], "input_changed")
    steps = {name: {suffix: pin(records / (name + suffix)) for suffix in
                   (".intent.json", ".json", ".stdout", ".stderr")} for name in STEPS}
    receipt = {**provenance, "status": "verified", "intent": pin(records / "intent.json"),
               "output_manifest": pin(output / "kit.json"), "steps": steps,
               "native_verification": ["parent-verify", "output-verify"]}
    write_new(records / "receipt.json", receipt)
    return receipt


def checked_pin(value):
    require(type(value) is dict and set(value) == {"path", "sha256"}, "pin_shape")
    regular(value["path"], MAX_JSON)
    require(pin(value["path"]) == value, "pin_changed")
    return Path(value["path"])


def parent_input(path):
    receipt = read(path)
    require(receipt["commit"] == SOURCE and receipt["kit_digest"] == PARENT_DIGEST
            and receipt["kit_on_host"] == PARENT_REMOTE, "parent_build_binding")
    manifest_path = Path(receipt["kit"]) / "kit.json"
    return manifest_path, manifest(manifest_path, PARENT_DIGEST)


def variant(directory, arm, parent):
    directory = Path(directory).absolute()
    records = directory / "records"
    path = directory / "kit/kit.json"
    digest = sha(regular(path, MAX_JSON))
    value = manifest(path, digest)
    if arm == "A":
        require(identical(parent, value), "baseline_repack_changed")
    else:
        pair(parent, value)
    receipt = read(records / "receipt.json")
    remote = REMOTE + "/" + arm
    require(receipt["schema"] == SCHEMA and receipt["status"] == "verified" and receipt["arm"] == arm
            and receipt["binary_source_revision"] == SOURCE and receipt["output"] == remote + "/kit",
            "repack_binding")
    require(receipt["parent_manifest"] == {"path": PARENT_REMOTE + "/kit.json", "sha256": PARENT_DIGEST}
            and receipt["tool"] == {"path": PARENT_REMOTE + "/artifacts/openswarm",
                                    "sha256": parent["artifacts"]["openswarm"]["sha256"]}
            and receipt["script"]["sha256"] == sha(__file__), "repack_parent_or_tool")
    bindings = {"template": "registration.toml", "baseline_policy": "baseline-policy.json",
                "policy": "policy.json", "intent": "intent.json"}
    for key, name in bindings.items():
        regular(records / name, MAX_JSON)
        require(receipt[key] == {"path": remote + "/records/" + name, "sha256": sha(records / name)},
                "repack_input_changed")
    intent = read(records / "intent.json")
    require(intent == {k: ("started" if k == "status" else receipt[k]) for k in intent}
            and set(intent) == {"schema", "status", "arm", "parent_manifest", "template", "tool", "baseline_policy",
                                "policy", "script", "binary_source_revision", "output"}, "repack_intent_changed")
    require(receipt["output_manifest"] == {"path": remote + "/kit/kit.json", "sha256": digest}, "repack_output_changed")
    require((records / "registration.toml").read_bytes() == input_bytes(parent, Path(PARENT_REMOTE), arm),
            "registration_input_changed")
    base_policy = read(records / "baseline-policy.json", POLICY_DIGEST)
    policy = read(records / "policy.json")
    require(identical(policy, policy_for(base_policy, arm)), "policy_changed")
    require(set(receipt["steps"]) == set(STEPS)
            and receipt["native_verification"] == ["parent-verify", "output-verify"], "native_verification_missing")
    for name in STEPS:
        require(set(receipt["steps"][name]) == {".intent.json", ".json", ".stdout", ".stderr"}, "native_step_files")
        for suffix, item in receipt["steps"][name].items():
            file = regular(records / (name + suffix), MAX_JSON)
            require(file.stat().st_size <= MAX_JSON and item == {"path": remote + "/records/" + name + suffix,
                                                                "sha256": sha(file)}, "native_step_changed")
        require(read(records / (name + ".intent.json")) == {"argv": commands(arm, digest)[name]}, "native_command_changed")
        result = read(records / (name + ".json"))
        require(type(result["exit"]) is int and result["exit"] == 0 and type(result["elapsed_ns"]) is int
                and result["elapsed_ns"] >= 0, "native_step_failed")
        if name != "pack":
            expected_digest = PARENT_DIGEST if name == "parent-verify" else digest
            require(read(records / (name + ".stdout")) == {"verified": True, "kit_digest": expected_digest,
                                                          "artifacts": 10}, "native_verification_readback")
    return {"source_commit": SOURCE, "kit_digest": digest, "kit": str(directory / "kit"),
            "kit_on_host": remote + "/kit", "artifacts": value["artifacts"], "quota_percent": QUOTAS[arm],
            "policy": pin(records / "policy.json"), "repack_receipt": pin(records / "receipt.json")}


def validate_variants(path, expected_digest=None):
    value = read(path, expected_digest)
    require(set(value) == {"schema", "native_source", "parent_build_receipt", "parent_manifest", "baseline_policy", "repacker", "arms"}
            and value["schema"] == VARIANTS_SCHEMA and value["native_source"] == SOURCE
            and set(value["arms"]) == {"A", "B"}, "variants_schema")
    parent_path, parent = parent_input(checked_pin(value["parent_build_receipt"]))
    require(value["parent_manifest"] == pin(parent_path) and checked_pin(value["repacker"]) == Path(__file__).resolve(),
            "variants_parent_or_repacker")
    checked_pin(value["baseline_policy"])
    require(value["baseline_policy"]["sha256"] == POLICY_DIGEST, "baseline_policy_changed")
    for arm, item in value["arms"].items():
        require(item == variant(Path(item["kit"]).parent, arm, parent), "variant_changed")
    pair(manifest(Path(value["arms"]["A"]["kit"]) / "kit.json", value["arms"]["A"]["kit_digest"]),
         manifest(Path(value["arms"]["B"]["kit"]) / "kit.json", value["arms"]["B"]["kit_digest"]))
    policy_pair(read(value["arms"]["A"]["policy"]["path"]), read(value["arms"]["B"]["policy"]["path"]))
    return value


def collect(args):
    parent_path, parent = parent_input(args.parent_receipt)
    arms = {arm: variant(getattr(args, arm.lower()), arm, parent) for arm in QUOTAS}
    value = {"schema": VARIANTS_SCHEMA, "native_source": SOURCE, "parent_build_receipt": pin(args.parent_receipt),
             "parent_manifest": pin(parent_path), "repacker": pin(__file__),
             "baseline_policy": pin(Path(args.a) / "records/baseline-policy.json"), "arms": arms}
    # Validate both complete inputs before the exclusive collection file is published.
    policy_pair(read(arms["A"]["policy"]["path"]), read(arms["B"]["policy"]["path"]))
    write_new(args.out, value)
    return validate_variants(args.out)


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    commands_parser = parser.add_subparsers(dest="command", required=True)
    command = commands_parser.add_parser("repack")
    for name in ("parent", "out", "records", "policy"):
        command.add_argument("--" + name, type=Path, required=True)
    command.add_argument("--parent-digest", required=True)
    command.add_argument("--arm", choices=QUOTAS, required=True)
    command = commands_parser.add_parser("collect")
    for name in ("parent-receipt", "a", "b", "out"):
        command.add_argument("--" + name, type=Path, required=True)
    command = commands_parser.add_parser("validate")
    command.add_argument("--variants", type=Path, required=True)
    command.add_argument("--digest")
    args = parser.parse_args()
    try:
        result = repack(args) if args.command == "repack" else collect(args) if args.command == "collect" else validate_variants(args.variants, args.digest)
        print(json.dumps(result))
    except (Refused, OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        print(json.dumps({"ok": False, "error": str(error) if isinstance(error, Refused) else type(error).__name__}))
        raise SystemExit(1) from None


if __name__ == "__main__":
    main()
