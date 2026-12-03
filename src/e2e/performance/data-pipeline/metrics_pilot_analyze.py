"""Analyze exactly the frozen twelve-pair instrumentation pilot after all arms."""

import argparse
import hashlib
import importlib.util
import json
from pathlib import Path


def module(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    loaded = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(loaded)
    return loaded


def read(path):
    return json.loads(path.read_text())


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def binding(root, relative, expected):
    path = Path(relative)
    if (
        path.is_absolute()
        or ".." in path.parts
        or not (root / path).resolve().is_relative_to(root.resolve())
    ):
        raise ValueError("evidence path escapes root")
    if sha(root / path) != expected:
        raise ValueError("evidence changed: " + relative)


def analyze(base):
    evidence = module("metrics_pilot_evidence")
    need = evidence.need
    plan = read(base / "pilot-plan.json")
    root = Path(__file__).resolve().parents[4]
    for name, expected in plan["source_files"].items():
        binding(root, name, expected)
    for name, expected in plan["scripts"].items():
        binding(base, name, expected)
    need(plan["allocation"] == module("metrics_campaign").allocation(plan), "allocation changed")
    campaign = module("metrics_campaign")
    confirmation = campaign.kind(plan) == campaign.CONFIRMATION
    plan_sha = sha(base / "pilot-plan.json")
    arms, sources, rids = [], {}, set()
    for row in plan["allocation"]:
        out = base / "native-comparison" / row["run"]
        value = read(out / "accepted.json")
        need(
            value["accepted"] and value["run"] == row["run"] and value["mode"] == row["mode"],
            "unaccepted arm",
        )
        need(
            value["plan_sha256"] == plan_sha
            and value["source"] == plan["source"]
            and value["kit_digest"] == plan["kit_digest"]
            and value["boot_id"] == plan["boot_id"]
            and value["history_sha256"] == plan["history_sha256"]
            and value["spec_sha256"] == plan["scripts"]["native-spec.toml"],
            "arm provenance",
        )
        if confirmation:
            need(
                value["experiment"] == campaign.CONFIRMATION
                and value["metrics_enabled"] is (row["mode"] == "on")
                and value["host_diagnostics"] is False,
                "confirmation condition mismatch",
            )
        need(value["rid"] not in rids, "reused native run identity")
        rids.add(value["rid"])
        for name, expected in value["evidence_sha256"].items():
            binding(out, name, expected)
        run = base / "native-host-runs" / row["run"]
        binding(run, "config.json", value["config_sha256"])
        export = run / "export"
        binding(export, "manifest.json", value["export_manifest_sha256"])
        for name, expected in read(export / "manifest.json")["files"].items():
            binding(export, name, expected)
        archived = read(out / "archived.json")
        need(
            archived["source"] == "/var/lib/openswarm/" + row["run"]
            and archived["retained"] == "/opt/openswarm-metrics-trace/retained/" + row["run"],
            "archive run identity",
        )
        clean = archived["cleanup"]
        need(
            archived["archived"]
            and clean["ok"]
            and clean["services_stopped"]
            and not any(
                clean[k]
                for k in (
                    "guest_cgroups",
                    "guest_netns",
                    "jail_dirs",
                    "jail_mounts",
                    "vmm_processes",
                )
            ),
            "cleanup missing",
        )
        sources[row["run"]] = {
            "accepted": sha(out / "accepted.json"),
            "archived": sha(out / "archived.json"),
        }
        arms.append(value)
    pairs = []
    for index in range(0, len(plan["allocation"]), 2):
        pair = {v["mode"]: v for v in arms[index : index + 2]}
        pairs.append(
            {
                "pair": index // 2 + 1,
                "latency_ratio": pair["on"]["work"]["p95_ns"] / pair["off"]["work"]["p95_ns"],
                "throughput_ratio": pair["on"]["work"]["throughput_per_s"]
                / pair["off"]["work"]["throughput_per_s"],
            }
        )
    return {
        "schema": (
            "openswarm.metrics-exporter-confirmation.v1"
            if confirmation
            else "openswarm.metrics-instrumentation-pilot.v1"
        ),
        "plan_sha256": plan_sha,
        "pairs": pairs,
        "result": evidence.compare_pairs(pairs, confirmation=confirmation),
        "source_receipts": sources,
        "arms": [
            {
                "run": a["run"],
                "mode": a["mode"],
                "p95_ns": a["work"]["p95_ns"],
                "throughput_per_s": a["work"]["throughput_per_s"],
                "usage": a["usage"],
                "trace_gate": a["trace_gate"],
            }
            for a in arms
        ],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    args = parser.parse_args()
    result = analyze(args.base.resolve(strict=True))
    with (args.base / "pilot-result.json").open("x") as stream:
        json.dump(result, stream, indent=2)
    print(json.dumps(result["result"]))


if __name__ == "__main__":
    main()
