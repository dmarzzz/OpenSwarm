#!/usr/bin/env bash
# Live API demo on one host: a run, the collector following it, the provider serving it.
#   scripts/live-demo.sh <spec.toml> <image> [runs-dir] [port]
# Needs: a release `openswarm` on PATH or OPENSWARM_BIN, OPENSWARM_DEV_ROOT set to this src/rust.
set -euo pipefail
spec=${1:?spec.toml}; image=${2:?guest image}; runs=${3:-./runs}; port=${4:-8790}
bin=${OPENSWARM_BIN:-openswarm}
"$bin" provider --runs "$runs" --bind "127.0.0.1:$port" > "$runs/provider.log" 2>&1 &
prov=$!; trap 'kill $prov 2>/dev/null || true' EXIT
echo "provider: http://127.0.0.1:$port/v1/host (pid $prov)"
echo "viewer:   cd ~/openswarm-viewer/src/viewer && python3 -I tap/osviz.py serve --port 8797 --api http://127.0.0.1:$port"
echo "open:     http://127.0.0.1:8797/?api=http://127.0.0.1:$port"
echo "oracle:   python3 -I ~/openswarm-viewer/src/viewer/tests/live/test_conformance.py --url http://127.0.0.1:$port"
"$bin" run --runs "$runs" --image "$image" "$spec" > "$runs/run.log" 2>&1 &
runpid=$!
until d=$(ls -td "$runs"/*/ 2>/dev/null | head -1) && [ -f "$d/config.json" ]; do sleep 0.5; done
run=${d%/}; echo "run: $run"
"$bin" collector "$run" > "$run/collector.log" 2>&1 &
col=$!; echo "collector: pid $col (live/ under the run)"
wait $runpid; rc=$?
wait $col || true
echo "run exit $rc; collector: $(tail -1 "$run/collector.log")"
echo "provider still serving $run; Ctrl-C to stop"
wait $prov
