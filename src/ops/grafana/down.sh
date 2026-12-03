#!/usr/bin/env bash
# Stop the native Grafana that up.sh started (by its pidfile, never by name).
# Also stops the old Loki/Alloy container stack and its forwarder if they are
# still around. Data under $GRAFANA_DATA is kept.
set -uo pipefail
DATA="${GRAFANA_DATA:-./.grafana-data}"
NATIVE="$DATA/native"

PID="$NATIVE/grafana.pid"
if [ -f "$PID" ]; then
  pid="$(cat "$PID")"
  # Only if the PID is still our Grafana (our config), not a reused PID.
  if ps -o command= -p "$pid" 2>/dev/null | grep -q "grafana server.*$NATIVE/grafana.ini"; then
    kill "$pid" && echo "stopped grafana ($pid)"
  fi
  rm -f "$PID"
fi

# ---- the old stack (Loki, Alloy, containerized Grafana, forward.py)
if [ -f "$DATA/forward.pid" ]; then
  pid="$(cat "$DATA/forward.pid")"
  if ps -o command= -p "$pid" 2>/dev/null | grep -q 'forward\.py'; then
    kill "$pid" && echo "stopped forwarder"
  fi
  rm -f "$DATA/forward.pid" "$DATA/forward.target"
fi
if command -v container >/dev/null 2>&1; then
  for c in osg-grafana osg-alloy osg-loki; do
    if container inspect "$c" >/dev/null 2>&1; then
      container stop "$c" >/dev/null 2>&1 || true
      container rm "$c" >/dev/null 2>&1 && echo "removed $c"
    fi
  done
fi
