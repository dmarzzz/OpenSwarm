#!/usr/bin/env python3
"""Build this adapter outside src against a chosen canonical admission crate."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess

parser = argparse.ArgumentParser()
parser.add_argument("--repository", type=Path, required=True)
parser.add_argument("fixture_args", nargs=argparse.REMAINDER)
args = parser.parse_args()
root = Path(__file__).resolve().parents[2]
canonical = args.repository.resolve(strict=True)
build = root / ".build/native-fixture"
build.mkdir(parents=True, exist_ok=True)
manifest = (
    '[workspace]\n[package]\nname="openswarm-native-fixture"\nversion="0.0.0"\nedition="2024"\n'
    '[[bin]]\nname="openswarm-native-fixture"\npath='
    + json.dumps(str(Path(__file__).with_name("main.rs")))
    + "\n"
    '[dependencies]\nserde_json="1"\nopenswarm-admission={path='
    + json.dumps(str(canonical / "src/rust/crates/openswarm-admission"))
    + "}\n"
)
(build / "Cargo.toml").write_text(manifest)
if not (build / "Cargo.lock").exists():
    shutil.copyfile(canonical / "src/rust/Cargo.lock", build / "Cargo.lock")
env = os.environ.copy()
env["CARGO_TARGET_DIR"] = str(root / ".build/c13")
subprocess.run(
    [
        "cargo",
        "+1.94.1",
        "run",
        "--offline",
        "--quiet",
        "--manifest-path",
        str(build / "Cargo.toml"),
        "--",
        *args.fixture_args,
    ],
    env=env,
    check=True,
)
