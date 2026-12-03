#!/bin/zsh
# Build the one controller binary that carries every task environment (mktasks.py output).
# The binary's source is a history-free commit: the worktree's src tree plus src/native/cooperbench-task,
# without artifacts and notes, so the bundle uploaded to a kit build host stays small.
# Usage: build.sh [OUT_DIR]   -> OUT_DIR/openswarm, OUT_DIR/slim, OUT_DIR/tasks.json
set -euo pipefail
W=${0:A:h:h:h:h:h}; O=${1:-$HOME/osw-projects/cb/bin}
T=${CARGO_TARGET_DIR:-$HOME/OpenSwarm/.build/rust/cb-native-slim/target}
[ -f $W/src/native/cooperbench-task/Dockerfile ] || { echo "run mktasks.py first" >&2; exit 1; }
cd $W
export GIT_INDEX_FILE=$(mktemp -u); git read-tree HEAD
git rm -r -q --cached artifacts notes attestations >/dev/null 2>&1 || true
git add -A src; git add -f src/native/cooperbench-task
TREE=$(git write-tree); rm -f $GIT_INDEX_FILE; unset GIT_INDEX_FILE
SLIM=$(git -c user.name=openswarm -c user.email=noreply@localhost commit-tree $TREE -m "cooperbench task kit on $(git rev-parse --short HEAD)")
S=$W/../cb-tasks-slim
[ -d $S ] || git worktree add -q --detach $S $SLIM
git -C $S checkout -q --detach $SLIM
(cd $S/src/rust && CARGO_TARGET_DIR=$T cargo build --release --locked -p openswarm 2>&1 | tail -2)
mkdir -p $O; cp $T/release/openswarm $O/openswarm.new; mv -f $O/openswarm.new $O/openswarm; echo $SLIM > $O/slim; cp $W/src/native/cooperbench-task/tasks.json $O/tasks.json
echo "slim $SLIM"; ls -la $O/openswarm | awk '{print $5" bytes"}'; $O/openswarm --version
