"""Fetch only digest-pinned Prisma binaries during the image build."""

import gzip
import hashlib
import json
import platform
import sys
import urllib.request
from pathlib import Path

target = {"aarch64": "linux-arm64-openssl-3.0.x", "x86_64": "debian-openssl-3.0.x"}[
    platform.machine()
]
manifest = Path(sys.argv[1]) if len(sys.argv) > 1 else Path("/build/prisma/engines.json")
destination = Path(sys.argv[2]) if len(sys.argv) > 2 else Path("/opt/prisma")
for item in json.loads(manifest.read_text()):
    if item["platform"] != target:
        continue
    request = urllib.request.Request(item["url"], headers={"User-Agent": "curl/8.7.1"})
    raw = urllib.request.urlopen(request, timeout=60).read(64 << 20)
    if hashlib.sha256(raw).hexdigest() != item["sha256"]:
        raise SystemExit("Prisma engine checksum mismatch")
    output = destination / item["binary"]
    output.write_bytes(gzip.decompress(raw))
    output.chmod(0o755)
