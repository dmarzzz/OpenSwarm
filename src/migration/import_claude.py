"""Import a reviewed Git snapshot, without activating upstream repo policy.

The manifest describes original imported bytes. Later adaptations do not rewrite
that provenance. This command refuses an existing destination or manifest.
"""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path, PurePosixPath
import shutil
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]
PIN = "146fd68fe3ccb7b07bfd5cb4513556a89a314616"
PREFIXES = ("bin/", "crates/", "guest/", "py/", "examples/", "tests/", "docs/", "assets/")
FILES = {
    "Cargo.toml", "Cargo.lock", "pyproject.toml", "uv.lock", "rust-toolchain.toml",
    "rustfmt.toml", "deny.toml", "typos.toml", "justfile", ".config/nextest.toml",
    "scripts/build-guest.sh", "scripts/build-rootfs.sh", "scripts/gen-py-printable.py",
    "README.md", "CONTRIBUTING.md", "SECURITY.md", "CHANGELOG.md", "CODE_OF_CONDUCT.md",
}


def git(source: Path, *args: str) -> bytes:
    return subprocess.check_output(["git", "-C", str(source), *args])


def snapshot(source: Path, revision: str) -> tuple[str, list[dict]]:
    commit = git(source, "rev-parse", "--verify", f"{revision}^{{commit}}").decode().strip()
    if commit != PIN:
        raise ValueError("only the reviewed full donor commit is admitted")
    tree = git(source, "rev-parse", f"{commit}^{{tree}}").decode().strip()
    entries = []
    for raw in git(source, "ls-tree", "-rz", "--full-tree", commit).split(b"\0"):
        if not raw:
            continue
        meta, name = raw.split(b"\t", 1)
        path = name.decode("utf-8")
        if not (path in FILES or path.startswith(PREFIXES)):
            continue
        mode, kind, blob = meta.decode().split()
        parts = PurePosixPath(path).parts
        if mode not in {"100644", "100755"} or kind != "blob":
            raise ValueError(f"selected source is not a regular file: {path}")
        if not parts or path.startswith("/") or any(p in {".", "..", ".git"} for p in parts):
            raise ValueError(f"unsafe source path: {path}")
        data = git(source, "cat-file", "blob", blob)
        if len(data) > 16 * 1024 * 1024:
            raise ValueError(f"unexpectedly large source file: {path}")
        entries.append({"source": path, "destination": f"src/rust/{path}",
                        "blob": blob, "mode": mode, "sha256": hashlib.sha256(data).hexdigest(),
                        "size": len(data), "data": data})
    if not entries or sum(e["size"] for e in entries) > 64 * 1024 * 1024:
        raise ValueError("empty or oversized source snapshot")
    return tree, entries


def run(source: Path, destination_root: Path = ROOT) -> dict:
    destination = destination_root / "src/rust"
    manifest = destination_root / "src/docs/imports/claude.json"
    if destination.exists() or destination.is_symlink() or manifest.exists() or manifest.is_symlink():
        raise FileExistsError("refusing to overwrite an import or its provenance")
    tree, entries = snapshot(source, PIN)
    destination.parent.mkdir(parents=True, exist_ok=True)
    manifest.parent.mkdir(parents=True, exist_ok=True)
    staging = Path(tempfile.mkdtemp(prefix=".claude-import-", dir=destination.parent))
    try:
        for entry in entries:
            target = staging / entry["source"]
            target.parent.mkdir(parents=True, exist_ok=True)
            with target.open("xb") as stream:
                stream.write(entry["data"])
            target.chmod(int(entry["mode"], 8) & 0o777)
        record = {
            "schema": 1, "repository": "openswarm-prototype",
            "commit": PIN, "tree": tree, "history_ref": "refs/imports/openswarm-prototype/146fd68",
            "classification": "reviewed source import; no security or release acceptance",
            "files": [{k: v for k, v in e.items() if k != "data"} for e in entries],
        }
        staging.rename(destination)
        with manifest.open("x") as stream:
            stream.write(json.dumps(record, indent=2) + "\n")
        return record
    finally:
        if staging.exists():
            shutil.rmtree(staging)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="local Git repository containing the reviewed donor commit")
    args = parser.parse_args()
    result = run(args.source)
    print(f"Imported {len(result['files'])} regular files from {result['commit']}")
