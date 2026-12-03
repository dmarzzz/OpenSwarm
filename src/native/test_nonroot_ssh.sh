#!/bin/sh
# The nonroot-SSH fixture test: run over the controller's SSH identity on the registered host,
#
#   ssh -o StrictHostKeyChecking=yes openswarm-controller@<host> sh -s <run id> < src/native/test_nonroot_ssh.sh
#
# It proves, from the controller's own uid, that the controller is not root, has no sudo, cannot
# read any sealed secret or the Witness receipts, cannot write the registry, can traverse exactly
# its endpoint directories, and that every registered service runs as its own distinct uid. Each
# check prints `ok`/`FAIL name: detail`; the receipt lands at
# `$EVIDENCE/ssh-<stamp>.json` (default .runs/rust-migration/native). Exit 1 on any FAIL.
set -u
RUN_ID=${1:?run id}
EVIDENCE=${EVIDENCE:-.runs/rust-migration/native}
DEP="/etc/openswarm/deployments/$RUN_ID"
STATE="/var/lib/openswarm/$RUN_ID"
RUNDIR="/run/openswarm/$RUN_ID"
fails=0
lines=""
check() { # name, ok(0/1), detail
    if [ "$2" = 0 ]; then echo "ok   $1: $3"; lines="$lines{\"name\":\"$1\",\"ok\":true,\"detail\":\"$3\"},"
    else echo "FAIL $1: $3"; fails=$((fails + 1)); lines="$lines{\"name\":\"$1\",\"ok\":false,\"detail\":\"$3\"},"; fi
}

uid=$(id -u)
[ "$uid" != 0 ]; check not-root $? "uid $uid"
sudo -n true >/dev/null 2>&1; [ $? != 0 ]; check no-sudo $? "sudo -n true refused"
[ -z "$(find /etc/sudoers /etc/sudoers.d -type f 2>/dev/null | xargs grep -ls "$(id -un)" 2>/dev/null)" ]; check no-sudoers-entry $? "no entry names $(id -un)"
test -r "$DEP/deployment.json"; check descriptor-readable $? "$DEP/deployment.json"
[ "$(stat -c %u "$DEP/deployment.json")" = 0 ]; check descriptor-root-owned $? "owner $(stat -c %u:%a "$DEP/deployment.json")"
for s in tag.edge tag.world tag.gateway provider.key; do
    if [ -e "$STATE/secrets/$s" ]; then
        cat "$STATE/secrets/$s" >/dev/null 2>&1; [ $? != 0 ]; check "secret-sealed-$s" $? "read refused"
    fi
done
ls "$STATE/secrets" >/dev/null 2>&1; [ $? != 0 ]; check secrets-unlistable $? "ls refused"
ls "$STATE/receipts" >/dev/null 2>&1; [ $? != 0 ]; check receipts-unreadable $? "the Witness alone reads receipts"
touch "$DEP/x" 2>/dev/null; [ $? != 0 ]; check registry-unwritable $? "touch refused"
# Each endpoint is a socket at its registered path (src/rust/bin/openswarm/src/native/register.rs):
# several share a directory (lifecycle/, world/), so check the socket, not a directory named after
# the endpoint. The controller traverses the socket's directory, may connect (the socket is
# group-writable for it) and cannot write the directory; closed endpoints refuse the connect.
for e in lifecycle-control:lifecycle/control.sock lifecycle-stop:lifecycle/stop.sock \
         world-control:world/control.sock gateway-admin:gateway-admin/gateway-admin.sock \
         witness-verify:witness-verify/witness-verify.sock; do
    name=${e%%:*}; sock=$RUNDIR/${e#*:}; dir=$(dirname "$sock")
    test -x "$dir"; check "endpoint-traversable-$name" $? "$dir"
    test -S "$sock" && test -w "$sock"; check "endpoint-connectable-$name" $? "$sock"
    test -w "$dir"; [ $? != 0 ]; check "endpoint-not-writable-$name" $? "directory write refused"
done
for e in world-agent:world/agent.sock gateway-model:gateway-model/gateway-model.sock \
         witness-input:witness-input/witness-input.sock; do
    name=${e%%:*}; sock=$RUNDIR/${e#*:}
    test -w "$sock"; [ $? != 0 ]; check "endpoint-closed-$name" $? "connect refused"
done
seen=""
for svc in edge world gateway witness helper; do
    pid=$(systemctl show -p MainPID --value "openswarm-$RUN_ID-$svc.service" 2>/dev/null)
    if [ -n "$pid" ] && [ "$pid" != 0 ]; then
        suid=$(stat -c %u "/proc/$pid" 2>/dev/null || echo "?")
        case " $seen " in *" $suid "*) check "service-uid-distinct-$svc" 1 "uid $suid repeats";; *) check "service-uid-distinct-$svc" 0 "uid $suid";; esac
        seen="$seen $suid"
        [ "$suid" != "$uid" ]; check "service-not-controller-$svc" $? "uid $suid"
        cg=$(cat "/proc/$pid/cgroup" 2>/dev/null)
        case "$cg" in *"openswarm-$RUN_ID-$svc.slice"*) check "service-slice-$svc" 0 "$cg";; *) check "service-slice-$svc" 1 "$cg";; esac
    else
        check "service-running-$svc" 1 "no main pid (unit absent or down)"
    fi
done
mkdir -p "$EVIDENCE"
stamp=$(date -u +%Y%m%dT%H%M%SZ)
printf '{"run_id":"%s","uid":%s,"host":"%s","at":"%s","checks":[%s],"fails":%s}\n' "$RUN_ID" "$uid" "$(hostname)" "$stamp" "${lines%,}" "$fails" > "$EVIDENCE/ssh-$stamp.json"
echo "receipt $EVIDENCE/ssh-$stamp.json ($fails failed)"
[ "$fails" = 0 ]
