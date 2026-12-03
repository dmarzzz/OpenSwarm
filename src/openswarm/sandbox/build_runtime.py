"""Build a minimal test guest tree from pinned binaries and the worker's OS files.

Run only through the isolated the deployment tooling worker playbook. No chroot execution,
host filesystem mounts, home directories, environment files or credentials copied.
The resulting image and dependency inventory are hashed before any VM boot.
"""
from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path


def build() -> None:
    if os.geteuid() != 0 or sys.platform != "linux":
        raise SystemExit("Linux root build worker required")
    root = Path("/opt/openswarm/runtime-root")
    root.mkdir(mode=0o755, exist_ok=True)
    root.chmod(0o755)
    sources: dict[str, str] = {}

    def copy(source: Path, destination: str | None = None) -> None:
        source = source.resolve(strict=True)
        target = root / (destination or str(source)).lstrip("/")
        target.parent.mkdir(mode=0o755, parents=True, exist_ok=True)
        shutil.copyfile(source, target)
        target.chmod(source.stat().st_mode & 0o755)
        sources[str(target.relative_to(root))] = hashlib.sha256(source.read_bytes()).hexdigest()

    def binary(source: str, destination: str) -> None:
        copy(Path(source), destination)
        (root / destination.lstrip("/")).chmod(0o755)
        result = subprocess.run(["ldd", source], check=False, text=True, capture_output=True)
        if result.returncode and "not a dynamic executable" not in result.stderr + result.stdout:
            raise RuntimeError("dependency inspection failed: " + source)
        if "not found" in result.stdout:
            raise RuntimeError("missing dynamic dependency: " + source)
        for dependency in re.findall(r"(?:=>\s*)?(/[^\s]+)\s+\(", result.stdout):
            copy(Path(dependency), dependency)

    for directory in ("proc", "sys", "dev", "run", "work", "scratch", "sbin", "etc", "opt/openswarm", "usr/local/bin"):
        (root / directory).mkdir(mode=0o755, parents=True, exist_ok=True)
    binary("/usr/bin/python3.12", "/usr/bin/python3")
    binary("/bin/dash", "/bin/sh")
    binary("/opt/openswarm/artifacts/nanocodex-0.6.7", "/usr/local/bin/nanocodex")
    copy(Path("/opt/openswarm/artifacts/runtime_probe.py"), "/opt/openswarm/runtime_probe.py")
    (root / "opt/openswarm/runtime_probe.py").chmod(0o444)
    copy(Path("/etc/ssl/certs/ca-certificates.crt"), "/etc/ssl/certs/ca-certificates.crt")
    source_lib = Path("/usr/lib/python3.12")
    shutil.copytree(source_lib, root / "usr/lib/python3.12", dirs_exist_ok=True,
                    ignore=shutil.ignore_patterns("__pycache__", "test", "tests"))
    # Extension modules have additional trusted OS-library dependencies.
    for extension in sorted((source_lib / "lib-dynload").glob("*.so")):
        binary(str(extension), str(extension))
    (root / "etc/passwd").write_text("root:x:0:0:root:/:/bin/sh\nagent:x:1000:1000:agent:/work:/bin/sh\n")
    (root / "etc/group").write_text("root:x:0:\nagent:x:1000:\n")
    (root / "etc/nsswitch.conf").write_text("passwd: files\ngroup: files\nhosts: files\n")
    (root / "etc/hosts").write_text("127.0.0.1 localhost\n")
    (root / "tmp").symlink_to("/work/tmp") if not (root / "tmp").is_symlink() else None
    packages = subprocess.check_output([
        "dpkg-query", "-W", "-f=${Package}=${Version}\\n", "libc6", "libgcc-s1", "libstdc++6",
        "python3.12", "python3.12-minimal", "libpython3.12-stdlib", "dash", "ca-certificates"], text=True)
    inventory = {"scope": "minimal runtime test image", "os_packages": packages.splitlines(),
                 "copied_files_sha256": sources,
                 "nanocodex": {"version": "0.6.7", "sha256": "c4ed651cad33ef510a6e82d2866e214e5c42ee7c22942a6d9f1468eb7608875a"}}
    Path("/opt/openswarm/artifacts/runtime-dependencies.json").write_text(json.dumps(inventory, indent=2) + "\n")


if __name__ == "__main__":
    build()
