#!/usr/bin/env python3
"""Read bounded Linux host evidence; never create a directory, cgroup, account or VM."""

import argparse
import datetime
import json
import os
from pathlib import Path
import pwd
import stat

MAX_TEXT = 64 * 1024
# /proc/cpuinfo grows by about 1.3 KiB per logical CPU (its `flags` lines), so a 60-CPU host exceeds the
# planner's 64 KiB text bound; the planner reads only these keys (openswarm-admission proc.rs: `processor`
# for the CPU count, `physical id` and `core id` for the physical cores), so the probe forwards only them.
CPUINFO_MAX = 4 * 1024 * 1024
CPUINFO_KEYS = ("processor", "physical id", "core id")


def read(path, limit=MAX_TEXT):
    with open(path, "rb") as stream:
        raw = stream.read(limit + 1)
    if len(raw) > limit:
        raise ValueError(f"{path}: exceeds {limit} bytes")
    return raw.decode("utf-8")


def reduce_cpuinfo(text):
    """The `processor`, `physical id` and `core id` lines of /proc/cpuinfo with its blank separators, in order."""
    kept = []
    for line in text.splitlines():
        if not line.strip():
            if kept and kept[-1] != "":
                kept.append("")
            continue
        key = line.split(":", 1)[0].strip()
        if key in CPUINFO_KEYS:
            kept.append(line)
    return "\n".join(kept) + ("\n" if kept else "")


def read_cpuinfo(path):
    return reduce_cpuinfo(read(path, CPUINFO_MAX))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--guest-parent", default="/firecracker")
    parser.add_argument("--run-root", default="/opt/openswarm-rust")
    args = parser.parse_args()
    if not args.guest_parent.startswith("/") or ".." in Path(args.guest_parent).parts:
        raise ValueError("guest parent must be an absolute cgroup path without traversal")
    cgroup_root = Path("/sys/fs/cgroup")
    parent = cgroup_root / args.guest_parent.lstrip("/")
    errors = {}

    def observed(path, reader=read):
        try:
            return reader(path)
        except (OSError, ValueError) as error:
            errors[str(path)] = f"{type(error).__name__}: {error}"
            return None

    files = {
        "cpuinfo": "/proc/cpuinfo",
        "smt_control": "/sys/devices/system/cpu/smt/control",
        "online": "/sys/devices/system/cpu/online",
        "meminfo": "/proc/meminfo",
        "nr_open": "/proc/sys/fs/nr_open",
        "file_max": "/proc/sys/fs/file-max",
        "pid_max": "/proc/sys/kernel/pid_max",
        "threads_max": "/proc/sys/kernel/threads-max",
        "loadavg": "/proc/loadavg",
        "osrelease": "/proc/sys/kernel/osrelease",
        "cpuset_effective": str(parent / "cpuset.cpus.effective"),
    }
    sources = {name: observed(path, read_cpuinfo if name == "cpuinfo" else read) for name, path in files.items()}
    ancestors = []
    if parent.is_dir():
        cursor = cgroup_root
        for part in Path(args.guest_parent).parts[1:]:
            cursor = cursor / part
            ancestors.append(
                {
                    "path": "/" + str(cursor.relative_to(cgroup_root)),
                    **{
                        key: observed(cursor / key.replace("_", "."))
                        for key in ("cpu_max", "memory_max", "pids_max")
                    },
                }
            )
        sources["ancestors"] = ancestors
    else:
        sources["ancestors"] = None
    vulnerabilities = Path("/sys/devices/system/cpu/vulnerabilities")
    sources["vulnerabilities"] = {p.name: observed(p) for p in sorted(vulnerabilities.iterdir())}
    vfs = os.statvfs(args.run_root)
    sources["run_root_free_bytes"] = vfs.f_bavail * vfs.f_frsize
    # These are operator declarations, not values inferred from kernel counters.
    sources["topology"] = "GuestVisible"
    sources["mitigation_mode"] = "Development"
    sources["physical_attested"] = []
    sources["sibling_cpu_reservations"] = None
    children = sorted(p for p in cgroup_root.iterdir() if p.is_dir())
    if len(children) > 256:
        raise ValueError("too many root cgroups")
    cgroups = {}
    for child in children:
        cgroups["/" + child.name] = {
            name: observed(child / name)
            for name in (
                "cpu.max",
                "memory.max",
                "memory.current",
                "pids.max",
                "pids.current",
                "cpuset.cpus.effective",
                "cgroup.procs",
            )
            if (child / name).exists()
        }
    roles = {}
    for uid in range(2001, 2007):
        try:
            entry = pwd.getpwuid(uid)
            roles[str(uid)] = {"user": entry.pw_name, "gid": entry.pw_gid}
        except KeyError:
            roles[str(uid)] = None
    out = {
        "schema": "openswarm.native-host-probe.v1",
        "observed_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "hostname": os.uname().nodename,
        "euid": os.geteuid(),
        "guest_parent": args.guest_parent,
        "guest_parent_exists": parent.is_dir(),
        "run_root": args.run_root,
        "run_root_device": os.stat(args.run_root).st_dev,
        "sources": sources,
        "root_cgroups": cgroups,
        "role_accounts": roles,
        "kvm_device": stat.S_ISCHR(os.stat("/dev/kvm").st_mode),
        "errors": errors,
        "unavailable": [
            "operator sibling CPU reservation policy",
            "final guest image bytes/digest",
            "final world bundle bytes/digest",
        ],
    }
    print(json.dumps(out, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
