"""Fail-closed trace reconciliation for the fixed metrics instrumentation pilot.

This proves accounting contracts, not negligible overhead. The fixed paired
native comparison remains a separate gate. Clock alignment uses independently
retained host clock samples, never the laptop's monotonic clock.
"""

import math
import random
import statistics


class Refused(ValueError):
    pass


def need(value, reason):
    if not value:
        raise Refused(reason)


def integer(value):
    return type(value) is int and value >= 0


def audit_traces(
    *,
    profile,
    viewer,
    exporter,
    sender,
    exporter_sha256,
    sender_config_sha256,
    scrapes,
    clock_samples,
    window,
    metrics_enabled=True,
):
    need(type(profile) is bool, "explicit profile state")
    need(
        viewer["schema"] == "openswarm.viewer-attempts.v1"
        and viewer["ok"] is True
        and viewer["profile"] is profile
        and viewer["failure"] is None,
        "viewer outcome",
    )
    need(len(viewer["mirrors"]) == 1, "one viewer mirror")
    mirror = viewer["mirrors"][0]
    need(mirror["complete"] is True and mirror["failure"] is None, "mirror outcome")
    attempts = mirror["records"]
    need(
        1 <= len(attempts) <= 1024 and mirror["storage_bytes"] == 1024 * 3 * 8,
        "viewer count or memory",
    )
    for index, row in enumerate(attempts):
        need(
            all(integer(row[k]) for k in ("start_ns", "end_ns", "exit_code"))
            and row["start_ns"] <= row["end_ns"]
            and row["exit_code"] == 0,
            "viewer attempt",
        )
        if index:
            need(row["start_ns"] >= attempts[index - 1]["end_ns"], "overlapping local copies")
    need(len(clock_samples) > 60, "clock coverage")
    need(
        all(
            all(integer(row[k]) for k in ("at_ns", "mono_ns", "clock_bracket_ns"))
            and row["clock_bracket_ns"] < 1_000_000
            for row in clock_samples
        ),
        "clock bracket",
    )
    need(
        all(
            0 < b["mono_ns"] - a["mono_ns"] < 2_500_000_000 and a["at_ns"] < b["at_ns"]
            for a, b in zip(clock_samples, clock_samples[1:])
        ),
        "clock order or gap",
    )
    offsets = [row["at_ns"] - row["mono_ns"] for row in clock_samples]
    need(max(offsets) - min(offsets) < 10_000_000, "clock discontinuity")
    offset = statistics.median(offsets)
    need(
        window[0] < window[1]
        and clock_samples[0]["at_ns"] / 1e9 < window[0]
        and clock_samples[-1]["at_ns"] / 1e9 > window[1],
        "clock window coverage",
    )
    need(type(metrics_enabled) is bool, "explicit metrics state")
    if metrics_enabled:
        need(
            len(scrapes) >= 6
            and all(
                math.isfinite(t) and v == 1 and window[0] <= t <= window[1] for t, v in scrapes
            ),
            "successful scrapes",
        )
        need(
            all(4 <= b[0] - a[0] <= 6 for a, b in zip(scrapes, scrapes[1:]))
            and scrapes[0][0] - window[0] <= 6
            and window[1] - scrapes[-1][0] <= 6,
            "scrape cadence or window coverage",
        )
    else:
        need(not scrapes and not profile, "metrics-off arm has scrapes or host diagnostics")
    if not profile:
        need(
            exporter is None and sender is None and viewer["sender_config_sha256"] is None,
            "disabled arm has diagnostics",
        )
        return {"profile": False, "viewer_attempts": len(attempts), "trace_gate": True}
    need(viewer["sender_config_sha256"] == sender_config_sha256, "sender config binding")
    need(
        sender["schema"] == "openswarm.viewer-sender-intervals.v1"
        and sender["ok"] is True
        and sender["failure"] is None,
        "sender outcome",
    )
    rows = sender["records"]
    need(
        sender["admitted"] == sender["completed"] == len(rows) == len(attempts),
        "sender count mismatch",
    )
    need(sender["storage_bytes"] == 1024 * 10 * 8, "sender memory")
    need(
        all(integer(sender[k]) for k in ("started_ns", "ended_ns", "cpu_ns", "peak_rss")),
        "sender counters",
    )
    identities = set()
    for index, row in enumerate(rows):
        need(all(integer(v) for v in row.values()), "sender numeric record")
        need(
            row["exit_code"] == row["interrupted"] == 0 and row["pid"] > 0, "sender transfer failed"
        )
        need(
            sender["started_ns"] <= row["started_ns"] <= row["ended_ns"] <= sender["ended_ns"],
            "sender interval outside collector",
        )
        identity = (row["pid"], row["started_ns"])
        need(identity not in identities, "duplicate sender interval")
        identities.add(identity)
        if index:
            need(row["started_ns"] >= rows[index - 1]["ended_ns"], "overlapping host senders")
    need(
        exporter["schema"] == "openswarm.metrics-render-intervals.v1"
        and exporter["ok"] is True
        and exporter["failure"] is None
        and exporter["profile"] is True
        and exporter["request_workers_joined"] is True,
        "exporter outcome",
    )
    need(exporter["source_sha256"] == exporter_sha256, "exporter source binding")
    trace = exporter["intervals"]
    need(
        trace["schema"] == exporter["schema"]
        and trace["complete"] is True
        and trace["capacity"] == 4096
        and trace["storage_bytes"] == 4096 * 9 * 8,
        "render trace memory or completeness",
    )
    renders = trace["records"]
    need(1 <= len(renders) <= 4096, "render count")
    ordered = sorted(renders, key=lambda x: x["acquired_ns"])
    for index, row in enumerate(ordered):
        need(all(integer(v) for v in row.values()), "render numeric record")
        need(row["ok"] == row["lock_acquired"] == 1, "render failure")
        need(
            exporter["started_ns"]
            <= row["start_ns"]
            <= row["acquired_ns"]
            <= row["end_ns"]
            <= exporter["ended_ns"],
            "render interval order",
        )
        need(row["cpu_start_ns"] <= row["cpu_acquired_ns"] <= row["cpu_end_ns"], "render CPU order")
        if index:
            need(row["acquired_ns"] >= ordered[index - 1]["end_ns"], "render lock overlap")
    # Prometheus sample timestamps and render starts share the host's timebase.
    # A 250ms association tolerance includes the separately bounded clock error
    # and scrape dispatch latency; this is not a claim of exact request timing.
    starts = [(row["start_ns"] + offset) / 1e9 for row in renders]
    selected = [
        i for i, start in enumerate(starts) if window[0] - 0.25 <= start <= window[1] + 0.25
    ]
    interior = {
        i for i, start in enumerate(starts) if window[0] + 0.25 <= start <= window[1] - 0.25
    }
    matched = []
    for timestamp, _ in scrapes:
        need(window[0] <= timestamp <= window[1], "scrape outside common window")
        candidates = [i for i in selected if abs(starts[i] - timestamp) <= 0.25]
        need(len(candidates) == 1 and candidates[0] not in matched, "scrape/render mismatch")
        matched.append(candidates[0])
    need(interior <= set(matched), "unaccounted render within common window")
    return {
        "profile": True,
        "trace_gate": True,
        "viewer_attempts": len(attempts),
        "sender_intervals": len(rows),
        "render_intervals": len(renders),
        "matched_inner_scrapes": len(matched),
        "clock_offset_range_ns": max(offsets) - min(offsets),
        "render_thread_cpu_ns": sum(r["cpu_end_ns"] - r["cpu_start_ns"] for r in renders),
        "sender_child_cpu_ns": sum(r["user_ns"] + r["system_ns"] for r in rows),
        "collector_cpu_ns": sender["cpu_ns"],
        "association_tolerance_s": 0.25,
    }


def compare_pairs(pairs, *, confirmation=False):
    """Fixed 12-pair pilot or 24-pair confirmation; never extend after results."""
    need(type(confirmation) is bool, "explicit confirmation state")
    count = 24 if confirmation else 12
    need(
        len(pairs) == count and [p["pair"] for p in pairs] == list(range(1, count + 1)),
        "fixed twenty-four pairs required" if confirmation else "fixed twelve pairs required",
    )
    keys = ("latency_ratio", "throughput_ratio")
    need(
        all(
            type(p[k]) in (int, float) and math.isfinite(p[k]) and p[k] > 0
            for p in pairs
            for k in keys
        ),
        "finite positive ratios required",
    )
    randomizer = random.Random(20261022)
    boot = {key: [] for key in keys}
    for _ in range(10000):
        selected = [randomizer.randrange(count) for _ in range(count)]
        for key in keys:
            boot[key].append(statistics.median(pairs[i][key] for i in selected))
    summary = {
        key: {
            "median": statistics.median(p[key] for p in pairs),
            "lower95": sorted(values)[249],
            "upper95": sorted(values)[9749],
        }
        for key, values in boot.items()
    }
    return {
        "summary": summary,
        ("native_qualified" if confirmation else "instrumentation_qualified"): summary[
            "latency_ratio"
        ]["upper95"]
        <= 1.05
        and summary["throughput_ratio"]["lower95"] >= 0.95,
        "publication_qualified": False,
        "bootstrap_samples": 10000,
        "seed": 20261022,
    }
