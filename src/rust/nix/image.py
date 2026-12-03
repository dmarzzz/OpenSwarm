"""Helpers for build-image.sh, run under fakeroot so stat() reports the owners the drive will carry.

  image.py manifest ROOT ARCH id=path [?id=path ...]   write ROOT/etc/openswarm/launches.json (write-manifest.sh)
  image.py layout ROOT                                  print `<uuid> <size MiB>` for mkfs.ext4
  image.py inputs OUT ROOT DRIVE_SHA256                 write OUT/inputs.json (build-guest.sh's keys)
"""
import hashlib
import json
import os
import stat
import sys


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def resolve(root, path):
    """readlink -f as seen from inside the image: absolute link targets restart at ROOT."""
    parts, out, hops = [p for p in path.split("/") if p], [], 0
    while parts:
        name = parts.pop(0)
        if name == ".":
            continue
        if name == "..":
            out = out[:-1]
            continue
        host = os.path.join(root, *out, name)
        if os.path.islink(host):
            hops += 1
            if hops > 40:
                sys.exit(f"manifest: too many links resolving {path}")
            target = os.readlink(host)
            if target.startswith("/"):
                out = []
            parts = [p for p in target.split("/") if p] + parts
        else:
            out.append(name)
    return "/" + "/".join(out)


def walk(root):
    for top, dirs, files in os.walk(root):
        dirs.sort()
        for name in sorted(dirs + files):
            yield os.path.join(top, name)


# swarm-init's rule for a row path (guest/swarm-init/src/manifest.rs ROOTS and EXACT): under one of
# these directories, or exactly one of these files; no `.`/`..`, at most 128 ASCII graphic bytes.
ROOTS = ("/usr/local/bin/", "/usr/bin/", "/usr/sbin/")
EXACT = ("/opt/python/bin/python3.12",)


def init_accepts(path):
    under = any(path.startswith(r) and len(path) > len(r) for r in ROOTS) or path in EXACT
    parts = path.split("/")
    return (under and len(path) <= 128 and "." not in parts and ".." not in parts
            and all(0x21 <= ord(c) <= 0x7E for c in path))


def manifest(root, arch, specs):
    # write-manifest.sh: strip every setuid/setgid bit, then refuse if any remain.
    for p in walk(root):
        st = os.lstat(p)
        if stat.S_ISREG(st.st_mode) and st.st_mode & 0o6000:
            os.chmod(p, stat.S_IMODE(st.st_mode) & ~0o6000)
    left = [p for p in walk(root) if stat.S_ISREG(os.lstat(p).st_mode) and os.lstat(p).st_mode & 0o6000]
    if left:
        sys.exit(f"write-manifest: setuid/setgid files remain: {left[:5]}")
    rows = []
    for spec in specs:
        optional = spec.startswith("?")
        ident, given = spec.lstrip("?").split("=", 1)
        p = resolve(root, given)
        host = root + p
        if optional and not (os.path.isfile(host) and os.access(host, os.X_OK)):
            continue
        st = os.lstat(host)
        if not stat.S_ISREG(st.st_mode):
            sys.exit(f"manifest row {ident}: {p} is not a regular file")
        if not init_accepts(p):
            sys.exit(f"manifest row {ident}: {p} is a path swarm-init refuses (ROOTS/EXACT)")
        if (st.st_uid, st.st_nlink) != (0, 1):
            sys.exit(f"manifest row {ident}: {p} must be root's with one link")
        if st.st_mode & 0o022:
            sys.exit(f"manifest row {ident}: {p} is group/other-writable")
        with open(host, "rb") as f:
            if f.read(4) != b"\x7fELF":
                sys.exit(f"manifest row {ident}: {p} is not ELF")
        rows.append('"%s":{"path":"%s","sha256":"%s"}' % (ident, p, sha256(host)))
    if not rows:
        sys.exit("write-manifest: no rows")
    out = os.path.join(root, "etc/openswarm/launches.json")
    with open(out, "w") as f:
        f.write('{"v":1,"arch":"%s","rows":{%s}}\n' % (arch, ",".join(rows)))
    os.chmod(out, 0o600)
    os.chown(out, 0, 0)


def strip_xattrs(root):
    """No extended attribute reaches the drive (mkfs.ext4 -d copies them): an ACL left by a tool
    under fakeroot would override the mode the image declares."""
    for p in [root, *walk(root)]:
        for x in os.listxattr(p, follow_symlinks=False):
            os.removexattr(p, x, follow_symlinks=False)
    left = [p for p in [root, *walk(root)] if os.listxattr(p, follow_symlinks=False)]
    if left:
        sys.exit(f"layout: extended attributes remain: {left[:5]}")


def layout(root):
    strip_xattrs(root)
    h, used, entries = hashlib.sha256(), 0, 0
    for p in walk(root):
        st = os.lstat(p)
        rel = os.path.relpath(p, root)
        entries += 1
        if stat.S_ISREG(st.st_mode):
            used += -(-st.st_size // 4096) * 4096
            what = sha256(p)
        elif stat.S_ISLNK(st.st_mode):
            what = os.readlink(p)
        else:
            what = ""
        h.update(f"{rel}\0{st.st_mode:o}\0{st.st_uid}\0{st.st_gid}\0{what}\n".encode())
    used_mb = -(-(used + entries * 4096) // (1 << 20))
    hexd = h.hexdigest()
    uuid = f"{hexd[0:8]}-{hexd[8:12]}-{hexd[12:16]}-{hexd[16:20]}-{hexd[20:32]}"
    # build-rootfs.sh: the files plus a quarter plus 64 MiB; the drive is mounted read-only.
    print(uuid, used_mb + used_mb // 4 + 64)


def inputs(out, root, drive_sha):
    env = os.environ
    launches = json.load(open(os.path.join(root, "etc/openswarm/launches.json")))
    rows = launches["rows"]
    canonical = json.dumps(launches, sort_keys=True, separators=(",", ":")).encode()
    role = env["ROLE"]
    sdk = os.path.join(root, "etc/openswarm/sdk.sha256")
    name = "guest" if role == "agent" else "world"
    platform = {"x86_64": "linux/amd64", "aarch64": "linux/arm64"}[env["ARCH"]]
    doc = {
        # build-guest.sh's keys; the Docker-only ones stay present and empty.
        "tag": f"openswarm-{name}:nix",
        "image_manifest_digest": "",
        "launches_digest": hashlib.sha256(canonical).hexdigest(),
        "dockerfile_sha256": "",
        "swarm_init_sha256": sha256(os.path.join(root, "usr/local/bin/swarm-init")),
        "swarm_sha256": sha256(os.path.join(root, "usr/local/bin/swarm")),
        "ca_bundle_sha256": open(os.path.join(root, "etc/openswarm/ca-certificates.sha256")).read().strip(),
        "debian_snapshot": "",
        "platform": platform,
        "nanocodex_sha256": rows.get("nanocodex", {}).get("sha256", ""),
        "target": role,
        "sdk_wheel_sha256": open(sdk).read().strip() if os.path.exists(sdk) else "",
        "world_host_sha256": rows.get("world-host", {}).get("sha256", ""),
        "base": f"nixpkgs/{env['NIXPKGS_REV']}",
        # What the Nix build adds.
        "builder": "nix",
        "drive_sha256": drive_sha,
        "nixpkgs_rev": env["NIXPKGS_REV"],
        "flake_lock_sha256": env["FLAKE_LOCK_SHA256"],
    }
    with open(os.path.join(out, "inputs.json"), "w") as f:
        json.dump(doc, f, indent=1, sort_keys=True)


if __name__ == "__main__":
    verb, args = sys.argv[1], sys.argv[2:]
    if verb == "manifest":
        manifest(args[0], args[1], args[2:])
    elif verb == "layout":
        layout(args[0])
    elif verb == "inputs":
        inputs(*args)
    else:
        sys.exit(__doc__)
