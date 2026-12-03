#!/bin/sh
# Root-only bootstrap of one registered OpenSwarm run on the isolated Linux test host
# (docs/RUST_NATIVE_CONTROLLER.md "Registration steps"). Run over the bootstrap SSH identity:
#
#   sudo sh src/native/bootstrap.sh /etc/openswarm/registration.toml
#
# It creates the six role accounts and the endpoint groups with the registered ids, runs
# `openswarm native register` (root-only, no cloud calls), applies the tmpfiles entry, reloads
# systemd, marks the descriptor immutable and starts the run's target. It never prints a secret
# and never grants the controller sudo. Idempotent accounts; registration itself refuses a second
# run with the same id. The optional second argument --prepare-only seals files and reloads the
# manager without enabling or starting the target. Its external owner must verify and activate it.
set -eu

INPUT=${1:?registration.toml}
MODE=${2:-start}
case "$MODE" in
    start|--prepare-only) ;;
    *) echo "bootstrap: expected registration.toml [--prepare-only]" >&2; exit 1 ;;
esac
test "$#" -le 2 || { echo "bootstrap: too many arguments" >&2; exit 1; }
OPENSWARM=${OPENSWARM:-/usr/libexec/openswarm/openswarm}

if [ "$(id -u)" != 0 ]; then
    echo "bootstrap: root only (this is uid $(id -u))" >&2
    exit 1
fi
if [ "$(uname -s)" != Linux ]; then
    echo "bootstrap: Linux only" >&2
    exit 1
fi
command -v systemctl >/dev/null || { echo "bootstrap: systemd is required" >&2; exit 1; }
test -x "$OPENSWARM" || { echo "bootstrap: $OPENSWARM is not an executable" >&2; exit 1; }

RUN_ID=$(sed -n 's/^run_id *= *"\([a-z0-9-]*\)".*/\1/p' "$INPUT" | head -1)
test -n "$RUN_ID" || { echo "bootstrap: no run_id in $INPUT" >&2; exit 1; }

# 1. accounts: users with their primary groups, then the endpoint groups and memberships. The
#    listing goes through a private temporary file under a root-only directory (never /tmp).
umask 077
WORK=$(mktemp -d /root/.openswarm-bootstrap.XXXXXX)
# These fixed-name stderr spans are advisory monotonic diagnostics. Clock or
# stderr failures must not alter bootstrap's status, stdout or security checks.
# Python is optional for these timers; missing coverage remains unknown.
# Each shell span includes clock-helper startup/exit overhead. These are coarse
# substeps, not sub-millisecond measurements; client/phase timers include it too.
PROFILE_NAME=
PROFILE_START=
PROFILE_ENABLED=${OPENSWARM_SETUP_PROFILE:-0}
profile_now() {
    # CLOCK_MONOTONIC has one host origin even on older Python/macOS fixture
    # runners, where monotonic_ns used a process-relative origin before 3.10.
    python3 -I -c 'import time; print(time.clock_gettime_ns(time.CLOCK_MONOTONIC))' 2>/dev/null || :
}
profile_begin() {
    [ "$PROFILE_ENABLED" = 1 ] || return 0
    PROFILE_NAME=$1
    PROFILE_START=$(profile_now)
    return 0
}
profile_end() {
    if [ -n "$PROFILE_NAME" ]; then
        PROFILE_END=$(profile_now)
        case "$PROFILE_START:$PROFILE_END" in
            *[!0-9:]*|:*|*:) ;;
            *)
                if [ "$PROFILE_END" -ge "$PROFILE_START" ]; then
                    # Ignore a closed diagnostic pipe only in this subshell;
                    # the bootstrap and its real operations keep their signals.
                    (trap '' PIPE; printf 'OSW_SETUP_V1 %s %s %s\n' "$PROFILE_NAME" "$((PROFILE_END - PROFILE_START))" "$1" >&2) || :
                fi ;;
        esac
    fi
    PROFILE_NAME=
    return 0
}
finish_bootstrap() {
    BOOT_STATUS=$?
    trap - EXIT
    if [ "$BOOT_STATUS" = 0 ]; then profile_end ok; else profile_end failed; fi
    rm -rf "$WORK"
    exit "$BOOT_STATUS"
}
trap finish_bootstrap EXIT
ACCOUNTS="$WORK/accounts.txt"
profile_begin bootstrap.accounts-plan
"$OPENSWARM" native accounts --input "$INPUT" > "$ACCOUNTS"
profile_end ok
profile_begin bootstrap.accounts-apply
while read -r kind a b c d; do
    case "$kind" in
        user)
            getent group "$c" >/dev/null || groupadd -g "$d" "$c"
            getent passwd "$a" >/dev/null || useradd -u "$b" -g "$c" -M -N -s /usr/sbin/nologin -d /nonexistent "$a"
            ;;
        group)
            # Per-run endpoint groups use fixed gids. A failed earlier run on this host can still hold the gid under
            # its own name (osw-<run>-<slot>); remove it when that run's services are gone, refuse while it is live.
            if ! getent group "$a" >/dev/null; then
                stale=$(getent group "$b" | cut -d: -f1)
                if [ -n "$stale" ]; then
                    case "$stale" in
                        osw-*-*)
                            prev=${stale#osw-}; prev=${prev%-*}
                            if systemctl is-active --quiet "openswarm-$prev-helper.service"; then
                                echo "bootstrap: gid $b is held by $stale of the live run $prev" >&2; exit 1
                            fi
                            groupdel "$stale" ;;
                        *) echo "bootstrap: gid $b is taken by $stale" >&2; exit 1 ;;
                    esac
                fi
                groupadd -g "$b" "$a"
            fi
            ;;
        member)
            usermod -aG "$a" "$b"
            ;;
    esac
done < "$ACCOUNTS"

# 2. the controller has no sudo: refuse to continue if an entry grants it
CONTROLLER=$(sed -n '/^\[roles.coordinator\]/,/^\[/{s/^user *= *"\(.*\)".*/\1/p;}' "$INPUT" | head -1)
if grep -rqs "^$CONTROLLER" /etc/sudoers /etc/sudoers.d 2>/dev/null; then
    echo "bootstrap: $CONTROLLER has a sudoers entry; remove it" >&2
    exit 1
fi

profile_end ok

# 3. registration: descriptor, recipes, configs, units, tmpfiles, sealed secrets
profile_begin bootstrap.register
"$OPENSWARM" native register --input "$INPUT"
profile_end ok

# 4. directories, units, session caps, immutability. The coordinator/observer caps are drop-ins
#    on user-<uid>.slice (applied to every logind session of those users after daemon-reload)
#    and limits.d nofile entries (applied at the next login); the controller refuses to run
#    outside user-<coordinator uid>.slice.
profile_begin bootstrap.tmpfiles
systemd-tmpfiles --create "/etc/tmpfiles.d/openswarm-$RUN_ID.conf"
profile_end ok
profile_begin bootstrap.daemon-reload
systemctl daemon-reload
profile_end ok
profile_begin bootstrap.descriptor-protect
DESCRIPTOR="/etc/openswarm/deployments/$RUN_ID/deployment.json"
chattr +i "$DESCRIPTOR" 2>/dev/null || echo "bootstrap: chattr +i unsupported here; the descriptor stays 0444 root-owned" >&2
profile_end ok
if [ "$MODE" = --prepare-only ]; then
    # The external deadline owner binds the sealed files and loaded units before
    # its separately recorded activation. Preparation never enables boot start.
    echo "bootstrap: prepared $RUN_ID; descriptor $DESCRIPTOR; services not started"
    exit 0
fi
profile_begin bootstrap.activation
systemctl enable --now "openswarm-$RUN_ID.target"
profile_end ok
profile_begin bootstrap.readiness
# Type=simple reports a started process before its sockets are ready. Wait for the
# registered services to bind before handing the deployment to the controller;
# that controller still performs all ownership/mode and peer-credential checks.
WAITED=0
while :; do
    READY=1
    for ROLE in edge world gateway witness helper provider; do
        # the provider (LIVE_API N5) is rendered only for a registration with the collector and provider roles
        if [ "$ROLE" = provider ] && ! systemctl cat "openswarm-$RUN_ID-provider.service" >/dev/null 2>&1; then
            continue
        fi
        STATUS=$(systemctl show "openswarm-$RUN_ID-$ROLE.service" -p ActiveState --value)
        case "$STATUS" in
            failed|inactive)
                echo "bootstrap: $ROLE stopped before readiness ($STATUS)" >&2
                exit 1
                ;;
            active) ;;
            *) READY=0 ;;
        esac
    done
    for ENDPOINT in lifecycle/control.sock lifecycle/stop.sock \
        world/agent.sock world/control.sock world/observer.sock \
        world-live/world-live.sock world-replay/world-replay.sock \
        gateway-model/gateway-model.sock gateway-admin/gateway-admin.sock \
        witness-input/witness-input.sock witness-verify/witness-verify.sock \
        witness-observe/witness-observe.sock; do
        test -S "/run/openswarm/$RUN_ID/$ENDPOINT" || READY=0
    done
    test "$READY" = 1 && break
    if [ "$WAITED" -ge 60 ]; then
        echo "bootstrap: registered service sockets not ready within 60s" >&2
        exit 1
    fi
    sleep 1
    WAITED=$((WAITED + 1))
done

profile_end ok
echo "bootstrap: registered $RUN_ID; descriptor $DESCRIPTOR"
echo "bootstrap: controller runs as $CONTROLLER: openswarm run --deployment $DESCRIPTOR /etc/openswarm/deployments/$RUN_ID/spec.toml"
