#!/bin/bash
# idea -> configured world -> deployed on DigitalOcean, timed. Usage: journey.sh NAME WORLD AGENTS 'k=v' ['k=v' ...]
# Each stderr line of every verb is stamped with seconds since T0; the record is journey-NAME.log.
# JOURNEY_TTL sets the lease TTL; JOURNEY_FAULTS a lifecycle fault plan (run --on --faults, development campaigns).
set -u
NAME=$1; WORLD=$2; AGENTS=$3; shift 3
B=${OPENSWARM_BIN:-$HOME/.cache/osw-seamless/release/openswarm}
export PATH=$(dirname "$B"):$PATH
WORK=${JOURNEY_WORK:-$HOME/osw-journeys}; mkdir -p "$WORK"; cd "$WORK"
LOG=$WORK/journey-$NAME.log; : > "$LOG"
T0=$(python3 -c 'import time; print(time.time())')
stamp() { python3 -u -c '
import sys, time
t0 = float(sys.argv[1]); tag = sys.argv[2]
for line in sys.stdin:
    sys.stdout.write(f"[{time.time() - t0:7.1f}s] {tag} {line}"); sys.stdout.flush()' "$T0" "$1" | tee -a "$LOG"; }
echo "T0 $(date -u +%FT%TZ) binary $($B --version) world $WORLD agents $AGENTS knobs $*" | tee -a "$LOG"
rm -rf "$NAME"
openswarm new "$NAME" --from "$WORLD" 2>&1 | stamp new
cd "$NAME"
python3 -I "$(dirname "$0")/edit_spec.py" "$AGENTS" "$@" 2>&1 | stamp edit
openswarm check 2>&1 | stamp check
openswarm run --on do --plan 2>&1 | stamp plan
openswarm run --on do ${JOURNEY_TTL:+--ttl "$JOURNEY_TTL"} ${JOURNEY_FAULTS:+--faults "$JOURNEY_FAULTS"} 2>&1 | stamp run
RUN_EXIT=${PIPESTATUS[0]}
# the canary: a run that "completed" with no agent acting is a regression, never a pass (exit 3 = inert since
# aa5e328; the actions count is checked too for older binaries)
if [ "$RUN_EXIT" = 3 ] || grep -q '"outcome": "inert"' "$LOG" || grep -qE '"actions": 0[,}]' "$LOG"; then
  echo "[canary] INERT: no agent acted; this journey FAILED" | tee -a "$LOG"; RUN_EXIT=3
fi
echo "[done] exit $RUN_EXIT total $(python3 -c "import time; print(round(time.time()-$T0,1))") s" | tee -a "$LOG"
exit "$RUN_EXIT"
