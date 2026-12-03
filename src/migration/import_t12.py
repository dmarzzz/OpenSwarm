"""Apply the reviewed T12 donor delta without rewriting initial import provenance."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import subprocess
import sys

from import_claude import ROOT, git


BASE = "146fd68fe3ccb7b07bfd5cb4513556a89a314616"
HEAD = "534b4011ea8812725d68bef15b02506d6726c935"
PREFIXES = ("bin/", "crates/", "guest/", "tests/", "docs/", "examples/")


def run(source: Path) -> None:
    manifest = ROOT / "src/docs/imports/claude-t12.json"
    if manifest.exists():
        raise FileExistsError("T12 import already recorded")
    names = git(source, "diff", "--name-only", BASE, HEAD).decode().splitlines()
    if not names or any(not n.startswith(PREFIXES) for n in names):
        raise ValueError("unexpected T12 path scope")
    entries = []
    for name in names:
        meta, path = git(source, "ls-tree", HEAD, "--", name).decode().strip().split("\t", 1)
        mode, kind, blob = meta.split()
        if path != name or mode not in {"100644", "100755"} or kind != "blob":
            raise ValueError(f"unexpected T12 file type: {name}")
        data = git(source, "cat-file", "blob", blob)
        entries.append({"source": name, "destination": f"src/rust/{name}", "mode": mode,
                        "blob": blob, "sha256": hashlib.sha256(data).hexdigest()})
    patch = git(source, "diff", "--binary", BASE, HEAD, "--", *names)
    subprocess.run(["git", "apply", "--check", "--directory=src/rust"], input=patch, cwd=ROOT, check=True)
    subprocess.run(["git", "apply", "--directory=src/rust"], input=patch, cwd=ROOT, check=True)
    record = {"schema": 1, "repository": "openswarm-prototype",
              "base": BASE, "commit": HEAD, "patch_sha256": hashlib.sha256(patch).hexdigest(),
              "history_ref": "refs/imports/openswarm-prototype/534b4011", "files": entries,
              "note": "Upstream bytes describe the delta before local adaptations; native acceptance pending."}
    with manifest.open("x") as stream:
        stream.write(json.dumps(record, indent=2) + "\n")
    print(f"Applied T12 at {HEAD}: {len(names)} paths")


if __name__ == "__main__":
    run(Path(sys.argv[1]))
