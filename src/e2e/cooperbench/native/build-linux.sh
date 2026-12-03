#!/usr/bin/env bash
# build.sh for a Linux controller machine: the same history-free commit and the same
# `cargo build --release --locked -p openswarm`, in bash. The Mac script stays as it is.
# Usage: build-linux.sh [OUT_DIR]   -> OUT_DIR/openswarm, OUT_DIR/libexec/openswarm, OUT_DIR/slim, OUT_DIR/tasks.json
#
# Differences from build.sh:
# - One build at a time is kept by a file lock beside the cargo target directory (builds share that directory and
#   the slim worktree); a second build waits. There is no BUILD.lock folder to make or remove.
# - OUT_DIR/openswarm is a launcher wrapper and the built binary is OUT_DIR/libexec/openswarm. The wrapper reads the
#   DigitalOcean token from a 0600 file (OSW_DO_TOKEN_FILE, default ~/osw/secrets/digitalocean.token) into
#   DIGITALOCEAN_TOKEN for that one process, the name targets.toml passes to the target plugin, and puts
#   ~/.local/bin (OpenTofu) on its PATH. The token is in no shell profile and no other process's environment.
set -euo pipefail
W=$(cd "$(dirname "$(readlink -f "$0")")/../../../.." && pwd)
O=${1:-$HOME/osw/bin/$(basename "$W")}
T=${CARGO_TARGET_DIR:-$HOME/osw/target}
export PATH="$HOME/.cargo/bin:$PATH"
[ -f "$W/src/native/cooperbench-task/Dockerfile" ] || { echo "run mktasks.py first" >&2; exit 1; }
mkdir -p "$T" "$O/libexec"
exec 9>"$T/../build.lock"
flock 9
cd "$W"
GIT_INDEX_FILE=$(mktemp -u); export GIT_INDEX_FILE
git read-tree HEAD
# --sparse: the checkout here leaves artifacts/ out, and without it git rm refuses the whole removal
git rm -r -q --cached --sparse artifacts notes attestations >/dev/null 2>&1 || true
git add -A src; git add -f src/native/cooperbench-task
TREE=$(git write-tree); rm -f "$GIT_INDEX_FILE"; unset GIT_INDEX_FILE
if git ls-tree --name-only "$TREE" | grep -qx artifacts; then echo "slim tree still holds artifacts/" >&2; exit 1; fi
SLIM=$(git -c user.name=openswarm -c user.email=noreply@localhost commit-tree "$TREE" -m "cooperbench task kit on $(git rev-parse --short HEAD)")
S=$W/../cb-tasks-slim
[ -d "$S" ] || git worktree add -q --detach "$S" "$SLIM"
git -C "$S" checkout -q --detach "$SLIM"
(cd "$S/src/rust" && CARGO_TARGET_DIR=$T cargo build --release --locked -p openswarm 2>&1 | tail -2)
cp "$T/release/openswarm" "$O/libexec/openswarm.new"; mv -f "$O/libexec/openswarm.new" "$O/libexec/openswarm"
cat > "$O/openswarm.new" <<'EOF'
#!/usr/bin/env bash
# Written by build-linux.sh. Runs the launcher beside it with the DigitalOcean token in this process only.
set -euo pipefail
f=${OSW_DO_TOKEN_FILE:-$HOME/osw/secrets/digitalocean.token}
if [ -f "$f" ]; then
  [ "$(stat -c %a "$f")" = 600 ] || { echo "openswarm wrapper: $f must be mode 0600" >&2; exit 78; }
  DIGITALOCEAN_TOKEN=$(<"$f"); export DIGITALOCEAN_TOKEN
fi
export PATH="$HOME/.local/bin:$PATH"
exec "$(dirname "$(readlink -f "$0")")/libexec/openswarm" "$@"
EOF
chmod 0755 "$O/openswarm.new"; mv -f "$O/openswarm.new" "$O/openswarm"
echo "$SLIM" > "$O/slim"; cp "$W/src/native/cooperbench-task/tasks.json" "$O/tasks.json"
echo "slim $SLIM"; stat -c '%s bytes' "$O/libexec/openswarm"; "$O/openswarm" --version
