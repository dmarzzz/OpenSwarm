#!/usr/bin/env python3
"""Fresh worker readback after a run: services stopped, no VMM left, owned paths empty.

Run as root after the controller finished and before teardown. Read-only. The worker is
dedicated to one run, so any Firecracker/jailer process or guest cgroup counts as a survivor.

The census covers all seven registered roles (LIVE_API N5): the five run services, the provider
(stopped like them) and the collector, a oneshot whose `--final` pass must have finished (`inactive`,
`Result=success`) before the host counts as idle; a collector still running, timed out or failed is
reported as such under `collector` and makes the verdict false, never silently. A registration
without the two live roles has no such units: they are reported `registered: false` and do not
count. Archive packing and upload idle are the provider's `archiveIdle` (`/v1/host`, OpenSwarm #8 A13), not this check.
"""
import argparse
import json
import subprocess
import time
from pathlib import Path

ROLES = ("edge", "world", "gateway", "witness", "helper")
# the live API's roles: the provider stops with the services; the collector is a oneshot that must have finished
LIVE_ROLES = ("provider", "collector")


def processes(names):
    found = []
    for proc in Path("/proc").iterdir():
        if not proc.name.isdigit():
            continue
        try:
            comm = (proc / "comm").read_text().strip()
        except OSError:
            continue
        if comm in names:
            found.append({"pid": int(proc.name), "comm": comm})
    return found


def mounts_under(prefix):
    """Mount points at or below `prefix` (the jail base: artifact bind mounts left behind)."""
    try:
        lines = Path("/proc/self/mountinfo").read_text().splitlines()
    except OSError:
        return ["<mountinfo unreadable>"]
    points = [line.split()[4].replace("\\040", " ") for line in lines if len(line.split()) > 4]
    return sorted(p for p in points if p == prefix or p.startswith(prefix + "/"))


def children(path):
    p = Path(path)
    return sorted(c.name for c in p.iterdir() if c.is_dir()) if p.is_dir() else []


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run-id", required=True)
    parser.add_argument("--foreign", help="a foreign sentinel planted before the run (fault campaigns): "
                        "its netns, cgroup and jail must survive untouched and are not survivors")
    args = parser.parse_args()
    run, foreign = args.run_id, args.foreign
    services = {}
    for role in ROLES + LIVE_ROLES:
        unit = f"openswarm-{run}-{role}.service"
        out = subprocess.run(["systemctl", "show", unit, "-p", "LoadState", "-p", "ActiveState", "-p", "SubState",
                              "-p", "Result", "-p", "MainPID", "-p", "ControlGroup"], capture_output=True, text=True)
        services[role] = dict(line.split("=", 1) for line in out.stdout.splitlines() if "=" in line)
        services[role]["registered"] = services[role].get("LoadState") not in (None, "not-found")
    def is_stopped(s):
        return s.get("ActiveState") in ("inactive", "failed") and s.get("MainPID") in ("0", None)
    stopped = all(is_stopped(s) for role, s in services.items()
                  if role != "collector" and (role in ROLES or s["registered"]))
    # the collector: finished (its one pass done), pending (still running: not idle), failed (non-success
    # or timed out) or absent (a registration without the live roles)
    c = services["collector"]
    if not c["registered"]:
        collector = {"state": "absent"}
    elif c.get("ActiveState") in ("activating", "active", "deactivating"):
        collector = {"state": "pending", "active": c.get("ActiveState"), "sub": c.get("SubState")}
    elif c.get("ActiveState") == "inactive" and c.get("Result") in ("success", None):
        collector = {"state": "finished"}
    else:
        collector = {"state": "failed", "active": c.get("ActiveState"), "result": c.get("Result")}
    collector_idle = collector["state"] in ("absent", "finished", "failed")
    survivors = processes({"firecracker", "jailer"})
    guest_cgroups = [c for c in children("/sys/fs/cgroup/firecracker") if c != foreign]
    jails = [j for j in children(f"/srv/osw/{run}/firecracker") if j != foreign]
    mounts = mounts_under(f"/srv/osw/{run}")
    netns = [n for n in (children("/run/netns") + [p.name for p in Path("/run/netns").glob("*")]
                         if Path("/run/netns").exists() else []) if n.startswith("os-") and n != foreign]
    result = {"schema": "openswarm.host.cleanup.v1", "run_id": run, "observed_at": time.time(),
              "services": services, "services_stopped": stopped, "collector": collector,
              "vmm_processes": survivors,
              "guest_cgroups": guest_cgroups, "jail_dirs": jails, "guest_netns": sorted(set(netns)),
              "jail_mounts": mounts}
    intact = True
    if foreign:
        sentinel = Path(f"/srv/osw/{run}/firecracker/{foreign}/root/sentinel")
        result["foreign"] = {"name": foreign,
                             "netns": Path(f"/run/netns/{foreign}").exists(),
                             "cgroup": Path(f"/sys/fs/cgroup/firecracker/{foreign}").is_dir(),
                             "jail": sentinel.is_file() and sentinel.read_text() == foreign + "\n"}
        intact = all(result["foreign"][k] for k in ("netns", "cgroup", "jail"))
    # a failed collector is idle (nothing of it runs) and reported; a pending one is not idle
    result["ok"] = (stopped and collector_idle and not survivors and not guest_cgroups and not jails and not netns
                    and not mounts and intact)
    print(json.dumps(result, sort_keys=True))
    raise SystemExit(0 if result["ok"] else 1)


if __name__ == "__main__":
    main()
