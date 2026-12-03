"""Where a native start's time goes: one table from a run's export.

Inputs, all in the export's tree (`var/lib/openswarm/<run>/`):
- `evidence/timings/start-<handle>.json`: the lifecycle helper's record of one START, Unix ms of its
  registration, its start permit, each provider stage (`start.queue`, `start.claim`, `start.netns`,
  `start.stage`, `start.lock`, `start.run`, `start.verify`; records before the staging fix have `start.lock`
  second), `start.readback`, `start.facts` and Running, or
  the failure's phase and text;
- `evidence/timings/ready-<handle>.json`: when the helper accepted that guest's first `ready` fact;
- `controller/evidence/<run>/*/controller.json`: per guest, when the controller sent its START and got the
  reply (`start_sent_ms`, `start_replied_ms`).

These are wall-clock diagnostics, not scored startup or caller E2E measurements. The helper
reconstructs Unix ms from its Instant clock; the controller uses wall time. Negative deltas remain
raw anomaly evidence and have no usable interval. Valid consecutive boundaries partition one START;
shares are unavailable when that observed partition has incomplete or inconsistent coverage. `gap`
is reported only for complete, non-overlapping controller starts.
Stage names must be recognized and unique; malformed sequences retain their raw evidence but no
provider-stage durations or shares. Historical stage order is allowed. p90 uses nearest rank:
the ceil(0.9 * n)-th sorted observation, with one-based ranks.

Compatibility: workflow.py writes this summary to start-timings.json; deploy.py renders it with
table(). Existing numeric stage summaries and rounded seconds remain for valid observations. Exact
first_sent_to_last_reply_ms, coverage and unavailable evidence are additive. Invalid interval stats
are null (never zero); the rounded envelope is absent unless every observed agent has a valid
controller pair. table also reads historical summaries without certifying their old aggregation.
Historical files are never rewritten by this module.

    python3 -I src/host/oswhost/timings.py EXPORT_DIR      # prints the table; --json for the summary
"""
from __future__ import annotations

import glob
import json
import statistics
import sys
from pathlib import Path

# The order stages are reported in; a stage a record lacks is skipped for that guest.
STAGES = ["request", "permit", "start.queue", "start.claim", "start.netns", "start.stage", "start.lock",
          "start.run", "start.verify", "start.readback", "start.facts", "publish", "reply", "boot-to-ready"]
PROVIDER_STAGES = frozenset(name for name in STAGES if name.startswith("start."))
MEANING = {
    "request": "controller sent START -> helper registered it",
    "permit": "helper start semaphore (concurrent_starts)",
    "start.queue": "provider start permit",
    "start.claim": "jail uid claim",
    "start.netns": "ip netns add",
    "start.stage": "kernel + drives bind-mounted into the jail",
    "start.lock": "host-wide PIT creation lock + PIT baseline",
    "start.run": "jail files, relay, jailer spawned",
    "start.verify": "VMM read back (threads, cgroup, limits)",
    "start.readback": "startup readback validated",
    "start.facts": "guest facts stream connected",
    "publish": "Running receipt written",
    "reply": "helper Running -> controller got the reply",
    "boot-to-ready": "Running -> guest's first ready fact",
}


def _load(path: Path):
    try:
        return json.loads(path.read_text())
    except (OSError, ValueError):
        return None


def run_dir(export: Path) -> Path | None:
    """The run's directory inside an export's tree."""
    found = sorted(glob.glob(str(export / "tree" / "var" / "lib" / "openswarm" / "*" / "evidence")))
    return Path(found[0]).parent if found else None


def _timestamp(value) -> bool:
    return type(value) is int and value >= 0


def _interval(before, after, stage: str, unavailable: list) -> tuple[int | None, int | None]:
    raw = after - before if _timestamp(before) and _timestamp(after) else None
    if raw is None or raw < 0:
        unavailable.append({"stage": stage, "reason": "missing-boundary" if raw is None else "negative-delta",
                            "before_ms": before, "after_ms": after, "raw_ms": raw})
        return None, raw
    return raw, raw


def _provider_stages(raw, unavailable: list) -> list | None:
    """Reject the entire ambiguous partition rather than overwrite or bridge an entry."""
    problem = None
    seen = set()
    if not isinstance(raw, list):
        problem = "not-a-list"
    else:
        for item in raw:
            if not isinstance(item, list) or len(item) != 2 or not isinstance(item[0], str):
                problem = "malformed-entry"
            elif item[0] not in PROVIDER_STAGES:
                problem = "unrecognized-stage"
            elif item[0] in seen:
                problem = "duplicate-stage"
            if problem:
                break
            seen.add(item[0])
    if problem:
        unavailable.append({"stage": "provider-stages", "reason": "invalid-stage-sequence",
                            "problem": problem, "raw_stages": raw})
        return None
    return raw


def _p90(values: list[int]) -> int | None:
    """Nearest-rank p90 of sorted values; integer arithmetic keeps the rank exact."""
    return values[(9 * len(values) + 9) // 10 - 1] if values else None


def per_guest(base: Path) -> list[dict]:
    """Observed STARTs, including controller handles whose helper record is missing.

    `ms` contains only usable intervals or null; `raw_ms` and `unavailable` retain
    the recorded negative deltas/endpoints. Missing boundaries never bridge stages.
    """
    controller = {}
    for path in sorted(base.glob("controller/evidence/*/*/controller.json")):
        doc = _load(path) or {}
        for g in (doc.get("drive") or {}).get("guests", []):
            if g.get("handle"):
                controller[g["handle"]] = g
    ready = {}
    for path in base.glob("evidence/timings/ready-*.json"):
        doc = _load(path) or {}
        if doc.get("handle") and _timestamp(doc.get("ready_ms")):
            ready[doc["handle"]] = doc["ready_ms"]
    records = {}
    for path in sorted(base.glob("evidence/timings/start-*.json")):
        doc = _load(path)
        if isinstance(doc, dict) and isinstance(doc.get("handle"), str):
            records[doc.get("handle")] = doc
    rows = []
    for handle in sorted(set(records) | set(controller)):
        doc, c = records.get(handle, {}), controller.get(handle, {})
        ms, raw_ms, unavailable = {}, {}, []
        stages = _provider_stages(doc.get("stages"), unavailable)
        marks = [("sent", c.get("start_sent_ms")), ("request", doc.get("registered_ms")),
                 ("permit", doc.get("permit_ms"))]
        marks += stages if stages is not None else []
        marks += [("publish", doc.get("running_ms")), ("reply", c.get("start_replied_ms"))]
        for (_, before), (name, at) in zip(marks, marks[1:]):
            if stages is None and name == "publish":
                before = None  # Never bridge the rejected partition from permit to Running.
            ms[name], raw_ms[name] = _interval(before, at, name, unavailable)
        if stages is None:
            ms.update({name: None for name in PROVIDER_STAGES})
            raw_ms.update({name: None for name in PROVIDER_STAGES})
        ms["boot-to-ready"], raw_ms["boot-to-ready"] = _interval(
            doc.get("running_ms"), ready.get(handle), "boot-to-ready", unavailable)
        start, raw_start = _interval(doc.get("registered_ms"), doc.get("running_ms"),
                                     "start", unavailable)
        rows.append({"handle": handle, "role": doc.get("role", c.get("role")), "ms": ms,
                     "raw_ms": raw_ms, "unavailable": unavailable,
                     "sent_ms": c.get("start_sent_ms"), "replied_ms": c.get("start_replied_ms"),
                     "start_ms": start, "raw_start_ms": raw_start, "failure": doc.get("failure")})
    return rows


def summary(rows: list[dict]) -> dict:
    """Usable interval statistics; no inferred zeroes, shares or serial gaps."""
    agents = [r for r in rows if r["role"] == "agent"]
    unavailable = [dict(handle=r["handle"], role=r["role"], **item)
                   for r in rows for item in r.get("unavailable", [])]
    # Older helpers report fewer stage boundaries. Equal observed partitions can
    # still be summarized; unlike a partial cohort, their shares have one denominator.
    partitions = [set(r["ms"]) - {"boot-to-ready"} for r in agents]
    complete = bool(agents) and all(not r.get("unavailable") and not r["failure"] for r in agents)
    complete = complete and all(p == partitions[0] for p in partitions)
    total = sum(v for r in agents for k, v in r["ms"].items()
                if k != "boot-to-ready" and _timestamp(v))
    out = {"scope": "wall-clock diagnostic; not scored or caller E2E",
           "p90_method": "nearest-rank: ceil(0.9*n), one-based",
           "agents": len(agents), "failed": [r for r in rows if r["failure"]], "stages": {},
           "unavailable": unavailable, "stage_shares_complete": complete and total > 0}
    for stage in STAGES:
        if not any(stage in r["ms"] for r in agents):
            continue
        values = sorted(r["ms"][stage] for r in agents if _timestamp(r["ms"].get(stage)))
        out["stages"][stage] = {
            "count": len(values), "unavailable_count": len(agents) - len(values),
            "median": statistics.median(values) if values else None,
            "p90": _p90(values),
            "max": values[-1] if values else None,
            "share": (round(sum(values) / total, 3)
                      if stage != "boot-to-ready" and out["stage_shares_complete"] else None),
            "meaning": MEANING[stage]}
    pairs = []
    for r in agents:
        elapsed, raw = _interval(r.get("sent_ms"), r.get("replied_ms"), "controller-start", [])
        if elapsed is None:
            out["unavailable"].append({"handle": r["handle"], "role": r["role"],
                "stage": "controller-start", "reason": "missing-boundary" if raw is None else "negative-delta",
                "before_ms": r.get("sent_ms"), "after_ms": r.get("replied_ms"), "raw_ms": raw})
        else:
            pairs.append((r["sent_ms"], r["replied_ms"]))
    out["controller_pairs"] = {"count": len(pairs), "unavailable_count": len(agents) - len(pairs)}
    if agents and len(pairs) == len(agents):
        span = max(reply for _, reply in pairs) - min(sent for sent, _ in pairs)
        out["first_sent_to_last_reply_ms"] = span
        out["first_sent_to_last_reply_s"] = round(span / 1000, 1)
        pairs.sort()
        gaps = [b[0] - a[1] for a, b in zip(pairs, pairs[1:])]
        out["serial_gap_status"] = "overlap" if any(gap < 0 for gap in gaps) else (
            "serial" if gaps else "insufficient-starts")
        if gaps and out["serial_gap_status"] == "serial":
            gaps.sort()
            out["stages"]["gap"] = {"count": len(gaps), "median": statistics.median(gaps),
                "p90": _p90(gaps), "max": gaps[-1],
                "share": None, "meaning": "controller: one reply -> the next START sent (serial)"}
    else:
        out["serial_gap_status"] = "missing-controller-pairs"
    starts = sorted(r["start_ms"] for r in agents if _timestamp(r["start_ms"]))
    out["start_ms"] = {"count": len(starts), "unavailable_count": len(agents) - len(starts),
                       "median": statistics.median(starts) if starts else None,
                       "max": starts[-1] if starts else None}
    return out


def table(s: dict) -> str:
    """Render current or historical diagnostic JSON without promoting its scope."""
    envelope = ""
    if "first_sent_to_last_reply_ms" in s:
        envelope = (f", {s['first_sent_to_last_reply_s']} s ({s['first_sent_to_last_reply_ms']} ms)"
                    " from first START to latest reply")
    elif "first_sent_to_last_reply_s" in s:
        envelope = f", legacy reported envelope {s['first_sent_to_last_reply_s']} s (not revalidated)"
    lines = [f"start timings (wall-clock diagnostic; not scored or caller E2E): {s['agents']} agent STARTs{envelope}",
             f"  {'stage':<15} {'median':>8} {'p90':>8} {'max':>8} {'share':>6}  meaning"]
    for stage, v in s["stages"].items():
        share = "" if v["share"] is None else f"{v['share'] * 100:.0f}%"
        cells = [f"{v[key]:>6.0f}ms" if v[key] is not None else "     n/a"
                 for key in ("median", "p90", "max")]
        missing = f"; {v['unavailable_count']} unavailable" if v.get("unavailable_count") else ""
        lines.append(f"  {stage:<15} {' '.join(cells)} {share:>6}  {v['meaning']}{missing}")
    if "p90_method" in s:
        lines.append(f"  p90: {s['p90_method']}")
    if s.get("stage_shares_complete") is False:
        lines.append("  shares unavailable: incomplete/inconsistent coverage or zero total")
    if s.get("serial_gap_status") not in (None, "serial"):
        lines.append(f"  serial gap unavailable: {s['serial_gap_status']}")
    if s.get("unavailable"):
        lines.append(f"  unavailable intervals: {len(s['unavailable'])}; raw boundaries/deltas retained in JSON")
    for r in s["failed"][:5]:
        lines.append(f"  FAILED {r['role']} {str(r['handle'])[:12]}: {r['failure']}")
    return "\n".join(lines)


def from_export(export: Path) -> dict | None:
    base = run_dir(export)
    if base is None or not (base / "evidence" / "timings").is_dir():
        return None
    return summary(per_guest(base))


if __name__ == "__main__":
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    if len(args) != 1:
        sys.exit("usage: python3 -I src/host/oswhost/timings.py EXPORT_DIR [--json]")
    result = from_export(Path(args[0]))
    if result is None:
        sys.exit("no evidence/timings in this export (a kit from before start instrumentation)")
    print(json.dumps(result, indent=1, default=str) if "--json" in sys.argv else table(result))
