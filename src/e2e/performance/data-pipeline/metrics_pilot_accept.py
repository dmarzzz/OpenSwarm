"""Native correctness and diagnostic gates for the fixed instrumentation pilot."""

import hashlib
import importlib.util
import json
import sys
from pathlib import Path

root = Path(__file__).resolve().parents[4]
base = Path(sys.argv[1]).resolve()
run, mode = sys.argv[2:]
out = base / "native-comparison" / run
export = base / "native-host-runs" / run / "export"
tree = export / "tree/var/lib/openswarm" / run
s = importlib.util.spec_from_file_location(
    "audit", root / "src/e2e/performance/data-pipeline/metrics_native_audit.py"
)
m = importlib.util.module_from_spec(s)
s.loader.exec_module(m)
plan = json.loads((base / "pilot-plan.json").read_text())
spec = importlib.util.spec_from_file_location(
    "campaign", root / "src/e2e/performance/data-pipeline/metrics_campaign.py"
)
campaign = importlib.util.module_from_spec(spec)
spec.loader.exec_module(campaign)
enabled, profile = campaign.conditions(plan, mode)
confirmation = campaign.kind(plan) == campaign.CONFIRMATION
if confirmation:
    assert plan["allocation"] == campaign.allocation(plan)

allocation = next(x for x in plan["allocation"] if x["run"] == run)
assert allocation["mode"] == mode
config = json.loads((base / "native-host-runs" / run / "config.json").read_text())
assert config["kit"]["digest"] == plan["kit_digest"]
assert (
    config["run_id"] == run
    and config["host"] == "root@" + plan["host"]
    and config["spec"]["sha256"] == plan["scripts"]["native-spec.toml"]
)
armed = json.loads((out / "armed.json").read_text())
assert (
    armed["armed"]
    and armed["mode"] == mode
    and armed["boot_id"] == plan["boot_id"]
    and armed["history_sha256"] == plan["history_sha256"]
    and armed["campaign_sha256"] == plan["campaign_sha256"]
)
if confirmation:
    assert (
        armed["experiment"] == campaign.CONFIRMATION
        and armed["metrics_enabled"] is enabled
        and armed["host_diagnostics"] is False
        and armed["sender_config_sha256"] is None
    )
assert json.loads((out / "setup.intent.json").read_text())["source"] == plan["source"]
viewer = json.loads((out / "viewer-connected.json").read_text())
assert (
    viewer["run"] == run
    and viewer["rid"] == config["rid"]
    and viewer["connected"]
    and viewer["browser_verified"]
)
for name, digest in plan["scripts"].items():
    assert hashlib.sha256((base / name).read_bytes()).hexdigest() == digest
for name, digest in plan["source_files"].items():
    assert hashlib.sha256((root / name).read_bytes()).hexdigest() == digest
manifest = json.loads((export / "manifest.json").read_text())
assert manifest["run_id"] == run
assert (
    manifest["execution"]["ok"]
    and manifest["verify_native"]["exit"] == 0
    and manifest["host_cleanup_ok"]
    and not manifest["missing_paths"]
)
for relative, digest in manifest["files"].items():
    path = Path(relative)
    assert not path.is_absolute() and ".." not in path.parts
    candidate = export / path
    assert candidate.resolve().is_relative_to(export.resolve())
    assert not candidate.is_symlink()
    ancestor = candidate.parent
    while ancestor != export:
        assert not ancestor.is_symlink()
        ancestor = ancestor.parent
    assert hashlib.sha256(candidate.read_bytes()).hexdigest() == digest
required = {str(path.relative_to(export)) for path in tree.rglob("*") if path.is_file()}
assert required and required <= set(manifest["files"])
assert json.loads((out / "close.receipt.json").read_text())["code"] == 0
receipts = [json.loads(p.read_text()) for p in (tree / "evidence/receipts").glob("event-*.json")]
episodes = [
    r
    for r in receipts
    if (r.get("status") or {}).get("role") == "agent"
    and (r.get("fact") or {}).get("k") == "episode"
]
assert len(episodes) == 10 and len({r["status"]["handle"] for r in episodes}) == 10
for r in episodes:
    f = r["fact"]
    assert (
        f["n"] == 1
        and f["launch"] == "command"
        and f["state"] == "exited"
        and f["exit_code"] == 0
        and f["cgroup_empty"]
        and not f["truncated"]
        and f["oom_kills"] == 0
        and f["escaped"] == 0
        and f["agent_procs"] == 0
    )
spend = tree / "gateway/spend.jsonl"
assert not spend.exists() or spend.stat().st_size == 0
inputs = m.read_rows(tree / "witness/inputs.jsonl")
access = m.read_rows(tree / "edge/access.jsonl")
work = m.audit(m.read_rows(tree / "witness/events.jsonl"), inputs, access)
observer = out / "diagnostics/observer"
observer_receipt = json.loads((observer / "receipt.json").read_text())
assert observer_receipt["ok"]
if confirmation:
    assert observer_receipt["enabled"] is enabled
samples = [json.loads(line) for line in (observer / "samples.jsonl").read_text().splitlines()]
assert len(samples) > 60
assert all(0 <= r["clock_bracket_ns"] < 1_000_000 for r in samples)
offsets = [r["at_ns"] - r["mono_ns"] for r in samples]
assert max(offsets) - min(offsets) < 10_000_000
assert all(0 < b["mono_ns"] - a["mono_ns"] < 2_500_000_000 for a, b in zip(samples, samples[1:]))
by_req = {r["request"]: r for r in access if r.get("path") == "/world/act"}
pings = [by_req[r["req"]] for r in inputs if r.get("k") == "act" and r["body"].get("a") == "ping"]
firsts = [
    by_req[r["req"]]["at_ms"]
    for r in inputs
    if r.get("k") == "act" and r["body"] == {"a": "ping", "x": 0}
]
assert len(firsts) == 10
assert samples[0]["at_ns"] / 1e6 < min(firsts) and samples[-1]["at_ns"] / 1e6 > max(
    max(r["at_ms"] + r["ms"] + 2 for r in by_req.values()),
    max(r["caller_end_upper_ms"] for r in work["agents"]),
)
# Use the common inner window, leaving 1 s on each side of approximate first-arrival origins.
start = (max(firsts) + 1000) / 1000
end = (min(firsts) + 59000) / 1000
assert end - start > 45
services = ["openswarm-exporter", "prometheus", "prometheus-node-exporter"]
usage = {}
for name in services:
    rows = [r["services"][name] for r in samples]
    if not enabled:
        assert armed["main_pids"][name] == 0
        assert all(not (r["cgroup.procs"] or "").strip() and r["rss_kib"] == 0 for r in rows)
        continue
    assert all((r["cgroup.procs"] or "").strip() and r["rss_kib"] > 0 for r in rows)

    def cpu(r):
        return int(dict(x.split() for x in r["cpu.stat"].splitlines())["usage_usec"])

    assert armed["main_pids"][name] > 0 and all(
        str(armed["main_pids"][name]) in r["cgroup.procs"].split() for r in rows
    )
    assert all(cpu(a) <= cpu(b) for a, b in zip(rows, rows[1:]))
    inner = [r["services"][name] for r in samples if start <= r["at_ns"] / 1e9 <= end]
    assert len(inner) > 40
    usage[name] = {
        "cpu_usec": cpu(inner[-1]) - cpu(inner[0]),
        "peak_rss_kib": max(r["rss_kib"] for r in rows),
        "peak_cgroup_bytes": max(int(r["memory.current"]) for r in rows),
    }
scrapes = []
if enabled:
    data = json.loads((observer / "scrapes.json").read_text())
    assert data["status"] == "success"
    result = data["data"]["result"]
    assert len(result) == 1
    assert (
        result[0]["metric"]["job"] == "openswarm"
        and result[0]["metric"]["instance"] == "127.0.0.1:9101"
    )
    scrapes = [(float(t), float(v)) for t, v in result[0]["values"] if start <= float(t) <= end]
    assert len(scrapes) >= 6 and all(v == 1 for _, v in scrapes)
    assert all(4 <= b[0] - a[0] <= 6 for a, b in zip(scrapes, scrapes[1:]))
else:
    assert not (observer / "scrapes.json").exists()
s = importlib.util.spec_from_file_location(
    "traces", root / "src/e2e/performance/data-pipeline/metrics_pilot_evidence.py"
)
t = importlib.util.module_from_spec(s)
s.loader.exec_module(t)


def read_optional(name):
    p = out / "diagnostics" / name
    return json.loads(p.read_text()) if p.exists() else None


viewer_attempts = json.loads((out / "viewer-attempts.json").read_text())
assert viewer_attempts["viewer_sha256"] == plan["source_files"]["src/viewer/tap/osviz.py"]
trace_gate = t.audit_traces(
    profile=profile,
    metrics_enabled=enabled,
    viewer=viewer_attempts,
    exporter=read_optional("render/trace.json"),
    sender=read_optional("sender/trace.json"),
    exporter_sha256=plan["exporter_sha256"],
    sender_config_sha256=armed["sender_config_sha256"],
    scrapes=scrapes,
    clock_samples=samples,
    window=[start, end],
)
finished = read_optional("finished.json")
assert (
    finished["finished"] and finished["sender_processes"] == [] and finished["source_drift"] == []
)
mirror = json.loads((out / "mirror-readback.json").read_text())
assert (
    mirror["matched"]
    and mirror["run"] == run
    and mirror["local_senders"] == []
    and mirror["remote_senders"] == []
)
assert mirror["local_files"] == mirror["remote_files"] and len(mirror["local_files"]) > 0
readback = json.loads((out / "diagnostic-readback.json").read_text())
assert readback["complete"] and readback["errors"] == []
required_diagnostics = {
    "finished.json",
    "observer/receipt.json",
    "observer/samples.jsonl",
}
if enabled:
    required_diagnostics.add("observer/scrapes.json")
if profile:
    required_diagnostics |= {"sender/trace.json", "render/trace.json"}
assert required_diagnostics <= set(readback["sha256"])
for name, sha in readback["sha256"].items():
    relative = Path(name)
    assert not relative.is_absolute() and ".." not in relative.parts
    assert hashlib.sha256((out / "diagnostics" / relative).read_bytes()).hexdigest() == sha
evidence = [
    "armed.json",
    "setup.intent.json",
    "viewer-connected.json",
    "viewer-attempts.json",
    "mirror-readback.json",
    "diagnostic-readback.json",
    "close.receipt.json",
]
if plan.get("operator_action") == "conduct":
    assert json.loads((out / "execute-admission.json").read_text())["conduct"] is True
    child = json.loads((out / "viewer-child.json").read_text())
    assert child == {"code": 0, "forced_stop": False}
    evidence += ["execute-admission.json", "viewer-child.json"]
evidence += ["diagnostics/" + name for name in readback["sha256"]]
result = {
    "evidence_sha256": {
        name: hashlib.sha256((out / name).read_bytes()).hexdigest() for name in evidence
    },
    "source": plan["source"],
    "kit_digest": plan["kit_digest"],
    "boot_id": plan["boot_id"],
    "spec_sha256": plan["scripts"]["native-spec.toml"],
    "history_sha256": plan["history_sha256"],
    "rid": config["rid"],
    "config_sha256": hashlib.sha256(
        (base / "native-host-runs" / run / "config.json").read_bytes()
    ).hexdigest(),
    "arm_sha256": hashlib.sha256((out / "armed.json").read_bytes()).hexdigest(),
    "plan_sha256": hashlib.sha256((base / "pilot-plan.json").read_bytes()).hexdigest(),
    "accepted": True,
    "experiment": campaign.kind(plan),
    "metrics_enabled": enabled,
    "host_diagnostics": profile,
    "trace_gate": trace_gate,
    "run": run,
    "mode": mode,
    "work": work,
    "clock_offset_range_ns": max(offsets) - min(offsets),
    "common_window": [start, end],
    "successful_scrapes": len(scrapes),
    "usage": usage,
    "export_manifest_sha256": hashlib.sha256((export / "manifest.json").read_bytes()).hexdigest(),
    "observer_sha256": hashlib.sha256((observer / "samples.jsonl").read_bytes()).hexdigest(),
}
with (out / "accepted.json").open("x") as f:
    json.dump(result, f, indent=2)
print(
    json.dumps(
        {
            "accepted": True,
            "experiment": campaign.kind(plan),
            "metrics_enabled": enabled,
            "host_diagnostics": profile,
            "trace_gate": trace_gate,
            "run": run,
            "p95_ms": work["p95_ns"] / 1e6,
            "throughput_per_s": work["throughput_per_s"],
            "scrapes": len(scrapes),
        }
    )
)
