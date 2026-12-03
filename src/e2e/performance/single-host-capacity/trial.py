#!/usr/bin/env python3
"""Run one finite capacity attempt through the existing native host workflow.

Provisioning and host destruction remain separate owned cloud operations. Every
attempt is new; failures and phase output are retained. This adds no runtime code.
"""

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import tomllib

ROOT = Path(__file__).resolve().parents[4]
RUNTIME = "d86bfe9ba445acd1bcdf8ae8816178fef9a396f2"


def read(path):
    return json.loads(Path(path).read_text())


def save(path, value):
    with Path(path).open("x") as stream:
        os.chmod(path, 0o600)
        json.dump(value, stream, indent=2, sort_keys=True)
        stream.write("\n")


def need(condition, message):
    if not condition:
        raise RuntimeError(message)


def inputs(base):
    for row in read(base / "input-pins.json"):
        path = base / row["path"]
        need(hashlib.sha256(path.read_bytes()).hexdigest() == row["sha256"], "input changed")
    kits = list((base / "kits").glob("*/build-kit.json"))
    need(len(kits) == 1, "one completed kit required")
    kit = read(kits[0])
    need(kit["commit"] == runtime(base), "wrong runtime")
    need(hashlib.sha256((Path(kit["kit"]) / "kit.json").read_bytes()).hexdigest()
         == kit["kit_digest"], "kit manifest changed")
    cloud = base / "cloud/cap1024a"
    lease = read(cloud / "lease.json")
    resources = read(cloud / "resources.json")
    need(not resources.get("pending"), "host not provisioned")
    return kit, cloud, lease, resources


def runtime(base):
    pin = base / "runtime.json"
    commit = read(pin)["commit"] if pin.exists() else RUNTIME
    need(re.fullmatch(r"[a-f0-9]{40}", commit) is not None, "full runtime commit required")
    return commit


def child(base, run_id, count, verb):
    sys.path.insert(0, str(ROOT / "src/host"))
    from oswhost import cli
    argv = ["--runs-root", str(base / "host"), verb, run_id]
    if verb == "setup":
        kit, cloud, lease, resources = inputs(base)
        argv += ["--host", "root@" + resources["ipv4"],
                 "--identity", str(cloud / "keys/bootstrap_ed25519"),
                 "--known-hosts", str(cloud / "keys/known_hosts"),
                 "--spec", str(base / f"inputs/pixels-{count}.toml"),
                 "--kit", kit["kit"], "--kit-digest", kit["kit_digest"],
                 "--kit-on-host", kit["kit_on_host"], "--resolver", "host", "--no-archive"]
    args = cli.parser().parse_args(argv)
    # The same field used by run --on: persist the cloud lease before run creation.
    if verb == "setup":
        args.lease_expires_at = lease["expires_at"]
    try:
        result = args.handler(args)
    except Exception as error:
        print(json.dumps({"ok": False, "error": str(error),
                          "kind": type(error).__name__}))
        return 2
    print(json.dumps(result, indent=2))
    return 0


def phase(base, trial, run_id, count, verb):
    argv = [sys.executable, "-I", "-B", str(Path(__file__).resolve()), str(base),
            "--id", run_id, "--count", str(count), "--phase", verb]
    started = time.time()
    save(trial / f"{verb}.intent.json", {"argv": argv, "started_at": started})
    with (trial / f"{verb}.stdout").open("xb") as out, (trial / f"{verb}.stderr").open("xb") as err:
        os.fchmod(out.fileno(), 0o600)
        os.fchmod(err.fileno(), 0o600)
        result = subprocess.run(argv, stdout=out, stderr=err, check=False)
    receipt = {"phase": verb, "returncode": result.returncode,
               "started_at": started, "finished_at": time.time()}
    save(trial / f"{verb}.result.json", receipt)
    print(json.dumps(receipt), flush=True)
    return result.returncode == 0


@contextmanager
def observe(base, trial):
    """Keep unsealed five-second host samples; a hard timeout bounds remote work."""
    configs = list((base / "kits").glob("*/ssh_config"))
    need(len(configs) == 1, "one pinned build SSH configuration required")
    argv = ["ssh", "-F", str(configs[0]), "osw-build",
            "timeout --signal=TERM 7200 vmstat -w -t 5 1440"]
    started = time.time()
    save(trial / "observer.intent.json", {"argv": argv, "started_at": started,
                                         "scope": "unsealed whole-host diagnostics"})
    with (trial / "vmstat.stdout").open("xb") as out, (trial / "vmstat.stderr").open("xb") as err:
        process = subprocess.Popen(argv, stdout=out, stderr=err)
        try:
            yield
        finally:
            already_exited = process.poll() is not None
            if not already_exited:
                process.terminate()
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
            save(trial / "observer.result.json", {"started_at": started,
                 "finished_at": time.time(), "returncode": process.returncode,
                 "already_exited": already_exited})


def audit(base, run_id, count):
    export = base / "host" / run_id / "export"
    accepted = read(export / "acceptance.json")
    cleanup = read(export / "host-cleanup.json")
    manifest = read(export / "manifest.json")
    checks = {
        "accepted": accepted.get("export_acceptance_passed") is True,
        "agents": accepted.get("agents") == count,
        "all_episodes": accepted.get("agent_clean_episodes") == count * 12,
        "all_actions": accepted.get("actions") == count * 12,
        "per_agent_actions": len(accepted.get("actions_by_agent", {})) == count
        and all(n == 12 for n in accepted["actions_by_agent"].values()),
        "model_calls": accepted.get("ledger_calls") == count * 36,
        "replay": accepted.get("world_replay_match") is True,
        "root_stops": accepted.get("all_root_stop_readbacks") is True,
        "host_cleanup": cleanup.get("ok") is True and manifest.get("host_cleanup_ok") is True,
        "service_stop": manifest.get("service_stop_exit") == 0,
        "execution": manifest.get("execution", {}).get("ok") is True,
        "complete_export": not manifest.get("missing_paths"),
    }
    return {"ok": all(checks.values()), "checks": checks,
            "agents": count, "actions": accepted.get("actions"),
            "episodes": accepted.get("agent_clean_episodes"),
            "calls": accepted.get("ledger_calls"),
            "edge_refusals": accepted.get("edge_refusals"),
            "archive_sha256": manifest.get("archive_sha256")}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    parser.add_argument("--id", required=True)
    parser.add_argument("--count", type=int, required=True)
    parser.add_argument("--phase", choices=["setup", "run", "export", "recover", "salvage", "close"])
    args = parser.parse_args()
    base = args.base.resolve()
    need(base.is_relative_to(ROOT / ".runs"), "evidence must be in this checkout")
    need(1 <= args.count <= 1000, "agent count outside spec bounds")
    need(args.id.isalnum() and args.id.startswith("cap"), "invalid owned run id")
    if args.phase:
        return child(base, args.id, args.count, args.phase)
    kit, _, lease, _ = inputs(base)
    # Use the same launch floor as run --on. The production workflow independently
    # clips execution before the actual cloud expiry and reserves its export time.
    sys.path.insert(0, str(ROOT / "src/host"))
    from oswhost.deploy import lease_need

    specification = tomllib.loads((base / f"inputs/pixels-{args.count}.toml").read_text())
    parallel = specification["sandbox"]["start_parallel"]
    need(specification["agents"]["count"] == args.count, "cohort differs from specification")
    need(isinstance(parallel, int) and parallel >= 1, "positive start window required")
    minimum, lease_parts = lease_need({"agents": args.count, "start_parallel": parallel,
                                      "duration_s": specification["world"]["duration_s"]},
                                     build=False)
    need(lease["expires_at"] - time.time() > minimum, "insufficient lease for another trial")
    trial = base / "trials" / args.id
    trial.mkdir(parents=True, mode=0o700, exist_ok=False)
    save(trial / "intent.json", {"agents": args.count, "runtime": runtime(base),
                                "start_parallel": parallel,
                                "lease_minimum_s": minimum, "lease_parts": lease_parts,
                                "cloud_expires_at": lease["expires_at"],
                                "created_at": time.time(), "run_id": args.id,
                                "inputs": read(base / "input-pins.json"),
                                "kit_digest": kit["kit_digest"],
                                "harness_sha256": hashlib.sha256(
                                    Path(__file__).read_bytes()).hexdigest()})
    result = {"ok": False, "agents": args.count, "run_id": args.id}
    try:
        setup = phase(base, trial, args.id, args.count, "setup")
        if setup:
            with observe(base, trial):
                ran = phase(base, trial, args.id, args.count, "run")
                executed = (base / "host" / args.id / "receipts/09-execute.json").exists()
                if executed:
                    exported = phase(base, trial, args.id, args.count, "export")
                    if ran and exported:
                        result = dict(audit(base, args.id, args.count), run_id=args.id)
                else:
                    phase(base, trial, args.id, args.count, "recover")
                    phase(base, trial, args.id, args.count, "salvage")
    except Exception as error:
        result["operator_error"] = {"kind": type(error).__name__, "message": str(error)}
    finally:
        if (base / "host" / args.id / "config.json").exists():
            closed = phase(base, trial, args.id, args.count, "close")
            result["closed"] = closed
            result["ok"] = result["ok"] and closed
    save(trial / "result.json", result)
    print(json.dumps(result), flush=True)
    return 0 if result["ok"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
