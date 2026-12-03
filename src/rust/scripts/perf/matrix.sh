#!/usr/bin/env bash
# A matrix of identical runs of one spec, one after another, each with the collector attached.
#   scripts/perf/matrix.sh <spec.toml> <n> <image> [runs-dir]
# Needs OPENSWARM_BIN (a release `openswarm`) and OPENSWARM_DEV_ROOT (this src/rust).
# Runs are SEQUENTIAL: never two apple runs at once. It refuses to start while another
# `openswarm run` is alive, and stops on the first failed run. Each run directory's name,
# index, exit code and wall time go into <runs-dir>/matrix-<ts>.json, rewritten after
# every run, so a stopped matrix still says what ran (state running, stopped,
# interrupted or done). The collector gives up 120 s after a run's records stop growing. Then:
#   python3 -I scripts/perf/extract.py <runs-dir>/<run>... > samples.ndjson
set -euo pipefail
spec=${1:?usage: matrix.sh <spec.toml> <n> <image> [runs-dir]}
n=${2:?n}; image=${3:?guest image}; runs=${4:-./runs}
: "${OPENSWARM_BIN:?set OPENSWARM_BIN to a release openswarm binary}"
: "${OPENSWARM_DEV_ROOT:?set OPENSWARM_DEV_ROOT to src/rust}"
export OPENSWARM_DEV_ROOT
bin=$OPENSWARM_BIN
host=${OPENSWARM_HOST:-$(hostname -s)}
case $n in ''|*[!0-9]*) echo "matrix: n must be a positive integer" >&2; exit 2;; esac
[ "$n" -ge 1 ] || { echo "matrix: n must be at least 1" >&2; exit 2; }
[ -f "$spec" ] || { echo "matrix: no spec at $spec" >&2; exit 2; }
[ -x "$bin" ] || { echo "matrix: OPENSWARM_BIN=$bin is not executable" >&2; exit 2; }
mkdir -p "$runs"

# The spec's top-level name (the first `name =` before any [table]).
experiment=$(awk '/^\[/{exit} /^[ \t]*name[ \t]*=/{sub(/^[^=]*=[ \t]*/,""); gsub(/^"|"[ \t]*(#.*)?$/,""); print; exit}' "$spec")
[ -n "$experiment" ] || experiment=$(basename "$spec" .toml)

other_run() { pgrep -f "openswarm run" >/dev/null 2>&1; }
if other_run; then
  echo "matrix: another 'openswarm run' is alive; not starting a second one" >&2; exit 3
fi
lock="$runs/.matrix.lock"
mkdir "$lock" 2>/dev/null || { echo "matrix: $lock exists (another matrix on this runs dir?)" >&2; exit 3; }

ts=$(date -u +%Y%m%dt%H%M%Sz)
manifest="$runs/matrix-$ts.json"
rows="$runs/.matrix-$ts.rows"
: > "$rows"
runpid=""; colpid=""
cleanup() {
  # A run asked to stop tears its sandboxes down; wait for it before releasing the lock.
  if [ -n "$runpid" ]; then kill "$runpid" 2>/dev/null || true; wait "$runpid" 2>/dev/null || true; fi
  [ -n "$colpid" ] && kill "$colpid" 2>/dev/null || true
  rm -f "$rows"; rmdir "$lock" 2>/dev/null || true
}
trap cleanup EXIT
trap 'write_manifest interrupted 2>/dev/null || true; echo "matrix: interrupted; $manifest" >&2; exit 130' INT TERM

now_ms() { python3 -I -c 'import time; print(int(time.time() * 1000))'; }

write_manifest() { # $1: state
  python3 -I - "$rows" "$manifest" "$experiment" "$spec" "$n" "$image" "$host" "$ts" "$1" <<'PY'
import json, os, sys
rows_path, out, experiment, spec, n, image, host, ts, state = sys.argv[1:]
runs = []
with open(rows_path) as f:
    for line in f:
        if line.strip():
            runs.append(json.loads(line))
doc = {"schema": "openswarm.perf-matrix/1", "experiment": experiment, "spec": os.path.abspath(spec),
       "n": int(n), "image": image, "host": host, "startedAt": ts, "state": state, "runs": runs}
tmp = out + ".tmp"
with open(tmp, "w") as f:
    json.dump(doc, f, indent=1)
    f.write("\n")
os.replace(tmp, out)
PY
}

# Run directories that exist before a run starts, so the new one is told apart.
snapshot() { ls -1 "$runs" 2>/dev/null | sort; }

write_manifest running
echo "matrix: $experiment x $n -> $manifest"
i=1
while [ "$i" -le "$n" ]; do
  if other_run; then
    write_manifest stopped
    echo "matrix: another 'openswarm run' is alive before run $i of $n; stopping" >&2
    exit 3
  fi
  before=$(snapshot)
  t0=$(now_ms)
  log="$runs/.matrix-$ts-$i.log"
  "$bin" run --runs "$runs" --image "$image" "$spec" > "$log" 2>&1 &
  runpid=$!
  run=""
  while :; do
    # Liveness first, then the scan: a run that writes config.json and exits in between is
    # still found by this last scan.
    alive=1; kill -0 "$runpid" 2>/dev/null || alive=0
    for d in $(comm -13 <(echo "$before") <(snapshot)); do
      if [ -d "$runs/$d" ] && [ -f "$runs/$d/config.json" ]; then run=$d; break; fi
    done
    [ -n "$run" ] && break
    [ "$alive" -eq 1 ] || break
    sleep 0.5
  done
  if [ -n "$run" ]; then
    # A run that dies without sealing would otherwise hold the collector for its default hour.
    "$bin" collector "$runs/$run" --host "$host" --idle-timeout 120 > "$runs/$run/collector.log" 2>&1 &
    colpid=$!
  fi
  set +e; wait "$runpid"; rc=$?; set -e
  runpid=""
  wall=$(( $(now_ms) - t0 ))
  col="none"
  if [ -n "$colpid" ]; then
    set +e; wait "$colpid"; crc=$?; set -e
    colpid=""; col="exit $crc"
  fi
  if [ -n "$run" ]; then mv "$log" "$runs/$run/run.log" 2>/dev/null || true; fi
  python3 -I -c 'import json,sys; a=sys.argv; print(json.dumps({"index": int(a[1]), "run": a[2] or None, "exit": int(a[3]), "wallMs": int(a[4]), "collector": a[5]}))' \
    "$i" "$run" "$rc" "$wall" "$col" >> "$rows"
  printf 'matrix: %d/%d %s exit %d wall %.1f s collector %s\n' "$i" "$n" "${run:-(no run dir)}" "$rc" "$(echo "$wall / 1000" | bc -l)" "$col"
  if [ "$rc" -ne 0 ]; then
    write_manifest "stopped"
    if [ -n "$run" ]; then log="$runs/$run/run.log"; fi
    echo "matrix: run $i of $n failed (exit $rc); stopping. log: $log" >&2
    exit 1
  fi
  write_manifest running
  i=$((i + 1))
done
write_manifest done
echo "matrix: done, $n of $n ok; $manifest"
