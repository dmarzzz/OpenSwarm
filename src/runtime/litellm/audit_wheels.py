"""Inventory wheel contents before importing anything from the proxy closure."""

import hashlib
import json
import sys
import zipfile
from pathlib import Path

root = Path(sys.argv[1])
inventory = []
for path in sorted(root.glob("*.whl")):
    with zipfile.ZipFile(path) as wheel:
        names = wheel.namelist()
        forbidden = [n for n in names if n.endswith(".pth") or n.startswith(
            ("enterprise/", "litellm_enterprise/"))]
        if "enterprise" in path.name.lower() or forbidden:
            raise SystemExit(f"Forbidden executable startup/enterprise content: {path.name}")
        inventory.append({"wheel": path.name, "bytes": path.stat().st_size,
                          "expanded_bytes": sum(x.file_size for x in wheel.infolist()),
                          "sha256": hashlib.sha256(path.read_bytes()).hexdigest()})
if not inventory:
    raise SystemExit("No wheels to audit")
print(json.dumps(inventory, indent=2))
