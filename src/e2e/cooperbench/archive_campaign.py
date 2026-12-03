"""Preserve private campaign records as verified, deduplicated ZIP parts."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import stat
import subprocess
import zipfile
from pathlib import Path, PurePosixPath

MIB = 1024 * 1024
MAX_OBJECT_BYTES = 256 * MIB
PRUNED_NAMES = {
    ".git",
    "__pycache__",
    ".pytest_cache",
    ".ruff_cache",
    "mpl-cache",
    "node_modules",
    ".venv",
}
PRUNED_ROOTS = {
    "package-worktree": "Published project checkout; its commit is retained in campaign receipts",
    "viewer-count-fix": "Viewer checkout; relevant source files are included separately",
    "viewer-count-fix-worktree": "Earlier viewer checkout; relevant source files are included separately",
    "fd-before-calibration-replay-v1": "Historical artifact metadata backup, already preserved by project history",
    "cost-followup-image-archives-v1": "Local OCI image exports; build recipes, image digests and receipts are retained",
    "completed-four-fixtures-oci-store-v1": "Local OCI image cache; build recipes, image digests and receipts are retained",
}
PROVIDER_SECRET = re.compile(rb"\bsk-(?:proj-|ant-)?[A-Za-z0-9_-]{24,}")
# Exact synthetic constants reviewed in deployment, collector and gateway tests.
# These are public test inputs, not credentials inferred safe from a prefix.
SYNTHETIC_TEST_VALUES = {
    "36a705595f59a4354ea8da4b102e871340156693e42bf6cd56826f9599aa5628",
    "e0f7d97b1066f21d2aa14b1663c08b18e49d2696e20d76fcdcd9f49e8c791477",
    "3631b5f17840df1cb0575b3708c982cf0ad5f89a00a1b1af1dcdf21f75b9a1cf",
    "df3c75681e682b8ca87788b6db1c22c82e215925f33f859db9a75331d80345ec",
    "f1ed0a5c7068ab0832904b050c3dd3d94c2d29a939c29f3e721e47a84ed51d72",
    "3d81d5ab8341ebfaa2e9206d17bf7134ea85b0c69022f6ca1e83756de28f6567",
    "ffec8f4018ed41b90f56dec9bc27f1d6b8d6aa8c899661d4cbb883ac17b01fc6",
}


def read(path):
    return json.loads(path.read_text())


def sha(path):
    result = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(MIB), b""):
            result.update(chunk)
    return result.hexdigest()


def save(path, value):
    with path.open("x") as stream:
        stream.write(json.dumps(value, indent=2) + "\n")


def safe_relative(value):
    path = PurePosixPath(value)
    if not value or path.is_absolute() or any(part in {"", ".", ".."} for part in value.split("/")):
        raise ValueError(f"Unsafe archive path: {value!r}")
    return Path(*path.parts)


def inventory(root, campaign, output):
    selected = set()
    exclusions = []

    def exclude(path, reason):
        item = {"path": str(path.relative_to(root)), "reason": reason}
        if path.is_file() and not path.is_symlink():
            item.update(size=path.stat().st_size, sha256=sha(path))
        exclusions.append(item)

    for directory, names, filenames in os.walk(campaign, followlinks=False):
        base = Path(directory)
        for name in list(names):
            path = base / name
            reason = None
            if path.resolve() == output.resolve():
                reason = "This archive's output directory"
            elif base == campaign and name.startswith("private-campaign-archive-v"):
                reason = "Earlier archival output; attempt receipts are retained separately"
            elif path.is_symlink():
                reason = "Symlink; never follow external targets during archival"
            elif name in PRUNED_NAMES:
                reason = "Rebuildable tool or version-control cache"
            elif base == campaign and name in PRUNED_ROOTS:
                reason = PRUNED_ROOTS[name]
            elif name in {"baseline", "repo"}:
                reason = "Extracted benchmark repository; source pins, patches and grading receipts are retained"
            if reason:
                names.remove(name)
                exclude(path, reason)
        for name in filenames:
            path = base / name
            if path.is_symlink() or not path.is_file():
                exclude(path, "Non-regular file or symlink")
            elif name.endswith(".oci.tar"):
                exclude(
                    path,
                    "Local OCI image export; build recipes, image digests and receipts are retained",
                )
            elif name == "baseline.tar":
                exclude(
                    path, "Benchmark baseline export; source pins and grading receipts are retained"
                )
            elif path.suffix in {".key", ".pem"} or name == ".env":
                exclude(path, "Credential-bearing file type; never copy credentials")
            elif name == ".DS_Store" or path.suffix == ".pyc":
                exclude(path, "Rebuildable local cache")
            else:
                selected.add(path)

    # Viewer worktrees contain unrelated historical artifacts. Keep their actual
    # source rather than recursively archiving those checkouts.
    for checkout in ("viewer-count-fix", "viewer-count-fix-worktree"):
        for source in (campaign / checkout).glob("*/src/viewer"):
            selected.update(
                path
                for path in source.rglob("*")
                if path.is_file() and not path.is_symlink() and "__pycache__" not in path.parts
            )
    tracked = (
        subprocess.check_output(
            [
                "git",
                "ls-files",
                "-z",
                "src",
                "tests",
                ".smithers",
                ".github",
                "AGENTS.md",
                "uv.lock",
                "pyproject.toml",
                "package.json",
                "package-lock.json",
            ],
            cwd=root,
        )
        .decode()
        .split("\0")
    )
    selected.update(root / name for name in tracked if name and (root / name).is_file())
    selected.add(Path(__file__).resolve())
    selected.add(Path(__file__).resolve().with_name("test_archive_campaign.py"))
    # Preserve the published pilot's actual gate output, including the failed
    # documentation attempt that used an older interpreter.
    checkpoint = read(campaign / "pilot-content-publication-checkpoint-v1.json")
    for gate, receipt_id in checkpoint["gates"].items():
        receipts = root / ".flows/openswarm-evidence" / gate
        selected.update(path for path in (receipts / receipt_id).iterdir() if path.is_file())
        for attempt in receipts.glob(receipt_id[:13] + "*"):
            selected.update(path for path in attempt.iterdir() if path.is_file())
    selected = {path.resolve() for path in selected}
    files = []
    objects = {}
    for path in sorted(selected):
        if not path.is_relative_to(root):
            raise ValueError("Archive input escapes the project")
        size = path.stat().st_size
        if size > MAX_OBJECT_BYTES:
            raise ValueError(
                f"Oversized input requires explicit review: {path.relative_to(root)} ({size} bytes)"
            )
        digest = sha(path)
        files.append(
            {
                "path": str(path.relative_to(root)),
                "sha256": digest,
                "size": size,
                "mode": stat.S_IMODE(path.stat().st_mode),
            }
        )
        objects.setdefault(digest, path)
    spend = read(campaign / "campaign-spend-snapshot-v3.json")
    pins = {row["path"]: row["sha256"] for row in files}
    checked = []
    for row in spend["runs"]:
        run = campaign / row["evidence_group"] / row["run_name"]
        manifest = read(run / "manifest.json")
        assert manifest["rid"] == row["rid"]
        assert pins[str((run / "manifest.json").relative_to(root))] == row["manifest_sha256"]
        for name, digest in manifest["files"].items():
            source = run / safe_relative(name)
            assert pins[str(source.relative_to(root))] == digest.removeprefix("sha256:"), str(
                source
            )
        checked.append(
            {
                "run_id": row["rid"],
                "manifest": str((run / "manifest.json").relative_to(root)),
                "sealed_files": len(manifest["files"]),
            }
        )
    assert len(checked) == 103
    return files, objects, exclusions, checked


def build(root, campaign, output, target_bytes=32 * MIB):
    root, campaign, output = root.resolve(), campaign.resolve(), output.resolve()
    if output.exists():
        raise ValueError("Choose a new output directory; previous evidence is never overwritten")
    output.mkdir(parents=True)
    files, objects, exclusions, checked = inventory(root, campaign, output)
    print(
        json.dumps(
            {
                "stage": "inventoried",
                "files": len(files),
                "unique_objects": len(objects),
                "source_bytes": sum(row["size"] for row in files),
                "accounted_runs": len(checked),
            }
        ),
        flush=True,
    )
    save(
        output / "inventory.json",
        {"files": files, "exclusions": exclusions, "accounted_runs": checked},
    )
    parts = []
    source_map = {}
    stream = None
    current = None

    def close_part():
        if stream is not None:
            stream.close()
            path = output / current["file"]
            current.update(size=path.stat().st_size, sha256=sha(path))
            assert current["size"] < 95 * MIB, "Part exceeds the private repository file limit"
            parts.append(current)

    try:
        for digest, source in sorted(objects.items()):
            if stream is None or stream.fp.tell() >= target_bytes:
                close_part()
                slug = f"cooperbench-campaign-records-part{len(parts) + 1:02d}"
                current = {"id": slug, "file": f"{slug}-v1.zip", "objects": []}
                stream = zipfile.ZipFile(
                    output / current["file"], "x", compression=zipfile.ZIP_DEFLATED, compresslevel=6
                )
            data = source.read_bytes()
            assert hashlib.sha256(data).hexdigest() == digest, "Input changed after inventory"
            if any(
                hashlib.sha256(match.group()).hexdigest() not in SYNTHETIC_TEST_VALUES
                for match in PROVIDER_SECRET.finditer(data)
            ):
                raise ValueError(
                    f"Potential provider credential requires review: {source.relative_to(root)}"
                )
            info = zipfile.ZipInfo("objects/" + digest, (2026, 10, 27, 0, 0, 0))
            info.compress_type = zipfile.ZIP_DEFLATED
            info.external_attr = 0o100600 << 16
            stream.writestr(info, data)
            current["objects"].append(digest)
            source_map[digest] = str(source.relative_to(root))
        close_part()
        stream = None
    finally:
        if stream is not None:
            stream.close()
    index = {
        "schema": "cooperbench-private-campaign-archive/1",
        "scope": "Private experiment records through the audited pilot; confirmation absent",
        "source_commit": subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=root, text=True
        ).strip(),
        "producer_sha256": sha(Path(__file__).resolve()),
        "files": files,
        "parts": parts,
        "exclusions": exclusions,
        "accounted_runs": checked,
        "credential_pattern_check": {
            "unreviewed_matches": 0,
            "reviewed_synthetic_test_value_sha256": sorted(SYNTHETIC_TEST_VALUES),
            "scope": "Known provider-token patterns; not a proof against every possible secret encoding",
        },
        "limits": [
            "Container images and extracted benchmark baselines are not included; recipes and pins are retained",
            "Archive verification proves byte preservation, not fresh model execution or test reproducibility",
            "This index does not establish remote durability until independently fetched and verified",
        ],
    }
    save(output / "cooperbench-campaign-records-index-v1.json", index)
    save(
        output / "filing-inputs.json",
        {"object_source_paths": source_map, "producer": str(Path(__file__).resolve())},
    )
    verified = verify(index, output)
    save(output / "local-verification.json", verified)
    print(json.dumps(verified), flush=True)


def part_path(folder, part):
    direct = folder / safe_relative(part["file"])
    return (
        direct
        if direct.is_file()
        else folder / safe_relative(part["id"]) / safe_relative(part["file"])
    )


def validate_index(index):
    if index["schema"] != "cooperbench-private-campaign-archive/1":
        raise ValueError("Unsupported archive schema")
    paths = set()
    sizes = {}
    for row in index["files"]:
        path = safe_relative(row["path"])
        if path in paths or not re.fullmatch(r"[0-9a-f]{64}", row["sha256"]):
            raise ValueError("Duplicate path or invalid object digest")
        if not 0 <= row["size"] <= MAX_OBJECT_BYTES:
            raise ValueError("Object exceeds the extraction bound")
        if row["sha256"] in sizes and sizes[row["sha256"]] != row["size"]:
            raise ValueError("Conflicting object sizes")
        paths.add(path)
        sizes[row["sha256"]] = row["size"]
    if any(parent in paths for path in paths for parent in path.parents):
        raise ValueError("File and directory paths overlap")
    members = [digest for part in index["parts"] for digest in part["objects"]]
    if len(members) != len(set(members)) or set(members) != set(sizes):
        raise ValueError("Archive parts do not cover every unique object exactly once")
    return sizes


def verify(index, folder, restore=None):
    sizes = validate_index(index)
    if restore is not None:
        if restore.exists():
            raise ValueError("Restore destination must not exist")
        restore.mkdir(parents=True, mode=0o700)
    destinations = {}
    for row in index["files"]:
        destinations.setdefault(row["sha256"], []).append(row)
    for part in index["parts"]:
        path = part_path(folder, part)
        if sha(path) != part["sha256"] or path.stat().st_size != part["size"]:
            raise ValueError(f"Archive part failed its hash: {part['id']}")
        with zipfile.ZipFile(path) as stream:
            names = stream.namelist()
            expected = {"objects/" + digest for digest in part["objects"]}
            if len(names) != len(set(names)) or set(names) != expected:
                raise ValueError("Unexpected or duplicate ZIP members")
            for digest in part["objects"]:
                info = stream.getinfo("objects/" + digest)
                if info.file_size != sizes[digest]:
                    raise ValueError("ZIP object size differs from index")
                data = stream.read(info)
                if hashlib.sha256(data).hexdigest() != digest:
                    raise ValueError("ZIP object content failed its hash")
                if restore is not None:
                    for row in destinations[digest]:
                        target = restore / safe_relative(row["path"])
                        target.parent.mkdir(parents=True, exist_ok=True)
                        with target.open("xb") as output:
                            output.write(data)
                        target.chmod(row["mode"] & 0o700 | 0o600)
    return {
        "passed": True,
        "parts": len(index["parts"]),
        "files": len(index["files"]),
        "unique_objects": len(sizes),
        "accounted_runs": len(index.get("accounted_runs", [])),
        "restored": restore is not None,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    build_parser = commands.add_parser("build")
    build_parser.add_argument("--root", type=Path, default=Path.cwd())
    build_parser.add_argument("--campaign", type=Path, required=True)
    build_parser.add_argument("--output", type=Path, required=True)
    verify_parser = commands.add_parser("verify")
    verify_parser.add_argument("--index", type=Path, required=True)
    verify_parser.add_argument("--parts-root", type=Path, required=True)
    verify_parser.add_argument("--restore", type=Path)
    args = parser.parse_args()
    if args.command == "build":
        build(args.root, args.campaign, args.output)
    else:
        print(json.dumps(verify(read(args.index), args.parts_root, args.restore)))


if __name__ == "__main__":
    main()
