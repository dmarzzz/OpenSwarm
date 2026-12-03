#!/usr/bin/env python3
"""Stage the ADR-pinned world-image interpreter as openswarm-build; execute no guest code."""

import datetime
import hashlib
import json
import os
from pathlib import Path
import pwd
import tarfile
import urllib.parse
import urllib.request

NAME = "cpython-3.12.13+20260807-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz"
BASE = "https://github.com/astral-sh/python-build-standalone/releases/download/20260807/"
ARCHIVE_SHA = "506191be3ee7bd190a8834dcdc1b3bc70aab50608deccc711935aa007239cabd"
ARCHIVE_BYTES = 34_163_738
PYTHON_SHA = "021044895e95be79dc2f110367607e684119afbc8ce75f6f0eec94844e0acec7"
ROOT = Path("/opt/openswarm-rust/build/world-python")
if os.geteuid() == 0 or pwd.getpwuid(os.geteuid()).pw_name != "openswarm-build":
    raise SystemExit("run only as the nonroot openswarm-build user")
ROOT.mkdir(mode=0o750, parents=False, exist_ok=True)
if ROOT.is_symlink() or ROOT.stat().st_uid != os.geteuid():
    raise SystemExit("build input directory ownership mismatch")


def digest(path):
    sha = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            sha.update(chunk)
    return sha.hexdigest()


with urllib.request.urlopen(BASE + "SHA256SUMS", timeout=30) as response:
    sums = response.read((1 << 20) + 1)
if len(sums) > 1 << 20:
    raise SystemExit("published checksum document exceeds 1 MiB")
lines = [line.split() for line in sums.decode("ascii").splitlines()]
matches = [fields[0] for fields in lines if len(fields) == 2 and fields[1].lstrip("*") == NAME]
if matches != [ARCHIVE_SHA]:
    raise SystemExit("published checksum does not exactly match the approved archive")
archive = ROOT / NAME
if not archive.exists():
    partial = ROOT / (NAME + ".part")
    with partial.open("xb") as out:
        with urllib.request.urlopen(BASE + urllib.parse.quote(NAME), timeout=30) as response:
            total = 0
            while chunk := response.read(1 << 20):
                total += len(chunk)
                if total > ARCHIVE_BYTES:
                    raise SystemExit("archive exceeded its registered byte length")
                out.write(chunk)
        out.flush()
        os.fsync(out.fileno())
    if partial.stat().st_size != ARCHIVE_BYTES or digest(partial) != ARCHIVE_SHA:
        raise SystemExit("downloaded archive differs from registered bytes/hash")
    partial.chmod(0o444)
    partial.rename(archive)
if (
    archive.is_symlink()
    or archive.stat().st_size != ARCHIVE_BYTES
    or digest(archive) != ARCHIVE_SHA
):
    raise SystemExit("existing archive differs from approved bytes/hash")
extracted = ROOT / "extracted"
if not extracted.exists():
    temporary = ROOT / ("extract-" + str(os.getpid()))
    temporary.mkdir(mode=0o750)
    with tarfile.open(archive, "r:gz") as stream:
        stream.extractall(temporary, filter="data")
    temporary.rename(extracted)
python = extracted / "python/bin/python3.12"
if python.is_symlink() or digest(python) != PYTHON_SHA:
    raise SystemExit("extracted interpreter does not match approved executable hash")
receipt = {
    "observed_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
    "uid": os.geteuid(),
    "archive": str(archive),
    "archive_bytes": ARCHIVE_BYTES,
    "archive_sha256": ARCHIVE_SHA,
    "published_sums_sha256": hashlib.sha256(sums).hexdigest(),
    "python": str(python),
    "python_sha256": PYTHON_SHA,
    "guest_code_executed": False,
}
(ROOT / "SHA256SUMS").write_bytes(sums)
(ROOT / "preparation-receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
print(json.dumps(receipt, indent=2))
