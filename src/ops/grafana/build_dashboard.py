#!/usr/bin/env python3
"""Write dashboards/openswarm-latency.json from the perf report's CARDS and SECTIONS.

The card titles and definition texts are read from src/rust/scripts/perf/report.py
(parsed, not imported), so the Grafana panels and the static report describe the
same measurements. Every panel reads the provider's data API (/v1/perf/samples and
/v1/perf/summary, LIVE_API.md §3, §9.1) through the Infinity datasource; nothing
else is queried. Run: python3 -IB src/ops/grafana/build_dashboard.py [--out PATH]
"""

import argparse
import ast
import json
from pathlib import Path
from urllib.parse import quote

HERE = Path(__file__).resolve().parent
REPORT = HERE.parents[1] / "rust" / "scripts" / "perf" / "report.py"
OUT = HERE / "dashboards" / "openswarm-latency.json"
DS = {"type": "yesoreyeram-infinity-datasource", "uid": "openswarm-api"}
# Every query carries the two variables; an empty value is no filter (the provider
# ignores empty query parameters), which is what the "All" option holds.
SEL = "experiment=${experiment}&run=${run}"
LIMIT = 200_000  # the provider's maximum page (MAX_LIMIT in perf.rs)

# Histogram upper bound per card, in ms: samples above it are not drawn (a Grafana
# filter transform, not a server-side cut), so a long tail cannot squash the body
# into one bar. Buckets are bound/40 wide. The p50/p95 panel uses every sample.
BOUND_MS = {
    "start_run_ms": 30_000,
    "start_verify_ms": 1_000,
    "start_facts_ms": 1_000,
    "facts_first_ms": 5_000,
    "start_ms": 30_000,
    "boot_ms": 15_000,
    "host_ready_ms": 30_000,
    "first_ready_to_open": 5_000,
    "open_ms": 500,
    "admission_ms": 50,
    "model_rtt_ms": 12_000,
    "edge_responses": 12_000,
    "edge_act": 100,
    "edge_view": 50,
    "edge_wait": 10_000,
    "act_p95_ms": 100,
    "loop_lag_p95_ms": 50,
    "lag_p50_ms": 1_000,
    "lag_max_ms": 2_000,
    "close_ms": 15_000,
    "replay_ms": 2_000,
    "seal_ms": 2_000,
    "teardown_ms": 30_000,
    "think_ms": 60_000,
}
BUCKETS = 40
TABLE_W = 7  # grid columns of a card's table: the longest experiment name plus four numbers
CARD_H = 12  # grid units: a table of ten experiments plus its header, unscrolled
# As report.py: an edge model call counts only when answered (a refused call is a
# fast 429, not a round trip). Every other edge path keeps every status.
ANSWERED_ONLY = {"edge_responses"}


def fmt_ms(ms):
    return f"{ms // 1000} s" if ms >= 1000 and ms % 1000 == 0 else f"{ms} ms"


def literals(path, names):
    tree = ast.parse(path.read_text())
    out = {}
    for node in tree.body:
        if isinstance(node, ast.Assign) and len(node.targets) == 1:
            t = node.targets[0]
            if isinstance(t, ast.Name) and t.id in names:
                out[t.id] = ast.literal_eval(node.value)
    return out


def describe(card):
    _comp, _met, _title, what, span, clock, sample = card
    return f"{what}\n\nFrom → to: {span}. Clock: {clock}. One sample is {sample}."


def selector(card):
    """The card's (component, metric, path) filter as a query string."""
    comp, met = card[0], card[1]
    met, _, path = met.partition("|")
    q = f"component={comp}&metric={met}"
    return q + (f"&path={quote(path, safe='/')}" if path else "")


def infinity(ref, url, root, columns):
    """One Infinity query of the provider: a JSON GET of `url` (relative to the
    datasource's base URL), `root` a JSONata expression, `columns` (selector, type)."""
    return {
        "refId": ref, "datasource": DS, "type": "json", "source": "url", "format": "table",
        "parser": "backend", "url": url, "url_options": {"method": "GET", "data": ""},
        "root_selector": root,
        "columns": [{"selector": s, "text": s, "type": t} for s, t in columns],
        "filters": [], "computed_columns": [],
    }


def samples(sel, cols):
    return infinity("A", f"/v1/perf/samples?{sel}&{SEL}&limit={LIMIT}", "samples", cols)


# summary's per-group stats are an object keyed by group; turn them into rows sorted by
# experiment (a JSONata function body is a {block}, hence the doubled braces
# around each object). Infinity's JSONata collapses a one-element result to an object (read as
# nulls) and calls an empty one an error; $append([], …) keeps it a (maybe empty) array.
BY_ROWS = ('$append([], $sort($each(metrics[0].by, function($v, $k) '
           '{{"experiment": $k, "n": $v.n, "p50": $v.p50, "p95": $v.p95, "max": $v.max}}), '
           'function($a, $b) {$a.experiment > $b.experiment}))')


def summary(sel, ref="A"):
    return infinity(ref, f"/v1/perf/summary?by=experiment&{sel}&{SEL}", BY_ROWS,
                    [("experiment", "string"), ("n", "number"), ("p50", "number"), ("p95", "number"),
                     ("max", "number")])


def flt(field, matcher, value):
    return {"fieldName": field, "config": {"id": matcher, "options": {"value": value}}}


# One frame per experiment, the experiment as a label: how histograms get one series
# per experiment and how the p50/p95 stats name each value.
PARTITION = {"id": "partitionByValues", "options": {"fields": ["experiment"], "keepFields": False,
                                                     "naming": {"asLabels": True}}}

_id = iter(range(1, 10_000))


def stat(title, targets, x, y, w, h, unit="ms", desc="", transformations=None):
    return {
        "id": next(_id), "type": "stat", "title": title, "description": desc,
        "datasource": DS, "gridPos": {"x": x, "y": y, "w": w, "h": h},
        "targets": targets, "transformations": transformations or [],
        "fieldConfig": {"defaults": {"unit": unit, "decimals": None,
                                     "color": {"mode": "fixed", "fixedColor": "text"},
                                     "mappings": [], "thresholds": {"mode": "absolute", "steps": [{"color": "text", "value": None}]}},
                        "overrides": []},
        "options": {"reduceOptions": {"values": False, "calcs": ["lastNotNull"], "fields": ""},
                    "orientation": "horizontal", "textMode": "value", "colorMode": "none",
                    "graphMode": "none", "justifyMode": "auto", "wideLayout": True,
                    "showPercentChange": False},
    }


def card_panels(key, card, x, y):
    bound = BOUND_MS[key]
    title, desc = card[2], describe(card)
    sel = selector(card)
    answered = key in ANSWERED_ONLY
    hdesc = (f"{desc}\n\nValues above {fmt_ms(bound)} are not drawn; "
             "the table beside it uses all values.")
    cols = [("experiment", "string"), ("value", "number")] + ([("status", "number")] if answered else [])
    keep = [flt("value", "lowerOrEqual", bound)]
    if answered:
        keep += [flt("status", "greaterOrEqual", 200), flt("status", "lower", 300)]
    tf = [
        {"id": "filterByValue", "options": {"type": "include", "match": "all", "filters": keep}},
        {"id": "organize", "options": {"excludeByName": {"status": True}}},
        PARTITION,
    ]
    h = {
        "id": next(_id), "type": "histogram", "title": f"{title} (≤ {fmt_ms(bound)})",
        "description": hdesc, "datasource": DS, "gridPos": {"x": x, "y": y, "w": 24 - TABLE_W, "h": CARD_H},
        "targets": [samples(sel, cols)], "transformations": tf,
        "fieldConfig": {"defaults": {"unit": "ms", "min": 0, "max": bound,
                                     "displayName": "${__field.labels.experiment}",
                                     "color": {"mode": "palette-classic"},
                                     "custom": {"fillOpacity": 45, "lineWidth": 1, "gradientMode": "none",
                                                "stacking": {"mode": "none", "group": "A"}}},
                        "overrides": []},
        "options": {"combine": False, "bucketSize": bound / BUCKETS, "bucketOffset": 0,
                    "legend": {"showLegend": True, "displayMode": "list", "placement": "bottom"},
                    "tooltip": {"mode": "multi", "sort": "desc"}},
    }
    STATS = ["n", "p50", "p95", "max"]
    if answered:
        # /v1/perf/summary has no status filter, so the answered-only quantiles are
        # Grafana's reducer over the same samples (it may differ from nearest rank by
        # one sample).
        target = samples(sel, cols)
        red = {"n": "count", "p50": "p50", "p95": "p95", "max": "max"}
        stf = [{"id": "filterByValue", "options": {"type": "include", "match": "all", "filters": keep[1:]}},
               {"id": "groupBy", "options": {"fields": {
                   "experiment": {"operation": "groupby", "aggregations": []},
                   "value": {"operation": "aggregate", "aggregations": list(red.values())}}}},
               {"id": "organize", "options": {"renameByName": {f"value ({r})": k for k, r in red.items()}}}]
        tdesc = desc + "\n\nAnswered calls only: n, p50, p95, max by Grafana's reducers over /v1/perf/samples."
    else:
        # Infinity marks this frame numeric-long; a pass-through groupBy (one row per
        # experiment already) rebuilds it as a plain table.
        target = summary(sel)
        stf = [{"id": "groupBy", "options": {"fields": {
                   "experiment": {"operation": "groupby", "aggregations": []},
                   **{k: {"operation": "aggregate", "aggregations": ["lastNotNull"]} for k in STATS}}}},
               {"id": "organize", "options": {"renameByName": {f"{k} (lastNotNull)": k for k in STATS}}}]
        tdesc = desc + "\n\nPer experiment from /v1/perf/summary: n, nearest-rank p50 and p95, max."
    # columns in reading order, whatever order groupBy left them in
    # (organize orders by the names it receives, before its own renames)
    names = ({k: f"value ({r})" for k, r in red.items()} if answered
             else {k: f"{k} (lastNotNull)" for k in STATS})
    stf[-1]["options"]["indexByName"] = {"experiment": 0, **{names[k]: i + 1 for i, k in enumerate(STATS)}}
    stf.append({"id": "sortBy", "options": {"sort": [{"field": "p50", "desc": False}]}})
    width = lambda name, w: {"matcher": {"id": "byName", "options": name},
                             "properties": [{"id": "custom.width", "value": w}]}
    t = {
        "id": next(_id), "type": "table", "title": f"{title} · per experiment", "description": tdesc,
        "datasource": DS, "gridPos": {"x": x + 24 - TABLE_W, "y": y, "w": TABLE_W, "h": CARD_H},
        "targets": [target], "transformations": stf,
        "fieldConfig": {
            "defaults": {"unit": "ms", "decimals": None, "custom": {"align": "auto", "minWidth": 40,
                         "cellOptions": {"type": "auto"}, "inspect": False}},
            "overrides": [
                {"matcher": {"id": "byName", "options": "n"},
                 "properties": [{"id": "unit", "value": "none"}, {"id": "decimals", "value": 0},
                                {"id": "custom.width", "value": 42}]},
                width("experiment", 150), width("p50", 64), width("p95", 64), width("max", 72),
            ]},
        "options": {"showHeader": True, "cellHeight": "sm", "footer": {"show": False},
                    "enablePagination": False, "sortBy": [{"displayName": "p50", "desc": False}]},
    }
    return [h, t]


# -- the "Per agent" row ---------------------------------------------------------------
# /v1/perf/samples has no `agent` parameter (perf.rs Filter: component, metric, experiment,
# run, path, since), so every per-agent query fetches the run's rows and the JSONata root
# selector keeps or groups by agent in Grafana's Infinity backend. Follow-up for the API: an
# `agent` filter, and `by=agent` on /v1/perf/summary, so the provider does this instead.
AGENT = 'agent = "${agent}"'
P50 = "($s := $sort($v); $s[$ceil($count($s) / 2) - 1])"  # nearest rank, as summarize.py


def per_agent(ref, sel, name, expr, keep=None):
    """One row per agent of the selected run: {agent, name: expr over that agent's values $v}."""
    rows = "samples" + (f"[{keep}]" if keep else "")
    root = ("$append([], $each(" + rows + "{agent: [value]}, function($v, $k) "
            '{{"agent": $k, "' + name + '": ' + expr + "}}))")
    return infinity(ref, f"/v1/perf/samples?{sel}&{SEL}&limit={LIMIT}", root,
                    [("agent", "string"), (name, "number")])


def agent_samples(sel, cols, ref="A"):
    return infinity(ref, f"/v1/perf/samples?{sel}&{SEL}&limit={LIMIT}",
                    f"$append([], samples[{AGENT}])", cols)


def agent_row(cards, keys, y):
    """The selected run's agents as a table, then the selected agent's VM start split and one
    histogram per remaining card of `keys` (report.py's AGENT_ROW)."""
    out = [{"id": next(_id), "type": "row", "title": "Per agent", "collapsed": False,
            "gridPos": {"x": 0, "y": y, "w": 24, "h": 1}, "panels": []}]
    y += 1
    act = selector(cards["edge_act"])
    cols = [  # (column, card selector, aggregate, keep, unit)
        ("VM start", selector(cards["start_ms"]), P50, None, "ms"),
        ("guest boot", selector(cards["boot_ms"]), P50, None, "ms"),
        ("calls", selector(cards["model_rtt_ms"]), "$count($v)", None, "none"),
        ("tokens out", "component=gateway&metric=output_tokens", "$sum($v)", None, "none"),
        ("acts", act, "$count($v)", "status >= 200 and status < 300", "none"),
        ("4xx acts", act, "$count($v)", "status >= 400 and status < 500", "none"),
        ("think p50", selector(cards["think_ms"]), P50, None, "ms"),
    ]
    refs = "ABCDEFGHIJ"
    targets = [per_agent(refs[i], sel, name, expr, keep) for i, (name, sel, expr, keep, _u) in enumerate(cols)]
    unit = lambda name, u: {"matcher": {"id": "byName", "options": name},
                            "properties": [{"id": "unit", "value": u}, {"id": "decimals", "value": 0}]}
    out.append({
        "id": next(_id), "type": "table", "title": "Agents of the selected run",
        "description": ("One row per agent of ${run}: VM start and guest boot (p50 if several runs are selected), "
                        "model calls answered by the gateway (n of model_rtt_ms rows) and their output tokens, "
                        "2xx and 4xx `/world/act` requests at the edge, and the p50 think time. "
                        "Grouped by agent in the query (the API has no agent filter yet)."),
        "datasource": DS, "gridPos": {"x": 0, "y": y, "w": 24, "h": 8}, "targets": targets,
        "transformations": [
            {"id": "joinByField", "options": {"byField": "agent", "mode": "outerTabular"}},
            {"id": "organize", "options": {"indexByName": {"agent": 0, **{c[0]: i + 1 for i, c in enumerate(cols)}}}},
            {"id": "sortBy", "options": {"sort": [{"field": "agent", "desc": False}]}},
        ],
        # the joined frames would otherwise suffix each column with its query's refId
        "fieldConfig": {"defaults": {"displayName": "${__field.name}",
                                     "custom": {"align": "auto", "cellOptions": {"type": "auto"}, "inspect": False}},
                        "overrides": [unit(c[0], c[4]) for c in cols]},
        "options": {"showHeader": True, "cellHeight": "sm", "footer": {"show": False},
                    "sortBy": [{"displayName": "agent", "desc": False}]},
    })
    y += 8
    w = 24 // (1 + len([k for k in keys if not k.startswith("start_")]))
    phases = [k for k in keys if k.startswith("start_")]
    x = 0
    if phases:
        targets = [per_agent(refs[i], selector(cards[k]), cards[k][2], P50, AGENT) for i, k in enumerate(phases)]
        out.append({
            "id": next(_id), "type": "barchart", "title": "VM start of ${agent}, by step",
            "description": "\n\n".join(f"{cards[k][2]}: {cards[k][3]}" for k in phases)
                           + "\n\nThe steps sum to the VM start exactly (p50 per step if several runs are selected).",
            "datasource": DS, "gridPos": {"x": x, "y": y, "w": w, "h": 9}, "targets": targets,
            "transformations": [{"id": "joinByField", "options": {"byField": "agent", "mode": "outerTabular"}}],
            "fieldConfig": {"defaults": {"unit": "ms", "min": 0, "color": {"mode": "palette-classic"},
                                         "displayName": "${__field.name}",
                                         "custom": {"fillOpacity": 80, "lineWidth": 0}}, "overrides": []},
            "options": {"orientation": "horizontal", "xField": "agent", "stacking": "normal",
                        "showValue": "always", "groupWidth": 0.6, "barWidth": 0.9,
                        "legend": {"showLegend": True, "displayMode": "list", "placement": "bottom"},
                        "tooltip": {"mode": "multi", "sort": "none"}},
        })
        x += w
    for key in keys:
        if key in phases:
            continue
        card, bound = cards[key], BOUND_MS[key]
        out.append({
            "id": next(_id), "type": "histogram", "title": f"{card[2]} of ${{agent}} (≤ {fmt_ms(bound)})",
            "description": f"{describe(card)}\n\nThe selected agent's samples only; values above {fmt_ms(bound)} are not drawn.",
            "datasource": DS, "gridPos": {"x": x, "y": y, "w": w, "h": 9},
            "targets": [agent_samples(selector(card), [("value", "number")])],
            "transformations": [{"id": "filterByValue", "options": {"type": "include", "match": "all",
                                                                    "filters": [flt("value", "lowerOrEqual", bound)]}}],
            "fieldConfig": {"defaults": {"unit": "ms", "min": 0, "max": bound, "displayName": card[2],
                                         "color": {"mode": "palette-classic"},
                                         "custom": {"fillOpacity": 60, "lineWidth": 1, "gradientMode": "none",
                                                    "stacking": {"mode": "none", "group": "A"}}},
                            "overrides": []},
            "options": {"combine": False, "bucketSize": bound / BUCKETS, "bucketOffset": 0,
                        "legend": {"showLegend": False, "displayMode": "list", "placement": "bottom"},
                        "tooltip": {"mode": "single", "sort": "none"}},
        })
        x += w
    return out, y + 9


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--out", type=Path, default=OUT, help=f"output JSON (default {OUT})")
    args = ap.parse_args()
    lit = literals(REPORT, {"CARDS", "SECTIONS", "AGENT_ROW"})
    cards, sections = lit["CARDS"], lit["SECTIONS"]
    assert set(BOUND_MS) == set(cards), set(BOUND_MS) ^ set(cards)
    panels, y = agent_row(cards, lit["AGENT_ROW"], 0)

    def overall(sel, field="p50"):
        return infinity("A", f"/v1/perf/summary?{sel}&{SEL}", f'$append([], metrics[0].{{"{field}": {field}}})',
                        [(field, "number")])

    top = [
        ("runs", infinity("A", f"/v1/perf/summary?by=run&{SEL}", '$append([], {"runs": $count(groups)})',
                          [("runs", "number")]), "none"),
        ("samples", infinity("A", f"/v1/perf/summary?{SEL}", '$append([], {"samples": $sum(metrics.n)})',
                             [("samples", "number")]), "short"),
        ("VM start p50", overall(selector(cards["start_ms"])), "ms"),
        ("model call p50", overall(selector(cards["model_rtt_ms"])), "ms"),
        ("edge act p50", overall(selector(cards["edge_act"])), "ms"),
        ("collector lag p50", overall(selector(cards["lag_p50_ms"])), "ms"),
    ]
    x = 0
    for title, target, unit in top:
        panels.append(stat(title, [target], x, y, 4, 4, unit=unit))
        x += 4
    y += 4

    for _sid, title, keys in sections:
        panels.append({"id": next(_id), "type": "row", "title": title, "collapsed": False,
                       "gridPos": {"x": 0, "y": y, "w": 24, "h": 1}, "panels": []})
        y += 1
        for key in keys:  # one card per line: histogram + its table
            panels += card_panels(key, cards[key], 0, y)
            y += CARD_H

    def var(name, url):
        # An Infinity variable: "All" is an empty value, which the provider reads as no filter.
        root = ('$append([{"__text": "All", "__value": ""}], '
                '$map(groups, function($g) {{"__text": $g, "__value": $g}}))')
        q = infinity(name, url, root, [("__text", "string"), ("__value", "string")])
        return {
            "name": name, "label": name, "type": "query", "datasource": DS,
            "query": {"queryType": "infinity", "infinityQuery": q, "query": "", "refId": name},
            "refresh": 1, "multi": False, "includeAll": False, "sort": 0,
            "current": {"selected": True, "text": "All", "value": ""},
        }

    def agent_var():
        # the run's agents, from its VM starts (one per agent), in agent-number order
        root = ('$append([], $map($sort($distinct(samples.agent), function($a, $b) '
                '{$number($substringAfter($a, "agent-")) > $number($substringAfter($b, "agent-"))}), '
                'function($a) {{"__text": $a, "__value": $a}}))')
        q = infinity("agent", f"/v1/perf/samples?component=vm&metric=start_ms&run=${{run}}&limit=1000", root,
                     [("__text", "string"), ("__value", "string")])
        return {
            "name": "agent", "label": "agent", "type": "query", "datasource": DS,
            "query": {"queryType": "infinity", "infinityQuery": q, "query": "", "refId": "agent"},
            "refresh": 1, "multi": False, "includeAll": False, "sort": 0,
            "current": {"selected": True, "text": "agent-1", "value": "agent-1"},
        }

    dash = {
        "uid": "openswarm-latency", "title": "OpenSwarm latency", "editable": False,
        "description": "OpenSwarm run latencies (edge, gateway, world, host/guest timings, collector), read from the provider's /v1/perf API. The records stay the truth; this board only reads.",
        "tags": ["openswarm", "perf"], "timezone": "utc", "schemaVersion": 41, "version": 1,
        # The API covers every run the provider serves; the variables filter it, not time.
        "time": {"from": "now-1y", "to": "now"}, "timepicker": {"hidden": True}, "refresh": "",
        "templating": {"list": [var("experiment", "/v1/perf/summary?by=experiment&component=run&metric=wall_ms"),
                                var("run", "/v1/perf/summary?by=run&experiment=${experiment}"),
                                agent_var()]},
        "annotations": {"list": []}, "panels": panels,
    }
    args.out.write_text(json.dumps(dash, indent=2, ensure_ascii=False) + "\n")
    print(f"wrote {args.out} ({len(panels)} panels)")


if __name__ == "__main__":
    main()
