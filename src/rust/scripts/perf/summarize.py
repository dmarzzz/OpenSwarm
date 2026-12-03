#!/usr/bin/env python3
"""Percentile summary of extract.py samples, as a Markdown table and JSON.

    python3 -I scripts/perf/summarize.py samples.ndjson [--by experiment] [--json out.json] [--all-paths]

One row per component/metric (edge metrics also split by path, unless
--all-paths): n, p50, p90, p95, p99, max, mean over every sample, then one
column per value of --by (default experiment) with that group's p50 / p95
and n. Percentiles are exact nearest-rank over the sorted samples: the
p-th percentile of n values is the ceil(p/100 * n)-th smallest. The JSON
summary goes to --json, default <samples>.summary.json ('-' to skip).
Python 3.9 stdlib only.
"""
import argparse
import json
import math
import sys

PCTS = (50, 90, 95, 99)


def pct(xs, p):
    """Nearest-rank percentile of a sorted, non-empty list."""
    k = max(1, math.ceil(p / 100.0 * len(xs)))
    return xs[k - 1]


def stats(values):
    xs = sorted(values)
    out = {"n": len(xs)}
    for p in PCTS:
        out[f"p{p}"] = pct(xs, p)
    out["max"] = xs[-1]
    out["min"] = xs[0]
    # Preserve the reference's Python 3.9 left-to-right summation. Python 3.12
    # changed sum(float), which otherwise changes recorded means by a few ULPs
    # solely because a different interpreter launches the same oracle.
    total = 0
    for value in xs:
        total += value
    out["mean"] = total / len(xs)
    return out


def fmt(v):
    if v is None:
        return ""
    if isinstance(v, float) and not v.is_integer():
        a = abs(v)
        s = f"{v:.3f}" if a < 10 else f"{v:.1f}" if a < 1000 else f"{v:.0f}"
        return s.rstrip("0").rstrip(".") if "." in s else s
    return f"{int(v)}"


def load(path):
    rows = []
    f = sys.stdin if path == "-" else open(path, encoding="utf-8")
    with f:
        for line in f:
            line = line.strip()
            if line:
                try:
                    rows.append(json.loads(line))
                except ValueError:
                    print(f"summarize: skipped an unparsable line", file=sys.stderr)
    return rows


def key_of(r, all_paths):
    path = r.get("path") if (r.get("component") == "edge" and not all_paths) else None
    return (r.get("component"), r.get("metric"), path)


def summarize(rows, by, all_paths):
    groups, units, cols = {}, {}, set()
    for r in rows:
        # Older sample files may contain money; never aggregate those historical fields.
        if r.get("metric") == "usd" or r.get("unit") == "usd":
            continue
        v = r.get("value")
        if not isinstance(v, (int, float)) or isinstance(v, bool):
            continue
        k = key_of(r, all_paths)
        g = str(r.get(by)) if r.get(by) is not None else "(none)"
        cols.add(g)
        groups.setdefault(k, {}).setdefault(g, []).append(v)
        units[k] = r.get("unit")
    cols = sorted(cols)
    out = []
    for k in sorted(groups, key=lambda k: tuple("" if x is None else str(x) for x in k)):
        allv = [v for vs in groups[k].values() for v in vs]
        entry = {"component": k[0], "metric": k[1], "unit": units[k]}
        if k[2] is not None:
            entry["path"] = k[2]
        entry.update(stats(allv))
        entry["by"] = {g: stats(vs) for g, vs in sorted(groups[k].items())}
        out.append(entry)
    return out, cols


def markdown(summary, cols, by):
    head = ["component", "metric", "unit", "n", "p50", "p90", "p95", "p99", "max", "mean"]
    head += [f"{c} p50 / p95 (n)" for c in cols]
    lines = ["| " + " | ".join(head) + " |", "|" + "|".join(["---"] * 3 + ["---:"] * (len(head) - 3)) + "|"]
    for e in summary:
        u = e["unit"]
        metric = e["metric"] + (f" `{e['path']}`" if e.get("path") else "")
        cells = [e["component"], metric, u or "", str(e["n"])]
        cells += [fmt(e[f"p{p}"]) for p in PCTS] + [fmt(e["max"]), fmt(e["mean"])]
        for c in cols:
            s = e["by"].get(c)
            cells.append(f"{fmt(s['p50'])} / {fmt(s['p95'])} ({s['n']})" if s else "")
        lines.append("| " + " | ".join(cells) + " |")
    return "\n".join(lines)


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("samples", help="NDJSON from extract.py ('-' for stdin)")
    ap.add_argument("--by", default="experiment", help="the field to split columns by (experiment, run, world, agents, ...)")
    ap.add_argument("--json", dest="json_out", help="where to write the JSON summary ('-' to skip)")
    ap.add_argument("--all-paths", action="store_true", help="do not split edge metrics by path")
    a = ap.parse_args(argv)
    rows = load(a.samples)
    summary, cols = summarize(rows, a.by, a.all_paths)
    print(markdown(summary, cols, a.by))
    out = a.json_out or ("-" if a.samples == "-" else a.samples.rsplit(".", 1)[0] + ".summary.json")
    if out != "-":
        doc = {"schema": "openswarm.perf-summary/1", "by": a.by, "groups": cols,
               "percentiles": "nearest-rank, exact over sorted samples", "metrics": summary}
        with open(out, "w", encoding="utf-8") as f:
            json.dump(doc, f, indent=1)
            f.write("\n")
        print(f"summarize: wrote {out}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
