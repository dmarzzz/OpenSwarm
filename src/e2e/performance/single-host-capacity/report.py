#!/usr/bin/env python3
"""Summarize retained trials and package their evidence using an allowlist."""

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import tarfile
import tomllib

ROOT = Path(__file__).resolve().parents[4]


def read(path):
    return json.loads(path.read_text())


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def resources(trial):
    path = trial / "vmstat.stdout"
    if not path.exists():
        return None
    lines = path.read_text().splitlines()
    columns = lines[1].split() if len(lines) > 1 else []
    samples = []
    # The first numeric row is the average since boot, not a campaign sample.
    for line in lines[3:]:
        values = line.split()
        if len(values) >= len(columns) and values[0].isdigit():
            samples.append(dict(zip(columns, values)))
    if not samples:
        return None
    return {"scope": "Unsealed five-second whole-host samples; not per-agent accounting",
            "samples": len(samples),
            "max_cpu_user_system_guest_percent": max(
                sum(int(s[k]) for k in ("us", "sy", "gu")) for s in samples),
            "min_free_gib": min(int(s["free"]) / 1024 ** 2 for s in samples),
            "max_io_wait_percent": max(int(s["wa"]) for s in samples),
            "max_steal_percent": max(int(s["st"]) for s in samples)}


def witness_budget(export, run_id):
    root = f"var/lib/openswarm/{run_id}/witness/"
    names = ("inputs.jsonl", "events.jsonl", "world-transcript.jsonl")
    sizes = {}
    events = Counter()
    event_bytes = Counter()
    with tarfile.open(export / "evidence.tar.gz") as archive:
        for member in archive:
            name = member.name.removeprefix("./")
            if member.isfile():
                sizes[name] = member.size
            if name == root + "events.jsonl":
                with archive.extractfile(member) as stream:
                    for line in stream:
                        kind = json.loads(line)["kind"]
                        events[kind] += 1
                        event_bytes[kind] += len(line)
    if not all(root + name in sizes for name in names):
        return None
    logs = {name: sizes[root + name] for name in names}
    # The pinned runtime charges each published barrier twice, accounting for
    # the temporary publication copy as well as its completed file.
    barriers = 2 * sum(size for name, size in sizes.items()
                       if name.startswith(root + "checkpoints/barrier-") and name.endswith(".json"))
    return {"logs": logs, "barrier_charge": barriers,
            "charged_bytes": sum(logs.values()) + barriers, "limit_bytes": 64 << 20,
            "events_by_kind": dict(events), "event_bytes_by_kind": dict(event_bytes)}


def summarize(base):
    rows = []
    for trial in sorted((base / "trials").iterdir()):
        intent = read(trial / "intent.json")
        result = read(trial / "result.json")
        spec = tomllib.loads((base / f"inputs/pixels-{intent['agents']}.toml").read_text())
        row = {"run_id": trial.name, "agents": intent["agents"],
               "runtime": intent["runtime"], "accepted": result["ok"],
               "created_at": intent["created_at"], "kit_digest": intent["kit_digest"],
               "harness_sha256": intent["harness_sha256"],
               "workload_checks": result.get("checks"),
               "operator_error": result.get("operator_error"),
               "start_parallel": spec["sandbox"]["start_parallel"],
               "closed": result.get("closed", False), "phases": {},
               "resources": resources(trial)}
        for path in sorted(trial.glob("*.result.json")):
            phase = read(path)
            if "phase" in phase:
                row["phases"][phase["phase"]] = {
                    "returncode": phase["returncode"],
                    "seconds": phase["finished_at"] - phase["started_at"]}
        export = base / "host" / trial.name / "export"
        if export.exists():
            acceptance_path = export / "acceptance.json"
            acceptance = read(acceptance_path) if acceptance_path.exists() else None
            manifest = read(export / "manifest.json")
            if digest(export / "evidence.tar.gz") != manifest["archive_sha256"]:
                raise ValueError(f"{trial.name}: exported archive digest differs from manifest")
            row["acceptance"] = None if acceptance is None else {key: acceptance.get(key) for key in (
                "export_acceptance_passed", "agents", "agent_clean_episodes",
                "actions", "ledger_calls", "edge_refusals", "world_replay_match",
                "all_root_stop_readbacks", "start_timings_ms")}
            row["execution"] = manifest["execution"]
            row["host_cleanup"] = read(export / "host-cleanup.json").get("ok")
            row["archive_sha256"] = manifest["archive_sha256"]
            row["witness_budget"] = witness_budget(export, trial.name)
        rows.append(row)
    rows.sort(key=lambda row: row["created_at"])
    counts = {}
    for row in rows:
        key = str(row["agents"])
        counts.setdefault(key, {"accepted": 0, "failed": 0})
        counts[key]["accepted" if row["accepted"] else "failed"] += 1
    confirmed = [int(n) for n, result in counts.items()
                 if result["accepted"] >= 3 and result["failed"] == 0]
    return {"campaign": base.name, "trials": rows, "counts": counts,
            "largest_single_pass": max((r["agents"] for r in rows if r["accepted"]), default=None),
            "largest_three_passes_without_observed_failure": max(confirmed, default=None),
            "searches": [read(p) for p in sorted(base.glob("searches/*/result.json"))]}


def evidence(base):
    # No cloud state, SSH material, controller config or arbitrary recursive tree.
    paths = set()
    for pattern in (
        "*.json", "*.stdout", "*.stderr", "inputs/**/*", "harness-*/*",
        "trials/*/*", "searches/*/*", "candidate-checks/*/*", "host/*/receipts/*.json",
        "host/*/export/*.json", "host/*/export/evidence.tar.gz",
        "kits/*/build-kit.json", "kits/*/build-check.json", "kits/*/kit/kit.json",
        "build-attempt1/kits/*/build-check.json",
    ):
        for path in base.glob(pattern):
            if path.is_file() and not path.is_symlink():
                paths.add(path)
    return paths


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    parser.add_argument("bases", type=Path, nargs="+")
    args = parser.parse_args()
    out = args.out.resolve()
    bases = [base.resolve() for base in args.bases]
    if not all(p.is_relative_to(ROOT / ".runs") for p in [out, *bases]):
        raise ValueError("report inputs and output must be owned run evidence")
    out.mkdir(exist_ok=False)
    summary = {
        "scope": "Finite pixels workload, 12 episodes and 36 mock calls per agent; "
                 "real Firecracker guests; development CPU policy; no sustained or real-model claim",
        "campaigns": [summarize(base) for base in bases],
        "machine_evidence": [
            {"allocation": read(base / "allocation-intent.json"),
             "probe": read(base / "host-probe-initial.stdout")}
            for base in bases if (base / "allocation-intent.json").exists()],
        "cloud_cleanup": [read(base / "cloud-cleanup.json") for base in bases
                          if (base / "cloud-cleanup.json").exists()],
    }
    paths = set().union(*(evidence(base) for base in bases))
    paths.update(Path(__file__).parent.glob("*.py"))
    paths.add(ROOT / "notes/experiments/single-host-capacity-20261024/DESIGN.md")
    paths.add(ROOT / "src/rust/crates/openswarm-witness/src/journal.rs")
    paths.add(ROOT / "src/rust/crates/openswarm-record/src/safe.rs")
    inventory = [{"path": str(p.relative_to(ROOT)), "sha256": digest(p),
                  "bytes": p.stat().st_size} for p in sorted(paths)]
    for name, value in (("summary.json", summary), ("inventory.json", inventory)):
        (out / name).write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")
    groups = [[]]
    size = 0
    for path in sorted(paths):
        if size + path.stat().st_size > 70_000_000 and groups[-1]:
            groups.append([])
            size = 0
        groups[-1].append(path)
        size += path.stat().st_size
    packages = []
    for index, group in enumerate(groups, 1):
        target = out / f"evidence-part{index}.tar.gz"
        with tarfile.open(target, "x:gz") as archive:
            for path in group:
                archive.add(path, arcname=str(path.relative_to(ROOT)), recursive=False)
            archive.add(out / "summary.json", arcname="summary.json", recursive=False)
            archive.add(out / "inventory.json", arcname="inventory.json", recursive=False)
        # Every part includes the global summary and inventory, so all inputs
        # contribute to every part even when its raw evidence is in another part.
        packages.append({"path": str(target), "bytes": target.stat().st_size,
                         "sha256": digest(target),
                         "ingredients": [str(p) for p in sorted(paths)]})
    (out / "packages.json").write_text(json.dumps(packages, indent=2) + "\n")
    print(json.dumps({"summary": str(out / "summary.json"),
                      "packages": str(out / "packages.json"), "files": len(paths),
                      "bytes": sum(p["bytes"] for p in packages)}))


if __name__ == "__main__":
    main()
