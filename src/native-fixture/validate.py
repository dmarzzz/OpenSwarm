#!/usr/bin/env python3
"""Compile typed diagnostics from explicit existing libraries; never start a guest."""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess

parser = argparse.ArgumentParser()
parser.add_argument("--repository", type=Path, required=True)
parser.add_argument("--helper-revision", required=True)
parser.add_argument("--guest-revision", required=True)
parser.add_argument("--dependency-dir", type=Path, required=True)
parser.add_argument("--lifecycle-rlib", required=True)
parser.add_argument("--serde-json-rlib", required=True)
parser.add_argument("--proto-rlib", required=True)
parser.add_argument("--plans", type=Path, required=True)
parser.add_argument("--output", type=Path, required=True)
parser.add_argument(
    "--run-suffix", help="1..16 ASCII letters/digits/_/-; fresh namespace for a new attempt"
)
mode = parser.add_mutually_exclusive_group()
mode.add_argument("--serial-starts", action="store_true", help="start one diagnostic guest at a time")
mode.add_argument("--fault-probe", action="store_true", help="three-agent120s fault diagnostic")
args = parser.parse_args()
if (args.serial_starts or args.fault_probe) and args.run_suffix is None:
    parser.error("diagnostic override requires a fresh --run-suffix")
root = Path(__file__).resolve().parents[2]
source = Path(__file__).resolve().parent
build = root / ".build/native-fixture"
build.mkdir(parents=True, exist_ok=True)
if args.output.exists() and any(args.output.iterdir()):
    raise ValueError("output directory must be empty; preserve every registration attempt")
args.output.mkdir(parents=True, exist_ok=True)


def digest(path):
    value = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            value.update(chunk)
    return value.hexdigest()


def revision(value):
    return subprocess.check_output(
        ["git", "-C", str(args.repository), "rev-parse", "--verify", value + "^{commit}"],
        text=True,
    ).strip()


helper = revision(args.helper_revision)
guest = revision(args.guest_revision)
libraries = {
    "openswarm_lifecycle": args.dependency_dir / args.lifecycle_rlib,
    "serde_json": args.dependency_dir / args.serde_json_rlib,
    "openswarm_proto": args.dependency_dir / args.proto_rlib,
}
receipt = {
    "helper_revision": helper,
    "guest_revision": guest,
    "libraries": {str(path): digest(path) for path in libraries.values()},
    "provenance_note": "Caller must supply libraries from a confirmed build of helper_revision.",
    "commands": [],
}


def compile_file(path, binary, crates):
    command = [
        "rustup",
        "run",
        "1.94.1",
        "rustc",
        "--edition=2024",
        str(path),
        "-L",
        "dependency=" + str(args.dependency_dir),
    ]
    for crate in crates:
        command.extend(["--extern", crate + "=" + str(libraries[crate])])
    command.extend(["-o", str(binary)])
    subprocess.run(command, check=True)
    receipt["commands"].append(command)


compile_file(source / "config.rs", build / "config", ["openswarm_lifecycle", "serde_json"])
settings = subprocess.check_output(
    [
        "git",
        "-C",
        str(args.repository),
        "show",
        guest + ":src/rust/guest/swarm-init/src/settings.rs",
    ]
)
settings_path = build / "image-settings.rs"
settings_path.write_bytes(settings)
receipt["guest_settings_sha256"] = hashlib.sha256(settings).hexdigest()
wrapper = build / "settings-check-wrapper.rs"
wrapper.write_text(
    "#[allow(dead_code)]\n#[path="
    + json.dumps(str(settings_path))
    + "]\nmod settings;\n"
    + "include!("
    + json.dumps(str(source / "settings_check.rs"))
    + ");\n"
)
compile_file(wrapper, build / "settings-check", ["openswarm_proto", "serde_json"])
plans = json.loads(args.plans.read_text())
if revision(plans["artifacts"]["source_commit"]) != guest:
    raise ValueError("guest settings revision differs from image source receipt")
artifacts = args.output / "artifacts.json"
artifacts.write_text(json.dumps(plans["artifacts"], indent=2) + "\n")
for plan in plans["plans"]:
    count = plan["admission"]["counts"]
    if count["agents"] not in (1, 3, 50) or count["live_world_guests"] or count["replay_world_guests"]:
        continue
    if args.fault_probe and count["agents"] != 3:
        continue
    admission = args.output / (plan["name"] + "-admission.json")
    admission.write_text(json.dumps(plan["admission"], indent=2) + "\n")
    config = args.output / ("diag" + str(count["agents"]) + "-typed-config.json")
    command = [str(build / "config"), str(admission), str(artifacts)]
    if args.run_suffix is not None:
        command.append(args.run_suffix)
    if args.serial_starts:
        command.append("--serial-starts")
    if args.fault_probe:
        command.append("--fault-probe")
    config.write_bytes(subprocess.check_output(command))
    typed = json.loads(config.read_text())
    if not typed["typed_validation_passed"]:
        raise RuntimeError(typed["validation_error"])
    checks = subprocess.check_output([str(build / "settings-check"), str(config)])
    config.with_name(config.stem + "-settings-check.json").write_bytes(checks)
    print(config, typed["config_digest"])
(args.output / "build-receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
