#!/usr/bin/env bash
# Convert the guest OCI image into the read-only ext4 base drive the firecracker provider boots, cached by image id:
#   scripts/build-rootfs.sh <image ref> [drives dir]      → prints `<image id> <drive path> <drive sha256>`
# The drive is `<drives dir>/<image id hex>.ext4` (default dir ~/.cache/openswarm/drives), mode 0444, with a
# `<hex>.ext4.sha256` beside it that `prepare` checks before a run. An existing drive is kept (delete it to rebuild).
#
# Root is needed: the image's files keep their owners (root, agent 1000) only when extracted by root. Run it with sudo
# (the provider itself runs as root, docs/SANDBOXES.md). Deterministic where e2fsprogs allows: a fixed UUID and hash
# seed derived from the image id, a fixed creation time, no journal, files in sorted order; mtimes come from the image.
set -euo pipefail
ref=${1:?usage: build-rootfs.sh <image ref> [drives dir]}
dir=${2:-${HOME}/.cache/openswarm/drives}
[ "$(id -u)" = 0 ] || { echo "build-rootfs.sh: run as root (sudo): the drive must keep the image's file owners" >&2; exit 1; }
command -v docker >/dev/null || { echo "build-rootfs.sh: docker is needed to export the image" >&2; exit 1; }
command -v mkfs.ext4 >/dev/null || { echo "build-rootfs.sh: mkfs.ext4 (e2fsprogs) is needed" >&2; exit 1; }

id=$(docker image inspect --format '{{.Id}}' "$ref")
case "$id" in sha256:????????????????????????????????????????????????????????????????) ;; *)
  echo "build-rootfs.sh: $ref has no sha256 image id (got ${id:-nothing})" >&2; exit 1 ;; esac
hex=${id#sha256:}
out="$dir/$hex.ext4"
if [ -f "$out" ] && [ -f "$out.sha256" ]; then
  echo "$id $out $(cat "$out.sha256")"
  exit 0
fi
install -d -m 0755 "$dir"

work=$(mktemp -d "${TMPDIR:-/tmp}/openswarm-rootfs.XXXXXX")
cid=
cleanup() {
  [ -n "$cid" ] && docker rm -f "$cid" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

# `docker create` never starts the image; `export` gives the flattened root filesystem as a tar.
cid=$(docker create --network none "$id" /usr/local/bin/swarm-init)
mkdir "$work/root"
docker export "$cid" | tar -C "$work/root" --numeric-owner --same-owner -xpf -
docker rm -f "$cid" >/dev/null
cid=
# What a container runtime adds on export and the guest must not carry; the guest mounts its own /dev, /proc, /sys.
rm -f "$work/root/.dockerenv"
for d in dev proc sys run tmp work; do install -d "$work/root/$d"; done
chmod 1777 "$work/root/tmp"
chown 1000:1000 "$work/root/work" && chmod 0700 "$work/root/work"
[ -x "$work/root/usr/local/bin/swarm-init" ] || { echo "build-rootfs.sh: $ref has no /usr/local/bin/swarm-init" >&2; exit 1; }

# Size: the files plus a quarter, at least 64 MiB; the drive is mounted read-only, so free space is never used.
used=$(du -sm "$work/root" | cut -f1)
size=$(( used + used / 4 + 64 ))
uuid=$(printf '%s' "$hex" | sed -E 's/^(.{8})(.{4})(.{4})(.{4})(.{12}).*/\1-\2-\3-\4-\5/')
tmp="$out.tmp.$$"
rm -f "$tmp"
truncate -s "${size}M" "$tmp"
E2FSPROGS_FAKE_TIME=0 mkfs.ext4 -q -F -L openswarm-root -U "$uuid" -b 4096 -I 256 -O ^has_journal \
  -E "hash_seed=$uuid,root_owner=0:0,lazy_itable_init=0,nodiscard" -d "$work/root" "$tmp"
sum=$(sha256sum "$tmp" | cut -d' ' -f1)
chmod 0444 "$tmp"
mv -f "$tmp" "$out"
printf '%s\n' "$sum" > "$out.sha256"
chmod 0444 "$out.sha256"
echo "$id $out $sum"
