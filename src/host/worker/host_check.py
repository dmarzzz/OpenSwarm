#!/usr/bin/env python3
"""Host admission floor on a fresh worker: a real KVM VM ioctl, cgroup v2, capacity, tools.

Run as root over the bootstrap identity. Read-only apart from one KVM VM file descriptor that is
closed immediately. Prints one JSON object; exits 1 and names every failed check otherwise.
This is a coarse floor before transfer. The typed `openswarm_admission::plan` result is the
authoritative admission; this check never replaces it.
"""
import argparse
import fcntl
import json
import os
import platform
import shutil
import time
from pathlib import Path

TOOLS = ("rsync", "systemctl", "systemd-tmpfiles", "chattr", "sha256sum", "curl", "useradd", "tar")


def meminfo():
    rows = {}
    for line in Path("/proc/meminfo").read_text().splitlines():
        key, value = line.split(":", 1)
        rows[key] = int(value.split()[0]) * 1024
    return rows


def kvm():
    try:
        fd = os.open("/dev/kvm", os.O_RDWR)
    except OSError as error:
        return {"ok": False, "detail": f"open /dev/kvm: {error}"}
    try:
        version = fcntl.ioctl(fd, 0xAE00, 0)  # KVM_GET_API_VERSION
        vm = fcntl.ioctl(fd, 0xAE01, 0)  # KVM_CREATE_VM
        os.close(vm)
        return {"ok": version == 12, "api": version, "create_vm": True, "vm_closed": True}
    except OSError as error:
        return {"ok": False, "detail": f"KVM ioctl: {error}"}
    finally:
        os.close(fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--min-cpus", type=int, required=True)
    parser.add_argument("--min-memory-bytes", type=int, required=True)
    parser.add_argument("--min-disk-bytes", type=int, required=True)
    parser.add_argument("--disk-path", default="/opt")
    args = parser.parse_args()
    memory = meminfo()
    disk = shutil.disk_usage(args.disk_path)
    mounts = Path("/proc/mounts").read_text().splitlines()
    cgroup2 = any(row.split()[1:3] == ["/sys/fs/cgroup", "cgroup2"] for row in mounts)
    controllers = Path("/sys/fs/cgroup/cgroup.controllers")
    checks = {
        "root": {"ok": os.geteuid() == 0},
        "x86_64": {"ok": platform.machine() == "x86_64", "detail": platform.machine()},
        "kvm": kvm(),
        "cgroup2": {"ok": cgroup2, "controllers": controllers.read_text().split() if controllers.exists() else []},
        "cpus": {"ok": (os.cpu_count() or 0) >= args.min_cpus, "have": os.cpu_count(), "need": args.min_cpus},
        "memory": {"ok": memory["MemTotal"] >= args.min_memory_bytes, "have": memory["MemTotal"],
                   "need": args.min_memory_bytes},
        "disk": {"ok": disk.free >= args.min_disk_bytes, "have": disk.free, "need": args.min_disk_bytes},
        "tools": {"ok": all(shutil.which(t) for t in TOOLS),
                  "missing": [t for t in TOOLS if not shutil.which(t)]},
    }
    for name in ("cpu", "memory", "pids", "cpuset"):
        checks["cgroup2"]["ok"] &= name in checks["cgroup2"]["controllers"]
    failed = sorted(k for k, v in checks.items() if not v["ok"])
    print(json.dumps({"schema": "openswarm.host.host-check.v1", "ok": not failed, "failed": failed,
                      "observed_at": time.time(), "hostname": platform.node(),
                      "kernel": platform.release(), "checks": checks,
                      "smt_active": (Path("/sys/devices/system/cpu/smt/active").read_text().strip()
                                     if Path("/sys/devices/system/cpu/smt/active").exists() else None),
                      "scope": "capacity floor and a real KVM ioctl; not production isolation"},
                     sort_keys=True))
    raise SystemExit(1 if failed else 0)


if __name__ == "__main__":
    main()
