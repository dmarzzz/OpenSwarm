#!/usr/bin/env python3
"""Owned Linux service controls for the fixed instrumentation pilot.

Only installed, source-pinned operators call this helper. It never accepts guest
input or credentials. It prepares diagnostics around a separately authorized
native run; it does not execute native work or bypass lifecycle checks.
"""

import argparse
import fnmatch
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import socket
import stat
import subprocess
import sys
import time

ROOT = Path("/opt/openswarm-metrics-trace")
SERVICES = ["openswarm-exporter", "prometheus", "prometheus-node-exporter"]


_spec = importlib.util.spec_from_file_location(
    "metrics_campaign", Path(__file__).with_name("metrics_campaign.py")
)
campaign = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(campaign)


def need(value, why):
    if not value:
        raise RuntimeError(why)


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def save(path, value):
    with Path(path).open("x") as out:
        os.chmod(path, 0o600)
        json.dump(value, out, sort_keys=True, indent=2)
        out.write("\n")


def command(argv, timeout=30):
    result = subprocess.run(argv, capture_output=True, text=True, timeout=timeout)
    need(result.returncode == 0, "operator command failed")
    return result.stdout


def wait_for(check, seconds):
    deadline = time.monotonic() + seconds
    while True:
        value = check()
        if value:
            return value
        need(time.monotonic() < deadline, "readiness deadline")
        time.sleep(0.1)


def status(unit):
    text = command(
        [
            "systemctl",
            "show",
            unit,
            "--property=MainPID",
            "--property=ActiveState",
            "--property=Result",
            "--property=MemoryMax",
            "--property=TasksMax",
            "--property=ExecStart",
        ]
    )
    return dict(line.split("=", 1) for line in text.splitlines())


def host_boot_id():
    return Path("/proc/sys/kernel/random/boot_id").read_text().strip()


def context(path, expected, run, action):
    need(os.geteuid() == 0 and sys.platform == "linux", "Linux root operator required")
    need(path == ROOT / "campaign.json" and digest(path) == expected, "campaign identity")
    config = json.loads(path.read_text())
    need(
        ROOT.resolve(strict=True) == ROOT and ROOT.stat().st_mode & 0o077 == 0,
        "private campaign root",
    )
    need(host_boot_id() == config["boot_id"], "host boot changed")
    # Expiry prevents admission, never authenticated owned cleanup/readback.
    # Source drift also invalidates evidence but must not disable shutdown.
    drift = []
    for name, sha in config["files"].items():
        try:
            if digest(name) != sha:
                drift.append(name)
        except FileNotFoundError:
            drift.append(name)
    if action == "arm":
        need(
            time.time() < config["expires_at"] and not drift,
            "lease expired or installed source changed",
        )
    config["observed_source_drift"] = drift
    row = next((item for item in config["allocation"] if item["run"] == run), None)
    need(
        row is not None
        and re.fullmatch(r"(?:metricstrace|metricsconfirm)-p[0-9]{1,2}-(on|off)", run),
        "run allocation",
    )
    return config, row, ROOT / run


def sender_processes():
    """Read-only census, returning identities rather than arbitrary command lines."""
    found = []
    for directory in Path("/proc").iterdir():
        if not directory.name.isdecimal():
            continue
        try:
            name = (directory / "comm").read_text().strip()
            args = (directory / "cmdline").read_bytes().split(b"\0")
            is_wrapper = (
                any(arg.endswith(b"/sender_trace.py") for arg in args) and b"sender" in args
            )
            if name != "rsync" and not is_wrapper:
                continue
            raw = (directory / "stat").read_text()
            found.append(
                {
                    "pid": int(directory.name),
                    "name": name,
                    "start_ticks": int(raw[raw.rfind(")") + 2 :].split()[19]),
                    "wrapper": is_wrapper,
                }
            )
        except (FileNotFoundError, ProcessLookupError):
            pass
    return found


def arm(config, row, out):
    need(config["expires_at"] - time.time() >= 900, "no new arm in final fifteen minutes")
    need(not out.exists() and not sender_processes(), "arm already exists or sender active")
    run_root = Path("/var/lib/openswarm") / row["run"]
    need(run_root.is_dir() and not run_root.is_symlink(), "native run not prepared")
    history = json.loads((ROOT / "history.json").read_text())
    need(digest(ROOT / "history.json") == config["history_sha256"], "history manifest changed")
    expected = {item["path"].split("/")[0] for item in history} | {row["run"]}
    need(
        {p.name for p in run_root.parent.iterdir()} == expected,
        "unexpected retained run population",
    )
    for item in history:
        path = run_root.parent / item["path"]
        need(
            path.stat().st_size == item["bytes"] and digest(path) == item["sha256"],
            "history bytes changed",
        )
    enabled, profile = campaign.conditions(config, row["mode"])
    out.mkdir(mode=0o700)
    command(["systemctl", "stop", *SERVICES])
    need(
        all(status(name)["ActiveState"] == "inactive" for name in SERVICES),
        "metrics failed to stop",
    )
    drop = Path("/etc/systemd/system/openswarm-exporter.service.d")
    drop.mkdir(exist_ok=True)
    # Identical task/memory and restart policy in both arms. No CPU quota, affinity
    # or niceness changes. Production command is the uninstrumented control.
    service = "[Service]\nMemoryMax=192M\nTasksMax=64\nRestart=no\nTimeoutStopSec=10\nExecStart=\n"
    exporter_sha = config["files"]["/opt/openswarm-metrics/exporter.py"]
    if campaign.conditions(config, row["mode"])[1]:
        service += (
            "ExecStart=/usr/bin/python3 -IB "
            + str(ROOT / "stage/metrics_trace.py")
            + " --source /opt/openswarm-metrics/exporter.py --source-sha256 "
            + exporter_sha
            + " --profile on --output "
            + str(out / "render")
            + " --max-seconds 600\n"
        )
    else:
        service += "ExecStart=/usr/bin/python3 -I /opt/openswarm-metrics/exporter.py\n"
    (drop / "pilot.conf").write_text(service)
    sender_config = None
    if campaign.conditions(config, row["mode"])[1]:
        (out / "sender").mkdir(mode=0o700)
        (out / "sender_trace.py").write_bytes((ROOT / "stage/sender_trace.py").read_bytes())
        os.chmod(out / "sender_trace.py", 0o400)
        sender_config = {
            "schema": "openswarm.viewer-sender-intervals.v1",
            "run_root": str(run_root),
            "argv": [*config["sender_prefix"], ".", str(run_root) + "/"],
            "socket": str(out / "sender/sender.sock"),
            "rsync_sha256": config["rsync_sha256"],
            "boot_id": config["boot_id"],
        }
        save(out / "config.json", sender_config)
        command(
            [
                "systemd-run",
                "--unit=osw-trace-" + row["run"],
                "--property=RuntimeMaxSec=620",
                "--property=MemoryMax=64M",
                "--property=TasksMax=16",
                "--property=TimeoutStopSec=10",
                "/usr/bin/python3",
                "-IB",
                str(out / "sender_trace.py"),
                "collect",
                "--directory",
                str(out / "sender"),
                "--max-seconds",
                "600",
            ]
        )
        wait_for(lambda: (out / "sender/ready.json").exists(), 10)
    command(["systemctl", "daemon-reload"])
    if enabled:
        command(["systemctl", "start", *SERVICES])
    if campaign.conditions(config, row["mode"])[1]:
        wait_for(lambda: (out / "render/ready.json").exists(), 10)
    # Keep warm-up equal and outside the ping window. Readiness requests are not
    # made to the render endpoint, so measured render count is scrape-owned.
    warmed = time.monotonic() + 20
    wait_for(lambda: time.monotonic() >= warmed, 22)
    states = {name: status(name) for name in SERVICES}
    need(
        all(
            (v["ActiveState"] == "active" and int(v["MainPID"]) > 0)
            if enabled
            else (v["ActiveState"] == "inactive" and v["MainPID"] == "0")
            for v in states.values()
        ),
        "metrics readiness",
    )
    need(
        states["openswarm-exporter"]["MemoryMax"] == str(192 << 20)
        and states["openswarm-exporter"]["TasksMax"] == "64",
        "exporter bounds",
    )
    for port in (9090, 9100, 9101):
        with socket.socket() as sock:
            need(
                (sock.connect_ex(("127.0.0.1", port)) == 0) == enabled,
                "metrics listener condition mismatch",
            )
    command(
        [
            "systemd-run",
            "--unit=osw-observer-" + row["run"],
            "--property=RuntimeMaxSec=630",
            # The observer exits after writing its stop-file receipt. Retain its
            # unit until finish explicitly stops it, so systemd cannot unload
            # successful exit evidence before the termination checks.
            "--property=RemainAfterExit=yes",
            "--property=MemoryMax=128M",
            "--property=TasksMax=8",
            "/usr/bin/python3",
            "-IB",
            str(ROOT / "stage/native_observer.py"),
            str(out / "observer"),
            "on" if enabled else "off",
        ]
    )
    wait_for(lambda: (out / "observer/samples.jsonl").exists(), 10)
    result = {
        "armed": True,
        "experiment": campaign.kind(config),
        "metrics_enabled": enabled,
        "host_diagnostics": profile,
        "mode": row["mode"],
        "boot_id": config["boot_id"],
        "history_sha256": config["history_sha256"],
        "at": time.time(),
        "main_pids": {name: int(value["MainPID"]) for name, value in states.items()},
        "services": states,
        "exporter_dropin_sha256": digest(drop / "pilot.conf"),
        "sender_config_sha256": digest(out / "config.json") if sender_config else None,
        "remote_directory": str(out),
        "campaign_sha256": digest(ROOT / "campaign.json"),
    }
    save(out / "armed.json", result)
    return result


def finish(config, row, out):
    need(out.is_dir(), "arm absent")
    if (out / "finished.json").exists():
        # Preserve the first outcome. A subsequent cloud cleanup may still be
        # required; it must not rewrite a failed experiment as successful.
        return json.loads((out / "finished.json").read_text())
    errors = []
    before = sender_processes()
    if before:
        errors.append("sender_active_before_stop")
    try:
        (out / "observer/stop").touch(exist_ok=True)
        wait_for(lambda: (out / "observer/receipt.json").exists(), 10)
        need(json.loads((out / "observer/receipt.json").read_text())["ok"], "observer failed")
    except (OSError, ValueError, RuntimeError):
        errors.append("observer_stop_failed")
    # Continue known owned service shutdown after a missing trace, stale sender,
    # or failed observer. Evidence failure must never bypass cleanup attempts.
    units = SERVICES + ["osw-observer-" + row["run"]]
    if campaign.conditions(config, row["mode"])[1]:
        units.append("osw-trace-" + row["run"])
    for name in ["prometheus", *[x for x in units if x != "prometheus"]]:
        try:
            command(["systemctl", "stop", name])
        except (OSError, RuntimeError, subprocess.SubprocessError):
            errors.append("unit_stop_failed:" + name)
    if campaign.conditions(config, row["mode"])[1]:
        for name in ("sender", "render"):
            try:
                need(json.loads((out / name / "trace.json").read_text())["ok"], "diagnostic failed")
            except (OSError, ValueError, KeyError, RuntimeError):
                errors.append("diagnostic_failed:" + name)
    states = {}
    for name in units:
        try:
            states[name] = wait_for(
                lambda: value if (value := status(name))["ActiveState"] != "active" else None, 10
            )
            need(
                states[name]["ActiveState"] == "inactive"
                and states[name]["MainPID"] == "0"
                and states[name]["Result"] == "success",
                "service termination failed",
            )
        except (OSError, RuntimeError, subprocess.SubprocessError):
            errors.append("unit_termination_failed:" + name)
    after = sender_processes()
    if after:
        errors.append("sender_active_after_stop")
    result = {
        "finished": not errors,
        "errors": errors,
        "services": states,
        "sender_processes_before": before,
        "sender_processes": after,
        "source_drift": config["observed_source_drift"],
        "at": time.time(),
    }
    save(out / "finished.json", result)
    return result


def readback(config, row, out):
    # Failed outcomes need evidence too. A terminal receipt, successful or not,
    # authorizes bounded copying; only the separate acceptance gate can pass it.
    need((out / "finished.json").is_file(), "finish before readback")
    names = [
        "armed.json",
        "finished.json",
        "observer/samples.jsonl",
        "observer/receipt.json",
    ]
    if campaign.conditions(config, row["mode"])[1]:
        names += [
            "sender/trace.json",
            "render/trace.json",
            "sender/ready.json",
            "render/ready.json",
            "config.json",
        ]
    if campaign.conditions(config, row["mode"])[0]:
        names.append("observer/scrapes.json")
    files, errors, total = {}, [], 0
    for name in names:
        path = out / name
        try:
            need(
                not path.is_symlink() and path.is_file() and path.stat().st_size <= 2 << 20,
                "diagnostic readback bound",
            )
            value = path.read_text()
            size = len(value.encode())
            need(total + size <= 3 << 20, "total readback bound")
            files[name] = value
            total += size
        except (OSError, UnicodeError, RuntimeError):
            errors.append(name)
    return {
        "files": files,
        "errors": errors,
        "complete": not errors,
        "sha256": {
            name: hashlib.sha256(value.encode()).hexdigest() for name, value in files.items()
        },
    }


def quiescence(config, row, out):
    need(
        (Path("/opt/openswarm-build") / config["source"] / "build.rc").read_text().strip() == "0",
        "native build incomplete",
    )
    units = command(
        [
            "systemctl",
            "list-units",
            "--state=running",
            "--type=service",
            "--plain",
            "--no-legend",
            "osw*validation*",
            "*smithers*",
        ]
    )
    need(not units.strip(), "validation competes with pilot")
    busy = []
    for directory in Path("/proc").iterdir():
        if not directory.name.isdecimal():
            continue
        try:
            name = (directory / "comm").read_text().strip()
            if name in (
                "cargo",
                "rustc",
                "rustdoc",
                "cc1",
                "cc1plus",
                "ld",
                "ld.lld",
                "ninja",
                "make",
                "pytest",
            ):
                busy.append({"pid": int(directory.name), "name": name})
        except (FileNotFoundError, ProcessLookupError):
            pass
    need(not busy, "build or tests compete with pilot")
    return {"quiet": True, "boot_id": config["boot_id"], "at": time.time()}


def mirror_inventory(root, rules):
    need(root.resolve(strict=True) == root, "native root symlink")
    # Keep this standalone remote helper's projection in agreement with the
    # viewer: only the publisher's exact temporary filename may be hidden.
    hide = "H /controller/evidence/controller-run.rc.tmp"
    need(isinstance(rules, list) and 1 <= len(rules) <= 64 and rules[-1] == "- *", "viewer filter form")
    hidden = {hide[3:]} if rules[:1] == [hide] else set()
    included = rules[1:-1] if hidden else rules[:-1]
    need(all(isinstance(r, str) and r.startswith("+ /") and ".." not in r and "?" not in r
             and "[" not in r and "***" not in r for r in included), "viewer filter form")
    rows = []
    for path in sorted(root.rglob("*")):
        relative = str(path.relative_to(root))
        if relative in hidden or not any(fnmatch.fnmatchcase(relative, rule[3:]) for rule in included):
            continue
        info = path.lstat()
        if stat.S_ISDIR(info.st_mode):
            continue
        need(stat.S_ISREG(info.st_mode) and info.st_size <= 256 << 20, "mirror input type or bound")
        rows.append({"path": relative, "bytes": info.st_size, "sha256": digest(path)})
        need(len(rows) <= 10000, "mirror inventory count")
    return rows


def inventory(config, row, out):
    root = Path("/var/lib/openswarm") / row["run"]
    return {"files": mirror_inventory(root, config["viewer_filters"]), "run": row["run"], "at": time.time()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "action", choices=("arm", "finish", "readback", "census", "inventory", "quiescence")
    )
    parser.add_argument("--campaign", type=Path, required=True)
    parser.add_argument("--campaign-sha256", required=True)
    parser.add_argument("--run", required=True)
    args = parser.parse_args()
    config, row, out = context(args.campaign, args.campaign_sha256, args.run, args.action)
    if args.action == "census":
        value = {"sender_processes": sender_processes()}
    else:
        value = {
            "arm": arm,
            "finish": finish,
            "readback": readback,
            "inventory": inventory,
            "quiescence": quiescence,
        }[args.action](config, row, out)
    print(json.dumps(value))


if __name__ == "__main__":
    main()
