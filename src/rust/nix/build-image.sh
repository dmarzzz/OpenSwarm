# Assemble one guest root and write its ext4 drive; run under fakeroot by packages.nix (inputs come as env).
# The tree mirrors guest/Dockerfile's agent and world targets (docs/RUST_GUEST.md, GUEST_IMAGES_NIX.md):
# swarm-init/swarm/nanocodex in /usr/local/bin, root-owned /etc/openswarm 0700, /work 0700 for uid 1000, uid 1001
# runner, /root 0700, the CA bundle and its digest, image-role, launches.json, and for world /opt/python with the
# SDK wheel installed by digest and /etc/openswarm/sdk.sha256. The drive is made the way build-rootfs.sh makes it.
set -euo pipefail
umask 022
sha() { sha256sum "$1" | cut -d' ' -f1; }
# Never `install -m` here: under fakeroot the mode change is faked, but coreutils also writes a real
# POSIX ACL matching the file's real 0600, and `mkfs.ext4 -d` copies xattrs into the drive, where
# that ACL denies uid 1000 even though the inode mode reads 0755. Copy, then chmod; image.py also
# strips every xattr before mkfs and refuses a tree that still has one.
put() { cp "$2" "$3" && chmod "$1" "$3"; }
r=$PWD/root
mkdir -p "$r/nix/store"

# The userland's store closure, copied as plain files: no hard links (every launch row must have one link), no
# owner or time carried over (all files become root's below; mkfs clamps every time to SOURCE_DATE_EPOCH).
while read -r p; do cp -R "$p" "$r/nix/store/"; done < "$CLOSURE"

cd "$r"
mkdir -p usr/bin usr/sbin usr/local/bin usr/local/lib/openswarm etc/ssl/certs etc/openswarm \
  dev proc sys run/openswarm tmp work root "$(dirname "$LOADER")"
ln -s usr/bin bin
ln -s usr/sbin sbin
for f in "$TOOL_ENV"/bin/*; do ln -s "$f" "usr/bin/$(basename "$f")"; done
# /bin/sh is dash at Debian's path: a regular file /usr/bin/dash (swarm-init only launches rows under
# /usr/local/bin, /usr/bin, /usr/sbin; guest/swarm-init/src/manifest.rs ROOTS), never a store path.
put 0755 "$DASH/bin/dash" usr/bin/dash
ln -sfn dash usr/bin/sh
ln -s ../bin/false usr/sbin/nologin           # runner's login shell, as in the Dockerfile's useradd
ln -s "$GLIBC/$LOADER" "$LOADER"              # the FHS loader path the pinned glibc executables request

put 0755 "$GUEST_BINS/bin/swarm-init" usr/local/bin/swarm-init
put 0755 "$GUEST_BINS/bin/swarm" usr/local/bin/swarm
put 0755 "$WRITE_MANIFEST" usr/local/lib/openswarm/write-manifest.sh
if [ -n "$NANOCODEX_GZ" ]; then
  gunzip -c "$NANOCODEX_GZ" > usr/local/bin/nanocodex
  chmod 0755 usr/local/bin/nanocodex
  [ "$(sha usr/local/bin/nanocodex)" = "$NANOCODEX_EXE_SHA256" ] || { echo "nanocodex sha256 differs" >&2; exit 1; }
fi

put 0644 "$CA_BUNDLE" etc/ssl/certs/ca-certificates.crt
sha etc/ssl/certs/ca-certificates.crt > etc/openswarm/ca-certificates.sha256
chmod 0644 etc/openswarm/ca-certificates.sha256
cat > etc/passwd <<'EOF'
root:x:0:0:root:/root:/bin/bash
agent:x:1000:1000::/work:/bin/bash
runner:x:1001:1001::/run/runner:/usr/sbin/nologin
nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin
EOF
cat > etc/group <<'EOF'
root:x:0:
agent:x:1000:
runner:x:1001:
nogroup:x:65534:
EOF
printf 'passwd: files\ngroup: files\nhosts: files\n' > etc/nsswitch.conf
chmod 0644 etc/passwd etc/group etc/nsswitch.conf

if [ "$ROLE" = world ]; then
  mkdir -p opt
  tar -xzf "$PYTHON_TGZ" -C opt
  [ "$(sha opt/python/bin/python3.12)" = "$PYTHON_EXE_SHA256" ] || { echo "python3.12 sha256 differs" >&2; exit 1; }
  whl=$(ls "$SDK_WHEEL_DIR"/openswarm-*.whl)
  sdk_sha=$(sha "$whl")
  # No index, no dependencies, no .pyc (the host runs the interpreter with -IB); console scripts point at the
  # guest's interpreter path, never at this build directory.
  "$BUILD_PYTHON/bin/python3" -I -c '
import sys
from installer import install
from installer.destinations import SchemeDictionaryDestination
from installer.sources import WheelFile
root, whl = sys.argv[1], sys.argv[2]
site = "/opt/python/lib/python3.12/site-packages"
scheme = {"purelib": site, "platlib": site, "headers": "/opt/python/include/python3.12/openswarm",
          "scripts": "/opt/python/bin", "data": "/opt/python"}
dest = SchemeDictionaryDestination(scheme, interpreter="/opt/python/bin/python3.12", script_kind="posix",
                                   bytecode_optimization_levels=(), destdir=root)
with WheelFile.open(whl) as source:
    install(source, dest, additional_metadata={"INSTALLER": b"nix\n"})' "$r" "$whl"
  "$GLIBC/$LOADER" "$r/opt/python/bin/python3.12" -IB -c 'import openswarm.host'
  find opt/python -name __pycache__ -prune -exec rm -rf {} +
  printf '%s\n' "$sdk_sha" > etc/openswarm/sdk.sha256
  chmod 0600 etc/openswarm/sdk.sha256
  chmod -R go-w opt/python
fi

chown -R 0:0 "$r"
chown 1000:1000 work
chmod 0700 work root etc/openswarm run/openswarm
chmod 1777 tmp
if [ "$ROLE" = world ]; then
  rows="swarm=/usr/local/bin/swarm sh=/bin/sh world-host=/opt/python/bin/python3.12"
else
  rows="swarm=/usr/local/bin/swarm sh=/bin/sh ?nanocodex=/usr/local/bin/nanocodex"
fi
# The launch manifest (write-manifest.sh's rows and checks, resolved inside this root) and the setuid sweep.
# shellcheck disable=SC2086
python3 -I "$IMAGE_PY" manifest "$r" "$ARCH" $rows
printf '%s\n' "$ROLE" > etc/openswarm/image-role
chmod 0644 etc/openswarm/image-role

# The drive: build-rootfs.sh's flags. The UUID and hash seed come from a digest of the tree (path, type, mode,
# owner, size, link target, content), the times from SOURCE_DATE_EPOCH=0, the defaults from the pinned config.
read -r uuid size_mb < <(python3 -I "$IMAGE_PY" layout "$r")
mkdir -p "$out"
img=$out/$IMAGE_NAME.ext4
truncate -s "${size_mb}M" "$img"
SOURCE_DATE_EPOCH=0 E2FSPROGS_FAKE_TIME=0 mkfs.ext4 -q -F -L openswarm-root -U "$uuid" -b 4096 -I 256 \
  -O ^has_journal -E "hash_seed=$uuid,root_owner=0:0,lazy_itable_init=0,nodiscard" -d "$r" "$img"
drive_sha=$(sha "$img")
printf '%s\n' "$drive_sha" > "$img.sha256"
cp etc/openswarm/launches.json "$out/launches.json"
python3 -I "$IMAGE_PY" inputs "$out" "$r" "$drive_sha"
chmod 0444 "$img" "$img.sha256" "$out/launches.json" "$out/inputs.json"
