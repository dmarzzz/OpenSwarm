#!/usr/bin/env bash
# Start Grafana natively (Homebrew), reading only the OpenSwarm provider's data API.
# Idempotent: a running instance (our pidfile, our config) is left alone.
# Writes only under $GRAFANA_DATA/native. No containers, no forwarder.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DATA="${GRAFANA_DATA:-./.grafana-data}"
NATIVE="$DATA/native"
PORT="${GRAFANA_PORT:-3001}"
# The provider to read. Any host works; the datasource may reach nothing else.
API="${OPENSWARM_API:-http://127.0.0.1:8791}"
API="${API%/}"
INFINITY_VERSION="4.1.1"

command -v grafana >/dev/null || { echo "up.sh: grafana not found; brew install grafana" >&2; exit 1; }
HOMEPATH="$(brew --prefix grafana)/share/grafana"

# The old Loki/Alloy container stack must be gone first: it is a second reader of
# the same records, and its forwarder holds :3000.
legacy=""
if command -v container >/dev/null 2>&1; then
  for c in osg-grafana osg-alloy osg-loki; do
    container inspect "$c" >/dev/null 2>&1 && legacy="$legacy $c"
  done
fi
if [ -f "$DATA/forward.pid" ] && ps -o command= -p "$(cat "$DATA/forward.pid")" 2>/dev/null | grep -q 'forward\.py'; then
  legacy="$legacy forwarder"
fi
# OSG_ALLOW_LEGACY=1 starts anyway (the ports differ, 3001 vs 3000), for side-by-side checks.
if [ -n "$legacy" ] && [ "${OSG_ALLOW_LEGACY:-}" = 1 ]; then
  echo "up.sh: warning: the old Loki/Alloy stack is still running:$legacy (OSG_ALLOW_LEGACY=1)" >&2
elif [ -n "$legacy" ]; then
  echo "up.sh: the old Loki/Alloy stack is still running:$legacy" >&2
  echo "up.sh: run $HERE/down.sh first (it stops the old stack too), then up.sh again" >&2
  exit 1
fi

mkdir -p "$NATIVE/data" "$NATIVE/logs" "$NATIVE/plugins"
chmod 700 "$NATIVE"

PID="$NATIVE/grafana.pid"
alive() { [ -f "$PID" ] && ps -o command= -p "$(cat "$PID")" 2>/dev/null | grep -q "grafana server.*$NATIVE/grafana.ini"; }

# A running instance pointed at another provider is restarted (the datasource is
# provisioned at start).
if alive && [ "$(cat "$NATIVE/api.target" 2>/dev/null)" != "$API" ]; then
  kill "$(cat "$PID")"
  for _ in $(seq 1 30); do alive || break; sleep 1; done
  if alive; then
    echo "up.sh: Grafana (pid $(cat "$PID")) did not exit 30 s after SIGTERM; not starting a second one. Stop it, then rerun." >&2
    exit 1
  fi
fi

if ! alive; then
  rm -f "$PID"
  if [ ! -f "$NATIVE/plugins/yesoreyeram-infinity-datasource/plugin.json" ]; then
    grafana cli --homepath "$HOMEPATH" --pluginsDir "$NATIVE/plugins" \
      plugins install yesoreyeram-infinity-datasource "$INFINITY_VERSION" >/dev/null
  fi

  # Admin password: $GRAFANA_ADMIN_PASSWORD, else one generated once into a 0600 file.
  # It is applied only when Grafana creates its database (first start).
  PWFILE="$NATIVE/admin-password"
  if [ -n "${GRAFANA_ADMIN_PASSWORD:-}" ]; then
    ADMIN_PW="$GRAFANA_ADMIN_PASSWORD"
  else
    if [ ! -s "$PWFILE" ]; then
      (umask 077; openssl rand -hex 16 >"$PWFILE")
    fi
    chmod 600 "$PWFILE"
    ADMIN_PW="$(cat "$PWFILE")"
  fi

  # Our config, regenerated each start. Values with paths are absolute.
  cat >"$NATIVE/grafana.ini" <<INI
[paths]
data = $NATIVE/data
logs = $NATIVE/logs
plugins = $NATIVE/plugins
provisioning = $HERE/provisioning

[server]
http_addr = 127.0.0.1
http_port = $PORT

[security]
admin_user = admin

[auth.anonymous]
enabled = true
org_role = Viewer

[dashboards]
default_home_dashboard_path = $HERE/dashboards/openswarm-latency.json

[analytics]
reporting_enabled = false
check_for_updates = false
check_for_plugin_updates = false

[plugins]
preinstall_disabled = true

[news]
news_feed_enabled = false

[log]
mode = file
INI

  echo "$API" >"$NATIVE/api.target"
  OPENSWARM_API="$API" OSG_DASHBOARDS="$HERE/dashboards" GF_SECURITY_ADMIN_PASSWORD="$ADMIN_PW" \
    nohup grafana server --homepath "$HOMEPATH" --config "$NATIVE/grafana.ini" \
    >"$NATIVE/logs/stdout.log" 2>&1 &
  echo $! >"$PID"
  disown || true
fi

for _ in $(seq 1 60); do curl -fsS "http://127.0.0.1:$PORT/api/health" >/dev/null 2>&1 && break; sleep 1; done
curl -fsS "http://127.0.0.1:$PORT/api/health" >/dev/null || { echo "up.sh: Grafana not answering on 127.0.0.1:$PORT; see $NATIVE/logs" >&2; exit 1; }
curl -fsS "$API/v1/perf/metrics" >/dev/null 2>&1 || echo "up.sh: warning: $API/v1/perf/metrics does not answer; panels will be empty until the provider runs" >&2

echo "reads   $API/v1/perf/*"
echo "grafana http://127.0.0.1:$PORT/d/openswarm-latency (pid $(cat "$PID"))"
if [ -n "${GRAFANA_ADMIN_PASSWORD:-}" ]; then echo "admin   password from \$GRAFANA_ADMIN_PASSWORD"; else echo "admin   password in $NATIVE/admin-password"; fi
