"""Build a separate pinned CLI fixture image; never modify the active image.

Linux root worker only, offline after archive staging. No chroot or image
mounts. All vendor archives must match the committed distribution pins.
"""
from __future__ import annotations

import argparse
import base64
from dataclasses import asdict
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import subprocess
import sys
import tarfile

from ..adapters import CLAUDE, CODEX, PI


def digest(path, algorithm="sha256"):
    with Path(path).open("rb") as stream:
        return hashlib.file_digest(stream, algorithm).digest()


def verify_archive(path, pin):
    path = Path(path)
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_mode & 0o022 or info.st_uid not in {0, os.geteuid()} \
            or not 0 < info.st_size <= 512 << 20:
        raise ValueError("adapter archive is not a bounded trusted regular file")
    if pin.archive_integrity.startswith("sha256:"):
        actual, expected = digest(path).hex(), pin.archive_integrity.removeprefix("sha256:")
    else:
        actual = base64.b64encode(digest(path, "sha512")).decode()
        expected = pin.archive_integrity.removeprefix("sha512-")
    if actual != expected:
        raise ValueError("adapter archive does not match its distribution pin")


def extract_archive(path, destination):
    """Extract bounded regular vendor files without links or path traversal."""
    destination = Path(destination)
    destination.mkdir(mode=0o700)
    total, count, seen = 0, 0, set()
    with tarfile.open(path) as archive:
        for member in archive:
            count += 1
            relative = PurePosixPath(member.name)
            if count > 10000 or member.name in seen or relative.is_absolute() \
                    or ".." in relative.parts or not relative.parts \
                    or len(member.name) > 1024 or not (member.isdir() or member.isfile()):
                raise ValueError("unsafe adapter archive member")
            seen.add(member.name)
            target = destination.joinpath(*relative.parts)
            if member.isdir():
                target.mkdir(mode=0o755, parents=True, exist_ok=True)
                continue
            total += member.size
            if member.size < 0 or total > 2 << 30:
                raise ValueError("adapter expanded archive exceeds its bound")
            target.parent.mkdir(mode=0o755, parents=True, exist_ok=True)
            with archive.extractfile(member) as source, target.open("xb") as output:
                shutil.copyfileobj(source, output, 1 << 20)
            target.chmod(0o555 if member.mode & 0o111 else 0o444)


def image_destination(path, boundary):
    """An extracted base must not redirect a root copy through a symlink."""
    path, boundary = Path(path), Path(boundary)
    relative = path.relative_to(boundary)
    if not relative.parts or ".." in relative.parts or not stat.S_ISDIR(boundary.lstat().st_mode):
        raise ValueError("image destination escapes its directory")
    current = boundary
    for part in relative.parts[:-1]:
        current /= part
        current.mkdir(mode=0o755, exist_ok=True)
        if not stat.S_ISDIR(current.lstat().st_mode):
            raise ValueError("image destination parent is not a regular directory")
    try:
        info = path.lstat()
    except FileNotFoundError:
        pass
    else:
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
            raise ValueError("image destination is not an unlinked regular file")
    return path


def copy_ingredient(source, destination, boundary, *, executable=False):
    source = Path(source)
    if not stat.S_ISREG(source.lstat().st_mode):
        raise ValueError("adapter image ingredient must be regular")
    destination = image_destination(destination, boundary)
    fd = os.open(destination, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "wb") as output, source.open("rb") as stream:
        shutil.copyfileobj(stream, output, 1 << 20)
        os.fchmod(output.fileno(), 0o555 if executable else 0o444)


def build(manifest_path, package_source, archive_dir, output):
    if sys.platform != "linux" or os.geteuid() != 0:
        raise RuntimeError("adapter image build requires the isolated Linux root worker")
    output, package_source, archive_dir = Path(output), Path(package_source).resolve(strict=True), Path(archive_dir)
    if not re.fullmatch("/opt/openswarm/adapter-image-[a-z0-9-]{1,48}", str(output)):
        raise ValueError("adapter output must be a new isolated adapter-image directory")
    manifest = json.loads(Path(manifest_path).read_text())
    base = manifest["artifacts"]["rootfs"]
    base_image = Path(base["path"])
    if digest(base_image).hex() != base["sha256"]:
        raise ValueError("trusted base image digest differs")
    archives = [(CODEX, "codex.tar.gz"), (PI, "pi.tar.gz"), (CLAUDE, "claude-code.tar.gz")]
    for pin, name in archives:
        verify_archive(archive_dir / name, pin)
    if shutil.disk_usage(output.parent).free < (8 << 30):
        raise RuntimeError("adapter image build requires eight GiB of disk headroom")
    output.mkdir(mode=0o700)
    root = output / "root"
    root.mkdir(mode=0o755)
    subprocess.run(["debugfs", "-R", f"rdump / {root}", str(base_image)], check=True,
                   capture_output=True, timeout=120)
    if not (root / "sbin/swarm-init").is_file() or not (root / "usr/bin/python3").is_file():
        raise RuntimeError("trusted base image extraction is incomplete")
    for pin, name in archives:
        extract_archive(archive_dir / name, output / pin.name)
    copied = {}

    def copy(source, target, executable=False):
        source, target = Path(source), Path(target)
        copy_ingredient(source, target, output, executable=executable)
        copied[str(target.relative_to(output))] = digest(source).hex()

    binaries = [(output / "codex/codex-x86_64-unknown-linux-musl", "usr/local/bin/codex"),
                (output / "claude-code/package/claude", "usr/local/bin/claude")]
    pi_root = output / "pi/pi"
    for path in sorted(pi_root.rglob("*")):
        if path.is_file():
            copy(path, root / "opt/openswarm/agents/pi" / path.relative_to(pi_root), bool(path.stat().st_mode & 0o111))
    binaries.append((pi_root / "pi", "opt/openswarm/agents/pi/pi"))
    for source, destination in binaries:
        copy(source, root / destination, True)
        result = subprocess.run(["ldd", str(source)], capture_output=True, text=True, timeout=15)
        if "not found" in result.stdout or result.returncode and not any(
                value in result.stdout + result.stderr for value in ("not a dynamic executable", "statically linked")):
            raise RuntimeError("adapter dynamic dependencies unavailable")
        for dependency in re.findall(r"(?:=>\s*)?(/[^\s]+)\s+\(", result.stdout):
            copy(Path(dependency).resolve(strict=True), root / dependency.lstrip("/"), True)
    for name in ("runtime_init.c", "confinement_probe_init.c", "guest_network.h", "guest_network_probe.h",
                 "guest_snapshot.h", "world_control.h"):
        copy(package_source / "sandbox" / name, output / "build" / name)
    copy(package_source / "sandbox/adapter_bootstrap.py", root / "opt/openswarm/adapter_bootstrap.py")
    image_destination(root / "sbin/swarm-init", output)
    subprocess.run(["gcc", "-static", "-Os", "-Wall", "-Wextra", "-Werror",
                    str(output / "build/runtime_init.c"), "-o", str(root / "sbin/swarm-init")],
                   check=True, capture_output=True, timeout=60)
    (root / "sbin/swarm-init").chmod(0o555)
    image = output / "adapters.ext4"
    with image.open("xb") as stream:
        stream.truncate(max(2 << 30, base_image.stat().st_size))
    subprocess.run(["mkfs.ext4", "-q", "-F", "-d", str(root), str(image)], check=True,
                   capture_output=True, timeout=180)
    image.chmod(0o444)
    result = {**manifest, "scope": "pinned adapter fixture; live guest and wire admission is separate",
              "adapter_build": {"base_rootfs": base, "pins": [asdict(pin) for pin, _ in archives],
                                "files_sha256": copied, "build_script_sha256": digest(__file__).hex()},
              "artifacts": {**manifest["artifacts"], "rootfs": {"path": str(image), "sha256": digest(image).hex()}}}
    (output / "manifest.json").write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("manifest", "package-source", "archive-dir", "output"):
        parser.add_argument("--" + name, type=Path, required=True)
    args = parser.parse_args()
    build(args.manifest, args.package_source, args.archive_dir, args.output)


if __name__ == "__main__":
    main()
