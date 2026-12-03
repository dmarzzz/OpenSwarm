#!/usr/bin/env python3
"""Narrow an observed capacity bracket, then repeat its highest passing count.

This is an exploratory search, not a statistical claim of a monotone boundary.
All attempts remain in the evidence. A repeat failure stops the search.
"""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import time
import tomllib

ROOT = Path(__file__).resolve().parents[4]


def read(path):
    return json.loads(path.read_text())


def save(path, value):
    with path.open("x") as stream:
        json.dump(value, stream, indent=2, sort_keys=True)
        stream.write("\n")


def completed(base, run_id):
    result = read(base / "trials" / run_id / "result.json")
    cleanup = read(base / "host" / run_id / "export/host-cleanup.json")
    manifest = read(base / "host" / run_id / "export/manifest.json")
    if not (result.get("closed") and cleanup.get("ok")
            and manifest.get("host_cleanup_ok") and manifest.get("service_stop_exit") == 0):
        raise RuntimeError(f"{run_id}: cleanup and close must pass before another trial")
    classify(result, manifest["execution"])
    return result


def classify(result, execution):
    """Stop on administrative or unclassified failure instead of shrinking the bracket."""
    if result.get("operator_error"):
        raise RuntimeError("operator error is not a capacity observation")
    if result["ok"]:
        return
    error = execution.get("error") or {}
    message = error.get("message", "").lower()
    if any(word in message for word in ("lease", "ttl", "interrupt", "cancel", "signal")):
        raise RuntimeError("censored execution is not a capacity observation")
    if (execution.get("ok") is False and error.get("code") == "run-failed"
            and "controller outcome failed:" in message):
        return
    work_checks = {"agents", "all_episodes", "all_actions", "per_agent_actions", "model_calls"}
    failed = {key for key, value in result.get("checks", {}).items() if not value}
    if execution.get("ok") is True and failed and failed <= work_checks:
        return
    raise RuntimeError("unclassified failure requires operator review before continuing")


def spec_for(base, count):
    source = (base / "inputs/pixels-200.toml").read_text()
    if source.count("count = 200") != 1:
        raise ValueError("expected one cohort count")
    expected = source.replace("count = 200", f"count = {count}")
    path = base / f"inputs/pixels-{count}.toml"
    if path.exists():
        if path.read_text() != expected:
            raise ValueError("existing specification differs from count-only fixture")
    else:
        with path.open("x") as stream:
            stream.write(expected)
        pins_path = base / "input-pins.json"
        pins = read(pins_path)
        pins.append({"path": str(path.relative_to(base)),
                     "sha256": hashlib.sha256(path.read_bytes()).hexdigest()})
        temporary = pins_path.with_suffix(".next")
        save(temporary, pins)
        temporary.replace(pins_path)
    return tomllib.loads(expected)


def attempt(base, count, step, directory):
    spec_for(base, count)
    number = 1
    while (base / "trials" / f"cap{count}s{number}").exists():
        number += 1
    run_id = f"cap{count}s{number}"
    save(directory / f"{step}.intent.json", {"count": count, "run_id": run_id,
                                            "at": time.time()})
    print(json.dumps({"step": step, "run_id": run_id, "count": count}), flush=True)
    with (directory / f"{step}.stdout").open("x") as out, \
            (directory / f"{step}.stderr").open("x") as err:
        process = subprocess.run([sys.executable, "-I", "-B",
                                  str(Path(__file__).with_name("trial.py")), str(base),
                                  "--id", run_id, "--count", str(count)],
                                 stdout=out, stderr=err, check=False)
    result = read(base / "trials" / run_id / "result.json")
    save(directory / f"{step}.result.json", result)
    completed(base, run_id)
    if process.returncode != (0 if result["ok"] else 2):
        raise RuntimeError("trial process status differs from retained result")
    print(json.dumps(result), flush=True)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    parser.add_argument("--low", required=True, help="completed passing run ID")
    parser.add_argument("--high", required=True, help="completed failing run ID")
    parser.add_argument("--name", required=True, help="new search evidence directory")
    args = parser.parse_args()
    base = args.base.resolve()
    if not base.is_relative_to(ROOT / ".runs") or not args.name.isalnum():
        raise ValueError("owned base and alphanumeric search name required")
    low, high = completed(base, args.low), completed(base, args.high)
    if not (low["ok"] and not high["ok"] and low["agents"] < high["agents"]):
        raise ValueError("passing lower and failed upper observations required")
    intents = [read(base / "trials" / run_id / "intent.json")
               for run_id in (args.low, args.high)]
    for key in ("runtime", "kit_digest"):
        if intents[0][key] != intents[1][key]:
            raise ValueError("bracket source and kit must match")
    for result in (low, high):
        if spec_for(base, result["agents"])["sandbox"]["start_parallel"] != 1:
            raise ValueError("this search requires the serial profile")
    directory = base / "searches" / args.name
    directory.mkdir(parents=True, exist_ok=False)
    save(directory / "intent.json", {"low": args.low, "high": args.high,
         "runtime": intents[0]["runtime"], "at": time.time(),
         "harness_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
         "rule": "integer bisection then two repeats; stop on repeat failure"})
    step = 0
    while high["agents"] - low["agents"] > 1:
        result = attempt(base, (low["agents"] + high["agents"]) // 2, step, directory)
        step += 1
        if result["ok"]:
            low = result
        else:
            high = result
    repeats = []
    for _ in range(2):
        result = attempt(base, low["agents"], step, directory)
        step += 1
        repeats.append(result)
        if not result["ok"]:
            break
    final = {"largest_pass": low, "adjacent_failure": high, "repeats": repeats,
             "all_three_passed": len(repeats) == 2 and all(r["ok"] for r in repeats),
             "scope": "observed exploratory bracket; no monotonicity or reliability guarantee"}
    save(directory / "result.json", final)
    print(json.dumps(final), flush=True)


if __name__ == "__main__":
    main()
