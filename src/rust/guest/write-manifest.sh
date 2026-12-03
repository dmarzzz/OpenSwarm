#!/bin/sh
# Write /etc/openswarm/launches.json (docs/GUEST-IMAGE.md §3) inside the image build, from `id=path` arguments:
#   write-manifest.sh swarm=/usr/local/bin/swarm sh=/bin/sh ?nanocodex=/usr/local/bin/nanocodex world-host=/opt/python/bin/python3.12
# A leading `?` makes a row optional (skipped when the path is not an executable file). Every row is checked as init
# checks it: the resolved path is a regular file, root's, one link, not group/other-writable, an ELF; the sha256 is of
# the file as copied. Also strips and then refuses any setuid/setgid bit anywhere in the image.
set -eu
find / -xdev -perm /6000 -type f -exec chmod a-s {} + 2>/dev/null || true
left=$(find / -xdev -perm /6000 -type f | wc -l)
[ "$left" = 0 ] || { echo "write-manifest: setuid/setgid files remain" >&2; exit 1; }
rows=
for arg in "$@"; do
  optional=0
  case "$arg" in \?*) optional=1; arg=${arg#\?} ;; esac
  id=${arg%%=*}; given=${arg#*=}
  if [ "$optional" = 1 ] && [ ! -x "$given" ]; then continue; fi
  p=$(readlink -f "$given")
  [ -f "$p" ] || { echo "manifest row $id: $p is not a regular file" >&2; exit 1; }
  [ "$(stat -c '%u %h' "$p")" = "0 1" ] || { echo "manifest row $id: $p must be root's with one link" >&2; exit 1; }
  [ $(( 0$(stat -c '%a' "$p") & 022 )) = 0 ] || { echo "manifest row $id: $p is group/other-writable" >&2; exit 1; }
  [ "$(od -An -tx1 -N4 "$p" | tr -d ' \n')" = 7f454c46 ] || { echo "manifest row $id: $p is not ELF" >&2; exit 1; }
  row=$(printf '"%s":{"path":"%s","sha256":"%s"}' "$id" "$p" "$(sha256sum "$p" | cut -d' ' -f1)")
  rows="${rows:+$rows,}$row"
done
[ -n "$rows" ] || { echo "write-manifest: no rows" >&2; exit 1; }
install -d -m 0700 -o 0 -g 0 /etc/openswarm
printf '{"v":1,"arch":"%s","rows":{%s}}\n' "$(uname -m)" "$rows" > /etc/openswarm/launches.json
chmod 0600 /etc/openswarm/launches.json; chown 0:0 /etc/openswarm/launches.json
cat /etc/openswarm/launches.json
