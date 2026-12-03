#!/usr/bin/env python3
"""Refresh or check the carried viewer: a pinned copy of `src/viewer` from openswarm-viewer.

`import` reads the files `openswarm view` serves (the tap and the page, `PATHS` less `EXCLUDE`) from one commit
of an openswarm-viewer checkout, never its working tree, writes them here and records the commit, each file's
SHA-256, size and git mode in `vendor.json`. `check` proves the files here are exactly that manifest (nothing
missing, edited or added); with `--source` it also proves every byte equals the recorded commit's blob.

    python3 -I src/viewer/sync.py import --source ~/openswarm-viewer [--rev main]
    python3 -I src/viewer/sync.py check [--source ~/openswarm-viewer]

Stdlib only, Python 3.9+. The source checkout is only read (`git rev-parse`, `ls-tree`, `cat-file`).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
MANIFEST = HERE / "vendor.json"
UPSTREAM = "src/viewer"
# what `osviz.py serve` reads: the tap, the two proxies it imports, and the page with its vendored three.js and fonts
PATHS = ("tap/osviz.py", "tap/v1proxy.py", "tap/archiveproxy.py", "web")
# the design prototype the UI ADR's pictures came from; the served page never loads it
EXCLUDE = ("web/proto/",)
# the directories the import owns; anything else under them is an unrecorded file
OWNED = ("tap", "web")


class SyncError(Exception):
    """A refused import or a failed check; the message is the reason."""


def git(source: Path, *args: str) -> bytes:
    out = subprocess.run(["git", "-C", str(source), *args], capture_output=True)
    if out.returncode != 0:
        raise SyncError(f"git {' '.join(args)} in {source}: {out.stderr.decode(errors='replace').strip()}")
    return out.stdout


def upstream_files(source: Path, commit: str) -> dict[str, str]:
    """{path relative to src/viewer: git mode} for the imported paths at `commit`."""
    listing = git(source, "ls-tree", "-r", "-z", commit, "--", *(f"{UPSTREAM}/{p}" for p in PATHS))
    files = {}
    for entry in filter(None, listing.split(b"\0")):
        meta, _, name = entry.decode().partition("\t")
        mode, kind, _ = meta.split()
        rel = name[len(UPSTREAM) + 1:]
        if kind != "blob" or mode not in ("100644", "100755"):
            raise SyncError(f"{name} at {commit} is a {kind} with mode {mode}; only regular files are imported")
        if not rel.startswith(EXCLUDE):
            files[rel] = mode
    for want in PATHS:
        if not any(rel == want or rel.startswith(want + "/") for rel in files):
            raise SyncError(f"{UPSTREAM}/{want} is missing at {commit}")
    return files


def blob(source: Path, commit: str, rel: str) -> bytes:
    return git(source, "cat-file", "blob", f"{commit}:{UPSTREAM}/{rel}")


def local_files() -> set[str]:
    found = set()
    for top in OWNED:
        for path in (HERE / top).rglob("*") if (HERE / top).exists() else ():
            if path.is_symlink():
                raise SyncError(f"{path} is a symlink")
            if path.is_file():
                found.add(path.relative_to(HERE).as_posix())
    return found


def cmd_import(a) -> None:
    source = Path(os.path.expanduser(a.source)).resolve()
    commit = git(source, "rev-parse", "--verify", f"{a.rev}^{{commit}}").decode().strip()
    files = upstream_files(source, commit)
    for rel in sorted(local_files() - set(files)):
        (HERE / rel).unlink()
    recorded = {}
    for rel, mode in sorted(files.items()):
        data = blob(source, commit, rel)
        path = HERE / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        path.chmod(0o755 if mode == "100755" else 0o644)
        recorded[rel] = {"sha256": hashlib.sha256(data).hexdigest(), "size": len(data), "mode": mode}
    for top in OWNED:  # directories the removed files left empty
        for d in sorted((HERE / top).rglob("*"), reverse=True):
            if d.is_dir() and not any(d.iterdir()):
                d.rmdir()
    manifest = {"repository": "openswarm-viewer", "path": UPSTREAM, "commit": commit,
                "paths": list(PATHS), "exclude": list(EXCLUDE), "files": recorded}
    MANIFEST.write_text(json.dumps(manifest, indent=1, sort_keys=True) + "\n")
    total = sum(f["size"] for f in recorded.values())
    print(f"imported {len(recorded)} files ({total} bytes) from {source} at {commit}")


def cmd_check(a) -> None:
    manifest = json.loads(MANIFEST.read_text())
    files = manifest["files"]
    problems = []
    present = local_files()
    problems += [f"{rel}: not recorded in vendor.json" for rel in sorted(present - set(files))]
    problems += [f"{rel}: missing" for rel in sorted(set(files) - present)]
    for rel in sorted(present & set(files)):
        data = (HERE / rel).read_bytes()
        if hashlib.sha256(data).hexdigest() != files[rel]["sha256"] or len(data) != files[rel]["size"]:
            problems.append(f"{rel}: differs from vendor.json")
    if a.source:
        source = Path(os.path.expanduser(a.source)).resolve()
        commit = manifest["commit"]
        upstream = upstream_files(source, commit)
        if set(upstream) != set(files):
            problems.append(f"the file list differs from {commit}: "
                            f"+{sorted(set(upstream) - set(files))} -{sorted(set(files) - set(upstream))}")
        for rel in sorted(set(upstream) & set(files)):
            if hashlib.sha256(blob(source, commit, rel)).hexdigest() != files[rel]["sha256"]:
                problems.append(f"{rel}: vendor.json differs from {commit}")
            if upstream[rel] != files[rel]["mode"]:
                problems.append(f"{rel}: mode {files[rel]['mode']} differs from {commit} ({upstream[rel]})")
    if problems:
        raise SyncError("the carried viewer does not match its record:\n  " + "\n  ".join(problems))
    against = f" and {manifest['commit']} in {a.source}" if a.source else ""
    print(f"ok: {len(files)} files match vendor.json{against}")


def main(argv=None) -> int:
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = p.add_subparsers(dest="cmd", required=True)
    i = sub.add_parser("import", help="copy the viewer from one commit of an openswarm-viewer checkout")
    i.add_argument("--source", default="~/openswarm-viewer", help="the openswarm-viewer checkout (read only)")
    i.add_argument("--rev", default="main", help="the revision to import (default: main)")
    i.set_defaults(handler=cmd_import)
    c = sub.add_parser("check", help="the files here equal vendor.json (and, with --source, the recorded commit)")
    c.add_argument("--source", help="an openswarm-viewer checkout holding the recorded commit")
    c.set_defaults(handler=cmd_check)
    a = p.parse_args(argv)
    try:
        a.handler(a)
    except SyncError as e:
        print(f"viewer sync: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
