#!/usr/bin/env python3
"""Replace only agent-image pins in an operator artifact document; no host actions."""

import argparse
import json
from pathlib import Path
import re

parser = argparse.ArgumentParser()
parser.add_argument("infrastructure", type=Path)
parser.add_argument("image_pins", type=Path)
parser.add_argument("output", type=Path)
args = parser.parse_args()
artifacts = json.loads(args.infrastructure.read_text())
pins = json.loads(args.image_pins.read_text())
if (
    pins["rootfs_uid"] != 0
    or pins["rootfs_nlink"] != 1
    or pins["rootfs_mode"] != "0o444"
    or not isinstance(pins["rootfs_bytes"], int)
    or pins["rootfs_bytes"] <= 0
    or not Path(pins["rootfs_path"]).is_absolute()
    or Path(pins["rootfs_path"]).name != pins["rootfs_file"]
):
    raise ValueError("root-owned flat immutable image receipt required")
for key in ["rootfs_sha256", "launches_digest"]:
    if not re.fullmatch(r"[0-9a-f]{64}", pins[key]):
        raise ValueError("exact lowercase sha256 required: " + key)
artifacts["guest-image"] = {
    "path": pins["rootfs_path"],
    "bytes": pins["rootfs_bytes"],
    "sha256": pins["rootfs_sha256"],
    "uid": pins["rootfs_uid"],
    "mode": pins["rootfs_mode"],
    "nlink": pins["rootfs_nlink"],
}
for key in ["launches_digest", "source_commit", "image_manifest_digest"]:
    artifacts[key] = pins[key]
artifacts["diagnostic_only"] = True
args.output.write_text(json.dumps(artifacts, indent=2) + "\n")
