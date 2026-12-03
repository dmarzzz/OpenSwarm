#!/usr/bin/env python3
"""Direct host workflow for six fixed A/B trials; never provisions or deletes hosts.

init freezes inputs. prepare performs setup and starts the viewer without running
agents. After opening that viewer, execute --view-confirmed runs and audits the
workload. A failed operation is retained and cannot silently become a new trial.
No model bodies or credentials are printed by this wrapper.
"""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import time
import urllib.request


HERE = Path(__file__).resolve().parent
REPO = HERE.parents[3]
HOST = REPO / "src/host/openswarm-host"
VERIFIER = HERE.parent / "workload/native_evidence.py"
ANALYZER = HERE / "analyze.py"
VIEWER = Path.home() / "openswarm-viewer/src/viewer/tap/osviz.py"
ALLOCATION = [(1, "A"), (1, "B"), (2, "B"), (2, "A"), (3, "A"), (3, "B")]


class Refused(Exception):
    """Fixed operator-facing failure codes."""


def require(ok, code):
    if not ok:
        raise Refused(code)


def read(path):
    raw = Path(path).read_bytes()
    require(len(raw) <= 4 << 20, "metadata_too_large")
    return json.loads(raw)


def digest(path):
    value = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            value.update(chunk)
    return value.hexdigest()


def write(path, value):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w") as stream:
        json.dump(value, stream, indent=2, sort_keys=True)
        stream.write("\n")
        stream.flush()
        os.fsync(stream.fileno())


def pin(path):
    path = Path(path).resolve()
    return {"path": str(path), "sha256": digest(path)}


def cmd_init(args):
    # Reuse the reviewed operations helper's exact shared-image/kit checks.
    spec = importlib.util.spec_from_file_location("image_ab_ops", HERE / "ops.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    kits = module.load_kits([args.arm_a, args.arm_b])
    require(args.prefix.isalnum() and args.prefix.islower() and len(args.prefix) <= 16, "invalid_run_prefix")
    result = {
        "schema": "openswarm.image-verification-ab.campaign.v1", "created_at": time.time(),
        "spec": pin(args.spec), "resolver": pin(args.resolver),
        "scripts": [pin(path) for path in (Path(__file__), HOST, VERIFIER, ANALYZER, VIEWER)],
        "arms": {arm: {"source_commit": kit["commit"], "kit_digest": kit["digest"],
                        "kit": str(Path(kit["manifest"]).parent), "kit_on_host": kit["path"],
                        "artifacts": kit["artifacts"]} for arm, kit in zip(("A", "B"), kits)},
        "allocation": [{"pair": pair, "arm": arm, "order": i,
                        "run_id": f"{args.prefix}{i}{arm.lower()}"}
                       for i, (pair, arm) in enumerate(ALLOCATION, 1)],
        "host_policy": "fresh g-16vcpu-64gb sfo2 host per trial, same clean snapshot, no replacements",
    }
    write(args.output, result)
    return {"campaign": str(args.output.resolve()), "sha256": digest(args.output),
            "allocation": result["allocation"]}


def inputs(args):
    campaign = read(args.campaign)
    require(campaign["schema"] == "openswarm.image-verification-ab.campaign.v1", "campaign_schema")
    for item in [campaign["spec"], campaign["resolver"], *campaign["scripts"]]:
        require(digest(item["path"]) == item["sha256"], "campaign_input_changed")
    for arm in campaign["arms"].values():
        require(digest(Path(arm["kit"]) / "kit.json") == arm["kit_digest"], "kit_manifest_changed")
    require([(r["pair"], r["arm"]) for r in campaign["allocation"]] == ALLOCATION,
            "allocation_changed")
    trial = campaign["allocation"][args.order - 1]
    require(trial["order"] == args.order, "order_mismatch")
    root = args.root.resolve()
    target = root / f"trial-{args.order}-{trial['arm']}"
    host_root = root / "host"
    return campaign, trial, target, host_root


def phase(target, label, argv, timeout=3600):
    """Retain raw subprocess streams privately and a bounded public result."""
    started, monotonic = time.time(), time.monotonic_ns()
    write(target / f"{label}.intent.json", {"started_at": started, "argv": [str(x) for x in argv]})
    result = {"phase": label, "started_at": started}
    with (target / f"{label}.stdout").open("xb") as stdout, (target / f"{label}.stderr").open("xb") as stderr:
        os.fchmod(stdout.fileno(), 0o600)
        os.fchmod(stderr.fileno(), 0o600)
        try:
            process = subprocess.run(argv, stdout=stdout, stderr=stderr, timeout=timeout, check=False)
            result.update(returncode=process.returncode, outcome="completed")
        except subprocess.TimeoutExpired:
            result.update(returncode=None, outcome="unknown_after_local_timeout")
        except OSError:
            result.update(returncode=None, outcome="local_spawn_failed")
    result.update(finished_at=time.time(), elapsed_monotonic_ms=(time.monotonic_ns() - monotonic) / 1_000_000)
    write(target / f"{label}.json", result)
    return result


def host_command(host_root, verb, run_id):
    return [sys.executable, "-I", "-B", str(HOST), "--runs-root", str(host_root), verb, run_id]


def viewer_where(port):
    with urllib.request.urlopen(f"http://127.0.0.1:{port}/api/where", timeout=2) as response:
        data = response.read((64 << 10) + 1)
    require(len(data) <= 64 << 10, "viewer_response_bound")
    return json.loads(data)


def start_viewer(target, host_root, trial, host, port):
    with socket.socket() as test:
        test.bind(("127.0.0.1", port))
    argv = host_command(host_root, "view", trial["run_id"]) + ["--viz", str(VIEWER), "--port", str(port)]
    with (target / "viewer.stdout").open("xb") as stdout, (target / "viewer.stderr").open("xb") as stderr:
        os.fchmod(stdout.fileno(), 0o600)
        os.fchmod(stderr.fileno(), 0o600)
        process = subprocess.Popen(argv, stdout=stdout, stderr=stderr, start_new_session=True)
    record = {"pid": process.pid, "argv": argv, "port": port, "url": f"http://127.0.0.1:{port}/",
              "run_id": trial["run_id"], "host": host, "started_at": time.time()}
    write(target / "viewer-process.json", record)
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        require(process.poll() is None, "viewer_exited")
        try:
            where = viewer_where(port)
        except (OSError, ValueError):
            time.sleep(0.25)
            continue
        require(where.get("kind") == "ssh" and where.get("name") == trial["run_id"]
                and where.get("ip") == host.removeprefix("root@"), "viewer_wrong_host")
        record["where"] = where
        write(target / "viewer-ready.json", record)
        return record
    raise Refused("viewer_not_ready")


def cmd_prepare(args):
    campaign, trial, target, host_root = inputs(args)
    for prior in campaign["allocation"][:args.order - 1]:
        earlier = args.root.resolve() / f"trial-{prior['order']}-{prior['arm']}"
        require(read(earlier / "audit.json")["ok"] is True, "prior_trial_not_audited")
        require(read(earlier / "inputs.json")["boot_id"] != args.boot_id, "host_boot_reused")
    target.mkdir(parents=True, mode=0o700, exist_ok=False)
    arm = campaign["arms"][trial["arm"]]
    require(args.host.startswith("root@") and " " not in args.host, "invalid_host")
    initial = {"schema": "openswarm.image-verification-ab.prepared.v1", **trial,
               "campaign": pin(args.campaign), "host": args.host, "boot_id": args.boot_id,
               "identity_path": str(args.identity.resolve()), "known_hosts": pin(args.known_hosts),
               "arm_pins": arm, "spec": campaign["spec"], "resolver": campaign["resolver"],
               "started_at": time.time(), "host_run": str(host_root / trial["run_id"])}
    write(target / "inputs.json", initial)
    argv = host_command(host_root, "setup", trial["run_id"]) + [
        "--host", args.host, "--identity", str(args.identity.resolve()),
        "--known-hosts", str(args.known_hosts.resolve()), "--spec", campaign["spec"]["path"],
        "--kit", arm["kit"], "--kit-digest", arm["kit_digest"], "--kit-on-host", arm["kit_on_host"],
        "--resolver", campaign["resolver"]["path"], "--provider-key-file", str(args.provider_key_file.resolve())]
    result = phase(target, "setup", argv)
    require(result["returncode"] == 0, "setup_failed_inspect_retained_logs")
    view = start_viewer(target, host_root, trial, args.host, args.port)
    write(target / "prepared.json", {"ok": True, "finished_at": time.time(), "viewer": view})
    return {"prepared": True, "workload_started": False, "run_id": trial["run_id"],
            "viewer_url": view["url"], "next": "Open viewer in browser, then execute --view-confirmed"}


def validate_prepared(args, campaign, trial, target, host_root):
    initial = read(target / "inputs.json")
    require(read(target / "prepared.json")["ok"] is True, "trial_not_prepared")
    require(initial["campaign"] == pin(args.campaign) and initial["arm_pins"] == campaign["arms"][trial["arm"]],
            "prepared_inputs_changed")
    known = initial["known_hosts"]
    require(digest(known["path"]) == known["sha256"], "host_key_changed")
    config = read(host_root / trial["run_id"] / "config.json")
    require(config["host"] == initial["host"] and config["kit"]["digest"] == initial["arm_pins"]["kit_digest"]
            and config["spec"]["sha256"] == initial["spec"]["sha256"], "host_config_changed")
    return initial


def audit(args, campaign, trial, target, host_root):
    receipt_root = host_root / trial["run_id"] / "receipts"
    exported = read(receipt_root / "10-export.json")
    require(exported["ok"] is True and exported["run_id"] == trial["run_id"], "export_not_verified")
    export = host_root / trial["run_id"] / "export"
    pins = exported["data"]
    result = phase(target, "smoke", [sys.executable, "-I", "-B", str(VERIFIER),
        "--export", str(export), "--output", str(target / "smoke"),
        "--manifest-sha256", pins["manifest_sha256"], "--archive-sha256", pins["archive_sha256"],
        "--run-id", trial["run_id"], "--model", "gpt-6-luna"])
    require(result["returncode"] == 0, "exact_work_verification_failed")
    result = phase(target, "extract", [sys.executable, "-I", "-B", str(ANALYZER), "extract",
        "--export", str(export), "--manifest-sha256", pins["manifest_sha256"], "--run-id", trial["run_id"],
        "--arm", trial["arm"], "--pair", str(trial["pair"]), "--order", str(trial["order"]),
        "--smoke-report", str(target / "smoke/report.json"), "--host-receipts", str(receipt_root),
        "--output", str(target / "analysis.json")])
    require(result["returncode"] == 0, "timing_analysis_failed")
    analysis = read(target / "analysis.json")
    expected = campaign["arms"][trial["arm"]]["artifacts"]
    require(all(analysis["pins"]["artifacts"].get(name) == "sha256:" + value["sha256"]
                for name, value in expected.items()), "deployed_artifact_mismatch")
    write(target / "audit.json", {"ok": True, "finished_at": time.time(), "analysis": pin(target / "analysis.json"),
                                   "export_pins": pins, "campaign": pin(args.campaign)})
    return {"audited": True, "analysis": str(target / "analysis.json"), "startup": analysis["startup"]}


def cmd_execute(args):
    campaign, trial, target, host_root = inputs(args)
    initial = validate_prepared(args, campaign, trial, target, host_root)
    require(args.view_confirmed, "open_viewer_before_execute")
    view = read(target / "viewer-ready.json")
    where = viewer_where(view["port"])
    require(where.get("kind") == "ssh" and where.get("name") == trial["run_id"]
            and where.get("ip") == initial["host"].removeprefix("root@"), "viewer_wrong_host")
    write(target / "execution.intent.json", {"started_at": time.time(), "viewer_confirmed": True,
                                             "viewer_where": where, "campaign": pin(args.campaign)})
    results = []
    for verb in ("run", "export", "close"):
        result = phase(target, verb, host_command(host_root, verb, trial["run_id"]))
        results.append(result)
        if result["outcome"] == "unknown_after_local_timeout":
            break  # Remote work may still run; inspection must establish its terminal state.
    first = next((r for r in results if r["returncode"] != 0), None)
    timing = {"schema": "openswarm.image-verification-ab.direct-workflow.v1", "run_id": trial["run_id"],
              "ok": first is None and len(results) == 3, "first_failure": first, "phases": results,
              "setup": read(target / "setup.json"),
              "meaning": "Local direct-host command spans; excludes browser inspection gap and cloud provisioning"}
    timing["sum_command_monotonic_ms"] = timing["setup"]["elapsed_monotonic_ms"] + sum(
        r["elapsed_monotonic_ms"] for r in results)
    write(target / "direct-workflow.json", timing)
    require(timing["ok"], "workflow_failed_first_failure_retained")
    return audit(args, campaign, trial, target, host_root)


def cmd_analyze(args):
    campaign, trial, target, host_root = inputs(args)
    validate_prepared(args, campaign, trial, target, host_root)
    return audit(args, campaign, trial, target, host_root)


def cmd_stop_view(args):
    _, trial, target, _ = inputs(args)
    record = read(target / "viewer-ready.json")
    where = viewer_where(record["port"])
    require(where.get("name") == trial["run_id"] and where.get("ip") == record["host"].removeprefix("root@"),
            "viewer_wrong_host")
    # The original subprocess execs into the tap. Confirm that PID's exact command before signalling.
    observed = subprocess.run(["ps", "-p", str(record["pid"]), "-o", "command="],
                              capture_output=True, text=True, check=False)
    require(observed.returncode == 0 and str(VIEWER) in observed.stdout
            and f"/var/lib/openswarm/{trial['run_id']}" in observed.stdout, "viewer_pid_changed")
    os.kill(record["pid"], signal.SIGTERM)
    write(target / "viewer-stopped.json", {"pid": record["pid"], "at": time.time()})
    return {"viewer_stopped": True, "run_id": trial["run_id"]}


def main():
    require(sys.version_info >= (3, 11), "python_3_11_required_for_native_verifier")
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    init = commands.add_parser("init")
    for name in ("arm-a", "arm-b", "resolver", "output"):
        init.add_argument("--" + name, type=Path, required=True)
    init.add_argument("--spec", type=Path, default=HERE / "openswarm.toml")
    init.add_argument("--prefix", default="imgab")
    init.set_defaults(handler=cmd_init)
    for name, handler in (("prepare", cmd_prepare), ("execute", cmd_execute), ("analyze", cmd_analyze),
                          ("stop-view", cmd_stop_view)):
        command = commands.add_parser(name)
        command.add_argument("--campaign", type=Path, required=True)
        command.add_argument("--root", type=Path, required=True)
        command.add_argument("--order", type=int, choices=range(1, 7), required=True)
        command.set_defaults(handler=handler)
        if name == "prepare":
            command.add_argument("--host", required=True)
            command.add_argument("--boot-id", required=True)
            for option in ("identity", "known-hosts", "provider-key-file"):
                command.add_argument("--" + option, type=Path, required=True)
            command.add_argument("--port", type=int, default=8818)
        if name == "execute":
            command.add_argument("--view-confirmed", action="store_true")
    args = parser.parse_args()
    os.umask(0o077)
    try:
        result = args.handler(args)
    except Exception as error:
        print(json.dumps({"ok": False, "code": str(error) if isinstance(error, Refused)
                          else type(error).__name__, "operation": args.command}))
        return 1
    print(json.dumps({"ok": True, "result": result}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
